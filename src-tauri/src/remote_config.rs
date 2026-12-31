//! 远程控制(云中继)Phase 0 任务 0-E:远程端发起 chat 回合时的配置解析。
//!
//! 背景(spec `docs/superpowers/specs/2026-09-15-remote-access-design.md`
//! §4.5):远程端(浏览器 / APP)发来的 `chat_send` 在 Rust 侧入站,**没有
//! 前端 store 快照**可用 —— 桌面 chat 的 provider / 模型 / key 都来自
//! WebView 内存态,远程路径必须在 Rust 侧自持解析。
//!
//! 解析优先级:
//! 1. **已登录且有付费权限**(`builtin_allowed`,由调用方从 AuthState 快照
//!    按 `require_paid_access` 同口径判定)→ `Builtin`:走内置模型(yunhou
//!    `/chat` 代理)。**本函数不碰 token** —— JWT 在使用时经
//!    `chat_access_token` 获取(刷新器注入 `YunhouChatProvider`,与桌面
//!    `llm_commands.rs` 同模式)。
//! 2. 否则回退 BYOK:`~/.kaya/model-library.json` 里按「Chat 消费协议」
//!    (chat 端点优先、缺 chat 回退 openai;**停用的切片视同被摘掉**,
//!    `enabled == false` 与从未配置同口径,2026-09-18 E53/E52b;trim 后
//!    空值视为不可解析 —— 与前端 `modelLibrary.ts::providerModelToProfile`
//!    的 chat→openai 同口径)解析:provider × model 双重循环,选中第一个
//!    chat 可用(含 openai 回退)且模型启用、protocols 覆盖的
//!    (provider, model),且该 provider 在 keychain 有非空
//!    `llm_api_key_<p_id>` → `Byok`(OpenAI 兼容 provider)。
//!    (2026-10-16 供应商分层 Task 11:v1 `read_entries` → v2
//!    `read_providers`;端点不再带 model,模型 id 取自 `ProviderModel`。
//!    2026-10-17 PR#105 review N-1:读前经 `ensure_migrated_v2` 触发
//!    v1→v2 迁移 —— 本路径不经 mutate_library 漏斗,不触发的话升级后
//!    首次 remote_enable 会把「迁移还没跑」误报成「未配置模型」。)
//! 3. 都没有 → `Ok(None)`(调用方按「未配置模型」回错)。
//!
//! 错误语义(2026-09-15 review I7):库文件**读取失败**(损坏 / IO)返回
//! `Err` 原样上抛 —— 此前折叠进 None,enable 侧会把「库损坏」误报成
//! 「需要已登录 / 配置模型」,真实原因被吞。缺文件 = 空库(`Ok(None)`,
//! 不算错误)。keychain 单条读失败仍按「跳过该 provider」降级(不阻断解析,
//! 错误日志只含 provider id)。
//!
//! 安全约定:
//! - `api_key` **绝不离开 Rust、绝不进日志、绝不上 wire**(spec §4.5):
//!   `RemoteChatConfig` 不实现 `Serialize`,`Debug` 手写 redact;
//! - 错误路径(库损坏 / keychain 失败)不泄露条目内容 —— 日志只含
//!   provider id;
//! - 本函数 Phase 0 暂不被任何命令调用(`pub(crate)` 供 Phase 1 的远程
//!   入站分发使用),不挂 Tauri 命令。

use std::path::Path;

use crate::model_library::{
    model_protocol_covers, read_providers, KeyStore, ModelProvider, ProviderModel,
};

/// 内置模型的占位 model —— 仅是本地展示/日志口径标记(2026-09-28 model
/// picker 起改为中性占位名,去品牌化):内置路径的 YunhouChatProvider 不
/// 消费 ChatRequest.model,真实模型由服务端默认或用户 picker 选择决定
/// (`builtin_model` wire 字段,None = 跟随默认)。远程端没有前端快照,
/// 缺省值在 Rust 侧自持一份。
pub(crate) const DEFAULT_BUILTIN_MODEL: &str = "yunhou-builtin";

/// 远程 chat 回合的 provider 配置。
///
/// 不实现 `Serialize`:它绝不跨 IPC / wire 边界(Phase 1 只在本进程内
/// 消费,直接构造 provider)。`api_key` 的 redact 见下方手写 `Debug`。
pub(crate) enum RemoteChatConfig {
    /// 内置模型(yunhou `/chat` 代理;JWT 在使用时经 `chat_access_token`
    /// 获取,本结构不含 token)。
    Builtin { model: String },
    /// BYOK(OpenAI 兼容 provider,`OpenAiCompatibleProvider`)。
    Byok {
        provider_id: String,
        model: String,
        base_url: String,
        api_key: String,
    },
    /// 统一模型库 provider(Phase 3 Task 5):oauth 凭据不再走
    /// keychain → 内存 key 的快照,**只带 id 与模型** —— client 由
    /// `统一网关的模型库路由` 在 turn 装配时解析
    /// (endpoint + 凭据都在那一步;token 不落本结构)。
    LibraryProvider { provider_id: String, model: String },
}

impl std::fmt::Debug for RemoteChatConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RemoteChatConfig::Builtin { model } => {
                f.debug_struct("Builtin").field("model", model).finish()
            }
            // api_key 永不进 Debug 输出(redact 定长串,不泄露长度)。
            RemoteChatConfig::Byok {
                provider_id,
                model,
                base_url,
                ..
            } => f
                .debug_struct("Byok")
                .field("provider_id", provider_id)
                .field("model", model)
                .field("base_url", base_url)
                .field("api_key", &"<redacted>")
                .finish(),
            RemoteChatConfig::LibraryProvider { provider_id, model } => f
                .debug_struct("LibraryProvider")
                .field("provider_id", provider_id)
                .field("model", model)
                .finish(),
        }
    }
}

/// 解析远程 chat 回合的 provider 配置(纯函数为主:库路径与 keychain 都
/// 由调用方注入,测试用 tempdir + 内存 fake,不碰 HOME / 真实 keychain,
/// 因此**不需要 HOME_LOCK**)。
///
/// `builtin_allowed` = 「已登录且有付费权限」:由调用方从 AuthState 快照
/// 判定(与 `require_paid_access(_, "builtin_chat")` 同口径)。本函数不读
/// AuthState、不碰 token —— 保持同步纯函数,远程入站(可能在任意 tokio
/// task 里)直接可用。
pub(crate) fn resolve_remote_chat_config(
    builtin_allowed: bool,
    store_path: &Path,
    keys: &mut dyn KeyStore,
    oauth_available: &dyn Fn(&ModelProvider) -> bool,
) -> Result<Option<RemoteChatConfig>, String> {
    // 1. 内置模型优先(与桌面 round-138 起的默认取向一致);此时完全不读
    //    库文件与 keychain。
    if builtin_allowed {
        return Ok(Some(RemoteChatConfig::Builtin {
            model: DEFAULT_BUILTIN_MODEL.to_string(),
        }));
    }
    // 2. BYOK 回退:先触发 v1→v2 迁移(2026-10-17 PR#105 review N-1)——
    //    本路径不经 `mutate_library` 漏斗,升级后首次 remote_enable 时库
    //    文件可能仍是 v1,直读 v2 providers 会拿到空表,把「迁移还没跑」
    //    误报成「未配置模型」。迁移失败不阻断(`ensure_migrated_v2` 内部
    //    留痕,读路径按库现状降级,下次漏斗命令自然重试)。
    //    库读取失败(损坏 / IO)原样上抛(2026-09-15 review
    //    I7:折叠成 None 会让 enable 把「库损坏」误报成「需要登录 / 配置
    //    模型」,真实原因被吞);缺文件 = 空库,不是错误。
    crate::model_library::ensure_migrated_v2(store_path, keys);
    let providers = read_providers(store_path).map_err(|e| format!("模型库读取失败: {e}"))?;
    for provider in &providers {
        // 每个 provider 取第一个 chat 可用的模型(chat 端点优先、openai
        // 回退;模型级停用 / protocols 不覆盖跳过);没有可聊天模型 → 整个
        // provider 跳过(keychain 查询也随之省掉)。
        let Some((base_url, model)) = provider
            .models
            .iter()
            .find_map(|m| chat_endpoint(provider, m))
        else {
            continue;
        };
        // oauth provider(Phase 3 Task 5):有未过期的 token 包即选中 ——
        // 只带 provider_id + model,凭据在 turn 装配时经统一 resolver 解析
        // (token 不进本结构)。
        if crate::model_library::provider_auth_kind(provider) == "oauth" {
            if oauth_available(provider) {
                return Ok(Some(RemoteChatConfig::LibraryProvider {
                    provider_id: provider.id.clone(),
                    model,
                }));
            }
            continue;
        }
        // keychain 读失败 / 无 key / 空白 key → 跳过该 provider,继续试下一
        // 条(与 `entry_key_present` 的 trim 判定同口径)。日志只含 provider
        // id,不含端点值与 key。
        let api_key = match keys.get_for_provider(provider) {
            Ok(Some(k)) if !k.trim().is_empty() => k.trim().to_string(),
            Ok(_) => continue,
            Err(e) => {
                eprintln!(
                    "[remote] keychain read for provider {} failed: {e}",
                    provider.id
                );
                continue;
            }
        };
        return Ok(Some(RemoteChatConfig::Byok {
            provider_id: provider.id.clone(),
            model,
            base_url,
            api_key,
        }));
    }
    Ok(None)
}

/// oauth 可用性的前置闸:未被标 expired(Task 3 的纯内存标记)且端点通过
/// 目录白名单。抽成纯函数(review round-4 M-2):原实现把这两个判据埋在
/// 全局 runtime + keychain 里,一行测试都写不了。
fn oauth_gate(provider: &ModelProvider, expired: bool) -> bool {
    !expired && crate::provider_auth::oauth_endpoints_allowlisted(provider)
}

/// oauth provider 是否「有可用的登录凭据」:未被标 expired(Task 3 的纯内存
/// 标记)、端点通过目录白名单,且 token 包(内存缓存优先 → keychain)非空。
/// 与网关装配 / agent sync 同一口径 —— 端点不合规时真实 token 不会被发出,
/// 远程也不该选中它。
pub(crate) fn oauth_bundle_available(
    region: crate::auth_region::Region,
    staging: bool,
    provider: &ModelProvider,
) -> bool {
    let runtime = crate::provider_auth::auth_runtime();
    if !oauth_gate(provider, runtime.is_expired(&provider.id)) {
        return false;
    }
    // 始终先核验权威 Keychain：跨进程删除/登出（Ok(None)）立即 fail-closed；
    // 本进程刷新落盘失败的降级态由 `resolve_effective_bundle_with_keychain` 精确识别。
    match crate::secret_tauri::oauth_token_get_sync(region, staging, &provider.id) {
        Ok(kc_bundle) => runtime
            .resolve_effective_bundle_with_keychain(&provider.id, kc_bundle)
            .is_some(),
        // 固定文案(不带 keychain 错误串):与本模块其它路径「只记 provider
        // id」的口径一致。
        Err(_) => {
            eprintln!("[remote] oauth token read for {} failed", provider.id);
            false
        }
    }
}

/// 「Chat 消费协议」的端点解析(2026-10-16 Task 11,v2 口径):chat 端点
/// 优先,缺 chat(或 chat 不可用)回退 openai;模型须启用且 protocols
/// 覆盖对应协议(`model_protocol_covers`,缺省 = 全协议)。
/// 可用 = 切片存在 + enabled + base_url trim 后非空(与
/// `agent_model_sync::usable_v2` / 前端 `providerModelToProfile` 同口径;
/// 停用切片视同缺席,2026-09-18 E53)。返回值已 trim(model id 取自
/// `ProviderModel`,trim 后为空 = 不可解析)。
pub(crate) fn chat_endpoint(
    provider: &ModelProvider,
    model: &ProviderModel,
) -> Option<(String, String)> {
    if !model.enabled {
        return None;
    }
    // 2026-10-27(OpenAI ChatGPT 订阅):`openai-chatgpt` preset **不是**
    // kaya 内置 Chat(remote chat 复用同一 Chat 消费协议)的合法目标 ——
    // kaya 自身说 Chat Completions,ChatGPT backend 只说 Responses(且强制
    // 账号身份头)。整条 provider 跳过。
    if crate::model_library::provider_is_chatgpt_flavor(provider) {
        return None;
    }
    let model_id = model.id.trim();
    if model_id.is_empty() {
        return None;
    }
    let usable = |base_url: &str| {
        let base_url = base_url.trim();
        (!base_url.is_empty()).then(|| (base_url.to_string(), model_id.to_string()))
    };
    if let Some(chat) = provider.chat.as_ref().filter(|c| c.enabled) {
        if model_protocol_covers(model, "chat") {
            if let Some(ep) = usable(&chat.base_url) {
                return Some(ep);
            }
        }
    }
    let openai = provider
        .openai
        .as_ref()
        .filter(|e| e.enabled && e.wire.trim() != "responses")?;
    if !model_protocol_covers(model, "openai") {
        return None;
    }
    usable(&openai.base_url)
}

// ---------------------------------------------------------------------------
// 测试:tempdir 当 home 写 model-library.json fixture + 内存 fake keychain
// (隔离模式照抄 model_library.rs 的测试,不碰 HOME / 真实 keychain,
// 无需 HOME_LOCK)。
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model_library::{api_key_name, ChatEndpointV2, ModelLibraryV2, ProviderEndpointV2};
    use std::collections::HashMap;
    use std::path::PathBuf;

    #[derive(Default)]
    struct FakeKeyStore {
        map: HashMap<String, String>,
        fail_get: bool,
        store: Option<PathBuf>,
    }

    impl KeyStore for FakeKeyStore {
        fn set(&mut self, key: &str, value: &str) -> Result<(), String> {
            self.map.insert(key.to_string(), value.to_string());
            Ok(())
        }
        fn delete(&mut self, key: &str) -> Result<(), String> {
            self.map.remove(key);
            Ok(())
        }
        fn get(&self, key: &str) -> Result<Option<String>, String> {
            if self.fail_get {
                return Err("keychain unavailable (test)".into());
            }
            Ok(self.map.get(key).cloned())
        }
        fn get_for_provider(&self, provider: &ModelProvider) -> Result<Option<String>, String> {
            let read = || self.get(&api_key_name(&provider.id));
            match self.store.as_ref() {
                Some(path) => {
                    crate::model_library::read_credential_for_current_provider(path, provider, read)
                }
                None => read(),
            }
        }
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        store: PathBuf,
        keys: FakeKeyStore,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        Fixture {
            store: dir.path().join("model-library.json"),
            keys: FakeKeyStore::default(),
            _dir: dir,
        }
    }

    fn chat_ep(base_url: &str) -> ChatEndpointV2 {
        ChatEndpointV2 {
            base_url: base_url.into(),
            reasoning_model: None,
            thinking: "auto".into(),
            max_context_messages: None,
            enabled: true,
        }
    }

    fn openai_ep(base_url: &str) -> ProviderEndpointV2 {
        ProviderEndpointV2 {
            base_url: base_url.into(),
            wire: "chat".into(),
            enabled: true,
        }
    }

    /// 直接写库文件 fixture(v2 形状;不走 upsert —— 要能构造「手改后
    /// trim 空值」这类 upsert 校验不会放行的形状)。
    fn write_library(f: &Fixture, providers: &[ModelProvider]) {
        let lib = ModelLibraryV2 {
            version: 2,
            providers: providers.to_vec(),
        };
        std::fs::write(&f.store, serde_json::to_string(&lib).unwrap()).unwrap();
    }

    fn model(id: &str) -> ProviderModel {
        ProviderModel {
            id: id.into(),
            vision: None,
            enabled: true,
            responses_via_chat: false,
            source: "manual".into(),
            protocols: vec![],
            slug: None,
            context_window: None,
            max_output_tokens: None,
            display_name: None,
            capabilities: Vec::new(),
            thinking: None,
            effective_thinking: None,
            thinking_efforts: Vec::new(),
            thinking_default: None,
            effective_thinking_efforts: Vec::new(),
        }
    }

    fn provider(id: &str, model_ids: &[&str]) -> ModelProvider {
        ModelProvider {
            id: id.into(),
            name: format!("provider {id}"),
            preset_id: None,
            chat: None,
            anthropic: None,
            openai: None,
            auth_kind: None,
            legacy_entry_id: None,
            models: model_ids.iter().map(|m| model(m)).collect(),
            models_fetched_at: None,
            models_fetch_error: None,
            extra_headers: std::collections::BTreeMap::new(),
        }
    }

    fn provider_with_chat(id: &str, base_url: &str, model_id: &str) -> ModelProvider {
        let mut p = provider(id, &[model_id]);
        p.chat = Some(chat_ep(base_url));
        p
    }

    fn resolve(f: &mut Fixture, builtin_allowed: bool) -> Option<RemoteChatConfig> {
        resolve_remote_chat_config(builtin_allowed, &f.store, &mut f.keys, &|_| false)
            .expect("fixture 路径不得触发库读取错误")
    }

    /// 带 oauth 可用性注入的解析(provider_id 集合内的 provider 视为已登录)。
    fn resolve_with_oauth(
        f: &mut Fixture,
        builtin_allowed: bool,
        oauth_ok: &[&str],
    ) -> Option<RemoteChatConfig> {
        let ids: Vec<String> = oauth_ok.iter().map(|s| (*s).to_string()).collect();
        resolve_remote_chat_config(
            builtin_allowed,
            &f.store,
            &mut f.keys,
            &move |provider: &ModelProvider| ids.iter().any(|x| x == &provider.id),
        )
        .expect("fixture 路径不得触发库读取错误")
    }

    #[test]
    fn builtin_preferred_when_paid() {
        // 已登录且有付费权限 → Builtin,即使库里有可用 BYOK provider 也不看
        // (内置模型优先,与桌面默认取向一致)。
        let mut f = fixture();
        write_library(
            &f,
            &[provider_with_chat(
                "p_00000001",
                "https://api.deepseek.com",
                "deepseek-chat",
            )],
        );
        f.keys.map.insert(api_key_name("p_00000001"), "sk-1".into());
        match resolve(&mut f, true) {
            Some(RemoteChatConfig::Builtin { model }) => {
                assert_eq!(model, DEFAULT_BUILTIN_MODEL)
            }
            other => panic!("expected Builtin, got {other:?}"),
        }
    }

    #[test]
    fn builtin_does_not_touch_store_or_keychain() {
        // 库路径不存在 + keychain 全失败也不影响 Builtin 分支(不读库、
        // 不读 keychain)。
        let mut f = fixture();
        f.keys.fail_get = true;
        assert!(matches!(
            resolve(&mut f, true),
            Some(RemoteChatConfig::Builtin { .. })
        ));
    }

    #[test]
    fn byok_fallback_uses_chat_endpoint() {
        let mut f = fixture();
        write_library(
            &f,
            &[provider_with_chat(
                "p_00000001",
                "https://api.deepseek.com",
                "deepseek-chat",
            )],
        );
        f.keys
            .map
            .insert(api_key_name("p_00000001"), "sk-secret".into());
        match resolve(&mut f, false) {
            Some(RemoteChatConfig::Byok {
                provider_id,
                model,
                base_url,
                api_key,
            }) => {
                assert_eq!(provider_id, "p_00000001");
                assert_eq!(model, "deepseek-chat");
                assert_eq!(base_url, "https://api.deepseek.com");
                assert_eq!(api_key, "sk-secret");
            }
            other => panic!("expected Byok, got {other:?}"),
        }
    }

    #[test]
    fn byok_fallback_rejects_incomplete_credential_transaction_after_reload() {
        let mut f = fixture();
        let current = provider_with_chat("p_00000001", "https://old.example/v1", "model");
        write_library(&f, std::slice::from_ref(&current));
        let mut store: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&f.store).unwrap()).unwrap();
        store["credential_pending"] = serde_json::json!({"p_00000001": true});
        std::fs::write(&f.store, serde_json::to_vec(&store).unwrap()).unwrap();
        f.keys.store = Some(f.store.clone());
        f.keys
            .map
            .insert(api_key_name(&current.id), "key-for-new-endpoint".into());
        assert!(
            resolve(&mut f, false).is_none(),
            "旧端点不得消费未提交的新 key"
        );
        // 用户显式保存成功后,正式事务会同时提交新端点并清掉 pending。
        let next = provider_with_chat(&current.id, "https://new.example/v1", "model");
        write_library(&f, &[next]);
        assert!(
            matches!(resolve(&mut f, false), Some(RemoteChatConfig::Byok { base_url, api_key, .. })
            if base_url == "https://new.example/v1" && api_key == "key-for-new-endpoint")
        );
    }

    /// 2026-10-17 PR#105 review N-1:库文件还是 v1(升级后首次
    /// remote_enable,漏斗还没跑过迁移)时,resolve 必须先触发 v1→v2
    /// 迁移再读 —— 否则空表被误报成「未配置模型」,且旧 m_ 键下的 key
    /// 搬家后可正常命中。
    #[test]
    fn byok_fallback_triggers_v1_to_v2_migration_first() {
        let mut f = fixture();
        std::fs::write(
            &f.store,
            r#"{"version":1,"entries":[{"id":"m_ab12cd34","name":"DeepSeek","chat":{"base_url":"https://api.deepseek.com","model":"deepseek-chat","thinking":"auto"}}]}"#,
        )
        .unwrap();
        f.keys
            .map
            .insert(api_key_name("m_ab12cd34"), "sk-legacy".into());
        match resolve(&mut f, false) {
            Some(RemoteChatConfig::Byok {
                provider_id,
                model,
                base_url,
                api_key,
            }) => {
                assert!(!provider_id.is_empty());
                assert_eq!(model, "deepseek-chat");
                assert_eq!(base_url, "https://api.deepseek.com");
                assert_eq!(api_key, "sk-legacy", "迁移搬移后的 key 必须命中");
            }
            other => panic!("expected Byok, got {other:?}"),
        }
        // 库文件已提交 v2;旧键由第二阶段删除。
        let raw = std::fs::read_to_string(&f.store).unwrap();
        assert!(raw.contains("\"version\": 2"), "got: {raw}");
        assert_eq!(f.keys.map.get(&api_key_name("m_ab12cd34")), None);
    }

    #[test]
    fn chat_missing_falls_back_to_openai_endpoint() {
        // Chat 消费协议:缺 chat 端点时回退 openai(与前端
        // providerModelToProfile 的 chat→openai 同口径)。
        let mut f = fixture();
        let mut p = provider("p_00000001", &["kimi-for-coding"]);
        p.openai = Some(openai_ep("https://api.kimi.com/coding/v1"));
        write_library(&f, &[p]);
        f.keys
            .map
            .insert(api_key_name("p_00000001"), "sk-kimi".into());
        match resolve(&mut f, false) {
            Some(RemoteChatConfig::Byok {
                model, base_url, ..
            }) => {
                assert_eq!(model, "kimi-for-coding");
                assert_eq!(base_url, "https://api.kimi.com/coding/v1");
            }
            other => panic!("expected Byok via openai fallback, got {other:?}"),
        }
    }

    #[test]
    fn trim_empty_chat_falls_back_to_openai() {
        // chat 端点存在但 trim 后为空(手改坏的库)= 不可解析 → 回退
        // openai;openai 也不可解析 → 该 (provider, model) 跳过。
        let mut f = fixture();
        let mut good = provider("p_00000001", &["kimi-k2"]);
        good.chat = Some(chat_ep("   "));
        good.openai = Some(openai_ep("https://api.kimi.com/v1"));
        let mut bad = provider("p_00000002", &["  "]);
        bad.chat = Some(chat_ep("https://a"));
        bad.openai = Some(openai_ep("  "));
        write_library(&f, &[bad, good]);
        f.keys.map.insert(api_key_name("p_00000001"), "sk-1".into());
        f.keys.map.insert(api_key_name("p_00000002"), "sk-2".into());
        match resolve(&mut f, false) {
            Some(RemoteChatConfig::Byok {
                model, base_url, ..
            }) => {
                assert_eq!(model, "kimi-k2");
                assert_eq!(base_url, "https://api.kimi.com/v1");
            }
            other => panic!("expected Byok, got {other:?}"),
        }
    }

    #[test]
    fn chatgpt_preset_provider_is_skipped_for_remote_chat() {
        // 2026-10-27(OpenAI ChatGPT 订阅):`openai-chatgpt` preset 只服务
        // 四家 Agent 经网关的 Responses 适配 —— **不是** kaya 内置 Chat
        // (remote chat 复用同一 Chat 消费协议)的合法目标。整条 provider
        // 跳过(不得落到下一条 provider 上,也不得向 ChatGPT 端点发
        // Chat Completions 请求)。
        let mut f = fixture();
        let mut chatgpt = provider_with_chat(
            "p_00000001",
            "https://chatgpt.com/backend-api/codex",
            "gpt-6-astra",
        );
        chatgpt.preset_id = Some("openai-chatgpt".to_string());
        chatgpt.auth_kind = Some("oauth".to_string());
        let mut normal =
            provider_with_chat("p_00000002", "https://api.deepseek.com/v1", "deepseek-chat");
        normal.preset_id = Some("deepseek".to_string());
        write_library(&f, &[chatgpt, normal]);
        f.keys.map.insert(api_key_name("p_00000002"), "sk-2".into());
        // ChatGPT provider 即使有 oauth 凭据也不选中;命中后面的普通
        // provider(它有 api key)。
        match resolve(&mut f, false) {
            Some(RemoteChatConfig::Byok {
                model, base_url, ..
            }) => {
                assert_eq!(model, "deepseek-chat");
                assert_eq!(base_url, "https://api.deepseek.com/v1");
            }
            other => panic!("expected Byok(deepseek), got {other:?}"),
        }
    }

    #[test]
    fn provider_without_keychain_key_is_skipped() {
        // 依次验证三条跳过规则:无可用模型(即使有 key)→ 跳过;keychain
        // 无 key → 跳过;空白 key 同样视为「没有 key」→ 跳过;第一条
        // 「可聊天模型 + 非空 key」齐全的 provider 胜出。
        let mut f = fixture();
        write_library(
            &f,
            &[
                {
                    // 有 key 但模型清单为空(无可用模型)→ 跳过
                    let mut p = provider("p_00000004", &[]);
                    p.chat = Some(chat_ep("https://d"));
                    p
                },
                provider_with_chat("p_00000001", "https://a", "m1"), // 无 key
                provider_with_chat("p_00000002", "https://b", "m2"), // 空白 key
                provider_with_chat("p_00000003", "https://c", "m3"),
            ],
        );
        f.keys.map.insert(api_key_name("p_00000004"), "sk-4".into());
        f.keys.map.insert(api_key_name("p_00000002"), "   ".into()); // 空白 key
        f.keys.map.insert(api_key_name("p_00000003"), "sk-3".into());
        match resolve(&mut f, false) {
            Some(RemoteChatConfig::Byok { model, api_key, .. }) => {
                assert_eq!(model, "m3");
                assert_eq!(api_key, "sk-3");
            }
            other => panic!("expected Byok(m3), got {other:?}"),
        }
    }

    #[test]
    fn disabled_or_uncovered_models_are_skipped() {
        // 2026-10-16(v2)模型级闸:模型停用 → 跳过;protocols 不含 chat /
        // openai → 不可聊天(anthropic-only 模型)。同一 provider 内取第一个
        // 可聊天模型。
        let mut f = fixture();
        let mut p = provider("p_00000001", &["off-model", "no-chat", "ok-model"]);
        p.chat = Some(chat_ep("https://a"));
        p.models[0].enabled = false;
        p.models[1].protocols = vec!["anthropic".into()];
        write_library(&f, &[p]);
        f.keys.map.insert(api_key_name("p_00000001"), "sk-1".into());
        match resolve(&mut f, false) {
            Some(RemoteChatConfig::Byok { model, .. }) => assert_eq!(model, "ok-model"),
            other => panic!("expected Byok(ok-model), got {other:?}"),
        }
    }

    #[test]
    fn keychain_read_failure_skips_provider() {
        // keychain 读失败不阻断解析:跳过该 provider;后面没有可用 provider
        // → None。
        let mut f = fixture();
        write_library(&f, &[provider_with_chat("p_00000001", "https://a", "m1")]);
        f.keys.fail_get = true;
        assert!(resolve(&mut f, false).is_none());
    }

    /// 2026-09-18(E53):停用切片视同缺席 —— chat 停用回退 openai;两者都
    /// 停用则该模型不可用(值保留,重新启用即恢复)。
    #[test]
    fn disabled_endpoints_are_skipped() {
        let mut f = fixture();
        let mut p = provider("p_00000001", &["kimi-k2"]);
        p.chat = Some(ChatEndpointV2 {
            enabled: false,
            ..chat_ep("https://api.deepseek.com")
        });
        p.openai = Some(openai_ep("https://api.kimi.com/v1"));
        write_library(&f, &[p]);
        f.keys.map.insert(api_key_name("p_00000001"), "sk-1".into());
        // chat 停用 → 回退 openai
        match resolve(&mut f, false) {
            Some(RemoteChatConfig::Byok { base_url, .. }) => {
                assert_eq!(base_url, "https://api.kimi.com/v1")
            }
            other => panic!("expected Byok via openai fallback, got {other:?}"),
        }
        // openai 也停用 → 整条不可用
        let mut all_off = provider("p_00000002", &["m2"]);
        all_off.chat = Some(ChatEndpointV2 {
            enabled: false,
            ..chat_ep("https://a")
        });
        all_off.openai = Some(ProviderEndpointV2 {
            enabled: false,
            ..openai_ep("https://b")
        });
        write_library(&f, &[all_off]);
        f.keys.map.insert(api_key_name("p_00000002"), "sk-2".into());
        assert!(resolve(&mut f, false).is_none());
    }

    #[test]
    fn nothing_configured_returns_none() {
        // 库文件不存在 → Ok(None);空 providers → Ok(None)(「未配置模型」
        // 语义,由调用方给友好文案)。
        let mut f = fixture();
        assert!(resolve(&mut f, false).is_none());
        write_library(&f, &[]);
        assert!(resolve(&mut f, false).is_none());
    }

    #[test]
    fn corrupt_store_surfaces_real_error() {
        // 2026-09-15 review I7:库损坏是真实错误,原样上抛(折叠成 None
        // 会让 enable 误报「需要登录 / 配置模型」,原因被吞)。
        let mut f = fixture();
        std::fs::write(&f.store, "not json").unwrap();
        let err = resolve_remote_chat_config(false, &f.store, &mut f.keys, &|_| false)
            .expect_err("损坏的库必须报错");
        assert!(err.contains("模型库读取失败"), "got: {err}");
    }

    #[test]
    fn resolved_values_are_trimmed() {
        // 与前端同口径:返回值一律 trim(库值被手工加了空格时,provider
        // 拿到的仍是干净值)。
        let mut f = fixture();
        write_library(
            &f,
            &[provider_with_chat(
                "p_00000001",
                "  https://api.deepseek.com  ",
                " deepseek-chat ",
            )],
        );
        f.keys
            .map
            .insert(api_key_name("p_00000001"), "  sk-padded ".into());
        match resolve(&mut f, false) {
            Some(RemoteChatConfig::Byok {
                provider_id,
                model,
                base_url,
                api_key,
            }) => {
                assert_eq!(provider_id, "p_00000001");
                assert_eq!(model, "deepseek-chat");
                assert_eq!(base_url, "https://api.deepseek.com");
                assert_eq!(api_key, "sk-padded");
            }
            other => panic!("expected Byok, got {other:?}"),
        }
    }

    /// Phase 3 Task 5:oauth provider 有可用 token 包 → 选中并只带
    /// provider_id + model(凭据不进 RemoteChatConfig);无包 → 跳过
    /// (继续试下一条);api_key provider 不受影响。
    #[test]
    fn oauth_provider_selected_without_bundle_material() {
        let mut f = fixture();
        let mut oauth = provider("p_00000002", &["kimi-for-coding"]);
        oauth.auth_kind = Some("oauth".to_string());
        oauth.openai = Some(openai_ep("https://api.kimi.com/coding/v1"));
        let api_key_provider = provider_with_chat("p_00000001", "https://a", "m1");
        write_library(&f, &[oauth.clone(), api_key_provider]);
        f.keys.map.insert(api_key_name("p_00000001"), "sk-1".into());

        // 未登录的 oauth 排在前:跳过 → 落到 api_key provider。
        match resolve_with_oauth(&mut f, false, &[]) {
            Some(RemoteChatConfig::Byok { model, .. }) => assert_eq!(model, "m1"),
            other => panic!("expected Byok(m1), got {other:?}"),
        }

        // 登录后:oauth provider 胜出(库序在前),只带 id + model。
        match resolve_with_oauth(&mut f, false, &["p_00000002"]) {
            Some(RemoteChatConfig::LibraryProvider { provider_id, model }) => {
                assert_eq!(provider_id, "p_00000002");
                assert_eq!(model, "kimi-for-coding");
            }
            other => panic!("expected LibraryProvider, got {other:?}"),
        }
    }

    /// Debug 手写:oauth 变体不含任何 token 字段(只有 id + model)。
    #[test]
    fn debug_of_library_provider_has_no_secret_fields() {
        let cfg = RemoteChatConfig::LibraryProvider {
            provider_id: "p_00000002".into(),
            model: "kimi-for-coding".into(),
        };
        let rendered = format!("{cfg:?}");
        assert!(rendered.contains("p_00000002"));
        assert!(!rendered.contains("token"));
        assert!(!rendered.contains("api_key"));
    }

    /// 前置闸的三条口径:白名单通过 + 未过期才算可用;端点停用 / 改到别的
    /// host、或已标 expired 一律 false。(review round-4 M-2)
    #[test]
    fn oauth_gate_requires_allowlisted_endpoint_and_unexpired() {
        let mut ok = provider("p_0a1b2cf4", &["kimi-for-coding"]);
        ok.auth_kind = Some("oauth".into());
        ok.preset_id = Some("kimi-code-plan-cn".into());
        ok.chat = Some(chat_ep("https://api.kimi.com/coding/v1"));
        assert!(oauth_gate(&ok, false));
        assert!(!oauth_gate(&ok, true), "expired 必须 fail-closed");

        let mut off = ok.clone();
        off.chat = Some(chat_ep("https://evil.example/v1"));
        assert!(!oauth_gate(&off, false), "非目录端点必须 fail-closed");

        // 端点全停用 = 没有「已启用端点」可比对,同样 fail-closed。
        let mut disabled = ok.clone();
        disabled.chat.as_mut().unwrap().enabled = false;
        assert!(!oauth_gate(&disabled, false));
    }

    #[test]
    fn debug_never_leaks_api_key() {
        // 安全不变量:api_key 不进任何格式化输出(redact 定长串,长度也不泄)。
        let cfg = RemoteChatConfig::Byok {
            provider_id: "p_00000001".into(),
            model: "m".into(),
            base_url: "https://a".into(),
            api_key: "sk-super-secret".into(),
        };
        let rendered = format!("{cfg:?}");
        assert!(!rendered.contains("sk-super-secret"), "got: {rendered}");
        assert!(rendered.contains("<redacted>"), "got: {rendered}");
    }

    #[test]
    fn chat_endpoint_rejects_responses_only_openai_and_falls_back_to_chat() {
        let mut p_resp = provider("p_00000010", &["m1"]);
        let mut ep = openai_ep("https://resp-only.example/v1");
        ep.wire = "responses".into();
        p_resp.openai = Some(ep);
        assert_eq!(chat_endpoint(&p_resp, &p_resp.models[0]), None);

        let mut p_with_chat = p_resp.clone();
        p_with_chat.chat = Some(chat_ep("https://chat-fallback.example/v1"));
        assert_eq!(
            chat_endpoint(&p_with_chat, &p_with_chat.models[0]),
            Some(("https://chat-fallback.example/v1".into(), "m1".into()))
        );

        let mut p_both = provider("p_00000011", &["m1"]);
        let mut ep_both = openai_ep("https://both.example/v1");
        ep_both.wire = "both".into();
        p_both.openai = Some(ep_both);
        assert_eq!(
            chat_endpoint(&p_both, &p_both.models[0]),
            Some(("https://both.example/v1".into(), "m1".into()))
        );
    }
}
