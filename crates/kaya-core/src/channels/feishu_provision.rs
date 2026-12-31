//! 飞书「扫码即连」Device Flow 一键创建应用(Task 11,spec:
//! docs/superpowers/plans/2026-08-21-im-channels.md Task 11 段)。
//!
//! 协议:飞书官方 Device Flow「一键创建机器人」(个人代理应用注册),
//! 端点与字段形状逐字对齐两个开源参照实现:
//!
//! - riba2534/feishu-cli `internal/auth/app_registration.go`
//!   (config create-app 命令的底层)
//! - easy-4-rust/oapi-sdk-rust `src/registration/mod.rs`
//!   (官方 Java/Go/Python SDK 同款协议的 Rust 移植)
//!
//! 提取到的确切形状(2026-08-22 核对):
//!
//! - 起始:POST `{accounts_base}/oauth/v1/app/registration`,
//!   form 字段 `action=begin` / `archetype=PersonalAgent` /
//!   `auth_method=client_secret` / `request_user_info=open_id tenant_brand`;
//!   成功响应 JSON 含 `device_code` / `user_code` /
//!   `verification_uri_complete` / `interval` / `expires_in`(别名
//!   `expire_in`,两参照各用其一)。
//! - 轮询:同端点 form `action=poll` + `device_code=<code>`;
//!   pending 时响应 `{"error":"authorization_pending"}`;`slow_down`
//!   表示调低频率;成功时返回 `client_id` / `client_secret` +
//!   `user_info.open_id`;`access_denied` = 用户拒绝;
//!   `expired_token` / `invalid_grant` = 注册码过期。
//! - QR 内容:`verification_uri_complete` 直接成码(feishu-cli 在缺失时
//!   用 `{open_base}/page/cli?user_code={user_code}` 兜底)。
//!
//! 本模块只提供单次调用(start 一次 / poll 一次),轮询循环由 src-tauri
//! 侧的后台 task 驱动 —— kaya-core 不自带循环。真实 URL 是常量,测试经
//! `_at` 变体注入 wiremock base_url。

use std::fmt;
use std::time::Duration;

use serde::Deserialize;

/// 飞书账号域(设备码协议宿主)。
pub const DEFAULT_ACCOUNTS_BASE: &str = "https://accounts.feishu.cn";
/// 设备码注册端点路径(begin 与 poll 共用同一端点)。
pub const REGISTRATION_PATH: &str = "/oauth/v1/app/registration";
/// 轮询间隔缺省(秒)—— 服务端未返回 interval 时的兜底。
const DEFAULT_INTERVAL_SECS: u64 = 5;
/// 有效期缺省(秒)—— 服务端未返回 expires_in 时的兜底
/// (feishu-cli 兜底 300,rust SDK 兜底 600;取保守值 300,
/// 以参照实现为准的假设,真实服务端总会显式返回)。
const DEFAULT_EXPIRES_SECS: u64 = 300;
/// 单次 HTTP 超时(对齐 feishu-cli 的 15s)。
const HTTP_TIMEOUT: Duration = Duration::from_secs(15);

/// 「开始授权」返回:QR 数据 + 后续轮询所需参数。
///
/// `accounts_base` 一并携带,poll 无需再传 base —— 测试注入 wiremock
/// 地址后 [`poll_device_authorization`] 自动打向 fake 端点。
#[derive(Clone)]
pub struct DeviceAuthStart {
    /// 渲染成二维码的 URL(`verification_uri_complete`,手机飞书扫码即达)。
    pub verification_url: String,
    pub device_code: String,
    /// 建议轮询间隔(秒)。
    pub interval_secs: u64,
    /// 授权有效期(秒),轮询总时长上限。
    pub expires_secs: u64,
    /// 本次会话的账号域(测试注入点)。
    accounts_base: String,
}

impl fmt::Debug for DeviceAuthStart {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceAuthStart")
            .field("verification_url", &self.verification_url)
            .field("device_code", &"<redacted>")
            .field("interval_secs", &self.interval_secs)
            .field("expires_secs", &self.expires_secs)
            .finish()
    }
}

/// 扫码确认后的创建结果。secret 只在 Rust 侧流转(src-tauri 写
/// Keychain),Debug 输出刻意 redact。
#[derive(Clone, Deserialize, Eq, PartialEq)]
pub struct ProvisionResult {
    /// 创建出的应用 App ID(wire 名 `client_id`)。
    #[serde(rename = "client_id")]
    pub app_id: String,
    /// 应用 App Secret(wire 名 `client_secret`)。
    #[serde(rename = "client_secret")]
    pub app_secret: String,
    /// 扫码用户 open_id(wire 在 `user_info.open_id`),allowlist 锁定用。
    pub creator_open_id: Option<String>,
}

impl fmt::Debug for ProvisionResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProvisionResult")
            .field("app_id", &self.app_id)
            .field("app_secret", &"<redacted>")
            .field("creator_open_id", &self.creator_open_id)
            .finish()
    }
}

/// 单次 poll 的三态结果(pending 由调用方按 interval 继续轮询)。
#[derive(Debug)]
pub enum ProvisionPolling {
    /// 用户尚未扫码确认(slow_down 同样归入 Pending,调用方保持现有
    /// 间隔即可 —— 我们本就按服务端建议间隔轮询)。
    Pending,
    Done(ProvisionResult),
    /// 终态失败(用户拒绝 / 过期 / 其他服务端错误)。
    Failed(String),
}

/// begin 响应(wire 字段名照抄协议;`expires_in` 有 rust SDK 的
/// `expire_in` 别名兼容)。
#[derive(Deserialize)]
struct BeginResponse {
    #[serde(default)]
    device_code: String,
    #[serde(default)]
    user_code: String,
    #[serde(default)]
    verification_uri_complete: String,
    #[serde(default)]
    interval: u64,
    #[serde(default, alias = "expire_in")]
    expires_in: u64,
}

/// poll 响应:pending 时只有 error;成功时有 client_id/client_secret。
#[derive(Deserialize)]
struct PollResponse {
    #[serde(default)]
    client_id: Option<String>,
    #[serde(default)]
    client_secret: Option<String>,
    #[serde(default)]
    user_info: Option<UserInfo>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    error_description: Option<String>,
}

#[derive(Deserialize)]
struct UserInfo {
    #[serde(default)]
    open_id: Option<String>,
}

/// 生产入口:走真实飞书账号域。
pub async fn start_device_authorization() -> Result<DeviceAuthStart, String> {
    start_device_authorization_at(DEFAULT_ACCOUNTS_BASE).await
}

/// 测试注入变体:`accounts_base` 指向任意 base(wiremock)。
pub async fn start_device_authorization_at(accounts_base: &str) -> Result<DeviceAuthStart, String> {
    // 应用级代理(2026-10-30):走代理感知构造器;运行态不可用 → Err
    // (fail closed,绝不静默直连)。
    let http = crate::net::proxy_reqwest::build_reqwest12_for(
        crate::net::proxy::ProxyScope::Channels,
        reqwest::Client::builder().timeout(HTTP_TIMEOUT),
    )
    .map_err(|_| crate::net::proxy::PROXY_UNAVAILABLE_USER_MESSAGE.to_string())?;
    let url = format!("{}{REGISTRATION_PATH}", trim_base(accounts_base));
    let resp = http
        .post(url)
        .form(&[
            ("action", "begin".to_owned()),
            ("archetype", "PersonalAgent".to_owned()),
            ("auth_method", "client_secret".to_owned()),
            ("request_user_info", "open_id tenant_brand".to_owned()),
        ])
        .send()
        .await
        .map_err(|e| format!("飞书注册请求失败: {e}"))?;

    let status = resp.status();
    let body: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| format!("飞书注册响应非 JSON (HTTP {status}): {e}"))?;
    // 协议错误形如 {"error": "...", "error_description": "..."}(OAuth 风格)。
    if !status.is_success() || body.get("error").is_some_and(|v| !v.is_null()) {
        let desc = body
            .get("error_description")
            .and_then(|v| v.as_str())
            .or_else(|| body.get("error").and_then(|v| v.as_str()))
            .unwrap_or("unknown error");
        return Err(format!("飞书应用注册失败 (HTTP {status}): {desc}"));
    }

    let data: BeginResponse =
        serde_json::from_value(body.clone()).map_err(|e| format!("飞书注册响应缺字段: {e}"))?;
    if data.device_code.trim().is_empty() {
        return Err("飞书应用注册失败: device_code 为空".into());
    }

    // QR 内容:优先服务端的 verification_uri_complete;缺失时按
    // feishu-cli 同款兜底拼 {open_base}/page/cli?user_code=<user_code>。
    let verification_url = if data.verification_uri_complete.trim().is_empty() {
        if data.user_code.trim().is_empty() {
            return Err("飞书应用注册失败: 响应缺少二维码链接".into());
        }
        format!(
            "{}/page/cli?user_code={}",
            open_base_for(accounts_base),
            data.user_code
        )
    } else {
        data.verification_uri_complete
    };

    Ok(DeviceAuthStart {
        verification_url,
        device_code: data.device_code,
        interval_secs: if data.interval == 0 {
            DEFAULT_INTERVAL_SECS
        } else {
            data.interval
        },
        expires_secs: if data.expires_in == 0 {
            DEFAULT_EXPIRES_SECS
        } else {
            data.expires_in
        },
        accounts_base: trim_base(accounts_base),
    })
}

/// 单次轮询(fix round-2 M-2/M-4② 兼容包装):transport 错误折叠成
/// Pending 让调用方按 interval 继续重试。需要区分「服务端说还没好」与
/// 「网络根本没通」的调用方(src-tauri 轮询循环要区分过期文案)改用
/// [`try_poll_device_authorization`]。
pub async fn poll_device_authorization(start: &DeviceAuthStart) -> ProvisionPolling {
    match try_poll_device_authorization(start).await {
        Ok(polling) => polling,
        // 网络抖动不算终态:让调用方继续按 interval 重试,直到 expires 上限。
        Err(e) => {
            eprintln!("[feishu_provision] poll transport error: {e}");
            ProvisionPolling::Pending
        }
    }
}

/// 单次轮询的原始结果:transport 层错误(连接失败 / 非 JSON / HTTP 5xx)
/// 以 `Err` 原样返回,协议层终态(access_denied 等)仍是
/// `ProvisionPolling::Failed`。src-tauri 后台循环据此记录「期间发生过
/// 网络异常」,deadline 到期时给出区别于纯超时的文案。
pub async fn try_poll_device_authorization(
    start: &DeviceAuthStart,
) -> Result<ProvisionPolling, String> {
    poll_once(&start.accounts_base, &start.device_code).await
}

async fn poll_once(accounts_base: &str, device_code: &str) -> Result<ProvisionPolling, String> {
    // 应用级代理(2026-10-30):与 start_device_authorization_at 同一口径。
    let http = crate::net::proxy_reqwest::build_reqwest12_for(
        crate::net::proxy::ProxyScope::Channels,
        reqwest::Client::builder().timeout(HTTP_TIMEOUT),
    )
    .map_err(|_| crate::net::proxy::PROXY_UNAVAILABLE_USER_MESSAGE.to_string())?;
    let url = format!("{accounts_base}{REGISTRATION_PATH}");
    let resp = http
        .post(url)
        .form(&[
            ("action", "poll".to_owned()),
            ("device_code", device_code.to_owned()),
        ])
        .send()
        .await
        .map_err(|e| format!("飞书轮询请求失败: {e}"))?;
    let status = resp.status();
    let body: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| format!("飞书轮询响应非 JSON (HTTP {status}): {e}"))?;
    if !status.is_success() {
        return Err(format!("飞书轮询 HTTP {status}"));
    }
    let data: PollResponse =
        serde_json::from_value(body).map_err(|e| format!("飞书轮询响应缺字段: {e}"))?;

    let err = data.error.unwrap_or_default();
    // 成功判定对齐 feishu-cli:error 缺席且 client_id/client_secret 齐备。
    if err.is_empty() {
        if let (Some(app_id), Some(app_secret)) = (data.client_id, data.client_secret) {
            if !app_id.trim().is_empty() && !app_secret.trim().is_empty() {
                return Ok(ProvisionPolling::Done(ProvisionResult {
                    app_id,
                    app_secret,
                    creator_open_id: data.user_info.and_then(|u| u.open_id),
                }));
            }
        }
        // error 缺席但凭证不齐:兼容 Go 实现的「继续等」分支。
        return Ok(ProvisionPolling::Pending);
    }

    match err.as_str() {
        "authorization_pending" | "slow_down" => Ok(ProvisionPolling::Pending),
        "access_denied" => Ok(ProvisionPolling::Failed(format!(
            "用户拒绝了应用注册{}",
            desc_suffix(&data.error_description)
        ))),
        "expired_token" | "invalid_grant" => Ok(ProvisionPolling::Failed(
            "注册码已过期,请重新扫码".to_owned(),
        )),
        other => Ok(ProvisionPolling::Failed(format!(
            "飞书应用注册失败 ({other}){}",
            desc_suffix(&data.error_description)
        ))),
    }
}

fn desc_suffix(desc: &Option<String>) -> String {
    match desc {
        Some(d) if !d.trim().is_empty() => format!(": {d}"),
        _ => String::new(),
    }
}

fn trim_base(base: &str) -> String {
    base.trim_end_matches('/').to_owned()
}

/// 账号域 → 开放平台域(QR 兜底链接用;feishu-cli 同款映射)。
fn open_base_for(accounts_base: &str) -> &'static str {
    if accounts_base.contains("larksuite.com") {
        "https://open.larksuite.com"
    } else {
        "https://open.feishu.cn"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{body_string_contains, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    async fn mount_begin(server: &MockServer, body: serde_json::Value) {
        Mock::given(method("POST"))
            .and(path(REGISTRATION_PATH))
            .and(body_string_contains("action=begin"))
            .and(body_string_contains("archetype=PersonalAgent"))
            .and(body_string_contains("auth_method=client_secret"))
            .and(body_string_contains("request_user_info=open_id"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(server)
            .await;
    }

    fn begin_ok() -> serde_json::Value {
        serde_json::json!({
            "device_code": "dev_abc",
            "user_code": "ABCD-1234",
            "verification_uri_complete": "https://open.feishu.cn/page/cli?user_code=ABCD-1234",
            "interval": 5,
            "expires_in": 300
        })
    }

    /// 直接构造指向 fake 端点的 start(poll 用例不需要真的走 begin)。
    async fn fake_start(server: &MockServer) -> DeviceAuthStart {
        DeviceAuthStart {
            verification_url: "https://open.feishu.cn/page/cli?user_code=X".into(),
            device_code: "dev_abc".into(),
            interval_secs: 5,
            expires_secs: 300,
            accounts_base: trim_base(&server.uri()),
        }
    }

    #[tokio::test]
    async fn begin_returns_qr_url_and_params() {
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        mount_begin(&server, begin_ok()).await;

        let start = start_device_authorization_at(&server.uri()).await.unwrap();
        assert_eq!(
            start.verification_url,
            "https://open.feishu.cn/page/cli?user_code=ABCD-1234"
        );
        assert_eq!(start.device_code, "dev_abc");
        assert_eq!(start.interval_secs, 5);
        assert_eq!(start.expires_secs, 300);
    }

    /// QR 内容形态:verification_uri_complete 直接成码;缺失时按
    /// feishu-cli 兜底 {open_base}/page/cli?user_code=<user_code>。
    #[tokio::test]
    async fn begin_falls_back_to_page_cli_url_without_verification_uri() {
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        mount_begin(
            &server,
            serde_json::json!({
                "device_code": "dev_x",
                "user_code": "ZZZZ-9999",
                "interval": 3,
                "expires_in": 120
            }),
        )
        .await;

        let start = start_device_authorization_at(&server.uri()).await.unwrap();
        assert_eq!(
            start.verification_url,
            "https://open.feishu.cn/page/cli?user_code=ZZZZ-9999"
        );
    }

    /// expires_in 缺省兜底(rust SDK 的 expire_in 别名同样接受)。
    #[tokio::test]
    async fn begin_defaults_interval_and_expiry_when_absent() {
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        mount_begin(
            &server,
            serde_json::json!({"device_code": "dev_d", "user_code": "U", "expire_in": 0}),
        )
        .await;
        let start = start_device_authorization_at(&server.uri()).await.unwrap();
        assert_eq!(start.interval_secs, DEFAULT_INTERVAL_SECS);
        assert_eq!(start.expires_secs, DEFAULT_EXPIRES_SECS);
    }

    #[tokio::test]
    async fn begin_error_response_is_err() {
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(REGISTRATION_PATH))
            .respond_with(ResponseTemplate::new(400).set_body_json(
                serde_json::json!({"error":"invalid_request","error_description":"bad archetype"}),
            ))
            .mount(&server)
            .await;
        let err = start_device_authorization_at(&server.uri())
            .await
            .unwrap_err();
        assert!(err.contains("bad archetype"), "err={err}");
    }

    /// poll 四态之 pending:{"error":"authorization_pending"},请求体带
    /// action=poll + device_code。
    #[tokio::test]
    async fn poll_pending() {
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(REGISTRATION_PATH))
            .and(body_string_contains("action=poll"))
            .and(body_string_contains("device_code=dev_abc"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"error":"authorization_pending"})),
            )
            .mount(&server)
            .await;

        let start = fake_start(&server).await;
        let out = poll_device_authorization(&start).await;
        assert!(matches!(out, ProvisionPolling::Pending));
    }

    /// slow_down 归入 Pending(我们已按服务端建议间隔轮询)。
    #[tokio::test]
    async fn poll_slow_down_is_pending() {
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"error":"slow_down"})),
            )
            .mount(&server)
            .await;
        let start = fake_start(&server).await;
        assert!(matches!(
            poll_device_authorization(&start).await,
            ProvisionPolling::Pending
        ));
    }

    /// poll 四态之 done:client_id/client_secret/user_info.open_id 映射到
    /// app_id/app_secret/creator_open_id。
    #[tokio::test]
    async fn poll_done_maps_wire_fields() {
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "client_id": "cli_a1",
                "client_secret": "sec_xyz",
                "user_info": {"open_id": "ou_creator", "tenant_brand": "feishu"}
            })))
            .mount(&server)
            .await;
        let start = fake_start(&server).await;
        match poll_device_authorization(&start).await {
            ProvisionPolling::Done(r) => {
                assert_eq!(r.app_id, "cli_a1");
                assert_eq!(r.app_secret, "sec_xyz");
                assert_eq!(r.creator_open_id.as_deref(), Some("ou_creator"));
            }
            other => panic!("expected Done, got {other:?}"),
        }
    }

    /// poll 四态之 failed(access_denied):用户拒绝是终态。
    #[tokio::test]
    async fn poll_access_denied_is_failed() {
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"error":"access_denied","error_description":"user denied"}),
            ))
            .mount(&server)
            .await;
        let start = fake_start(&server).await;
        match poll_device_authorization(&start).await {
            ProvisionPolling::Failed(msg) => {
                assert!(msg.contains("拒绝"), "msg={msg}");
                assert!(msg.contains("user denied"), "msg={msg}");
            }
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    /// poll 四态之 failed(expired_token):过期是终态。
    #[tokio::test]
    async fn poll_expired_is_failed() {
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"error":"expired_token"})),
            )
            .mount(&server)
            .await;
        let start = fake_start(&server).await;
        match poll_device_authorization(&start).await {
            ProvisionPolling::Failed(msg) => assert!(msg.contains("过期"), "msg={msg}"),
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    /// transport 错误 → Pending 分支(fix round-2 M-4②):端点不可达
    /// (server 先取 uri 再 drop,连接拒绝)时 `poll_device_authorization`
    /// 不终态化、返回 Pending 让调用方重试;`try_poll_device_authorization`
    /// 则以 Err 原样暴露 —— 两条路径都要锁死。
    #[tokio::test]
    async fn poll_transport_error_degrades_to_pending() {
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        let uri = server.uri();
        drop(server); // 端口已关:连接必然被拒

        let start = DeviceAuthStart {
            verification_url: "https://open.feishu.cn/page/cli?user_code=X".into(),
            device_code: "dev_dead".into(),
            interval_secs: 5,
            expires_secs: 300,
            accounts_base: trim_base(&uri),
        };

        assert!(
            try_poll_device_authorization(&start).await.is_err(),
            "try_ 变体必须把 transport 错误以 Err 暴露"
        );
        assert!(
            matches!(
                poll_device_authorization(&start).await,
                ProvisionPolling::Pending
            ),
            "兼容包装把 transport 错误折叠成 Pending(不终态化)"
        );
    }

    /// Debug redact:secret / device_code 绝不能出现在调试输出
    /// (日志卫生契约,eprintln 全仓可见)。
    #[tokio::test]
    async fn debug_outputs_redact_secrets() {
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let result = ProvisionResult {
            app_id: "cli_a".into(),
            app_secret: "TOPSECRET".into(),
            creator_open_id: Some("ou_x".into()),
        };
        assert!(!format!("{result:?}").contains("TOPSECRET"));

        let server = MockServer::start().await;
        mount_begin(&server, begin_ok()).await;
        let start = start_device_authorization_at(&server.uri()).await.unwrap();
        assert!(!format!("{start:?}").contains("dev_abc"));
    }
}
