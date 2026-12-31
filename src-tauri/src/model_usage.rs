//! model_usage_probe 命令壳(2026-10-12 设置页重设计 spec §5;
//! 2026-10-16 Task 10 换 provider 级)。
//! 职责链:v2 读路径找 provider → 端点优先级(chat → openai → anthropic,
//! 只看启用切片)取首个 base_url → adapter 匹配(不匹配 = Unsupported,
//! 零网络零 key 读取)→ keychain 读 key `llm_api_key_<p_id>`(缺失 =
//! error/auth "no_key",零网络)→ kaya_core::usage_probe。
//! app_log 只记 {provider_id, status} 不记金额(key 更不可能出现)。

use std::sync::atomic::Ordering;
use tauri::State;

use futures::future::BoxFuture;

use kaya_core::usage_probe::{
    adapter_for, probe_usage, probe_usage_with, ProbeCredentialMode, UsageCredentialError,
    UsageCredentialProvider, UsageProbeReport,
};

use crate::auth_region::Region;
use crate::auth_tauri::AuthState;
use crate::model_library::{provider_auth_kind, KeyStore, ModelProvider};

/// 测试可注入的解析结果(命令壳 = 薄封装,逻辑全在这层)。
pub(crate) enum ProbeTarget {
    Unsupported,
    NoKey,
    /// keychain 读取失败(本地故障,2026-10-12 发版 review round-1 F4)
    /// —— 与「没有 key」(NoKey → error/auth)分列:此前 Err 被吞成
    /// NoKey,前端染黄点报「key 失效(401/403)」是误报。
    KeychainFailed,
    Probe {
        base_url: String,
        api_key: String,
    },
    /// oauth provider(Task 6):adapter 命中后才允许 resolve(零凭据动作
    /// 保持在 miss 之前);bearer 由异步段 `resolve_bearer` 解析。
    ///
    /// `provider` 是解析目标时的快照(与 `base_url` 同源):凭据解析必须用
    /// 它,不能让 resolver 内部再读一次库 —— 两次读之间换库会绕过端点白名单
    /// (review Important:TOCTOU)。
    ProbeOAuth {
        base_url: String,
        provider: ModelProvider,
    },
}

pub(crate) fn resolve_probe_target(
    provider: &ModelProvider,
    keys: &mut dyn KeyStore,
) -> ProbeTarget {
    // 端点优先级:chat → openai → anthropic;只看 enabled(缺省 true)
    // 的切片;取第一个 base_url trim 非空的。
    let base_url = [
        provider
            .chat
            .as_ref()
            .filter(|c| c.enabled)
            .map(|c| c.base_url.as_str()),
        provider
            .openai
            .as_ref()
            .filter(|e| e.enabled)
            .map(|e| e.base_url.as_str()),
        provider
            .anthropic
            .as_ref()
            .filter(|e| e.enabled)
            .map(|e| e.base_url.as_str()),
    ]
    .into_iter()
    .flatten()
    .map(str::trim)
    .find(|u| !u.is_empty());
    let Some(base_url) = base_url else {
        return ProbeTarget::Unsupported;
    };
    // adapter 不匹配 → Unsupported(此时绝不读 keychain / 绝不 resolve)。
    if adapter_for(base_url).is_none() {
        return ProbeTarget::Unsupported;
    }
    // oauth:凭据归 resolve_bearer(异步段),同步阶段零 keychain 读。
    if provider_auth_kind(provider) == "oauth" {
        return ProbeTarget::ProbeOAuth {
            base_url: base_url.to_string(),
            provider: provider.clone(),
        };
    }
    // 匹配 → 读 key:keychain **读错误**(Err)与「没有 key」(Ok(None)/
    // 空)分列 —— F4:Err 是本地故障(error_kind "internal"),不是 key
    // 失效,不能吞成 NoKey 让前端报「key 已失效(401/403)」误报。
    match keys.get_for_provider(provider) {
        Ok(Some(k)) if !k.trim().is_empty() => ProbeTarget::Probe {
            base_url: base_url.to_string(),
            api_key: k,
        },
        Ok(_) => ProbeTarget::NoKey,
        Err(_) => ProbeTarget::KeychainFailed,
    }
}

/// oauth 探测凭据(Task 6):`resolve_bearer` 的 Automatic(首次)/
/// ForceAfter401(401 后)两态;usage 是只读路径 —— 二次 401 只报 auth,
/// 不 mark_expired(不改变登录态)。
struct OAuthProbeCredential {
    region: Region,
    staging: bool,
    /// 与探测目标 base_url 同源的 provider 快照(见 `ProbeTarget::ProbeOAuth`)。
    provider: ModelProvider,
}

impl UsageCredentialProvider for OAuthProbeCredential {
    fn refreshable(&self) -> bool {
        true
    }

    fn resolve<'a>(
        &'a self,
        mode: ProbeCredentialMode,
    ) -> BoxFuture<'a, Result<String, UsageCredentialError>> {
        let (region, staging, provider) = (self.region, self.staging, self.provider.clone());
        let resolve_mode = match mode {
            ProbeCredentialMode::Initial => crate::provider_auth::ResolveMode::Automatic,
            ProbeCredentialMode::ForceAfter401 { rejected_token } => {
                crate::provider_auth::ResolveMode::ForceAfter401 {
                    rejected_token: Some(rejected_token),
                }
            }
        };
        Box::pin(async move {
            match crate::provider_auth::resolve_bearer_with_seams(
                region,
                staging,
                std::slice::from_ref(&provider),
                &provider.id,
                kaya_core::net::proxy::ProxyScope::Usage,
                resolve_mode,
            )
            .await
            {
                Ok(b) => Ok(b.token),
                // review M3:无凭据类哨兵 → auth;keychain / join / refresh
                // 瞬态失败 → internal(前端不误报「key 失效」)。
                Err(e) if crate::provider_auth::is_no_credential_sentinel(&e) => {
                    Err(UsageCredentialError::NoCredential(e))
                }
                Err(e) => Err(UsageCredentialError::Internal(e)),
            }
        })
    }
}

/// 库读取 / keychain 读取都是同步 I/O(keyring 是同步 API),收进一次
/// spawn_blocking(与 model_library 命令层同先例)。
async fn probe_provider_usage(
    provider_id: String,
    region: Region,
    staging: bool,
) -> UsageProbeReport {
    let target = tauri::async_runtime::spawn_blocking(move || -> Result<ProbeTarget, String> {
        let store = crate::model_library::store_path()?;
        // Task 10:换 v2 读路径(`read_providers` = load_library + providers_of,
        // 与 overview 同一读口;迁移由漏斗承担,这里纯读)。
        // Task 14 终检(usage_probe 是否纳入迁移触发)结论:不纳入 ——
        // 探测的全部调用方(SettingsModels 挂载批量探测 / ProviderList 用量行
        // 重试)之前必然先跑过 model_library_list / overview(漏斗命令,首个
        // 即触发 v1→v2 迁移),不存在「未经迁移的 v1 库 + 手持 p_ id 直接
        // probe」的入口;给纯读路径塞写迁移反而违反读口零副作用口径。
        let providers = crate::model_library::read_providers(&store)?;
        let provider = providers
            .iter()
            .find(|p| p.id == provider_id)
            .ok_or_else(|| "model_usage_unknown_provider".to_string())?;
        let mut keys = crate::model_library::keychain_store(region, staging);
        Ok(resolve_probe_target(provider, &mut *keys))
    })
    .await;
    match target {
        Err(e) => err_report("parse", &format!("probe join error: {e}")),
        Ok(Err(msg)) if msg == "model_usage_unknown_provider" => {
            err_report("parse", "unknown provider")
        }
        Ok(Err(msg)) => err_report("parse", &msg),
        Ok(Ok(ProbeTarget::Unsupported)) => UsageProbeReport {
            status: "unsupported",
            kind: None,
            balance: None,
            used: None,
            limit: None,
            currency: None,
            error_kind: None,
            message: None,
        },
        Ok(Ok(ProbeTarget::NoKey)) => err_report("auth", "no_key"),
        // F4:keychain 读失败单列 internal(本地故障,前端不染黄点,只在
        // 用量行显示「本地钥匙串读取失败」)。
        Ok(Ok(ProbeTarget::KeychainFailed)) => err_report("internal", "keychain_read_failed"),
        Ok(Ok(ProbeTarget::Probe { base_url, api_key })) => probe_usage(&base_url, &api_key).await,
        // Task 6:oauth 凭据归 resolve_bearer(Automatic;401 → ForceAfter401
        // 重试一次,403 不刷新;由 core 编排)。adapter miss 已在上方短路。
        Ok(Ok(ProbeTarget::ProbeOAuth { base_url, provider })) => {
            let credential = OAuthProbeCredential {
                region,
                staging,
                provider,
            };
            probe_usage_with(&base_url, &credential).await
        }
    }
}

fn err_report(error_kind: &'static str, message: &str) -> UsageProbeReport {
    UsageProbeReport {
        status: "error",
        kind: None,
        balance: None,
        used: None,
        limit: None,
        currency: None,
        error_kind: Some(error_kind),
        message: Some(message.to_string()),
    }
}

/// Tauri 约束:带 `State` 引用的 async 命令必须返回 `Result` —— 探测失败
/// 语义已编码在 UsageProbeReport 里(status/error_kind),这里恒 `Ok`。
#[tauri::command]
pub async fn model_usage_probe(
    state: State<'_, AuthState>,
    provider_id: String,
) -> Result<UsageProbeReport, String> {
    let staging = state.staging.load(Ordering::Relaxed);
    let region = state.region();
    let report = probe_provider_usage(provider_id.clone(), region, staging).await;
    // app_log 只记 {provider_id, status} —— 金额与 key 绝不进日志。
    let level = if report.status == "error" {
        "warn"
    } else {
        "info"
    };
    let _ = kaya_core::app_log::io::append_line(
        "model_usage",
        level,
        serde_json::json!({ "provider_id": provider_id, "status": report.status }),
    )
    .await;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model_library::{ChatEndpointV2, KeyStore, ModelProvider, ProviderEndpointV2};
    use std::collections::HashMap;

    #[derive(Default)]
    struct FakeKeys {
        map: HashMap<String, String>,
    }

    impl KeyStore for FakeKeys {
        fn set(&mut self, key: &str, value: &str) -> Result<(), String> {
            self.map.insert(key.to_string(), value.to_string());
            Ok(())
        }
        fn delete(&mut self, key: &str) -> Result<(), String> {
            self.map.remove(key);
            Ok(())
        }
        fn get(&self, key: &str) -> Result<Option<String>, String> {
            Ok(self.map.get(key).cloned())
        }
    }

    fn chat_ep(base_url: &str, enabled: bool) -> ChatEndpointV2 {
        ChatEndpointV2 {
            base_url: base_url.into(),
            reasoning_model: None,
            thinking: "auto".into(),
            max_context_messages: None,
            enabled,
        }
    }

    fn provider_ep(base_url: &str, enabled: bool) -> ProviderEndpointV2 {
        ProviderEndpointV2 {
            base_url: base_url.into(),
            wire: "chat".into(),
            enabled,
        }
    }

    fn provider_with(
        id: &str,
        name: &str,
        chat: Option<ChatEndpointV2>,
        anthropic: Option<ProviderEndpointV2>,
        openai: Option<ProviderEndpointV2>,
    ) -> ModelProvider {
        ModelProvider {
            id: id.into(),
            name: name.into(),
            preset_id: None,
            chat,
            anthropic,
            openai,
            auth_kind: None,
            legacy_entry_id: None,
            models: vec![],
            models_fetched_at: None,
            models_fetch_error: None,
            extra_headers: std::collections::BTreeMap::new(),
        }
    }

    fn provider_deepseek_no_key() -> ModelProvider {
        provider_with(
            "p_00000001",
            "DeepSeek",
            Some(chat_ep("https://api.deepseek.com", true)),
            None,
            None,
        )
    }

    fn provider_anthropic() -> ModelProvider {
        provider_with(
            "p_00000002",
            "Claude",
            None,
            Some(provider_ep("https://api.anthropic.com", true)),
            None,
        )
    }

    fn provider_chat_disabled_openai_deepseek() -> ModelProvider {
        provider_with(
            "p_00000003",
            "DeepSeek openai",
            Some(chat_ep("https://api.deepseek.com", false)),
            None,
            Some(provider_ep("https://api.deepseek.com/v1", true)),
        )
    }

    fn fake_keys_empty() -> FakeKeys {
        FakeKeys::default()
    }

    fn fake_keys_with() -> FakeKeys {
        let mut keys = FakeKeys::default();
        // keychain 键 = `llm_api_key_<p_id>`(provider id,Task 10)。
        keys.map
            .insert("llm_api_key_p_00000003".into(), "sk-x".into());
        keys
    }

    #[test]
    fn provider_without_key_short_circuits_to_auth_error() {
        // provider 端点 host = api.deepseek.com,keystore 空
        let mut keys = fake_keys_empty();
        let r = resolve_probe_target(&provider_deepseek_no_key(), &mut keys);
        assert!(matches!(r, ProbeTarget::NoKey));
    }

    #[test]
    fn keychain_read_error_is_internal_not_no_key() {
        // F4(2026-10-12 发版 review round-1):keychain Err 单列
        // KeychainFailed(→ error/internal "keychain_read_failed"),不能
        // 吞成 NoKey 让前端报「key 已失效(401/403)」误报。
        struct FailingKeys;
        impl KeyStore for FailingKeys {
            fn set(&mut self, _key: &str, _value: &str) -> Result<(), String> {
                Err("keychain locked".into())
            }
            fn delete(&mut self, _key: &str) -> Result<(), String> {
                Err("keychain locked".into())
            }
            fn get(&self, _key: &str) -> Result<Option<String>, String> {
                Err("keychain locked".into())
            }
        }
        let mut keys = FailingKeys;
        let r = resolve_probe_target(&provider_deepseek_no_key(), &mut keys);
        assert!(matches!(r, ProbeTarget::KeychainFailed));
    }

    #[test]
    fn unsupported_host_never_needs_key() {
        // host 不在 adapter 表(anthropic)→ Unsupported,即使 key 缺失
        // 也不报 no_key(不报「该服务商不提供用量查询」以外的误导)
        let mut keys = fake_keys_empty();
        let r = resolve_probe_target(&provider_anthropic(), &mut keys);
        assert!(matches!(r, ProbeTarget::Unsupported));
    }

    #[test]
    fn enabled_endpoint_priority_is_chat_then_openai_then_anthropic() {
        // provider 同时有 chat(停用)+ openai(启用,host deepseek)→ 用 openai 的 base_url
        let mut keys = fake_keys_with();
        let r = resolve_probe_target(&provider_chat_disabled_openai_deepseek(), &mut keys);
        match r {
            ProbeTarget::Probe { base_url, .. } => assert!(base_url.contains("deepseek")),
            _ => panic!("expected Probe"),
        }
    }

    // ── Task 6:oauth 凭据面(adapter miss 先于一切凭据动作)────────────

    /// 计数 fake:记录 api_key 与 oauth token 的读取次数。
    #[derive(Default)]
    struct CountingKeys {
        ok: HashMap<String, String>,
        oauth: HashMap<String, String>,
        gets: std::cell::RefCell<HashMap<String, usize>>,
        oauth_gets: std::cell::RefCell<usize>,
    }
    impl KeyStore for CountingKeys {
        fn set(&mut self, key: &str, value: &str) -> Result<(), String> {
            self.ok.insert(key.to_string(), value.to_string());
            Ok(())
        }
        fn delete(&mut self, key: &str) -> Result<(), String> {
            self.ok.remove(key);
            Ok(())
        }
        fn get(&self, key: &str) -> Result<Option<String>, String> {
            *self.gets.borrow_mut().entry(key.to_string()).or_insert(0) += 1;
            Ok(self.ok.get(key).cloned())
        }
        fn oauth_access_token(&self, provider_id: &str) -> Result<Option<String>, String> {
            *self.oauth_gets.borrow_mut() += 1;
            Ok(self.oauth.get(provider_id).cloned())
        }
    }
    impl CountingKeys {
        fn total_gets(&self) -> usize {
            self.gets.borrow().values().sum()
        }
        fn oauth_gets(&self) -> usize {
            *self.oauth_gets.borrow()
        }
    }

    fn oauth_provider_deepseek() -> ModelProvider {
        let mut p = provider_deepseek_no_key();
        p.id = "p_oauth01".into();
        p.auth_kind = Some("oauth".into());
        p
    }

    /// adapter miss → Unsupported,**零 keychain / 零 resolver**(oauth 与
    /// api_key provider 都不得有任何凭据动作)。
    #[test]
    fn adapter_miss_never_touches_credentials() {
        let mut keys = CountingKeys::default();
        let r = resolve_probe_target(&provider_anthropic(), &mut keys);
        assert!(matches!(r, ProbeTarget::Unsupported));
        let mut oauth_kimi = provider_with(
            "p_oauth_kimi",
            "Kimi",
            Some(chat_ep("https://api.kimi.com/coding/v1", true)),
            None,
            None,
        );
        oauth_kimi.auth_kind = Some("oauth".into());
        let r = resolve_probe_target(&oauth_kimi, &mut keys);
        assert!(matches!(r, ProbeTarget::Unsupported));
        assert_eq!(keys.total_gets(), 0, "adapter miss 零 api_key 读");
        assert_eq!(keys.oauth_gets(), 0, "adapter miss 零 oauth 读");
    }

    /// adapter 命中:oauth provider 走 `ProbeOAuth`(不在同步阶段读凭据;
    /// resolve_bearer 归探测异步段),api_key provider 仍走 keychain。
    #[test]
    fn adapter_hit_routes_oauth_to_resolver_target() {
        let mut keys = CountingKeys::default();
        let r = resolve_probe_target(&oauth_provider_deepseek(), &mut keys);
        match r {
            ProbeTarget::ProbeOAuth { base_url, provider } => {
                assert!(base_url.contains("deepseek"));
                assert_eq!(provider.id, "p_oauth01");
            }
            _ => panic!("oauth provider 必须走 ProbeOAuth"),
        }
        assert_eq!(keys.total_gets(), 0);
        assert_eq!(keys.oauth_gets(), 0, "同步解析阶段零 oauth 读");

        // api_key provider 命中 adapter → 既有 keychain 路径。
        let mut keys = CountingKeys::default();
        keys.ok
            .insert("llm_api_key_p_00000001".into(), "sk-x".into());
        let r = resolve_probe_target(&provider_deepseek_no_key(), &mut keys);
        assert!(matches!(r, ProbeTarget::Probe { .. }));
        assert_eq!(keys.total_gets(), 1);
        assert_eq!(keys.oauth_gets(), 0);
    }

    /// oauth provider 无 token 包不是同步阶段的事 —— 目标仍为 ProbeOAuth,
    /// 由探测异步段拿 resolve_bearer 的固定哨兵(保「adapter 命中才 resolve」)。
    #[test]
    fn oauth_provider_without_token_still_targets_oauth_probe() {
        let mut keys = CountingKeys::default();
        let r = resolve_probe_target(&oauth_provider_deepseek(), &mut keys);
        assert!(matches!(r, ProbeTarget::ProbeOAuth { .. }));
        assert_eq!(keys.oauth_gets(), 0);
    }
}
