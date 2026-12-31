//! OAuth 类型(Phase 3 Task 1):flow 声明、供应商配置、token 包。
//!
//! 隐私口径:配置(client_id / 端点)只在 Rust 侧消费,绝不出 IPC
//! (wire 只暴露 flow / coming);token 包只存 Keychain(独立逻辑键
//! `llm_oauth_<provider_id>`,见 src-tauri secret_tauri.rs),`Debug`
//! 手写 redacted —— 绝不 derive,任何 `{:?}` 输出都不含 token 本体。

use serde::{Deserialize, Serialize};

/// OAuth flow 类型(序列化 snake_case)。
/// Phase 3 只实现 `DeviceCode`(RFC 8628,Kimi);`BrowserLoopback`
/// (2026-10-27 起:OpenAI ChatGPT 订阅 / Codex 官方浏览器 PKCE 流程)与
/// `DeepLink` 是保留类型,未实现前一律 fail-closed(见
/// `OAuthConfig::is_startable`)。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OAuthFlow {
    DeviceCode,
    BrowserLoopback,
    DeepLink,
}

impl OAuthFlow {
    /// wire 字符串口径(与 serde snake_case 一致;src-tauri 的 wire
    /// 投影只透传这个字符串,不整包序列化配置)。
    pub fn as_str(self) -> &'static str {
        match self {
            OAuthFlow::DeviceCode => "device_code",
            OAuthFlow::BrowserLoopback => "browser_loopback",
            OAuthFlow::DeepLink => "deep_link",
        }
    }
}

/// 目录里声明的供应商 OAuth 配置(overlay `[provider.oauth]` 块)。
/// 端点白名单化 —— OAuth 配置仅预设目录可声明,自定义 provider 没有
/// 这个块(防任意 URL 诱导授权,spec §6)。
///
/// 只 derive `Deserialize`(TOML 解析;2026-10-17 review M-4c):本结构
/// **没有任何序列化消费方** —— 目录 wire 投影只取 flow / coming,且
/// `CatalogProvider.oauth` 标了 `#[serde(skip_serializing)]`,不触发对
/// 本类型的 Serialize 约束。将来若需要序列化,明确加回并评估出线面。
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct OAuthConfig {
    pub flow: OAuthFlow,
    /// public client id。coming 占位条目留空(未取得官方第三方 client,
    /// 开放前必须补全;空 client_id 不可启动)。
    #[serde(default)]
    pub client_id: String,
    /// device_code:设备授权端点(RFC 8628 device_authorization)。
    pub device_authorization_endpoint: Option<String>,
    /// 换 token / refresh 端点(device_code 轮换同此端点)。
    pub token_endpoint: Option<String>,
    /// device_code:验证 URL 前缀(上屏 URL 的 allowlist 校验用,Task 2)。
    pub verification_url: Option<String>,
    /// browser_loopback:授权页端点(2026-10-27 起 OpenAI ChatGPT 订阅
    /// 走此形态 —— `https://auth.openai.com/oauth/authorize`)。
    /// deep_link 变体保留给未来需要自定义 scheme 的供应商。
    pub authorization_endpoint: Option<String>,
    /// true = 目录留位但不可启动(Anthropic 等)。
    #[serde(default)]
    pub coming: bool,
}

impl OAuthConfig {
    /// 可启动性(fail-closed 单点):未 coming、flow 已实现、该 flow 的
    /// 必填字段齐全,且**所有携带凭据的端点必须是 https**。
    ///
    /// 分 flow 判定(2026-10-27:browser_loopback 起可用):
    /// - `DeviceCode`:client_id + device_authorization_endpoint +
    ///   token_endpoint;
    /// - `BrowserLoopback`:client_id + authorization_endpoint +
    ///   token_endpoint;
    /// - `DeepLink`:未实现 → 恒不可启动。
    ///
    /// https 强制是凭据出网闸:device_code / refresh_token / authorization
    /// code 会 POST 到这些端点,目录覆盖层若被改成 `http://` 就是明文外泄
    /// —— 与上屏 URL 的 https 强制同口径,宁可不可启动也不明发。
    pub fn is_startable(&self) -> bool {
        if self.coming {
            return false;
        }
        match self.flow {
            OAuthFlow::DeviceCode => {
                !self.client_id.is_empty()
                    && self
                        .device_authorization_endpoint
                        .as_deref()
                        .is_some_and(is_https_endpoint)
                    && self
                        .token_endpoint
                        .as_deref()
                        .is_some_and(is_https_endpoint)
            }
            OAuthFlow::BrowserLoopback => {
                !self.client_id.is_empty()
                    && self
                        .authorization_endpoint
                        .as_deref()
                        .is_some_and(is_https_endpoint)
                    && self
                        .token_endpoint
                        .as_deref()
                        .is_some_and(is_https_endpoint)
            }
            // deep_link 未实现:恒 fail-closed(不猜协议形态)。
            OAuthFlow::DeepLink => false,
        }
    }
}

/// 端点必须是可解析的 `https` URL(带 host;拒绝 userinfo 与相对形态)。
fn is_https_endpoint(raw: &str) -> bool {
    let Ok(url) = url::Url::parse(raw.trim()) else {
        return false;
    };
    url.scheme() == "https" && url.host_str().is_some() && url.username().is_empty()
}

/// token 包(access / refresh / expires_at / device_id / account_id)。
///
/// - `expires_at`:**epoch 秒**(UTC;provider `expires_in` 换算后写入即
///   冻结,Task 3 临期判定只做整数比较,无时区 / 解析歧义);
/// - `device_id`:每 provider 随机 UUID(v4),随包持久化,refresh 沿用
///   不轮换(设备元数据稳定);
/// - `account_id`:**可选**(2026-10-27,OpenAI ChatGPT 订阅)—— ChatGPT
///   上游要求额外带 `chatgpt-account-id` 身份头,该值从 ID token 的
///   `https://api.openai.com/auth` claims 解析。Kimi(device_code)没有这个
///   概念,恒缺省 —— 序列化时 `skip_serializing_if` 保证旧四字段 JSON
///   **逐字节不变**(向后兼容:keychain 里的老条目照读)。
/// - JSON 序列化只落 Keychain(独立条目),绝不进库文件 / IPC / 日志 /
///   审计 / debug dump。
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct OAuthTokenBundle {
    pub access_token: String,
    pub refresh_token: String,
    pub expires_at: i64,
    pub device_id: String,
    /// ChatGPT 账号身份(可选;仅 Rust 内存 + keychain,绝不进 IPC /
    /// 日志 / 审计 —— Debug 里也是 redacted)。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
}

impl OAuthTokenBundle {
    /// 写入 / 读出前校验(存储层 fail-closed):空 token / 空 device_id /
    /// 非正 expires_at 是上游 bug 的产物,写进去只会让 Task 3 拿到不可用
    /// 凭据还无法与「未登录」区分。错误消息零 token 片段。
    pub fn validate(&self) -> Result<(), String> {
        if self.access_token.is_empty() {
            return Err("oauth token 包非法: access_token 为空".to_string());
        }
        if self.refresh_token.is_empty() {
            return Err("oauth token 包非法: refresh_token 为空".to_string());
        }
        if self.device_id.is_empty() {
            return Err("oauth token 包非法: device_id 为空".to_string());
        }
        if self.expires_at <= 0 {
            return Err("oauth token 包非法: expires_at 非正".to_string());
        }
        Ok(())
    }
}

/// 手写 redacted Debug(绝不 derive):access / refresh 恒为占位符,
/// 任何 `{:?}` 输出(token 包被误日志 / panic 携带)不含 token 本体。
/// `account_id` 同样 redacted —— 它是上游身份标识(不进 IPC / 日志 /
/// 审计,spec §凭据与上游路由)。
impl std::fmt::Debug for OAuthTokenBundle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OAuthTokenBundle")
            .field("access_token", &"<redacted>")
            .field("refresh_token", &"<redacted>")
            .field("expires_at", &self.expires_at)
            .field("device_id", &self.device_id)
            .field(
                "account_id",
                &self.account_id.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// flow 序列化一律 snake_case(overlay TOML / 未来 wire 共用)。
    #[test]
    fn oauth_flow_serde_is_snake_case() {
        assert_eq!(
            serde_json::to_string(&OAuthFlow::DeviceCode).unwrap(),
            "\"device_code\""
        );
        assert_eq!(
            serde_json::to_string(&OAuthFlow::BrowserLoopback).unwrap(),
            "\"browser_loopback\""
        );
        assert_eq!(
            serde_json::to_string(&OAuthFlow::DeepLink).unwrap(),
            "\"deep_link\""
        );
        assert_eq!(
            serde_json::from_str::<OAuthFlow>("\"device_code\"").unwrap(),
            OAuthFlow::DeviceCode
        );
        assert!(serde_json::from_str::<OAuthFlow>("\"password\"").is_err());
    }

    fn device_config() -> OAuthConfig {
        OAuthConfig {
            flow: OAuthFlow::DeviceCode,
            client_id: "cid".to_string(),
            device_authorization_endpoint: Some("https://auth.example/device".to_string()),
            token_endpoint: Some("https://auth.example/token".to_string()),
            verification_url: Some("https://example.com/activate".to_string()),
            authorization_endpoint: None,
            coming: false,
        }
    }

    /// browser_loopback 配置(2026-10-27:OpenAI ChatGPT 订阅形态)。
    fn browser_config() -> OAuthConfig {
        OAuthConfig {
            flow: OAuthFlow::BrowserLoopback,
            client_id: "app_example".to_string(),
            device_authorization_endpoint: None,
            token_endpoint: Some("https://auth.example/token".to_string()),
            verification_url: None,
            authorization_endpoint: Some("https://auth.example/authorize".to_string()),
            coming: false,
        }
    }

    /// 可启动性矩阵(fail-closed):coming / 未实现的 flow / 空 client_id /
    /// 缺端点,任一不满足即不可启动。
    #[test]
    fn oauth_config_is_startable_fails_closed() {
        assert!(device_config().is_startable());
        assert!(
            !OAuthConfig {
                coming: true,
                ..device_config()
            }
            .is_startable(),
            "coming 不可启动"
        );
        assert!(
            !OAuthConfig {
                flow: OAuthFlow::DeepLink,
                ..device_config()
            }
            .is_startable(),
            "deep_link 未实现,不可启动"
        );
        assert!(
            !OAuthConfig {
                client_id: String::new(),
                ..device_config()
            }
            .is_startable(),
            "空 client_id 不可启动"
        );
        assert!(
            !OAuthConfig {
                device_authorization_endpoint: None,
                ..device_config()
            }
            .is_startable(),
            "缺设备授权端点不可启动"
        );
        assert!(
            !OAuthConfig {
                token_endpoint: None,
                ..device_config()
            }
            .is_startable(),
            "缺 token 端点不可启动"
        );
        // verification_url / authorization_endpoint 是可选留位,不影响可启动性。
        assert!(OAuthConfig {
            verification_url: None,
            ..device_config()
        }
        .is_startable());
    }

    /// token 包 Debug 必须 redacted(手写 impl,绝不 derive):任何
    /// `{:?}` 输出(token 被误日志 / panic 携带)不含 access / refresh
    /// 本体;非敏感字段照常可读。account_id 是上游身份标识,同样 redacted。
    #[test]
    fn oauth_token_bundle_debug_is_redacted() {
        let bundle = OAuthTokenBundle {
            access_token: "ACCESS-SECRET".to_string(),
            refresh_token: "REFRESH-SECRET".to_string(),
            expires_at: 42,
            device_id: "device-1".to_string(),
            account_id: Some("ACCOUNT-SECRET".to_string()),
        };
        let dbg = format!("{bundle:?}");
        assert!(!dbg.contains("ACCESS-SECRET"), "Debug 不得含 access token");
        assert!(
            !dbg.contains("REFRESH-SECRET"),
            "Debug 不得含 refresh token"
        );
        assert!(!dbg.contains("ACCOUNT-SECRET"), "Debug 不得含 account id");
        assert!(dbg.contains("<redacted>"));
        assert!(dbg.contains("42"), "非敏感字段保留可读");
        assert!(dbg.contains("device-1"));
    }

    /// 写入 / 读出前校验:空 token / 空 device_id / 非正 expires_at
    /// fail-closed;错误消息零 token 片段。
    #[test]
    fn oauth_token_bundle_validate_fails_closed() {
        let ok = OAuthTokenBundle {
            access_token: "ACCESS-VALUE".to_string(),
            refresh_token: "REFRESH-VALUE".to_string(),
            expires_at: 1,
            device_id: "DEVICE-VALUE".to_string(),
            account_id: None,
        };
        assert!(ok.validate().is_ok());
        for bad in [
            OAuthTokenBundle {
                access_token: String::new(),
                ..ok.clone()
            },
            OAuthTokenBundle {
                refresh_token: String::new(),
                ..ok.clone()
            },
            OAuthTokenBundle {
                device_id: String::new(),
                ..ok.clone()
            },
            OAuthTokenBundle {
                expires_at: 0,
                ..ok.clone()
            },
            OAuthTokenBundle {
                expires_at: -1,
                ..ok.clone()
            },
        ] {
            let err = bad.validate().expect_err("非法包必须拒");
            for secret in ["ACCESS-VALUE", "REFRESH-VALUE", "DEVICE-VALUE"] {
                assert!(!err.contains(secret), "错误消息不得含凭据片段: {err}");
            }
        }
    }

    /// JSON 形状:snake_case 四字段,round-trip 无损(Keychain 落盘契约;
    /// expires_at = epoch 秒整数)。
    #[test]
    fn oauth_token_bundle_json_round_trips() {
        let bundle = OAuthTokenBundle {
            access_token: "eyJhbGciOi.access".to_string(),
            refresh_token: "eyJhbGciOi.refresh".to_string(),
            expires_at: 1_800_000_000,
            device_id: "11111111-2222-3333-4444-555555555555".to_string(),
            account_id: None,
        };
        let json = serde_json::to_string(&bundle).unwrap();
        for key in ["access_token", "refresh_token", "expires_at", "device_id"] {
            assert!(json.contains(key), "序列化缺字段 {key}");
        }
        assert_eq!(
            serde_json::from_str::<OAuthTokenBundle>(&json).unwrap(),
            bundle
        );
    }

    /// 旧四字段 JSON(Kimi 存量 keychain 条目)必须照读,且读出的包
    /// `account_id` 缺省 —— 兼容既有安装,不因新增可选字段而读不出。
    #[test]
    fn oauth_token_bundle_reads_legacy_four_field_json() {
        let legacy = r#"{"access_token":"a","refresh_token":"r","expires_at":17,"device_id":"d"}"#;
        let bundle: OAuthTokenBundle = serde_json::from_str(legacy).unwrap();
        assert_eq!(bundle.access_token, "a");
        assert_eq!(bundle.refresh_token, "r");
        assert_eq!(bundle.expires_at, 17);
        assert_eq!(bundle.device_id, "d");
        assert!(bundle.account_id.is_none(), "旧包没有 account id");
        assert!(bundle.validate().is_ok());
    }

    /// 旧四字段包序列化时**不得**新增 `account_id` 键 —— keychain 条目
    /// 逐字节不变(Kimi 路径零漂移)。
    #[test]
    fn oauth_token_bundle_legacy_serialization_has_no_account_id() {
        let bundle = OAuthTokenBundle {
            access_token: "a".to_string(),
            refresh_token: "r".to_string(),
            expires_at: 17,
            device_id: "d".to_string(),
            account_id: None,
        };
        let json = serde_json::to_string(&bundle).unwrap();
        assert!(
            !json.contains("account_id"),
            "缺省 account_id 不得上 wire: {json}"
        );
        // 带 account_id 时才出现(ChatGPT 路径)。
        let with_account = OAuthTokenBundle {
            account_id: Some("acct-1".to_string()),
            ..bundle
        };
        let json = serde_json::to_string(&with_account).unwrap();
        assert!(json.contains("account_id"));
        assert_eq!(
            serde_json::from_str::<OAuthTokenBundle>(&json).unwrap(),
            with_account
        );
    }

    /// browser_loopback 可启动性(2026-10-27):https 授权端点 + https
    /// token 端点 + 非空 client_id 齐全才可启动;缺任一即 fail-closed。
    #[test]
    fn browser_loopback_startable_requires_https_authorization_and_token() {
        assert!(browser_config().is_startable());
        for bad in [
            OAuthConfig {
                client_id: String::new(),
                ..browser_config()
            },
            OAuthConfig {
                authorization_endpoint: None,
                ..browser_config()
            },
            OAuthConfig {
                authorization_endpoint: Some("http://auth.example/authorize".to_string()),
                ..browser_config()
            },
            OAuthConfig {
                authorization_endpoint: Some("/relative".to_string()),
                ..browser_config()
            },
            OAuthConfig {
                token_endpoint: None,
                ..browser_config()
            },
            OAuthConfig {
                token_endpoint: Some("http://auth.example/token".to_string()),
                ..browser_config()
            },
            OAuthConfig {
                coming: true,
                ..browser_config()
            },
        ] {
            assert!(
                !bad.is_startable(),
                "browser 配置不完整时必须不可启动: {bad:?}"
            );
        }
        // device_code 字段对 browser flow 无意义 —— browser 缺 device
        // 端点仍可启动(反之亦然:device flow 缺 device 端点不可启动)。
        assert!(OAuthConfig {
            device_authorization_endpoint: None,
            ..browser_config()
        }
        .is_startable());
    }

    /// 携带凭据的端点必须是 https:目录覆盖层被改成 `http://`(或相对 /
    /// 带 userinfo 的形态)时 `is_startable` 必须 fail-closed —— 否则
    /// device_code 与 refresh_token 会明文出网。
    #[test]
    fn is_startable_requires_https_credential_endpoints() {
        let base = OAuthConfig {
            flow: OAuthFlow::DeviceCode,
            client_id: "client".to_string(),
            device_authorization_endpoint: Some(
                "https://auth.example.test/api/oauth/device_authorization".to_string(),
            ),
            token_endpoint: Some("https://auth.example.test/api/oauth/token".to_string()),
            verification_url: None,
            authorization_endpoint: None,
            coming: false,
        };
        assert!(base.is_startable(), "https 两端点必须可启动");
        for (device, token) in [
            ("http://auth.example.test/d", "https://auth.example.test/t"),
            ("https://auth.example.test/d", "http://auth.example.test/t"),
            ("/relative/path", "https://auth.example.test/t"),
            (
                "https://user:pw@auth.example.test/d",
                "https://auth.example.test/t",
            ),
            ("not a url", "https://auth.example.test/t"),
        ] {
            let bad = OAuthConfig {
                device_authorization_endpoint: Some(device.to_string()),
                token_endpoint: Some(token.to_string()),
                ..base.clone()
            };
            assert!(
                !bad.is_startable(),
                "非 https 端点必须不可启动: device={device} token={token}"
            );
        }
    }
}
