//! 供应商 OAuth(Phase 3):类型、目录声明解析、可启动性闸与协议客户端。
//!
//! 分工:
//!   - 目录侧:overlay `[provider.oauth]` 块 → `CatalogProvider::oauth`;
//!     client_id / 端点只在 Rust 侧消费,IPC 只暴露 flow / coming
//!     (src-tauri provider_catalog.rs 的 wire 投影),前端不把它们当
//!     启动依据 —— 启动走 Task 3 的 `provider_oauth_start`(Rust 按
//!     provider_id 重查目录)。
//!   - 协议客户端(Task 2):[`device_code`](RFC 8628 begin / poll /
//!     轮询循环 / refresh 轮换)与 [`kimi`](Kimi 官方常量 / 请求头 /
//!     设备元数据);错误全为固定哨兵,device_code 与 token 绝不进
//!     Debug / 日志。
//!   - 浏览器 PKCE(Task 2,2026-10-27):[`browser_loopback`](loopback
//!     监听 / PKCE / callback 校验)与 [`openai`](OpenAI ChatGPT 订阅的
//!     协议事实 / token 交换 / JWT 解析)—— 与 device flow 按 flow 分流,
//!     Kimi 侧行为不变。
//!   - token 包存储(独立 Keychain 条目)在 src-tauri `secret_tauri.rs`
//!     (`oauth_token_{get,set,delete}_sync`),kaya-core 不碰 keychain。

pub mod browser_loopback;
pub mod device_code;
pub mod kimi;
pub mod openai;
pub mod refreshing_client;
pub mod types;

pub use browser_loopback::{
    begin_browser_authorization, debug_safe_url, generate_pkce, generate_state, BrowserLoopback,
    PkcePair, OAUTH_BROWSER_BEGIN_FAILED, OAUTH_BROWSER_CALLBACK_FAILED, OAUTH_BROWSER_DENIED,
    OAUTH_BROWSER_NO_CODE, OAUTH_BROWSER_STATE_MISMATCH, OAUTH_BROWSER_TIMEOUT,
};
pub use device_code::{
    begin_device_authorization, poll_device_token, refresh_oauth_token, run_device_poll,
    DeviceAuthorization, DevicePoll, OAUTH_BEGIN_FAILED, OAUTH_INVALID_RESPONSE,
    OAUTH_INVALID_VERIFICATION_URL, OAUTH_POLL_DENIED, OAUTH_POLL_EXPIRED, OAUTH_POLL_FAILED,
    OAUTH_POLL_REJECTED, OAUTH_REFRESH_FAILED, OAUTH_REFRESH_INVALID_GRANT, OAUTH_REFRESH_REJECTED,
    POLL_DEADLINE,
};
pub use kimi::{generate_device_id, DeviceMeta};
pub use openai::{
    authorization_extra_params, exchange_authorization_code, parse_access_token_exp,
    parse_account_id, refresh_openai_token, CHATGPT_ACCOUNT_ID_HEADER, OAUTH_ACCOUNT_ID_MISSING,
    OAUTH_EXCHANGE_FAILED, OPENAI_CLIENT_ID, OPENAI_SCOPE,
};
pub use types::{OAuthConfig, OAuthFlow, OAuthTokenBundle};

use crate::catalog;

/// 目录 → 可启动 OAuth 配置(fail-closed 单点;Task 3
/// `provider_oauth_start` 的前置闸):
/// 目录无该 id(含自定义 provider)/ 条目无 oauth 块 / coming=true /
/// flow 未实现(Phase 3 仅 device_code)/ 配置不完整(空 client_id 或
/// 缺端点)→ None,调用方直接拒、零网络。
pub fn startable_config(provider_id: &str) -> Option<&'static OAuthConfig> {
    let config = catalog::find(provider_id)?.oauth.as_ref()?;
    config.is_startable().then_some(config)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Phase 3 Task 1:只有 Kimi(目录 overlay 声明、device_code、配置
    /// 完整)与 OpenAI ChatGPT 订阅(目录 overlay 声明、browser_loopback、
    /// 配置完整)可启动;其余一律 fail-closed —— coming 占位(Anthropic /
    /// `openai` API Key 条目)、无 oauth 声明的目录条目、自定义 provider
    /// (不在目录的 p_ id)、空 id。
    #[test]
    fn startable_config_resolves_kimi_and_openai_chatgpt() {
        let cfg = startable_config("kimi-code-plan-cn").expect("kimi-code-plan-cn 必须可启动");
        assert_eq!(cfg.flow, OAuthFlow::DeviceCode);
        assert!(!cfg.coming);
        let chatgpt = startable_config("openai-chatgpt").expect("openai-chatgpt 必须可启动");
        assert_eq!(chatgpt.flow, OAuthFlow::BrowserLoopback);
        assert!(!chatgpt.coming);
        assert!(
            startable_config("openai").is_none(),
            "coming 占位(API Key 条目)不可启动"
        );
        assert!(
            startable_config("anthropic").is_none(),
            "coming 占位不可启动"
        );
        assert!(startable_config("deepseek").is_none(), "无 oauth 声明");
        assert!(
            startable_config("custom").is_none(),
            "自定义 provider 无 oauth 配置"
        );
        assert!(startable_config("p_deadbeef").is_none(), "目录外 id");
        assert!(startable_config("").is_none());
    }
}
