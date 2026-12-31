//! OpenAI ChatGPT 订阅(Codex)OAuth 协议事实与 token 交换(2026-10-27)。
//!
//! 事实来源(Codex 官方客户端的浏览器 PKCE 流程):
//!   - public client id:`app_EMoamEEZ73f0CkXaXp7hrann`;
//!   - 授权端点:`https://auth.openai.com/oauth/authorize`;token 端点:
//!     `https://auth.openai.com/oauth/token`;
//!   - loopback 回调:`http://127.0.0.1:1455/auth/callback`(1455 被占时
//!     退到官方登记的 1457);
//!   - scope:`openid profile email offline_access api.connectors.read
//!     api.connectors.invoke`;额外参数 `id_token_add_organizations=true`、
//!     `codex_cli_simplified_flow=true`、`originator=codex_cli_rs`;
//!   - 上游请求端点:`https://chatgpt.com/backend-api/codex/responses`
//!     (Bearer + `chatgpt-account-id` 头)—— 与 `api.openai.com` 是**两个
//!     产品**,订阅 token 只发前者(见 `gateway::upstream`)。
//!   - **token 端点的请求形态按 flow 分流**:authorization-code 交换用
//!     **form**;refresh 用 **JSON body**(`Content-Type: application/json`,
//!     键集 `grant_type` / `client_id` / `refresh_token`,**不带 scope**)——
//!     与 Codex 官方客户端一致。
//!
//! 隐私口径(硬约束):
//!   - authorization code / code_verifier / refresh_token / access_token
//!     **绝不**进错误消息、日志、审计、IPC;所有错误都是固定 sentinel;
//!   - ID token 只用来解析 `chatgpt_account_id` 与 `exp` —— 解析完即丢弃,
//!     绝不落盘 / 进 IPC;
//!   - HTTP client 每次请求经应用级代理感知构造器(未启用代理时显式
//!     Direct,绝不读环境变量)+ 禁 redirect(表单带 code / refresh_token)
//!     + 10s 超时 + 响应体有界(64 KiB);运行态不可用 → 构造失败,
//!     按传输层失败归类(固定 sentinel)。

use std::time::Duration;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde::Deserialize;

use super::types::{OAuthConfig, OAuthTokenBundle};
use crate::net::proxy::ProxyScope;

/// Codex 官方 public client id(public client —— 无 client secret)。
pub const OPENAI_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
/// 授权 scope(space 分隔)。
pub const OPENAI_SCOPE: &str =
    "openid profile email offline_access api.connectors.read api.connectors.invoke";
/// ID token 里承载 ChatGPT 账号身份的 claim 名(URL 形态的 claim)。
pub const OPENAI_AUTH_CLAIM: &str = "https://api.openai.com/auth";
/// `chatgpt_account_id` 在上述 claim 里的键名。
pub const OPENAI_ACCOUNT_ID_KEY: &str = "chatgpt_account_id";
/// ChatGPT 上游的身份头(与 Bearer 同时发;绝不出网关的入站面)。
pub const CHATGPT_ACCOUNT_ID_HEADER: &str = "chatgpt-account-id";

// ─── 固定错误哨兵(零 body / code 回显) ──────────────────────────────

/// token 交换失败(网络 / 非 2xx / 端点缺失)。
pub const OAUTH_EXCHANGE_FAILED: &str = "oauth_exchange_failed";
/// 2xx 但响应形状非法(缺 access / refresh token / 非 JSON)。
pub const OAUTH_INVALID_RESPONSE: &str = "oauth_invalid_response";
/// ID token 里取不到 ChatGPT 账号身份 —— **fail-closed**(ChatGPT 上游
/// 必须带 `chatgpt-account-id`,缺了就发不出可用请求)。
pub const OAUTH_ACCOUNT_ID_MISSING: &str = "oauth_account_id_missing";
/// refresh 凭据被拒(401 / 403)。
pub const OAUTH_REFRESH_REJECTED: &str = "oauth_refresh_rejected";
/// refresh token 已永久失效(RFC 6749 §5.2 的 `invalid_grant` 等)。
pub const OAUTH_REFRESH_INVALID_GRANT: &str = "oauth_refresh_invalid_grant";
/// refresh 失败(瞬态 / 请求非法)。
pub const OAUTH_REFRESH_FAILED: &str = "oauth_refresh_failed";

// ─── 协议常量 ─────────────────────────────────────────────────────────

/// `expires_in` 夹取上限(秒;30 天)—— 远端可控值不得无界相加。
const MAX_EXPIRES_IN_SECS: u64 = 30 * 24 * 3600;
/// 响应体有界读取上限(字节)。
const MAX_RESPONSE_BYTES: usize = 64 * 1024;
/// 单次 HTTP 请求超时。
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

// ─── 授权 URL 额外参数(Codex 官方形态) ───────────────────────────────

/// Codex 官方客户端在授权 URL 上带的额外参数。
pub fn authorization_extra_params() -> [(&'static str, &'static str); 3] {
    [
        ("id_token_add_organizations", "true"),
        ("codex_cli_simplified_flow", "true"),
        ("originator", "codex_cli_rs"),
    ]
}

// ─── token 交换 ───────────────────────────────────────────────────────

/// authorization code → token 包。
///
/// 请求(form):`grant_type=authorization_code` / `code` / `redirect_uri` /
/// `client_id` / `code_verifier`。成功必须同时拿到 access token、refresh
/// token、ChatGPT 账号身份与有效 expiry —— 任一缺失都 fail-closed(固定
/// sentinel,零 body 回显)。
pub async fn exchange_authorization_code(
    config: &OAuthConfig,
    code: &str,
    code_verifier: &str,
    redirect_uri: &str,
    device_id: &str,
) -> Result<OAuthTokenBundle, String> {
    let url = config
        .token_endpoint
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .ok_or_else(|| OAUTH_EXCHANGE_FAILED.to_string())?;
    if code.trim().is_empty() || code_verifier.trim().is_empty() {
        return Err(OAUTH_EXCHANGE_FAILED.to_string());
    }
    let (status, body) = post_form_bounded(
        url,
        &[
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", redirect_uri),
            ("client_id", config.client_id.as_str()),
            ("code_verifier", code_verifier),
        ],
    )
    .await
    .map_err(|_| OAUTH_EXCHANGE_FAILED.to_string())?;
    if !status.is_success() {
        return Err(OAUTH_EXCHANGE_FAILED.to_string());
    }
    let parsed: TokenResponse =
        serde_json::from_str(&body).map_err(|_| OAUTH_INVALID_RESPONSE.to_string())?;
    build_bundle(&parsed, device_id, None, "")
}

/// refresh token 轮换(OpenAI 形态)。
///
/// 请求(**JSON body**,`Content-Type: application/json`):`grant_type` =
/// `refresh_token` / `client_id` / `refresh_token`。**与 authorization-code
/// 交换的 form 形态不同** —— Codex 官方客户端明确「ChatGPT refresh uses
/// JSON;authorization-code uses form」。请求**不带 scope**(官方 refresh
/// 请求只有上述三键;`resource` / `refresh_reason` 是可选参数,本实现不发)。
///
/// **与 Kimi 的 refresh 请求形状也不同**(Kimi 带 `X-Msh-*` 头)—— 两者按
/// flow 分流,互不影响。
///
/// 响应没带新 ID token 时**保留原 account id**(账号身份不随 token 轮换
/// 变化);没带新 refresh token 时保留原 refresh token(服务端不轮换的
/// 常见形态)。
pub async fn refresh_openai_token(
    config: &OAuthConfig,
    refresh_token: &str,
    device_id: &str,
    previous_account_id: Option<&str>,
    proxy_scope: ProxyScope,
) -> Result<OAuthTokenBundle, String> {
    refresh_openai_token_with_authority(
        config,
        refresh_token,
        device_id,
        previous_account_id,
        proxy_scope,
        None,
    )
    .await
}

pub async fn refresh_openai_token_with_authority(
    config: &OAuthConfig,
    refresh_token: &str,
    device_id: &str,
    previous_account_id: Option<&str>,
    proxy_scope: ProxyScope,
    authority: Option<&crate::net::proxy::SendGate>,
) -> Result<OAuthTokenBundle, String> {
    let url = config
        .token_endpoint
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .ok_or_else(|| OAUTH_REFRESH_FAILED.to_string())?;
    if refresh_token.trim().is_empty() {
        return Err(OAUTH_REFRESH_FAILED.to_string());
    }
    let payload = serde_json::json!({
        "grant_type": "refresh_token",
        "client_id": config.client_id,
        "refresh_token": refresh_token,
    });
    let (status, body) = post_json_bounded(url, &payload, proxy_scope, authority)
        .await
        .map_err(|_| OAUTH_REFRESH_FAILED.to_string())?;
    if matches!(status.as_u16(), 401 | 403) {
        return Err(OAUTH_REFRESH_REJECTED.to_string());
    }
    if !status.is_success() {
        // RFC 6749 §5.2 的永久失效码 —— 调用方据此置 expired。
        let permanent = serde_json::from_str::<TokenResponse>(&body)
            .ok()
            .and_then(|parsed| parsed.error)
            .is_some_and(|code| {
                matches!(
                    code.as_str(),
                    "invalid_grant" | "invalid_client" | "unauthorized_client"
                )
            });
        return Err(if permanent {
            OAUTH_REFRESH_INVALID_GRANT.to_string()
        } else {
            OAUTH_REFRESH_FAILED.to_string()
        });
    }
    let parsed: TokenResponse =
        serde_json::from_str(&body).map_err(|_| OAUTH_INVALID_RESPONSE.to_string())?;
    build_bundle(&parsed, device_id, previous_account_id, refresh_token)
}

/// token 响应 → token 包(形状校验 + account id 解析 + expiry 归一)。
fn build_bundle(
    parsed: &TokenResponse,
    device_id: &str,
    previous_account_id: Option<&str>,
    previous_refresh_token: &str,
) -> Result<OAuthTokenBundle, String> {
    let access_token = parsed.access_token.trim();
    let refresh_token = parsed.refresh_token.trim();
    if access_token.is_empty() {
        return Err(OAUTH_INVALID_RESPONSE.to_string());
    }
    // 账号身份(2026-10-28 第十一轮 review M2):**只有本轮 `id_token` 完全
    // 缺省时才**沿用上一轮 —— 一旦给了 ID token 却解析不出 chatgpt account
    // (含空串 / 非 JWT / claim 缺失或空白),必须 fail-closed:新 access token
    // 绝不能配旧账号身份(那等于把 A 的身份头递给 B 的凭据)。授权码交换
    // 路径没有 `previous_account_id`,故必须解析出账号才可能成功。
    let account_id = match parsed.id_token.as_deref() {
        Some(id_token) => {
            parse_account_id(id_token).ok_or_else(|| OAUTH_ACCOUNT_ID_MISSING.to_string())?
        }
        None => previous_account_id
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string)
            .ok_or_else(|| OAUTH_ACCOUNT_ID_MISSING.to_string())?,
    };
    // expiry:优先 `expires_in`;缺失时解析 access token JWT 的 `exp`。
    let expires_at = if parsed.expires_in > 0 {
        chrono::Utc::now()
            .timestamp()
            .checked_add(parsed.expires_in.min(MAX_EXPIRES_IN_SECS) as i64)
            .ok_or_else(|| OAUTH_INVALID_RESPONSE.to_string())?
    } else {
        parse_access_token_exp(access_token).ok_or_else(|| OAUTH_INVALID_RESPONSE.to_string())?
    };
    // refresh token:服务端没轮换(响应不带新值)时沿用旧的 —— 否则下一次
    // 刷新就没凭据了。
    let refresh_token = if refresh_token.is_empty() {
        previous_refresh_token.trim()
    } else {
        refresh_token
    };
    if refresh_token.is_empty() {
        return Err(OAUTH_INVALID_RESPONSE.to_string());
    }
    let bundle = OAuthTokenBundle {
        access_token: access_token.to_string(),
        refresh_token: refresh_token.to_string(),
        expires_at,
        device_id: device_id.to_string(),
        account_id: Some(account_id),
    };
    bundle
        .validate()
        .map_err(|_| OAUTH_INVALID_RESPONSE.to_string())?;
    Ok(bundle)
}

// ─── JWT 解析 ────────────────────────────────────────────────────────

/// 解析 ID token 里的 ChatGPT 账号身份(`https://api.openai.com/auth` →
/// `chatgpt_account_id`)。解析不出 → None(调用方 fail-closed)。
pub fn parse_account_id(id_token: &str) -> Option<String> {
    let claims = decode_jwt_claims(id_token)?;
    let auth = claims.get(OPENAI_AUTH_CLAIM)?;
    let account_id = auth.get(OPENAI_ACCOUNT_ID_KEY)?.as_str()?;
    let trimmed = account_id.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.to_string())
}

/// 解析 access token JWT 的 `exp`(epoch 秒)。
pub fn parse_access_token_exp(access_token: &str) -> Option<i64> {
    let claims = decode_jwt_claims(access_token)?;
    claims.get("exp").and_then(|v| v.as_i64())
}

/// JWT payload → JSON claims(header / signature 不看)。
fn decode_jwt_claims(token: &str) -> Option<serde_json::Value> {
    let token = token.trim();
    if token.is_empty() {
        return None;
    }
    let mut parts = token.split('.');
    let _header = parts.next()?;
    let payload = parts.next()?;
    let _signature = parts.next()?;
    // base64url:有的实现带 `=` padding,有的不带 —— 两种都要能解。
    let trimmed = payload.trim_end_matches('=');
    let bytes = URL_SAFE_NO_PAD
        .decode(trimmed.as_bytes())
        .ok()
        .or_else(|| {
            base64::engine::general_purpose::URL_SAFE
                .decode(trimmed.as_bytes())
                .ok()
        })?;
    serde_json::from_slice(&bytes).ok()
}

// ─── HTTP ────────────────────────────────────────────────────────────

/// token 端点响应(成功 / RFC 6749 错误共用形状)。
#[derive(Deserialize)]
struct TokenResponse {
    #[serde(default)]
    access_token: String,
    #[serde(default)]
    refresh_token: String,
    #[serde(default)]
    expires_in: u64,
    /// ID token(取账号身份 + 可能的 exp)。**只用于解析,绝不落盘**。
    #[serde(default)]
    id_token: Option<String>,
    /// RFC 6749 §5.2 的错误码。
    #[serde(default)]
    error: Option<String>,
}

/// POST form + 有界读取响应体。`Err(())` = 传输层失败。
async fn post_form_bounded(
    url: &str,
    form: &[(&str, &str)],
) -> Result<(reqwest::StatusCode, String), ()> {
    let client = client(ProxyScope::Models).map_err(|_| ())?;
    let response = client.post(url).form(form).send().await.map_err(|_| ())?;
    read_bounded(response).await
}

/// POST **JSON** body + 有界读取响应体(OpenAI refresh 的官方形态)。
///
/// `Content-Type: application/json` 显式写死(reqwest 的 `.json()` 也会
/// 写同样的头,但显式写更稳 —— 请求形状是协议事实,不该依赖 client 细节)。
async fn post_json_bounded(
    url: &str,
    payload: &serde_json::Value,
    proxy_scope: ProxyScope,
    authority: Option<&crate::net::proxy::SendGate>,
) -> Result<(reqwest::StatusCode, String), ()> {
    use crate::net::proxy_reqwest::{build_reqwest12_with_generation, send_with_authority};
    let (client, generation) = build_reqwest12_with_generation(
        proxy_scope,
        client_builder().retry(reqwest::retry::never()),
    )
    .map_err(|_| ())?;
    let request = client
        .post(url)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .json(payload);
    let response = send_with_authority(request, generation, authority)
        .await
        .map_err(|_| ())?;
    read_bounded(response).await
}

/// 有界读取响应体(≤ [`MAX_RESPONSE_BYTES`]);超限即 `Err(())`。
async fn read_bounded(
    mut response: reqwest::Response,
) -> Result<(reqwest::StatusCode, String), ()> {
    let status = response.status();
    let mut buffer: Vec<u8> = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| ())? {
        if buffer.len() + chunk.len() > MAX_RESPONSE_BYTES {
            return Err(());
        }
        buffer.extend_from_slice(&chunk);
    }
    String::from_utf8(buffer)
        .map(|body| (status, body))
        .map_err(|_| ())
}

/// HTTP client(应用级代理感知构造器 + 禁 redirect + 10s 超时 + 禁 idle
/// 复用;与 device flow 同款纪律)。低频调用,按请求构造。
fn client(proxy_scope: ProxyScope) -> Result<reqwest::Client, String> {
    crate::net::proxy_reqwest::build_reqwest12_for(proxy_scope, client_builder())
}

fn client_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .pool_max_idle_per_host(0)
        .timeout(REQUEST_TIMEOUT)
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine;
    use wiremock::matchers::{body_string_contains, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const DEVICE_ID: &str = "11111111-2222-3333-4444-555555555555";

    fn config_for(server: &MockServer) -> OAuthConfig {
        OAuthConfig {
            flow: super::super::OAuthFlow::BrowserLoopback,
            client_id: OPENAI_CLIENT_ID.to_string(),
            device_authorization_endpoint: None,
            token_endpoint: Some(format!("{}/oauth/token", server.uri())),
            verification_url: None,
            authorization_endpoint: Some("https://auth.openai.com/oauth/authorize".to_string()),
            coming: false,
        }
    }

    /// 造一个 JWT(payload 任意,签名占位)。
    fn jwt(claims: serde_json::Value) -> String {
        let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"none"}"#);
        let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).unwrap());
        format!("{header}.{payload}.sig")
    }

    fn id_token_with_account(account: &str) -> String {
        jwt(serde_json::json!({
            "https://api.openai.com/auth": {"chatgpt_account_id": account, "chatgpt_plan_type": "plus"},
            "exp": 1_800_000_000i64,
        }))
    }

    /// 授权 URL 额外参数:Codex 官方三件套。
    #[test]
    fn authorization_extra_params_are_codex_official() {
        assert_eq!(
            authorization_extra_params(),
            [
                ("id_token_add_organizations", "true"),
                ("codex_cli_simplified_flow", "true"),
                ("originator", "codex_cli_rs"),
            ]
        );
        assert_eq!(OPENAI_CLIENT_ID, "app_EMoamEEZ73f0CkXaXp7hrann");
    }

    /// ID token → 账号身份;无该 claim → None(fail-closed 由调用方负责)。
    #[test]
    fn account_id_parsed_from_id_token_claims() {
        let token = id_token_with_account("acct-123");
        assert_eq!(parse_account_id(&token).as_deref(), Some("acct-123"));
        // claim 路径错 → None
        let wrong = jwt(serde_json::json!({"https://api.openai.com/auth": {"other": "x"}}));
        assert_eq!(parse_account_id(&wrong), None);
        // 根本不是 JWT → None
        assert_eq!(parse_account_id("not-a-jwt"), None);
        assert_eq!(parse_account_id(""), None);
    }

    /// access token JWT 的 `exp` 解析。
    #[test]
    fn access_token_exp_parsed_from_jwt() {
        let token = jwt(serde_json::json!({"exp": 1_800_000_000i64}));
        assert_eq!(parse_access_token_exp(&token), Some(1_800_000_000));
        assert_eq!(parse_access_token_exp("opaque-token"), None);
    }

    /// 换 token:成功 → 包里有 access / refresh / account id / expiry。
    #[tokio::test]
    async fn exchange_code_returns_bundle_with_account_id() {
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .and(body_string_contains("grant_type=authorization_code"))
            .and(body_string_contains("code_verifier=verifier-abc"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "at-1",
                "refresh_token": "rt-1",
                "expires_in": 3600,
                "id_token": id_token_with_account("acct-1"),
            })))
            .mount(&server)
            .await;
        let bundle = exchange_authorization_code(
            &config_for(&server),
            "code-1",
            "verifier-abc",
            "http://127.0.0.1:1455/auth/callback",
            DEVICE_ID,
        )
        .await
        .expect("交换必须成功");
        assert_eq!(bundle.access_token, "at-1");
        assert_eq!(bundle.refresh_token, "rt-1");
        assert_eq!(bundle.account_id.as_deref(), Some("acct-1"));
        assert!(bundle.expires_at > 0);
        assert_eq!(bundle.device_id, DEVICE_ID);
    }

    /// 缺 ID token → **fail-closed**(账号身份缺失绝不放行)。
    #[tokio::test]
    async fn exchange_code_without_account_id_fails_closed() {
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "at-1",
                "refresh_token": "rt-1",
                "expires_in": 3600,
            })))
            .mount(&server)
            .await;
        let err = exchange_authorization_code(
            &config_for(&server),
            "code-1",
            "verifier-abc",
            "http://127.0.0.1:1455/auth/callback",
            DEVICE_ID,
        )
        .await
        .unwrap_err();
        assert_eq!(err, OAUTH_ACCOUNT_ID_MISSING);
    }

    /// refresh 未返回新 ID token → **保留原 account id**。
    #[tokio::test]
    async fn refresh_without_new_id_token_keeps_account_id() {
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .and(body_string_contains("\"grant_type\":\"refresh_token\""))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "at-2",
                "refresh_token": "rt-2",
                "expires_in": 3600,
            })))
            .mount(&server)
            .await;
        let bundle = refresh_openai_token(
            &config_for(&server),
            "rt-1",
            DEVICE_ID,
            Some("acct-1"),
            ProxyScope::Models,
        )
        .await
        .expect("refresh 必须成功");
        assert_eq!(bundle.access_token, "at-2");
        assert_eq!(bundle.refresh_token, "rt-2");
        assert_eq!(bundle.account_id.as_deref(), Some("acct-1"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn task9_openai_refresh_does_not_send_with_stale_proxy() {
        use crate::net::proxy::{install, SendGate};
        use crate::net::proxy_test_support::{
            http_proxy_config, spawn_http_proxy, spawn_target, ProxyAuth, ProxyRuntimeTestGuard,
        };
        use std::sync::Arc;

        let _proxy = ProxyRuntimeTestGuard::new();
        let target = spawn_target(None).await;
        let a = spawn_http_proxy(None, ProxyAuth::None).await;
        let b = spawn_http_proxy(None, ProxyAuth::None).await;
        install(http_proxy_config(a.addr.port()));
        let server = MockServer::start().await;
        let mut config = config_for(&server);
        config.token_endpoint = Some(format!(
            "http://target.test:{}/oauth/token",
            target.addr.port()
        ));
        let next = b.addr.port();
        let authority: SendGate = Arc::new(move |send| {
            install(http_proxy_config(next));
            send();
            true
        });
        let result = refresh_openai_token_with_authority(
            &config,
            "fixture-refresh",
            DEVICE_ID,
            Some("acct-fixture"),
            ProxyScope::Gateway,
            Some(&authority),
        )
        .await;
        a.assert_no_request();
        b.assert_no_request();
        target.assert_no_request();
        assert_eq!(result.unwrap_err(), OAUTH_REFRESH_FAILED);
    }

    #[tokio::test]
    async fn refresh_uses_caller_proxy_scope_in_both_directions() {
        let _runtime = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        for (direct_scope, proxied_scope) in [
            (ProxyScope::Gateway, ProxyScope::Models),
            (ProxyScope::Models, ProxyScope::Gateway),
        ] {
            let mut target = crate::net::proxy_test_support::spawn_target(None).await;
            let mut proxy = crate::net::proxy_test_support::spawn_http_proxy(
                None,
                crate::net::proxy_test_support::ProxyAuth::None,
            )
            .await;
            let mut proxy_config = crate::net::proxy_test_support::resolved(
                crate::net::proxy::ProxyProtocol::Http,
                proxy.addr.port(),
            )
            .config()
            .clone();
            proxy_config.direct_scopes = vec![direct_scope];
            crate::net::proxy::install(
                crate::net::proxy::ResolvedProxyConfig::new(proxy_config, None).unwrap(),
            );
            let config = OAuthConfig {
                flow: super::super::OAuthFlow::BrowserLoopback,
                client_id: OPENAI_CLIENT_ID.to_string(),
                device_authorization_endpoint: None,
                token_endpoint: Some(format!(
                    "http://target.test:{}/oauth/token",
                    target.addr.port()
                )),
                verification_url: None,
                authorization_endpoint: None,
                coming: false,
            };

            let err =
                refresh_openai_token(&config, "rt-1", DEVICE_ID, Some("acct-1"), proxied_scope)
                    .await
                    .expect_err("录制 target 的非 JSON 响应应按协议错误返回");
            assert_eq!(err, OAUTH_INVALID_RESPONSE);
            assert!(proxy.request().starts_with("POST http://target.test:"));
            assert!(target.request().starts_with("POST http://target.test:"));
            let proxy_hits = proxy.hits.load(std::sync::atomic::Ordering::SeqCst);
            let target_hits = target.hits.load(std::sync::atomic::Ordering::SeqCst);

            let err =
                refresh_openai_token(&config, "rt-1", DEVICE_ID, Some("acct-1"), direct_scope)
                    .await
                    .expect_err("保留域名 direct 解析失败，不得改走代理");
            assert_eq!(err, OAUTH_REFRESH_FAILED);
            assert_eq!(
                proxy.hits.load(std::sync::atomic::Ordering::SeqCst),
                proxy_hits
            );
            assert_eq!(
                target.hits.load(std::sync::atomic::Ordering::SeqCst),
                target_hits
            );
        }
    }

    /// 2026-10-28(第十一轮 review M2):refresh 响应**带了** ID token、却
    /// 解析不出 chatgpt account → **fail-closed**;绝不能把新 access token
    /// 配上一轮的旧账号身份(那等于把 A 的身份头递给 B 的凭据)。只有
    /// `id_token` **完全缺省**时才沿用(见上一条用例)。
    #[tokio::test]
    async fn refresh_with_unparseable_id_token_fails_closed() {
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        for bad_id_token in [
            // claim 路径在但没有 chatgpt_account_id
            jwt(serde_json::json!({"https://api.openai.com/auth": {"other": "x"}})),
            // 账号身份是空白
            jwt(serde_json::json!({"https://api.openai.com/auth": {"chatgpt_account_id": "   "}})),
            // 根本不是 JWT
            "not-a-jwt".to_string(),
            // 空串也是「存在但解析不出」,不得当成缺省
            String::new(),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/oauth/token"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "access_token": "at-bad",
                    "refresh_token": "rt-bad",
                    "expires_in": 3600,
                    "id_token": bad_id_token,
                })))
                .mount(&server)
                .await;
            let err = refresh_openai_token(
                &config_for(&server),
                "rt-1",
                DEVICE_ID,
                Some("acct-old"),
                ProxyScope::Models,
            )
            .await
            .unwrap_err();
            assert_eq!(
                err, OAUTH_ACCOUNT_ID_MISSING,
                "id_token={bad_id_token:?} 时必须 fail-closed,不得沿用旧账号"
            );
        }
    }

    /// refresh 返回新 ID token → 账号身份取新的。
    #[tokio::test]
    async fn refresh_with_new_id_token_updates_account_id() {
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "at-3",
                "refresh_token": "rt-3",
                "expires_in": 3600,
                "id_token": id_token_with_account("acct-9"),
            })))
            .mount(&server)
            .await;
        let bundle = refresh_openai_token(
            &config_for(&server),
            "rt-1",
            DEVICE_ID,
            Some("acct-1"),
            ProxyScope::Models,
        )
        .await
        .expect("refresh 必须成功");
        assert_eq!(bundle.account_id.as_deref(), Some("acct-9"));
    }

    /// refresh 请求体用 **JSON**(Codex 官方契约:ChatGPT refresh 走 JSON,
    /// authorization-code 才走 form),键集恰为
    /// `grant_type` / `client_id` / `refresh_token`,**不带 scope**。
    #[tokio::test]
    async fn refresh_uses_json_body_without_scope() {
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .and(header("content-type", "application/json"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "at-json",
                "refresh_token": "rt-json",
                "expires_in": 3600,
            })))
            .mount(&server)
            .await;
        let bundle = refresh_openai_token(
            &config_for(&server),
            "rt-1",
            DEVICE_ID,
            Some("acct-1"),
            ProxyScope::Models,
        )
        .await
        .expect("refresh 必须成功");
        assert_eq!(bundle.access_token, "at-json");
        let reqs = server.received_requests().await.unwrap();
        assert_eq!(reqs.len(), 1);
        let body: serde_json::Value =
            serde_json::from_slice(&reqs[0].body).expect("refresh body 必须是 JSON");
        let obj = body.as_object().expect("refresh body 必须是 JSON 对象");
        assert_eq!(obj.len(), 3, "refresh JSON 键集恰为三项: {obj:?}");
        assert_eq!(body["grant_type"], "refresh_token");
        assert_eq!(body["client_id"], OPENAI_CLIENT_ID);
        assert_eq!(body["refresh_token"], "rt-1");
        assert!(
            body.get("scope").is_none(),
            "OpenAI refresh 不带 scope(官方形态): {body}"
        );
    }

    /// authorization-code 交换仍走 **form**(与 refresh 的 JSON 形态分流)。
    #[tokio::test]
    async fn exchange_code_still_uses_form_body() {
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .and(header("content-type", "application/x-www-form-urlencoded"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "at-form",
                "refresh_token": "rt-form",
                "expires_in": 3600,
                "id_token": id_token_with_account("acct-form"),
            })))
            .mount(&server)
            .await;
        let bundle = exchange_authorization_code(
            &config_for(&server),
            "code-1",
            "verifier-abc",
            "http://127.0.0.1:1455/auth/callback",
            DEVICE_ID,
        )
        .await
        .expect("交换必须成功");
        assert_eq!(bundle.access_token, "at-form");
        let reqs = server.received_requests().await.unwrap();
        assert_eq!(reqs.len(), 1);
        let body = String::from_utf8(reqs[0].body.clone()).unwrap();
        assert!(body.contains("grant_type=authorization_code"), "{body}");
        assert!(body.contains("code_verifier=verifier-abc"), "{body}");
    }

    /// refresh 401 → `oauth_refresh_rejected`(调用方置 expired)。
    #[tokio::test]
    async fn refresh_401_is_rejected() {
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(401).set_body_json(serde_json::json!({
                "error": "invalid_token"
            })))
            .mount(&server)
            .await;
        let err = refresh_openai_token(
            &config_for(&server),
            "rt-1",
            DEVICE_ID,
            Some("acct-1"),
            ProxyScope::Models,
        )
        .await
        .unwrap_err();
        assert_eq!(err, OAUTH_REFRESH_REJECTED);
    }

    /// refresh 400 + `invalid_grant` → `oauth_refresh_invalid_grant`。
    #[tokio::test]
    async fn refresh_invalid_grant_is_permanent() {
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
                "error": "invalid_grant"
            })))
            .mount(&server)
            .await;
        let err = refresh_openai_token(
            &config_for(&server),
            "rt-1",
            DEVICE_ID,
            Some("acct-1"),
            ProxyScope::Models,
        )
        .await
        .unwrap_err();
        assert_eq!(err, OAUTH_REFRESH_INVALID_GRANT);
    }
}
