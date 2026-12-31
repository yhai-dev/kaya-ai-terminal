//! provider_catalog_list 命令壳(2026-10-16,模型供应商分层重构 Task 3)。
//! 薄壳:调 `kaya_core::catalog::catalog()`(编译期内嵌蒸馏快照 + overlay
//! 的合并视图),映成 wire struct 返回。目录是纯静态数据 —— 不涉及
//! keychain / 库文件 / 任何凭证,无 I/O,命令恒成功。

use serde::Serialize;

use kaya_core::catalog::{
    CatalogEndpoint, CatalogEndpoints, CatalogModel, CatalogProvider, UpstreamFlavor,
};
use kaya_core::oauth::OAuthConfig;

/// 单协议端点的 wire 形状(与 kaya-core CatalogEndpoint 逐字段一致;
/// `wire` 仅 openai 族有意义,None 不上 wire)。
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct CatalogEndpointWire {
    pub base_url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wire: Option<String>,
}

impl From<&CatalogEndpoint> for CatalogEndpointWire {
    fn from(ep: &CatalogEndpoint) -> Self {
        CatalogEndpointWire {
            base_url: ep.base_url.clone(),
            wire: ep.wire.clone(),
        }
    }
}

/// 三协议视图 wire:chat(kaya 对话)/ anthropic(claude-code)/ openai
/// (kimi-code / opencode / codex);缺省协议不上 wire。
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct CatalogEndpointsWire {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chat: Option<CatalogEndpointWire>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub anthropic: Option<CatalogEndpointWire>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub openai: Option<CatalogEndpointWire>,
}

impl From<&CatalogEndpoints> for CatalogEndpointsWire {
    fn from(eps: &CatalogEndpoints) -> Self {
        CatalogEndpointsWire {
            chat: eps.chat.as_ref().map(Into::into),
            anthropic: eps.anthropic.as_ref().map(Into::into),
            openai: eps.openai.as_ref().map(Into::into),
        }
    }
}

/// 目录模型 wire(蒸馏保留 id、vision / 思考能力 / 能力与档位标记、上下文
/// 窗口与输出上限;缺省值一律不上 wire)。
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct CatalogModelWire {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vision: Option<bool>,
    /// 思考能力(2026-10-22,models.dev `reasoning` 蒸馏);None = 未知
    /// (不上 wire)。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<bool>,
    /// 思考档位(2026-10-23,models.dev `reasoning_options` 蒸馏);
    /// 空表 = 未知(不上 wire)。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub thinking_efforts: Vec<String>,
    /// 输入模态(2026-10-23,models.dev `modalities.input` 蒸馏);
    /// 空表 = 未知(不上 wire)。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub input_modalities: Vec<String>,
    /// 工具调用(2026-10-23,models.dev `tool_call` 蒸馏);None = 未知
    /// (不上 wire)。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_use: Option<bool>,
    /// 上下文窗口(tokens);None = 未知(不上 wire)。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    /// 输出上限(tokens,2026-10-21 review 阻塞修复);None = 未知
    /// (不上 wire)。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u64>,
}

impl From<&CatalogModel> for CatalogModelWire {
    fn from(m: &CatalogModel) -> Self {
        CatalogModelWire {
            id: m.id.clone(),
            vision: m.vision,
            thinking: m.thinking,
            thinking_efforts: m.thinking_efforts.clone(),
            input_modalities: m.input_modalities.clone(),
            tool_use: m.tool_use,
            context_window: m.context_window,
            max_output_tokens: m.max_output_tokens,
        }
    }
}

/// 供应商 OAuth 声明 wire(Phase 3 Task 1):**只暴露 flow / coming** ——
/// client_id 与端点配置绝不出 IPC(前端不把它们当启动依据;启动走
/// Task 3 的 `provider_oauth_start`,Rust 按 provider_id 重查目录)。
/// coming=true 的条目(OpenAI / Anthropic)仅供 UI 置灰。
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct CatalogOAuthWire {
    /// "device_code" | "browser_loopback" | "deep_link"。
    pub flow: String,
    /// true = 目录留位但不可启动。
    pub coming: bool,
}

impl From<&OAuthConfig> for CatalogOAuthWire {
    fn from(c: &OAuthConfig) -> Self {
        CatalogOAuthWire {
            flow: c.flow.as_str().to_string(),
            coming: c.coming,
        }
    }
}

/// 供应商目录条目 wire(snake_case;hidden 恒 false 但保留在形状里,
/// 与 kaya-core CatalogProvider 的「wire 形状稳定」约定一致)。
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct CatalogProviderWire {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upstream_flavor: Option<UpstreamFlavor>,
    pub name: String,
    /// 协议族:"openai" | "anthropic"。
    pub family: String,
    /// family 主入口 base_url;custom 空白模板为 null。
    pub api: Option<String>,
    pub endpoints: CatalogEndpointsWire,
    pub models: Vec<CatalogModelWire>,
    /// 添加选择器排序键(小在前);蒸馏条目缺省不上 wire。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub featured: Option<u32>,
    pub auth_kinds: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub website: Option<String>,
    /// OAuth 声明(Phase 3);无 oauth 声明的条目不上 wire。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub oauth: Option<CatalogOAuthWire>,
    pub hidden: bool,
    /// overlay 预填的 provider 级自定义出站头(2026-10-20 批次一 §4.2)。
    /// 值可为 `$KAYA_SESSION_FINGERPRINT` 哨兵字面量(不含真值,非敏感,
    /// 可进 IPC);空表不上 wire。添加供应商时前端预填进库草稿,之后以库为准。
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub extra_headers: std::collections::BTreeMap<String, String>,
}

impl From<&CatalogProvider> for CatalogProviderWire {
    fn from(p: &CatalogProvider) -> Self {
        CatalogProviderWire {
            id: p.id.clone(),
            upstream_flavor: p.upstream_flavor,
            name: p.name.clone(),
            family: p.family.clone(),
            api: p.api.clone(),
            endpoints: (&p.endpoints).into(),
            models: p.models.iter().map(Into::into).collect(),
            featured: p.featured,
            auth_kinds: p.auth_kinds.clone(),
            website: p.website.clone(),
            oauth: p.oauth.as_ref().map(Into::into),
            hidden: p.hidden,
            extra_headers: p.extra_headers.clone(),
        }
    }
}

/// 供应商目录全量快照(hidden 条目已在 kaya-core 合并层过滤)。
/// 纯内存读取(OnceLock 惰性一次合并),无参,恒成功。
#[tauri::command]
pub fn provider_catalog_list() -> Vec<CatalogProviderWire> {
    kaya_core::catalog::catalog()
        .iter()
        .map(Into::into)
        .collect()
}

/// 冷启动所需的协议契约;只含目录显式声明,无模型列表/凭据/账号。
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct CatalogContractWire {
    pub id: String,
    pub upstream_flavor: UpstreamFlavor,
}

#[tauri::command]
pub fn provider_catalog_contracts() -> Vec<CatalogContractWire> {
    kaya_core::catalog::catalog()
        .iter()
        .filter_map(|p| {
            p.upstream_flavor
                .map(|upstream_flavor| CatalogContractWire {
                    id: p.id.clone(),
                    upstream_flavor,
                })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_contracts_match_full_wire_and_real_catalog() {
        let contracts = provider_catalog_contracts();
        let full = provider_catalog_list();
        assert!(!contracts.is_empty());
        for c in &contracts {
            let row = full.iter().find(|p| p.id == c.id).unwrap();
            assert_eq!(row.upstream_flavor, Some(c.upstream_flavor));
            let v = serde_json::to_value(c).unwrap();
            assert_eq!(v.as_object().unwrap().len(), 2);
            assert_eq!(v["upstream_flavor"], "chatgpt_responses");
        }
        assert_eq!(
            contracts.len(),
            full.iter().filter(|p| p.upstream_flavor.is_some()).count()
        );
    }

    /// wire 形状锁:序列化键名 snake_case 逐字段,与 TS `CatalogProvider`
    /// 镜像(src/lib/providerCatalog.ts)一一对应;Option 缺省不上 wire。
    #[test]
    fn wire_serializes_snake_case_and_skips_none() {
        let p = CatalogProviderWire {
            id: "deepseek".into(),
            upstream_flavor: None,
            name: "DeepSeek".into(),
            family: "openai".into(),
            api: Some("https://api.deepseek.com/v1".into()),
            endpoints: CatalogEndpointsWire {
                chat: Some(CatalogEndpointWire {
                    base_url: "https://api.deepseek.com/v1".into(),
                    wire: None,
                }),
                anthropic: None,
                openai: Some(CatalogEndpointWire {
                    base_url: "https://api.deepseek.com/v1".into(),
                    wire: Some("both".into()),
                }),
            },
            models: vec![
                CatalogModelWire {
                    id: "deepseek-flash".into(),
                    vision: None,
                    thinking: Some(true),
                    thinking_efforts: vec!["low".into(), "high".into()],
                    input_modalities: vec!["text".into(), "image".into()],
                    tool_use: Some(true),
                    context_window: Some(1_048_576),
                    max_output_tokens: Some(65_536),
                },
                CatalogModelWire {
                    id: "no-window".into(),
                    vision: None,
                    thinking: None,
                    thinking_efforts: Vec::new(),
                    input_modalities: Vec::new(),
                    tool_use: None,
                    context_window: None,
                    max_output_tokens: None,
                },
            ],
            featured: Some(10),
            auth_kinds: vec!["api_key".into()],
            website: None,
            oauth: None,
            hidden: false,
            extra_headers: Default::default(),
        };
        let v = serde_json::to_value(&p).expect("serialize wire");
        let obj = v.as_object().expect("top-level object");
        for key in [
            "id",
            "name",
            "family",
            "api",
            "endpoints",
            "models",
            "featured",
            "auth_kinds",
            "hidden",
        ] {
            assert!(obj.contains_key(key), "wire 缺字段 {key}");
        }
        // website / oauth 缺省(None)不上 wire;featured 有值要上。
        assert!(!obj.contains_key("website"), "None 字段不得上 wire");
        assert!(!obj.contains_key("oauth"), "无 oauth 声明不得上 wire");
        assert!(
            !obj.contains_key("extra_headers"),
            "空自定义头表不得上 wire"
        );
        assert_eq!(obj["featured"], serde_json::json!(10));
        // 嵌套:endpoints.anthropic None 不上 wire;endpoint.wire None 不上。
        let eps = obj["endpoints"].as_object().expect("endpoints object");
        assert!(!eps.contains_key("anthropic"));
        let chat = eps["chat"].as_object().expect("chat endpoint object");
        assert!(!chat.contains_key("wire"));
        assert_eq!(
            eps["openai"]["wire"],
            serde_json::json!("both"),
            "openai wire 声明必须透传"
        );
        // models 条目 vision None 不上 wire。
        assert!(!obj["models"][0].as_object().unwrap().contains_key("vision"));
        // models 条目 thinking(2026-10-22):Some(true) 上 wire,None 不上。
        assert_eq!(
            obj["models"][0]["thinking"],
            serde_json::json!(true),
            "思考能力标记必须上 wire"
        );
        assert!(
            !obj["models"][1]
                .as_object()
                .unwrap()
                .contains_key("thinking"),
            "无思考能力声明的模型不得上 thinking 键"
        );
        // models 条目的上下文窗口上 wire(2026-10-21 上下文窗口修复)。
        assert_eq!(
            obj["models"][0]["context_window"],
            serde_json::json!(1_048_576u64),
            "模型上下文窗口必须上 wire"
        );
        assert!(
            !obj["models"][1]
                .as_object()
                .unwrap()
                .contains_key("context_window"),
            "无窗口的模型不得上 context_window 键"
        );
        // models 条目的输出上限上 wire(2026-10-21 review 阻塞修复)。
        assert_eq!(
            obj["models"][0]["max_output_tokens"],
            serde_json::json!(65_536u64),
            "模型输出上限必须上 wire"
        );
        assert!(
            !obj["models"][1]
                .as_object()
                .unwrap()
                .contains_key("max_output_tokens"),
            "无输出上限的模型不得上 max_output_tokens 键"
        );
        // models 条目的能力 / 档位(2026-10-23):非空 / Some 上 wire,
        // 空表 / None 不上。
        assert_eq!(
            obj["models"][0]["thinking_efforts"],
            serde_json::json!(["low", "high"]),
            "思考档位必须上 wire"
        );
        assert_eq!(
            obj["models"][0]["input_modalities"],
            serde_json::json!(["text", "image"]),
            "输入模态必须上 wire"
        );
        assert_eq!(
            obj["models"][0]["tool_use"],
            serde_json::json!(true),
            "tool_use 声明必须上 wire"
        );
        for key in ["thinking_efforts", "input_modalities", "tool_use"] {
            assert!(
                !obj["models"][1].as_object().unwrap().contains_key(key),
                "未知能力不得上 {key} 键"
            );
        }
    }

    /// 命令本体:目录非空,hidden 条目已被合并层过滤。
    #[test]
    fn provider_catalog_list_returns_merged_catalog() {
        let list = provider_catalog_list();
        assert!(list.len() > 100, "蒸馏快照应带来百级供应商");
        assert!(list.iter().all(|p| !p.hidden));
        assert!(list.iter().any(|p| p.id == "deepseek"));
    }

    /// Phase 3 Task 1:oauth 投影只暴露 flow / coming —— client_id 与端点
    /// 配置绝不出 IPC(启动走 Task 3 的 provider_oauth_start,Rust 按
    /// provider_id 重查目录;前端不把配置当启动依据)。
    #[test]
    fn oauth_wire_exposes_flow_and_coming_but_never_client_id_or_endpoints() {
        let kimi = kaya_core::catalog::find("kimi-code-plan-cn").unwrap();
        let wire: CatalogProviderWire = kimi.into();
        let json = serde_json::to_string(&wire).expect("serialize wire");
        let oauth = wire.oauth.as_ref().expect("kimi 必须有 oauth wire");
        assert_eq!(oauth.flow, "device_code");
        assert!(!oauth.coming);
        // 隐私 tripwire:client_id / 端点 / 配置键名不得出现在 wire 上。
        for needle in [
            "client_id",
            "17e5f671",
            "auth.kimi.com",
            "device_authorization_endpoint",
            "token_endpoint",
            "verification_url",
        ] {
            assert!(!json.contains(needle), "wire 泄漏配置字段: {needle}");
        }
        // coming 占位(OpenAI / Anthropic)照常上 wire(UI 据此置灰)。
        let openai = kaya_core::catalog::find("openai").unwrap();
        let wire: CatalogProviderWire = openai.into();
        let oauth = wire.oauth.as_ref().expect("openai 必须有 coming 占位 wire");
        assert_eq!(oauth.flow, "browser_loopback");
        assert!(oauth.coming);
        // 无 oauth 声明的条目不上 wire。
        let deepseek = kaya_core::catalog::find("deepseek").unwrap();
        let wire: CatalogProviderWire = deepseek.into();
        assert!(wire.oauth.is_none());
    }

    /// 批次一 Task 3:overlay 预填的 provider 级自定义头上 wire(哨兵
    /// 字面量,不含真值)—— 前端 `catalogToProvider` 据此预填库草稿;
    /// 无预填的条目空表不上 wire。
    #[test]
    fn extra_headers_wire_carries_overlay_sentinel() {
        let go: CatalogProviderWire = kaya_core::catalog::find("opencode-go").unwrap().into();
        assert_eq!(
            go.extra_headers
                .get("x-opencode-session")
                .map(String::as_str),
            Some("$KAYA_SESSION_FINGERPRINT")
        );
        let json = serde_json::to_string(&go).expect("serialize wire");
        assert!(json.contains("x-opencode-session"), "预填头必须上 wire");
        let deepseek: CatalogProviderWire = kaya_core::catalog::find("deepseek").unwrap().into();
        assert!(deepseek.extra_headers.is_empty());
    }

    /// 2026-10-21(上下文窗口修复):目录 wire 带模型级上下文窗口 ——
    /// 前端「+ 添加供应商」据此预填库草稿,落库后 agent 配置写
    /// `max_context_size` 用它(不再恒 256K)。
    #[test]
    fn context_window_wire_carries_distilled_value() {
        let kimi: CatalogProviderWire = kaya_core::catalog::find("kimi-code-plan-cn")
            .expect("kimi-code-plan-cn 必须在目录里")
            .into();
        let model = kimi
            .models
            .iter()
            .find(|m| m.id == "kimi-for-coding")
            .expect("目录应含 kimi-for-coding");
        assert_eq!(
            model.context_window,
            Some(1_048_576),
            "1M 上下文的模型必须带窗口值"
        );
        assert_eq!(
            model.max_output_tokens,
            Some(32_768),
            "蒸馏的输出上限必须带 max_output_tokens(2026-10-21 review 阻塞修复)"
        );
        let json = serde_json::to_string(&kimi).expect("serialize wire");
        assert!(json.contains("context_window"), "窗口值必须上 wire");
        assert!(json.contains("max_output_tokens"), "输出上限必须上 wire");
    }
}
