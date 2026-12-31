//! Codex 运行时模型兼容性纯判定矩阵。
//!
//! 严格区分原生 Responses（`Verified` / `Unverified`）、网关 `ResponsesToChat`
//! 适配切片（`Limited`，含云猴内置 `/chat` 适配）以及不可用来源（`Unsupported`：
//! ChatGPT 订阅、禁用模型、缺凭据、Anthropic-only 与无 Responses 路由）。

use serde::{Deserialize, Serialize};

use crate::catalog::UpstreamFlavor;
use crate::gateway::state::AdapterKind;

const REASON_VERIFIED_NATIVE_RESPONSES: &str = "verified_native_responses";
const REASON_ADAPTER_RESPONSES_TO_CHAT: &str = "adapter_responses_to_chat";
const REASON_UNVERIFIED_RESPONSES_MODEL: &str = "unverified_responses_model";
const REASON_BUILTIN_CHAT_UNSUPPORTED: &str = "builtin_chat_unsupported";
const REASON_CHATGPT_SUBSCRIPTION_UNQUALIFIED: &str = "chatgpt_subscription_unqualified";
const REASON_MODEL_DISABLED: &str = "model_disabled";
const REASON_CREDENTIAL_MISSING: &str = "credential_missing";
const REASON_ANTHROPIC_ONLY_UNSUPPORTED: &str = "anthropic_only_unsupported";
const REASON_NO_RESPONSES_ROUTE: &str = "no_responses_route";

const KNOWN_REASON_CODES: &[&str] = &[
    REASON_VERIFIED_NATIVE_RESPONSES,
    REASON_ADAPTER_RESPONSES_TO_CHAT,
    REASON_UNVERIFIED_RESPONSES_MODEL,
    REASON_BUILTIN_CHAT_UNSUPPORTED,
    REASON_CHATGPT_SUBSCRIPTION_UNQUALIFIED,
    REASON_MODEL_DISABLED,
    REASON_CREDENTIAL_MISSING,
    REASON_ANTHROPIC_ONLY_UNSUPPORTED,
    REASON_NO_RESPONSES_ROUTE,
];

/// 模型在 Codex 运行时下的兼容性等级。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelCompatibilityStatus {
    Verified,
    Limited,
    Unverified,
    Unsupported,
}

/// 兼容性判定结果（仅含固定原因码与是否允许在 Codex 模式下选择）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct ModelCompatibility {
    pub status: ModelCompatibilityStatus,
    pub reason_code: &'static str,
    pub usable_in_codex: bool,
}

impl<'de> Deserialize<'de> for ModelCompatibility {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct RawModelCompatibility {
            status: ModelCompatibilityStatus,
            reason_code: String,
            usable_in_codex: bool,
        }

        let raw = RawModelCompatibility::deserialize(deserializer)?;
        let reason_code = match raw.reason_code.as_str() {
            REASON_VERIFIED_NATIVE_RESPONSES => REASON_VERIFIED_NATIVE_RESPONSES,
            REASON_ADAPTER_RESPONSES_TO_CHAT => REASON_ADAPTER_RESPONSES_TO_CHAT,
            REASON_UNVERIFIED_RESPONSES_MODEL => REASON_UNVERIFIED_RESPONSES_MODEL,
            REASON_BUILTIN_CHAT_UNSUPPORTED => REASON_BUILTIN_CHAT_UNSUPPORTED,
            REASON_CHATGPT_SUBSCRIPTION_UNQUALIFIED => REASON_CHATGPT_SUBSCRIPTION_UNQUALIFIED,
            REASON_MODEL_DISABLED => REASON_MODEL_DISABLED,
            REASON_CREDENTIAL_MISSING => REASON_CREDENTIAL_MISSING,
            REASON_ANTHROPIC_ONLY_UNSUPPORTED => REASON_ANTHROPIC_ONLY_UNSUPPORTED,
            REASON_NO_RESPONSES_ROUTE => REASON_NO_RESPONSES_ROUTE,
            other => {
                return Err(serde::de::Error::unknown_variant(other, KNOWN_REASON_CODES));
            }
        };
        Ok(Self {
            status: raw.status,
            reason_code,
            usable_in_codex: raw.usable_in_codex,
        })
    }
}

/// 模型兼容性判定输入（由壳层联合模型库、目录上游形态与网关切片装配）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ModelCompatibilityInput<'a> {
    pub provider_id: &'a str,
    pub preset_id: Option<&'a str>,
    pub responses_base_url: Option<&'a str>,
    pub model_id: &'a str,
    pub is_builtin: bool,
    pub upstream_flavor: Option<UpstreamFlavor>,
    pub enabled: bool,
    pub credential_ready: bool,
    pub has_native_responses: bool,
    pub responses_adapter: Option<AdapterKind>,
    pub has_anthropic_only: bool,
}

/// 在 macOS arm64 上已完成真实 live 实测的原生 Responses DeepSeek 模型标识。
const VERIFIED_NATIVE_RESPONSES_MODELS: &[&str] = &["deepseek-v4.1-flash", "deepseek-flash"];

/// 严格校验当前原生 Responses 端点是否确为已实测的 DeepSeek 官方端点。
///
/// 仅当：
/// 1. 若提供了 `preset_id`，其必须匹配 `"deepseek"`；
/// 2. 提供了有效的 `responses_base_url`，且为干净的 `https` 默认 443 端口、
///    无 userinfo/query/fragment、路径为 `""` / `"/"` / `"/v1"`；
/// 3. `crate::catalog::match_by_base_url` 命中官方 `"deepseek"` 目录条目。
/// 第三方中继、同名模型在其他供应商或覆盖为非官方地址的 DeepSeek 预设均判 `false`。
fn is_verified_official_deepseek_responses_endpoint(input: &ModelCompatibilityInput<'_>) -> bool {
    if input
        .preset_id
        .is_some_and(|id| !id.trim().eq_ignore_ascii_case("deepseek"))
    {
        return false;
    }
    let Some(raw_url) = input
        .responses_base_url
        .map(str::trim)
        .filter(|u| !u.is_empty())
    else {
        return false;
    };
    let Ok(parsed) = url::Url::parse(raw_url) else {
        return false;
    };
    if parsed.scheme() != "https"
        || parsed.port_or_known_default() != Some(443)
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return false;
    }
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let trimmed_path = parsed.path().trim_end_matches('/');
    let canonical = match trimmed_path {
        "" | "/v1" => format!("https://{}/v1", host.to_ascii_lowercase()),
        _ => return false,
    };
    crate::catalog::match_by_base_url(&canonical).is_some_and(|p| p.id == "deepseek")
}

/// 按固定优先级判定指定模型在 Codex 运行时中的兼容性。
pub fn evaluate_codex_model_compatibility(
    input: &ModelCompatibilityInput<'_>,
) -> ModelCompatibility {
    if input.upstream_flavor == Some(UpstreamFlavor::ChatgptResponses) {
        return ModelCompatibility {
            status: ModelCompatibilityStatus::Unsupported,
            reason_code: REASON_CHATGPT_SUBSCRIPTION_UNQUALIFIED,
            usable_in_codex: false,
        };
    }

    if !input.enabled {
        return ModelCompatibility {
            status: ModelCompatibilityStatus::Unsupported,
            reason_code: REASON_MODEL_DISABLED,
            usable_in_codex: false,
        };
    }

    if !input.credential_ready {
        return ModelCompatibility {
            status: ModelCompatibilityStatus::Unsupported,
            reason_code: REASON_CREDENTIAL_MISSING,
            usable_in_codex: false,
        };
    }

    if input.has_native_responses && input.responses_adapter.is_none() {
        let normalized_id = input.model_id.trim();
        if VERIFIED_NATIVE_RESPONSES_MODELS
            .iter()
            .any(|verified| normalized_id.eq_ignore_ascii_case(verified))
            && is_verified_official_deepseek_responses_endpoint(input)
        {
            return ModelCompatibility {
                status: ModelCompatibilityStatus::Verified,
                reason_code: REASON_VERIFIED_NATIVE_RESPONSES,
                usable_in_codex: true,
            };
        }
        return ModelCompatibility {
            status: ModelCompatibilityStatus::Unverified,
            reason_code: REASON_UNVERIFIED_RESPONSES_MODEL,
            usable_in_codex: true,
        };
    }

    if input.responses_adapter == Some(AdapterKind::ResponsesToChat) {
        return ModelCompatibility {
            status: ModelCompatibilityStatus::Limited,
            reason_code: REASON_ADAPTER_RESPONSES_TO_CHAT,
            usable_in_codex: true,
        };
    }

    if input.has_anthropic_only {
        return ModelCompatibility {
            status: ModelCompatibilityStatus::Unsupported,
            reason_code: REASON_ANTHROPIC_ONLY_UNSUPPORTED,
            usable_in_codex: false,
        };
    }

    ModelCompatibility {
        status: ModelCompatibilityStatus::Unsupported,
        reason_code: REASON_NO_RESPONSES_ROUTE,
        usable_in_codex: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_native_input() -> ModelCompatibilityInput<'static> {
        ModelCompatibilityInput {
            provider_id: "deepseek",
            preset_id: Some("deepseek"),
            responses_base_url: Some("https://api.deepseek.com/v1"),
            model_id: "deepseek-v4.1-flash",
            is_builtin: false,
            upstream_flavor: None,
            enabled: true,
            credential_ready: true,
            has_native_responses: true,
            responses_adapter: None,
            has_anthropic_only: false,
        }
    }

    #[test]
    fn deepseek_verified_native_responses_models_are_verified() {
        for raw_model in [
            "deepseek-v4.1-flash",
            "  DeepSeek-V4.1-Flash ",
            "deepseek-flash",
            " DeepSeek-Flash ",
        ] {
            let compat = evaluate_codex_model_compatibility(&ModelCompatibilityInput {
                model_id: raw_model,
                ..base_native_input()
            });
            assert_eq!(
                compat.status,
                ModelCompatibilityStatus::Verified,
                "{raw_model}"
            );
            assert_eq!(compat.reason_code, "verified_native_responses");
            assert!(compat.usable_in_codex);
        }
    }

    #[test]
    fn responses_to_chat_adapter_is_limited() {
        let compat = evaluate_codex_model_compatibility(&ModelCompatibilityInput {
            provider_id: "openai-compat",
            model_id: "qwen-max",
            has_native_responses: false,
            responses_adapter: Some(AdapterKind::ResponsesToChat),
            ..base_native_input()
        });
        assert_eq!(compat.status, ModelCompatibilityStatus::Limited);
        assert_eq!(compat.reason_code, "adapter_responses_to_chat");
        assert!(compat.usable_in_codex);
    }

    #[test]
    fn builtin_chat_with_responses_to_chat_adapter_is_limited_usable() {
        let builtin = evaluate_codex_model_compatibility(&ModelCompatibilityInput {
            provider_id: "builtin",
            preset_id: None,
            responses_base_url: None,
            model_id: "",
            is_builtin: true,
            upstream_flavor: None,
            enabled: true,
            credential_ready: true,
            has_native_responses: false,
            responses_adapter: Some(AdapterKind::ResponsesToChat),
            has_anthropic_only: false,
        });
        assert_eq!(builtin.status, ModelCompatibilityStatus::Limited);
        assert_eq!(builtin.reason_code, "adapter_responses_to_chat");
        assert!(builtin.usable_in_codex);

        // 旧持久化/测试数据中的 builtin_chat_unsupported 仍能反序列化。
        let legacy = r#"{"status":"unsupported","reason_code":"builtin_chat_unsupported","usable_in_codex":false}"#;
        let parsed: ModelCompatibility = serde_json::from_str(legacy).unwrap();
        assert_eq!(parsed.reason_code, "builtin_chat_unsupported");
        assert!(!parsed.usable_in_codex);
    }

    #[test]
    fn chatgpt_anthropic_disabled_and_missing_credential_are_unsupported() {
        let chatgpt = evaluate_codex_model_compatibility(&ModelCompatibilityInput {
            provider_id: "openai-chatgpt",
            model_id: "gpt-5.4",
            upstream_flavor: Some(UpstreamFlavor::ChatgptResponses),
            ..base_native_input()
        });
        assert_eq!(chatgpt.status, ModelCompatibilityStatus::Unsupported);
        assert_eq!(chatgpt.reason_code, "chatgpt_subscription_unqualified");
        assert!(!chatgpt.usable_in_codex);

        let disabled = evaluate_codex_model_compatibility(&ModelCompatibilityInput {
            enabled: false,
            ..base_native_input()
        });
        assert_eq!(disabled.status, ModelCompatibilityStatus::Unsupported);
        assert_eq!(disabled.reason_code, "model_disabled");
        assert!(!disabled.usable_in_codex);

        let missing_cred = evaluate_codex_model_compatibility(&ModelCompatibilityInput {
            credential_ready: false,
            ..base_native_input()
        });
        assert_eq!(missing_cred.status, ModelCompatibilityStatus::Unsupported);
        assert_eq!(missing_cred.reason_code, "credential_missing");
        assert!(!missing_cred.usable_in_codex);

        let anthropic_only = evaluate_codex_model_compatibility(&ModelCompatibilityInput {
            provider_id: "anthropic",
            model_id: "claude-sonnet-4-5",
            has_native_responses: false,
            responses_adapter: None,
            has_anthropic_only: true,
            ..base_native_input()
        });
        assert_eq!(anthropic_only.status, ModelCompatibilityStatus::Unsupported);
        assert_eq!(anthropic_only.reason_code, "anthropic_only_unsupported");
        assert!(!anthropic_only.usable_in_codex);

        let no_route = evaluate_codex_model_compatibility(&ModelCompatibilityInput {
            provider_id: "custom",
            model_id: "custom-model",
            has_native_responses: false,
            responses_adapter: None,
            has_anthropic_only: false,
            ..base_native_input()
        });
        assert_eq!(no_route.status, ModelCompatibilityStatus::Unsupported);
        assert_eq!(no_route.reason_code, "no_responses_route");
        assert!(!no_route.usable_in_codex);
    }

    #[test]
    fn other_native_responses_model_is_unverified_but_selectable() {
        let compat = evaluate_codex_model_compatibility(&ModelCompatibilityInput {
            provider_id: "openai",
            preset_id: Some("openai"),
            responses_base_url: Some("https://api.openai.com/v1"),
            model_id: "gpt-5.4-mini",
            has_native_responses: true,
            responses_adapter: None,
            ..base_native_input()
        });
        assert_eq!(compat.status, ModelCompatibilityStatus::Unverified);
        assert_eq!(compat.reason_code, "unverified_responses_model");
        assert!(compat.usable_in_codex);
    }

    #[test]
    fn deepseek_over_responses_to_chat_is_limited_not_verified() {
        // 即便 model_id 为 deepseek-v4.1-flash，只要经由 ResponsesToChat 适配，
        // 也必须降级为 Limited，不得标为 Verified。
        let compat_no_native = evaluate_codex_model_compatibility(&ModelCompatibilityInput {
            provider_id: "deepseek-chat-only",
            model_id: "deepseek-v4.1-flash",
            has_native_responses: false,
            responses_adapter: Some(AdapterKind::ResponsesToChat),
            ..base_native_input()
        });
        assert_eq!(compat_no_native.status, ModelCompatibilityStatus::Limited);
        assert_eq!(compat_no_native.reason_code, "adapter_responses_to_chat");
        assert!(compat_no_native.usable_in_codex);

        // 即使同时传入 has_native_responses = true，只要存在 adapter，仍落入 Limited。
        let compat_with_adapter = evaluate_codex_model_compatibility(&ModelCompatibilityInput {
            provider_id: "deepseek-adapted",
            model_id: "deepseek-v4.1-flash",
            has_native_responses: true,
            responses_adapter: Some(AdapterKind::ResponsesToChat),
            ..base_native_input()
        });
        assert_eq!(
            compat_with_adapter.status,
            ModelCompatibilityStatus::Limited
        );
        assert_eq!(compat_with_adapter.reason_code, "adapter_responses_to_chat");
        assert!(compat_with_adapter.usable_in_codex);
    }

    #[test]
    fn compatibility_precedence_and_serde_roundtrip() {
        // 优先级：chatgpt > disabled > credential_missing。
        let all_bad = evaluate_codex_model_compatibility(&ModelCompatibilityInput {
            provider_id: "builtin",
            preset_id: None,
            responses_base_url: None,
            model_id: "deepseek-v4.1-flash",
            is_builtin: true,
            upstream_flavor: Some(UpstreamFlavor::ChatgptResponses),
            enabled: false,
            credential_ready: false,
            has_native_responses: false,
            responses_adapter: None,
            has_anthropic_only: true,
        });
        assert_eq!(all_bad.reason_code, "chatgpt_subscription_unqualified");

        // 非 ResponsesToChat 适配器（例如反向 ChatToResponses）不得算作原生或 Limited。
        let reverse_adapter = evaluate_codex_model_compatibility(&ModelCompatibilityInput {
            has_native_responses: true,
            responses_adapter: Some(AdapterKind::ChatToResponses),
            ..base_native_input()
        });
        assert_eq!(
            reverse_adapter.status,
            ModelCompatibilityStatus::Unsupported
        );
        assert_eq!(reverse_adapter.reason_code, "no_responses_route");
        assert!(!reverse_adapter.usable_in_codex);

        // JSON 序列化与反序列化往返（含未知 reason_code 拒绝）。
        let verified = evaluate_codex_model_compatibility(&base_native_input());
        let json = serde_json::to_string(&verified).unwrap();
        assert!(json.contains("\"status\":\"verified\""));
        let back: ModelCompatibility = serde_json::from_str(&json).unwrap();
        assert_eq!(back, verified);

        let bogus = r#"{"status":"verified","reason_code":"invented_code","usable_in_codex":true}"#;
        assert!(serde_json::from_str::<ModelCompatibility>(bogus).is_err());
    }

    #[test]
    fn same_verified_model_on_non_official_endpoint_or_other_provider_is_unverified() {
        // 1) 官方 DeepSeek 端点归一等价形式（无斜杠/尾斜杠/大小写/默认端口/自定义条目直指官方端点）均为 Verified。
        for (preset_id, base_url) in [
            (Some("deepseek"), "https://api.deepseek.com/v1"),
            (Some("deepseek"), "https://api.deepseek.com/v1/"),
            (Some("deepseek"), " https://API.DeepSeek.COM/v1 "),
            (Some("deepseek"), "https://api.deepseek.com"),
            (Some("deepseek"), "https://api.deepseek.com:443/v1"),
            (None, "https://api.deepseek.com/v1"),
        ] {
            let compat = evaluate_codex_model_compatibility(&ModelCompatibilityInput {
                provider_id: "custom-or-deepseek",
                preset_id,
                responses_base_url: Some(base_url),
                model_id: "deepseek-v4.1-flash",
                ..base_native_input()
            });
            assert_eq!(
                compat.status,
                ModelCompatibilityStatus::Verified,
                "preset={preset_id:?} base_url={base_url}"
            );
            assert_eq!(compat.reason_code, "verified_native_responses");
            assert!(compat.usable_in_codex);
        }

        // 2) 同名模型在第三方/中继/非官方/缺 URL/错误 preset_id 下均不得标为 Verified，必须降级为 Unverified。
        for (provider_id, preset_id, base_url) in [
            (
                "openrouter",
                Some("openrouter"),
                Some("https://openrouter.ai/api/v1"),
            ),
            ("openai", Some("openai"), Some("https://api.openai.com/v1")),
            (
                "deepseek",
                Some("deepseek"),
                Some("https://relay.example.com/v1"),
            ),
            (
                "deepseek",
                Some("deepseek"),
                Some("http://api.deepseek.com/v1"),
            ),
            (
                "deepseek",
                Some("deepseek"),
                Some("https://user:pass@api.deepseek.com/v1"),
            ),
            (
                "deepseek",
                Some("deepseek"),
                Some("https://api.deepseek.com/anthropic"),
            ),
            (
                "deepseek",
                Some("deepseek"),
                Some("https://api.deepseek.com:8443/v1"),
            ),
            ("deepseek", Some("deepseek"), None),
            (
                "openrouter",
                Some("openrouter"),
                Some("https://api.deepseek.com/v1"),
            ),
        ] {
            let compat = evaluate_codex_model_compatibility(&ModelCompatibilityInput {
                provider_id,
                preset_id,
                responses_base_url: base_url,
                model_id: "deepseek-v4.1-flash",
                ..base_native_input()
            });
            assert_eq!(
                compat.status,
                ModelCompatibilityStatus::Unverified,
                "provider={provider_id} preset={preset_id:?} base_url={base_url:?}"
            );
            assert_eq!(compat.reason_code, "unverified_responses_model");
            assert!(compat.usable_in_codex);
        }
    }
}
