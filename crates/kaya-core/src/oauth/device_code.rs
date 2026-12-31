//! RFC 8628 device flow 与 token refresh 轮换(Phase 3 Task 2)。
//!
//! 分工:Kimi 专属事实(client_id / 端点路径 / `X-Msh-*` 头 / 上屏 URL
//! host 白名单)在 [`super::kimi`];本模块是与供应商无关的 device flow
//! 原语(begin / 单次 poll / 轮询循环 / refresh),经 `OAuthConfig` 的端点
//! 与 `DeviceMeta` 的头驱动 —— Phase 3 只有 Kimi 一家可启动。
//!
//! 隐私口径(硬约束):
//!   - `device_code` / `access_token` / `refresh_token` 绝不进错误消息与
//!     Debug 输出;所有错误都是固定 sentinel(零响应体回显,防恶意端点
//!     回显注入);
//!   - HTTP client 每次请求经应用级代理感知构造器(未启用代理时显式
//!     Direct,绝不读环境变量)+ 禁 redirect(表单里带 device_code /
//!     refresh_token,绝不跟去第三方 host)+ 单次请求 10 秒超时;
//!     运行态不可用 → 构造失败,按传输层失败归类(固定 sentinel);
//!   - 轮询循环有 15 分钟 deadline(防供应商端点拖死 UI),interval 夹取
//!     1–30 秒;device poll 只在登录 flow 生命周期内跑,不落盘、不进
//!     app_log。
//!
//! 时间口径:deadline / 退避 sleep 全部经 [`PollClock`] seam —— 生产是
//! 真实 tokio 时间,测试注入虚拟时钟零真实等待。不用 `tokio::time::pause`:
//! 仓库先例(`llm/tools/tavily/client.rs`)已注明虚拟时钟下 reqwest/hyper
//! 的 IO 定时器会瞬时到期,真请求跑不起来。

use std::time::Duration;

use futures::future::BoxFuture;
use serde::Deserialize;
use tokio::time::Instant;

use super::kimi::{self, DeviceMeta};
use super::types::{OAuthConfig, OAuthTokenBundle};
use crate::net::proxy::ProxyScope;

// ─── 固定错误哨兵(与 Task 3 的 DTO 错误映射对齐;全部零 body 回显) ───

/// begin 交换失败(网络 / 非 2xx / 端点缺失)。
pub const OAUTH_BEGIN_FAILED: &str = "oauth_begin_failed";
/// 单次 poll 交换失败(网络 / 5xx / 未知协议错误码);轮询循环内可重试。
pub const OAUTH_POLL_FAILED: &str = "oauth_poll_failed";
/// poll 被端点明确拒绝(401 / 403 / `invalid_client` / `unauthorized_client`)
/// —— client 被封禁 / 端点配置错,重试到 deadline 只是空等,按终态返回。
pub const OAUTH_POLL_REJECTED: &str = "oauth_poll_rejected";
/// 用户拒绝授权(Task 3 的 DTO 映射用;循环本身返回 `DevicePoll::Denied`)。
pub const OAUTH_POLL_DENIED: &str = "oauth_poll_denied";
/// 授权码过期 / 轮询 deadline 到期(Task 3 的 DTO 映射用)。
pub const OAUTH_POLL_EXPIRED: &str = "oauth_poll_expired";
/// refresh 凭据被拒(401 / 403;不重试)。
pub const OAUTH_REFRESH_REJECTED: &str = "oauth_refresh_rejected";
/// refresh token 已永久失效(RFC 6749 §5.2 的 `invalid_grant` /
/// `invalid_client` / `unauthorized_client`,端点通常回 400)。与
/// [`OAUTH_REFRESH_FAILED`] 分开:这条是「凭据已死,重新登录是唯一出路」,
/// 调用方据此置 expired;`refresh_failed` 只留给可恢复的瞬时失败。
pub const OAUTH_REFRESH_INVALID_GRANT: &str = "oauth_refresh_invalid_grant";
/// refresh 失败(重试耗尽 / 请求本身非法)。
pub const OAUTH_REFRESH_FAILED: &str = "oauth_refresh_failed";
/// 上屏验证 URL 不在 allowlist(仅 https + Kimi host)。
pub const OAUTH_INVALID_VERIFICATION_URL: &str = "oauth_invalid_verification_url";
/// 响应形状非法(2xx 但缺字段 / 非 JSON)。
pub const OAUTH_INVALID_RESPONSE: &str = "oauth_invalid_response";

// ─── 协议常量 ─────────────────────────────────────────────────────────

/// RFC 8628 device_code grant 类型。
const DEVICE_CODE_GRANT_TYPE: &str = "urn:ietf:params:oauth:grant-type:device_code";
/// refresh_token grant 类型。
const REFRESH_TOKEN_GRANT_TYPE: &str = "refresh_token";
/// 单次 HTTP 请求超时。
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// 轮询循环默认总 deadline(15 分钟;brief 口径)。
pub const POLL_DEADLINE: Duration = Duration::from_secs(15 * 60);
/// 轮询 interval 夹取下限 / 上限(秒;防疯狂轮询 / 防供应商端点拖死 UI)。
pub const MIN_INTERVAL_SECS: u64 = 1;
pub const MAX_INTERVAL_SECS: u64 = 30;
/// `slow_down` 的 interval 增量(秒;RFC 8628 建议 +5)。
const SLOW_DOWN_STEP_SECS: u64 = 5;
/// 服务端没给 interval 时的兜底(秒;brief 口径 5)。
const DEFAULT_INTERVAL_SECS: u64 = 5;
/// `expires_in` 夹取上限(秒;30 天)。远端可控值直接 `as i64` 相加在
/// 极端输入下会溢出(debug 构建 panic、release 回绕成负数),夹取后
/// 加法恒安全。
const MAX_EXPIRES_IN_SECS: u64 = 30 * 24 * 3600;
/// 服务端没给 expires_in 时的兜底(秒;取轮询 deadline 同值)。
const DEFAULT_EXPIRES_IN_SECS: u64 = 900;
/// refresh 退避重试:3 次尝试(首发 + 2 次重试),间隔 1s / 2s(2^n)。
const REFRESH_MAX_ATTEMPTS: u32 = 3;
const REFRESH_BACKOFF_BASE: Duration = Duration::from_secs(1);
/// 响应体有界读取上限(10 秒超时只约束时间不约束体积)。
const MAX_RESPONSE_BYTES: usize = 64 * 1024;

// ─── 类型 ─────────────────────────────────────────────────────────────

/// 「开始设备授权」结果(RFC 8628 device_authorization 响应)。
///
/// `device_code` / `user_code` 只在 flow 内存里流转:不进 wire DTO
/// (Task 3)、不进日志;Debug 手写 redacted(绝不 derive)——
/// `verification_url` 是上屏内容(非凭据),照常可读。
pub struct DeviceAuthorization {
    /// 用户上屏对照码(Task 3 渲染到授权卡;绝不进日志)。
    pub user_code: String,
    /// 轮询凭据(敏感;绝不进 Debug / 日志 / IPC)。
    pub device_code: String,
    /// 校验后的完整验证 URL(https + Kimi host allowlist)。
    pub verification_url: String,
    /// 授权有效期(秒)。
    pub expires_in_secs: u64,
    /// 轮询间隔(秒;已夹取 1–30)。
    pub interval_secs: u64,
}

impl std::fmt::Debug for DeviceAuthorization {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeviceAuthorization")
            .field("user_code", &"<redacted>")
            .field("device_code", &"<redacted>")
            .field(
                "verification_url",
                &redacted_verification_url(&self.verification_url),
            )
            .field("expires_in_secs", &self.expires_in_secs)
            .field("interval_secs", &self.interval_secs)
            .finish()
    }
}

/// 单次 poll 的协议级结果(transport 级失败走 `Err`)。
#[derive(Debug, PartialEq)]
pub enum DevicePoll {
    /// `authorization_pending`:用户还没批准,按 interval 继续。
    Pending,
    /// `slow_down`:服务端要求降频(循环里 interval +5 秒再夹取)。
    SlowDown,
    /// 成功:token 包(`device_id` = 本次 flow 的设备身份)。
    Done(OAuthTokenBundle),
    /// `access_denied`:用户拒绝。
    Denied,
    /// `expired_token`:授权码过期。
    Expired,
}

// ─── 时间 seam(私有;生产 = 真实 tokio 时间) ─────────────────────────

/// 轮询 / 退避的时间源。测试注入虚拟时钟:零真实等待,断言 sleep 序列。
trait PollClock: Send + Sync {
    /// 当前单调时刻(deadline 比较用)。
    fn now(&self) -> Instant;
    /// 等待指定时长(生产 = tokio sleep)。
    fn sleep<'a>(&'a self, dur: Duration) -> BoxFuture<'a, ()>;
}

/// 生产时钟。
struct SystemClock;

impl PollClock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn sleep<'a>(&'a self, dur: Duration) -> BoxFuture<'a, ()> {
        Box::pin(tokio::time::sleep(dur))
    }
}

// ─── 公开 API ─────────────────────────────────────────────────────────

/// 开始设备授权(RFC 8628 device_authorization;form 仅 `client_id`)。
///
/// 端点取 `config.device_authorization_endpoint`;失败一律固定 sentinel
/// (`oauth_begin_failed` / `oauth_invalid_response` /
/// `oauth_invalid_verification_url`)。上屏 URL 取响应的
/// `verification_uri_complete`(权威),缺失时用 overlay `verification_url`
/// 前缀 + `user_code` 兜底(feishu_provision 同款兜底形态),两者都过
/// allowlist 校验。
pub async fn begin_device_authorization(
    config: &OAuthConfig,
    meta: &DeviceMeta,
) -> Result<DeviceAuthorization, String> {
    let url = config
        .device_authorization_endpoint
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .ok_or_else(|| OAUTH_BEGIN_FAILED.to_string())?;
    let headers = kimi::kimi_headers(meta).ok_or_else(|| OAUTH_BEGIN_FAILED.to_string())?;
    let (status, body) = post_form_bounded(
        url,
        &[("client_id", config.client_id.as_str())],
        headers,
        ProxyScope::Models,
    )
    .await
    .map_err(|()| OAUTH_BEGIN_FAILED.to_string())?;
    if !status.is_success() {
        return Err(OAUTH_BEGIN_FAILED.to_string());
    }
    let parsed: BeginResponse =
        serde_json::from_str(&body).map_err(|_| OAUTH_INVALID_RESPONSE.to_string())?;
    if parsed.user_code.trim().is_empty() || parsed.device_code.trim().is_empty() {
        return Err(OAUTH_INVALID_RESPONSE.to_string());
    }
    // 上屏 URL:响应的 complete 形态是权威;缺失时用 overlay 前缀 +
    // user_code 兜底(feishu_provision 同款形态;用户码 percent-encode)。
    let raw = if parsed.verification_uri_complete.trim().is_empty() {
        let prefix = config
            .verification_url
            .as_deref()
            .map(str::trim)
            .filter(|prefix| !prefix.is_empty())
            .ok_or_else(|| OAUTH_INVALID_VERIFICATION_URL.to_string())?;
        let separator = if prefix.contains('?') { '&' } else { '?' };
        let code: String =
            url::form_urlencoded::byte_serialize(parsed.user_code.as_bytes()).collect();
        format!("{prefix}{separator}user_code={code}")
    } else {
        parsed.verification_uri_complete.trim().to_string()
    };
    Ok(DeviceAuthorization {
        user_code: parsed.user_code,
        device_code: parsed.device_code,
        verification_url: validate_verification_url(&raw)?,
        expires_in_secs: if parsed.expires_in == 0 {
            DEFAULT_EXPIRES_IN_SECS
        } else {
            parsed.expires_in.min(MAX_EXPIRES_IN_SECS)
        },
        // interval:字段缺失 → 5(serde 缺省,`BeginResponse::interval` 的
        // default fn);显式值一律夹取 1–30(0→1、60→30)。
        interval_secs: clamp_interval(parsed.interval),
    })
}

/// 单次轮询 token 端点(RFC 8628 device_code grant)。
///
/// 协议级结果(RFC 8628 错误码)走 `Ok(DevicePoll::*)`;传输 / 5xx /
/// 未知错误码走 `Err`(固定 sentinel,零 body 回显)。
pub async fn poll_device_token(
    config: &OAuthConfig,
    meta: &DeviceMeta,
    device_code: &str,
) -> Result<DevicePoll, String> {
    let url = config
        .token_endpoint
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .ok_or_else(|| OAUTH_POLL_FAILED.to_string())?;
    let headers = kimi::kimi_headers(meta).ok_or_else(|| OAUTH_POLL_FAILED.to_string())?;
    let (status, body) = post_form_bounded(
        url,
        &[
            ("client_id", config.client_id.as_str()),
            ("device_code", device_code),
            ("grant_type", DEVICE_CODE_GRANT_TYPE),
        ],
        headers,
        ProxyScope::Models,
    )
    .await
    .map_err(|()| OAUTH_POLL_FAILED.to_string())?;

    let parsed: TokenResponse = match serde_json::from_str(&body) {
        Ok(parsed) => parsed,
        // 非 JSON:2xx 是响应形状问题(终态);401/403 是 client 被拒
        // (终态);其余非 2xx 按交换失败(循环可重试)。
        Err(_) => {
            return Err(if status.is_success() {
                OAUTH_INVALID_RESPONSE
            } else if matches!(status.as_u16(), 401 | 403) {
                OAUTH_POLL_REJECTED
            } else {
                OAUTH_POLL_FAILED
            }
            .to_string())
        }
    };
    // 裁决序:body 错误码优先于 HTTP status —— RFC 8628 惯例错误走 400,
    // 但真实端点不保证。取舍示例:429 + `slow_down` → 按降频处理(期望
    // 行为);5xx + `authorization_pending` → 继续按 interval 轮询重试。
    // 与「错误只走 400」惯例的差异可接受:误判方向无害(都是"等一等
    // 再来",不会误判为成功 / 拒绝),5xx 无错误码时仍走可重试错误;
    // 真实服务端形态待真机验收(见报告遗留)。
    // 未知码归可重试类,由循环的 deadline 收敛,绝不把服务端文本带出去。
    if let Some(code) = parsed.error.as_deref().filter(|code| !code.is_empty()) {
        return match code {
            "authorization_pending" => Ok(DevicePoll::Pending),
            "slow_down" => Ok(DevicePoll::SlowDown),
            "access_denied" => Ok(DevicePoll::Denied),
            "expired_token" => Ok(DevicePoll::Expired),
            // client 身份被服务端拒绝(封禁 / 配置错):重试改变不了结果。
            "invalid_client" | "unauthorized_client" => Err(OAUTH_POLL_REJECTED.to_string()),
            // 未知码:鉴权类状态码按永久拒绝,其余仍归可重试(由 deadline 收敛)。
            _ => Err(if matches!(status.as_u16(), 401 | 403) {
                OAUTH_POLL_REJECTED
            } else {
                OAUTH_POLL_FAILED
            }
            .to_string()),
        };
    }
    if !status.is_success() {
        return Err(if matches!(status.as_u16(), 401 | 403) {
            OAUTH_POLL_REJECTED
        } else {
            OAUTH_POLL_FAILED
        }
        .to_string());
    }
    token_bundle_from(meta, &parsed)
        .map(DevicePoll::Done)
        .ok_or_else(|| OAUTH_INVALID_RESPONSE.to_string())
}

/// 轮询循环:按 interval 反复 poll 直到终态 / deadline。
///
/// - interval 夹取 1–30 秒;`slow_down` 再加 5 秒后重新夹取;
/// - `Err`(网络 / 5xx / 未知错误码)按 brief 重试至 deadline —— 但
///   `oauth_invalid_response`(服务端 2xx 却给不出可用响应)是终态,
///   立即返回,不空转到 deadline;
/// - deadline 到期:最后一次是 `Err` → 返回该错误;一直 pending /
///   slow_down → `Ok(DevicePoll::Expired)`。
pub async fn run_device_poll(
    config: &OAuthConfig,
    meta: &DeviceMeta,
    device_code: &str,
    interval_secs: u64,
    deadline: Duration,
) -> Result<DevicePoll, String> {
    run_device_poll_with_clock(
        &SystemClock,
        config,
        meta,
        device_code,
        interval_secs,
        deadline,
    )
    .await
}

/// [`run_device_poll`] 的时钟注入变体(测试用虚拟时钟;私有 seam)。
async fn run_device_poll_with_clock(
    clock: &dyn PollClock,
    config: &OAuthConfig,
    meta: &DeviceMeta,
    device_code: &str,
    interval_secs: u64,
    deadline: Duration,
) -> Result<DevicePoll, String> {
    let deadline_at = clock.now() + deadline;
    let mut interval = clamp_interval(interval_secs);
    loop {
        // 每轮重绑:轮与轮之间只以 interval 传递状态,上一轮的 error 已在
        // 上一轮的 deadline 判定中消费完(初值因此不存在"赋值未被读"问题)。
        let last_error: Option<String> = match poll_device_token(config, meta, device_code).await {
            Ok(DevicePoll::Pending) => None,
            Ok(DevicePoll::SlowDown) => {
                interval = clamp_interval(interval.saturating_add(SLOW_DOWN_STEP_SECS));
                None
            }
            // Done / Denied / Expired:终态。
            Ok(terminal) => return Ok(terminal),
            Err(error) => {
                // 2xx 却给不出可用响应 / 端点明确拒绝 client 都是终态
                // (重试到 deadline 只是白等 15 分钟);其余(网络 / 5xx /
                // 未知错误码)重试至 deadline。
                if error == OAUTH_INVALID_RESPONSE || error == OAUTH_POLL_REJECTED {
                    return Err(error);
                }
                Some(error)
            }
        };
        let remaining = deadline_at.saturating_duration_since(clock.now());
        if remaining.is_zero() {
            return deadline_outcome(last_error);
        }
        // 等待截断到剩余预算:不让最后一次等待越过 deadline。
        clock
            .sleep(Duration::from_secs(interval).min(remaining))
            .await;
        if clock.now() >= deadline_at {
            return deadline_outcome(last_error);
        }
    }
}

/// refresh token 轮换(`client_id` + `refresh_token` grant)。
///
/// - 成功必须同时含**新** access + refresh token(缺失 → 固定
///   `oauth_invalid_response`,绝不复用旧 refresh token 假装成功);
/// - 401 / 403 = 凭据被拒,不重试(`oauth_refresh_rejected`);
/// - 429 / 5xx / 网络 = 有界退避重试(3 次尝试,1s / 2s),耗尽 →
///   `oauth_refresh_failed`;其余非 2xx(请求本身非法)不重试;
/// - `expires_at` = 现在 + `expires_in`(epoch 秒,与 Task 1 包一致)。
pub async fn refresh_oauth_token(
    config: &OAuthConfig,
    meta: &DeviceMeta,
    refresh_token: &str,
    proxy_scope: ProxyScope,
) -> Result<OAuthTokenBundle, String> {
    refresh_oauth_token_with_authority(config, meta, refresh_token, proxy_scope, None).await
}

pub async fn refresh_oauth_token_with_authority(
    config: &OAuthConfig,
    meta: &DeviceMeta,
    refresh_token: &str,
    proxy_scope: ProxyScope,
    authority: Option<&crate::net::proxy::SendGate>,
) -> Result<OAuthTokenBundle, String> {
    refresh_with_clock_and_authority(
        &SystemClock,
        config,
        meta,
        refresh_token,
        proxy_scope,
        authority,
    )
    .await
}

/// [`refresh_oauth_token`] 的时钟注入变体(测试用虚拟时钟;私有 seam)。
#[cfg(test)]
async fn refresh_with_clock(
    clock: &dyn PollClock,
    config: &OAuthConfig,
    meta: &DeviceMeta,
    refresh_token: &str,
    proxy_scope: ProxyScope,
) -> Result<OAuthTokenBundle, String> {
    refresh_with_clock_and_authority(clock, config, meta, refresh_token, proxy_scope, None).await
}

async fn refresh_with_clock_and_authority(
    clock: &dyn PollClock,
    config: &OAuthConfig,
    meta: &DeviceMeta,
    refresh_token: &str,
    proxy_scope: ProxyScope,
    authority: Option<&crate::net::proxy::SendGate>,
) -> Result<OAuthTokenBundle, String> {
    let mut attempt: u32 = 0;
    loop {
        attempt += 1;
        match refresh_attempt(config, meta, refresh_token, proxy_scope, authority).await {
            RefreshAttempt::Done(bundle) => return Ok(bundle),
            RefreshAttempt::Rejected => return Err(OAUTH_REFRESH_REJECTED.to_string()),
            RefreshAttempt::InvalidGrant => return Err(OAUTH_REFRESH_INVALID_GRANT.to_string()),
            RefreshAttempt::Invalid => return Err(OAUTH_INVALID_RESPONSE.to_string()),
            RefreshAttempt::Fatal => return Err(OAUTH_REFRESH_FAILED.to_string()),
            RefreshAttempt::Retryable => {
                if attempt >= REFRESH_MAX_ATTEMPTS {
                    return Err(OAUTH_REFRESH_FAILED.to_string());
                }
                // 2^n 退避:第 1 次重试等 1s,第 2 次等 2s。
                clock
                    .sleep(REFRESH_BACKOFF_BASE * 2u32.pow(attempt - 1))
                    .await;
            }
        }
    }
}

/// 单次 refresh 交换的归类(重试策略在调用方)。
enum RefreshAttempt {
    Done(OAuthTokenBundle),
    /// 401 / 403:凭据被拒。
    Rejected,
    /// RFC 6749 §5.2 的永久失效错误码(`invalid_grant` / `invalid_client`
    /// / `unauthorized_client`,端点通常回 400):refresh token 已死,
    /// 重试与回退旧 access token 都无意义。
    InvalidGrant,
    /// 2xx 但 token 不齐(含非 JSON):形状问题。
    Invalid,
    /// 429 / 5xx / 网络:可退避重试。
    Retryable,
    /// 其余非 2xx(请求本身非法):不重试。
    Fatal,
}

async fn refresh_attempt(
    config: &OAuthConfig,
    meta: &DeviceMeta,
    refresh_token: &str,
    proxy_scope: ProxyScope,
    authority: Option<&crate::net::proxy::SendGate>,
) -> RefreshAttempt {
    use crate::net::proxy_reqwest::{
        build_reqwest12_with_generation, send_with_authority, GuardedSendError,
    };
    let Some(url) = config
        .token_endpoint
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
    else {
        return RefreshAttempt::Fatal;
    };
    let Some(headers) = kimi::kimi_headers(meta) else {
        return RefreshAttempt::Fatal;
    };
    let Ok((client, generation)) = build_reqwest12_with_generation(
        proxy_scope,
        oauth_client_builder().retry(reqwest::retry::never()),
    ) else {
        return RefreshAttempt::Retryable;
    };
    let request = client.post(url).headers(headers).form(&[
        ("client_id", config.client_id.as_str()),
        ("grant_type", REFRESH_TOKEN_GRANT_TYPE),
        ("refresh_token", refresh_token),
    ]);
    let response = match send_with_authority(request, generation, authority).await {
        Ok(response) => response,
        Err(GuardedSendError::Authorization | GuardedSendError::ProxyChanged) => {
            return RefreshAttempt::Fatal;
        }
        Err(GuardedSendError::Transport(_)) => return RefreshAttempt::Retryable,
    };
    let Ok((status, body)) = read_bounded(response).await else {
        return RefreshAttempt::Retryable;
    };
    if matches!(status.as_u16(), 401 | 403) {
        return RefreshAttempt::Rejected;
    }
    if status.is_success() {
        let parsed: TokenResponse = match serde_json::from_str(&body) {
            Ok(parsed) => parsed,
            Err(_) => return RefreshAttempt::Invalid,
        };
        return match token_bundle_from(meta, &parsed) {
            Some(bundle) => RefreshAttempt::Done(bundle),
            None => RefreshAttempt::Invalid,
        };
    }
    // 非 2xx(401 / 403 已分流):429 / 5xx 可退避重试;其余按 body 的
    // 固定错误码再分一次 —— RFC 6749 §5.2 的永久失效码落 `InvalidGrant`
    // (调用方置 expired),其余「请求本身非法」不重试。
    if status.as_u16() == 429 || status.is_server_error() {
        return RefreshAttempt::Retryable;
    }
    let permanent = serde_json::from_str::<TokenResponse>(&body)
        .ok()
        .and_then(|parsed| parsed.error)
        .is_some_and(|code| {
            matches!(
                code.as_str(),
                "invalid_grant" | "invalid_client" | "unauthorized_client"
            )
        });
    if permanent {
        RefreshAttempt::InvalidGrant
    } else {
        RefreshAttempt::Fatal
    }
}

// ─── 内部 ─────────────────────────────────────────────────────────────

/// HTTP client:应用级代理感知构造器 + 禁 redirect + 单次请求
/// 10 秒超时 + 禁 idle 连接复用。低频调用,按请求构造,代理设置
/// 变更无需重启即可生效。
///
/// `pool_max_idle_per_host(0)`:OAuth 端点一次登录只被调几次(轮询间隔
/// 5–30 秒),复用连接没有收益;而保留 idle 连接会踩「连接在服务端下线 /
/// 负载均衡掐 keep-alive 后变死连接」的坑(测试里每个 wiremock server
/// 都是短命的,端口复用后死连接会随机命中,表现为请求随机失败)。
/// 每次请求新建 TCP/TLS,换来的是确定性。
fn oauth_client(proxy_scope: ProxyScope) -> Result<reqwest::Client, String> {
    crate::net::proxy_reqwest::build_reqwest12_for(proxy_scope, oauth_client_builder())
}

fn oauth_client_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .pool_max_idle_per_host(0)
        .timeout(REQUEST_TIMEOUT)
}

/// POST form + 有界读取响应体。`Err(())` = 传输层失败(连接 / 超时 /
/// 读体中断 / 超限 / 非 UTF-8),由调用方归类到自己的哨兵。
async fn post_form_bounded(
    url: &str,
    form: &[(&str, &str)],
    headers: reqwest::header::HeaderMap,
    proxy_scope: ProxyScope,
) -> Result<(reqwest::StatusCode, String), ()> {
    // 代理运行态不可用时按传输层失败归类(caller 映射到固定 sentinel),
    // 绝不静默退回直连。
    let client = oauth_client(proxy_scope).map_err(|_| ())?;
    let response = client
        .post(url)
        .headers(headers)
        .form(form)
        .send()
        .await
        .map_err(|_| ())?;
    read_bounded(response).await
}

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

/// 从 2xx token 响应构造 token 包(access / refresh / `expires_in` 全须
/// 有效;`device_id` 取本次 flow 的设备身份)。`None` = 形状非法。
fn token_bundle_from(meta: &DeviceMeta, parsed: &TokenResponse) -> Option<OAuthTokenBundle> {
    if parsed.access_token.trim().is_empty()
        || parsed.refresh_token.trim().is_empty()
        || parsed.expires_in == 0
    {
        return None;
    }
    let bundle = OAuthTokenBundle {
        access_token: parsed.access_token.clone(),
        refresh_token: parsed.refresh_token.clone(),
        expires_at: chrono::Utc::now()
            .timestamp()
            .checked_add(parsed.expires_in.min(MAX_EXPIRES_IN_SECS) as i64)?,
        device_id: meta.device_id.clone(),
        account_id: None,
    };
    bundle.validate().ok().map(|()| bundle)
}

/// deadline 收敛口径:最后一次尝试是传输失败 → 原样返回;否则(一直
/// pending / slow_down)按 RFC 8628 视为授权码过期。
fn deadline_outcome(last_error: Option<String>) -> Result<DevicePoll, String> {
    match last_error {
        Some(error) => Err(error),
        None => Ok(DevicePoll::Expired),
    }
}

/// interval 夹取(秒):下限 1(防疯狂轮询),上限 30(防供应商端点
/// 拖死 UI)。
fn clamp_interval(secs: u64) -> u64 {
    secs.clamp(MIN_INTERVAL_SECS, MAX_INTERVAL_SECS)
}

/// 上屏验证 URL 校验:仅接受 `https` + host ∈ [`kimi::KIMI_VERIFICATION_HOSTS`]
/// (防恶意端点把用户诱导去钓鱼页);带 userinfo 的形态一并拒。
fn validate_verification_url(raw: &str) -> Result<String, String> {
    let invalid = || OAUTH_INVALID_VERIFICATION_URL.to_string();
    let parsed = url::Url::parse(raw).map_err(|_| invalid())?;
    if parsed.scheme() != "https" {
        return Err(invalid());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(invalid());
    }
    let host = parsed
        .host_str()
        .map(|h| h.trim_end_matches('.').to_ascii_lowercase());
    match host.as_deref() {
        Some(host) if kimi::KIMI_VERIFICATION_HOSTS.contains(&host) => Ok(raw.to_string()),
        _ => Err(invalid()),
    }
}

/// Debug 展示用:剥掉 query / fragment —— 生产形态
/// `verification_uri_complete` 的 query 内嵌 user_code,原样打印等于绕过
/// redaction。构造后 URL 已过 [`validate_verification_url`],解析失败理论
/// 不可达,回 `<invalid>` 兜底(绝不把原文带出去)。
fn redacted_verification_url(raw: &str) -> String {
    match url::Url::parse(raw) {
        Ok(mut parsed) => {
            parsed.set_query(None);
            parsed.set_fragment(None);
            parsed.to_string()
        }
        Err(_) => "<invalid>".to_string(),
    }
}

/// device_authorization 响应(字段名照 RFC 8628 / Kimi 服务端)。
#[derive(Deserialize)]
struct BeginResponse {
    #[serde(default)]
    user_code: String,
    #[serde(default)]
    device_code: String,
    #[serde(default)]
    verification_uri_complete: String,
    #[serde(default)]
    expires_in: u64,
    /// RFC 8628 interval 可选:字段缺失 → [`DEFAULT_INTERVAL_SECS`](5);
    /// 显式值在映射层夹取 1–30。
    #[serde(default = "default_interval_secs")]
    interval: u64,
}

/// `BeginResponse::interval` 的 serde 缺省(RFC 8628 缺省 5 秒)。
fn default_interval_secs() -> u64 {
    DEFAULT_INTERVAL_SECS
}

/// token 端点响应(poll 成功 / RFC 8628 错误 / refresh 成功共用形状)。
#[derive(Deserialize)]
struct TokenResponse {
    #[serde(default)]
    access_token: String,
    #[serde(default)]
    refresh_token: String,
    #[serde(default)]
    expires_in: u64,
    /// RFC 8628 错误码(`authorization_pending` / `slow_down` /
    /// `access_denied` / `expired_token`);`null` 按缺席处理。
    #[serde(default)]
    error: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use wiremock::matchers::{body_string, body_string_contains, header, method, path};
    use wiremock::{Mock, MockBuilder, MockServer, ResponseTemplate};

    const DEVICE_ID: &str = "11111111-2222-3333-4444-555555555555";
    const VERSION: &str = "3.1.1";
    /// 端口 0 永不监听:连接必然立即失败(不依赖机器状态,无真实等待),
    /// 用于传输层失败类测试。
    const UNREACHABLE_DEVICE_AUTH_URL: &str = "http://127.0.0.1:0/api/oauth/device_authorization";
    const UNREACHABLE_TOKEN_URL: &str = "http://127.0.0.1:0/api/oauth/token";

    // ─── 测试脚手架 ───────────────────────────────────────────────────

    /// 显式端点的 device_code 配置(传输失败 / 缺端点类测试用)。
    fn config_with_endpoints(device_auth_url: &str, token_url: &str) -> OAuthConfig {
        OAuthConfig {
            flow: super::super::OAuthFlow::DeviceCode,
            client_id: kimi::KIMI_CLIENT_ID.to_string(),
            device_authorization_endpoint: Some(device_auth_url.to_string()),
            token_endpoint: Some(token_url.to_string()),
            verification_url: Some("https://www.kimi.com/code/authorize_device".to_string()),
            authorization_endpoint: None,
            coming: false,
        }
    }

    /// 指向 wiremock 的 device_code 配置(生产形状:auth.kimi.com 端点)。
    fn test_config(server: &MockServer) -> OAuthConfig {
        config_with_endpoints(
            &format!(
                "{}{}",
                server.uri().trim_end_matches('/'),
                kimi::KIMI_DEVICE_AUTHORIZATION_PATH
            ),
            &format!(
                "{}{}",
                server.uri().trim_end_matches('/'),
                kimi::KIMI_TOKEN_PATH
            ),
        )
    }

    fn test_meta() -> DeviceMeta {
        DeviceMeta::new(DEVICE_ID.to_string(), VERSION.to_string())
    }

    /// 四个 Kimi 头全带的 matcher 链(缺一不匹配)。
    fn with_kimi_headers(mock: MockBuilder) -> MockBuilder {
        mock.and(header(kimi::HEADER_PLATFORM, kimi::KIMI_PLATFORM))
            .and(header(kimi::HEADER_VERSION, VERSION))
            .and(header(kimi::HEADER_DEVICE_NAME, kimi::KIMI_DEVICE_NAME))
            .and(header(kimi::HEADER_DEVICE_ID, DEVICE_ID))
    }

    /// 收到的请求:断言四个 Kimi 头齐全,且不发系统指纹头。
    fn assert_kimi_headers(request: &wiremock::Request) {
        let header_of = |name: &str| {
            request
                .headers
                .get(name)
                .and_then(|value| value.to_str().ok())
        };
        assert_eq!(header_of(kimi::HEADER_PLATFORM), Some(kimi::KIMI_PLATFORM));
        assert_eq!(header_of(kimi::HEADER_VERSION), Some(VERSION));
        assert_eq!(
            header_of(kimi::HEADER_DEVICE_NAME),
            Some(kimi::KIMI_DEVICE_NAME)
        );
        assert_eq!(header_of(kimi::HEADER_DEVICE_ID), Some(DEVICE_ID));
        assert!(
            !request.headers.contains_key("x-msh-device-model"),
            "不发设备型号头"
        );
        assert!(
            !request.headers.contains_key("x-msh-os-version"),
            "不发系统版本头"
        );
    }

    /// form 请求体 → 键值对(percent-decode)。
    fn form_pairs(body: &[u8]) -> Vec<(String, String)> {
        url::form_urlencoded::parse(body)
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect()
    }

    /// 虚拟时钟:`now` 从固定起点累加,`sleep` 立即兑现并记账 —— 零真实等待。
    struct FakeClock {
        start: Instant,
        elapsed: Mutex<Duration>,
        sleeps: Mutex<Vec<Duration>>,
    }

    impl FakeClock {
        fn new() -> Self {
            Self {
                start: Instant::now(),
                elapsed: Mutex::new(Duration::ZERO),
                sleeps: Mutex::new(Vec::new()),
            }
        }

        fn sleeps(&self) -> Vec<Duration> {
            self.sleeps
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone()
        }
    }

    impl PollClock for FakeClock {
        fn now(&self) -> Instant {
            self.start + *self.elapsed.lock().unwrap_or_else(|p| p.into_inner())
        }

        fn sleep<'a>(&'a self, dur: Duration) -> BoxFuture<'a, ()> {
            *self.elapsed.lock().unwrap_or_else(|p| p.into_inner()) += dur;
            self.sleeps
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(dur);
            Box::pin(async {})
        }
    }

    fn success_body() -> serde_json::Value {
        serde_json::json!({
            "access_token": "access-1",
            "refresh_token": "refresh-1",
            "expires_in": 3600
        })
    }

    /// 单次 poll 的快速夹具(独立 server,一次请求)。
    async fn poll_with_body(status: u16, body: serde_json::Value) -> Result<DevicePoll, String> {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(kimi::KIMI_TOKEN_PATH))
            .respond_with(ResponseTemplate::new(status).set_body_json(body))
            .mount(&server)
            .await;
        poll_device_token(&test_config(&server), &test_meta(), "dev-code-secret").await
    }

    // ─── begin ───────────────────────────────────────────────────────

    /// begin 请求形状:POST device_authorization、form **仅** `client_id`、
    /// 四个 Kimi 头;响应解析出 user_code / device_code / 校验过的 URL /
    /// interval / expires_in。
    #[tokio::test]
    async fn begin_sends_client_id_only_with_kimi_headers() {
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        with_kimi_headers(
            Mock::given(method("POST"))
                .and(path(kimi::KIMI_DEVICE_AUTHORIZATION_PATH))
                .and(body_string(format!(
                    "client_id={}",
                    kimi::KIMI_CLIENT_ID
                ))),
        )
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "user_code": "ABCD-1234",
            "device_code": "dev-code-secret",
            "verification_uri": "https://www.kimi.com/code/authorize_device",
            "verification_uri_complete": "https://www.kimi.com/code/authorize_device?user_code=ABCD-1234",
            "expires_in": 600,
            "interval": 5
        })))
        .mount(&server)
        .await;

        let auth = begin_device_authorization(&test_config(&server), &test_meta())
            .await
            .expect("begin 应成功");
        assert_eq!(auth.user_code, "ABCD-1234");
        assert_eq!(auth.device_code, "dev-code-secret");
        assert_eq!(
            auth.verification_url,
            "https://www.kimi.com/code/authorize_device?user_code=ABCD-1234"
        );
        assert_eq!(auth.expires_in_secs, 600);
        assert_eq!(auth.interval_secs, 5);

        let requests = server.received_requests().await.expect("有请求记录");
        assert_eq!(requests.len(), 1);
        assert_kimi_headers(&requests[0]);
        assert_eq!(
            form_pairs(&requests[0].body),
            vec![("client_id".to_string(), kimi::KIMI_CLIENT_ID.to_string())],
            "form 只能有 client_id"
        );
    }

    /// begin 非 2xx:固定 sentinel,零 body 回显(恶意端点回显注入不成立)。
    #[tokio::test]
    async fn begin_failure_is_fixed_sentinel_without_body_echo() {
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(kimi::KIMI_DEVICE_AUTHORIZATION_PATH))
            .respond_with(ResponseTemplate::new(500).set_body_string("SECRET-BODY-MARKER"))
            .mount(&server)
            .await;

        let err = begin_device_authorization(&test_config(&server), &test_meta())
            .await
            .expect_err("500 必须拒");
        assert_eq!(err, OAUTH_BEGIN_FAILED);
        assert!(!err.contains("SECRET-BODY-MARKER"), "零 body 回显");
    }

    /// begin 2xx 但缺字段 / 非 JSON → `oauth_invalid_response`。
    #[tokio::test]
    async fn begin_missing_fields_is_invalid_response() {
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(kimi::KIMI_DEVICE_AUTHORIZATION_PATH))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "user_code": "ABCD-1234"
            })))
            .mount(&server)
            .await;
        assert_eq!(
            begin_device_authorization(&test_config(&server), &test_meta())
                .await
                .expect_err("缺 device_code 必须拒"),
            OAUTH_INVALID_RESPONSE
        );

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(kimi::KIMI_DEVICE_AUTHORIZATION_PATH))
            .respond_with(ResponseTemplate::new(200).set_body_string("not json"))
            .mount(&server)
            .await;
        assert_eq!(
            begin_device_authorization(&test_config(&server), &test_meta())
                .await
                .expect_err("非 JSON 必须拒"),
            OAUTH_INVALID_RESPONSE
        );
    }

    /// 上屏 URL 校验:仅 https + Kimi 三 host;后缀伪装 / userinfo /
    /// 非 https / 非 URL 一律固定拒绝。
    #[test]
    fn validate_verification_url_enforces_https_and_kimi_hosts() {
        for ok in [
            "https://www.kimi.com/code/authorize_device?user_code=X",
            "https://kimi.com/authorize",
            "https://auth.kimi.com/device",
            "https://WWW.KIMI.COM/code/authorize_device",
            "https://www.kimi.com./code/authorize_device",
        ] {
            assert_eq!(validate_verification_url(ok).as_deref(), Ok(ok), "{ok}");
        }
        for bad in [
            "http://www.kimi.com/code/authorize_device",
            "https://evil.example/authorize",
            "https://www.kimi.com.evil.example/authorize",
            "https://user:pass@www.kimi.com/authorize",
            "javascript:alert(1)",
            "not a url",
            "",
        ] {
            assert_eq!(
                validate_verification_url(bad),
                Err(OAUTH_INVALID_VERIFICATION_URL.to_string()),
                "{bad}"
            );
        }
    }

    /// 响应缺 `verification_uri_complete` 时用 overlay 前缀 + user_code
    /// 兜底(feishu_provision 同款形态);overlay 也没有 → 固定拒绝。
    #[tokio::test]
    async fn begin_falls_back_to_config_verification_url() {
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(kimi::KIMI_DEVICE_AUTHORIZATION_PATH))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "user_code": "ABCD-1234",
                "device_code": "dev-code-secret",
                "expires_in": 60,
                "interval": 5
            })))
            .mount(&server)
            .await;

        let auth = begin_device_authorization(&test_config(&server), &test_meta())
            .await
            .expect("兜底 URL 应成立");
        assert_eq!(
            auth.verification_url,
            "https://www.kimi.com/code/authorize_device?user_code=ABCD-1234"
        );

        let mut config = test_config(&server);
        config.verification_url = None;
        assert_eq!(
            begin_device_authorization(&config, &test_meta())
                .await
                .expect_err("无兜底锚必须拒"),
            OAUTH_INVALID_VERIFICATION_URL
        );
    }

    /// interval 映射:字段**缺失** → 5(RFC 8628 缺省);显式值一律夹取
    /// 1–30(0→1、1→1、5→5、60→30)。expires_in 缺省 → 900。
    #[tokio::test]
    async fn begin_defaults_and_clamps_interval() {
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let cases: [(Option<u64>, u64); 5] = [
            (None, DEFAULT_INTERVAL_SECS),
            (Some(0), MIN_INTERVAL_SECS),
            (Some(1), MIN_INTERVAL_SECS),
            (Some(5), 5),
            (Some(60), MAX_INTERVAL_SECS),
        ];
        for (interval, expected) in cases {
            let server = MockServer::start().await;
            let mut body = serde_json::json!({
                "user_code": "A",
                "device_code": "d",
                "verification_uri_complete": "https://www.kimi.com/code/authorize_device"
            });
            if let Some(interval) = interval {
                body["interval"] = serde_json::json!(interval);
            }
            Mock::given(method("POST"))
                .and(path(kimi::KIMI_DEVICE_AUTHORIZATION_PATH))
                .respond_with(ResponseTemplate::new(200).set_body_json(body))
                .mount(&server)
                .await;
            let auth = begin_device_authorization(&test_config(&server), &test_meta())
                .await
                .unwrap();
            assert_eq!(auth.interval_secs, expected, "interval={interval:?}");
            assert_eq!(auth.expires_in_secs, DEFAULT_EXPIRES_IN_SECS);
        }
    }

    // ─── poll(单次) ─────────────────────────────────────────────────

    /// poll 请求形状:RFC 8628 device_code grant(form 三字段)+ 四个头;
    /// `authorization_pending` → `Pending`。
    #[tokio::test]
    async fn poll_sends_rfc8628_grant_and_maps_pending() {
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        with_kimi_headers(
            Mock::given(method("POST"))
                .and(path(kimi::KIMI_TOKEN_PATH))
                .and(body_string_contains(
                    "grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Adevice_code",
                )),
        )
        .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
            "error": "authorization_pending"
        })))
        .mount(&server)
        .await;

        let poll = poll_device_token(&test_config(&server), &test_meta(), "dev-code-secret")
            .await
            .expect("pending 是协议级结果");
        assert_eq!(poll, DevicePoll::Pending);

        let requests = server.received_requests().await.expect("有请求记录");
        assert_eq!(requests.len(), 1);
        assert_kimi_headers(&requests[0]);
        let pairs = form_pairs(&requests[0].body);
        assert!(pairs.contains(&("client_id".to_string(), kimi::KIMI_CLIENT_ID.to_string())));
        assert!(pairs.contains(&("device_code".to_string(), "dev-code-secret".to_string())));
        assert!(pairs.contains(&(
            "grant_type".to_string(),
            "urn:ietf:params:oauth:grant-type:device_code".to_string()
        )));
    }

    /// RFC 8628 错误码映射;未知错误码 → `oauth_poll_failed`(可重试类)。
    #[tokio::test]
    async fn poll_maps_rfc8628_error_codes() {
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        assert_eq!(
            poll_with_body(400, serde_json::json!({"error": "slow_down"}))
                .await
                .unwrap(),
            DevicePoll::SlowDown
        );
        assert_eq!(
            poll_with_body(400, serde_json::json!({"error": "access_denied"}))
                .await
                .unwrap(),
            DevicePoll::Denied
        );
        assert_eq!(
            poll_with_body(400, serde_json::json!({"error": "expired_token"}))
                .await
                .unwrap(),
            DevicePoll::Expired
        );
        assert_eq!(
            poll_with_body(400, serde_json::json!({"error": "invalid_grant"}))
                .await
                .unwrap_err(),
            OAUTH_POLL_FAILED
        );
    }

    /// 裁决序锁:body 错误码优先于 HTTP status(见 poll_device_token 内
    /// 注释的取舍)—— 429 + slow_down → 降频;5xx + authorization_pending
    /// → 继续轮询(而非当 5xx 重试)。
    #[tokio::test]
    async fn poll_body_error_takes_precedence_over_status() {
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        assert_eq!(
            poll_with_body(429, serde_json::json!({"error": "slow_down"}))
                .await
                .unwrap(),
            DevicePoll::SlowDown
        );
        assert_eq!(
            poll_with_body(503, serde_json::json!({"error": "authorization_pending"}))
                .await
                .unwrap(),
            DevicePoll::Pending
        );
    }

    /// poll 成功:token 包带本次设备身份,`expires_at` = now + expires_in。
    #[tokio::test]
    async fn poll_success_builds_bundle_with_device_id() {
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let before = chrono::Utc::now().timestamp();
        let poll = poll_with_body(200, success_body()).await.unwrap();
        let DevicePoll::Done(bundle) = poll else {
            panic!("应为 Done");
        };
        assert_eq!(bundle.access_token, "access-1");
        assert_eq!(bundle.refresh_token, "refresh-1");
        assert_eq!(bundle.device_id, DEVICE_ID, "device_id 写进包");
        assert!(
            bundle.expires_at >= before + 3600 && bundle.expires_at <= before + 3600 + 5,
            "expires_at 应为 epoch 秒 now + expires_in: {}",
            bundle.expires_at
        );
        assert!(bundle.validate().is_ok());
    }

    /// poll 2xx 缺 token(缺 refresh / 缺 access / expires_in=0)→ 固定
    /// `oauth_invalid_response`(终态)。
    #[tokio::test]
    async fn poll_invalid_success_shape_is_invalid_response() {
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        for body in [
            serde_json::json!({"access_token": "a"}),
            serde_json::json!({"refresh_token": "r"}),
            serde_json::json!({"access_token": "a", "refresh_token": "r", "expires_in": 0}),
        ] {
            assert_eq!(
                poll_with_body(200, body.clone()).await.unwrap_err(),
                OAUTH_INVALID_RESPONSE,
                "{body}"
            );
        }
        assert_eq!(
            poll_with_body(200, serde_json::json!({}))
                .await
                .unwrap_err(),
            OAUTH_INVALID_RESPONSE
        );
    }

    /// poll 5xx / 非 JSON 错误体 → `oauth_poll_failed`(可重试类),零回显。
    #[tokio::test]
    async fn poll_transport_class_errors_are_poll_failed() {
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(kimi::KIMI_TOKEN_PATH))
            .respond_with(ResponseTemplate::new(503).set_body_string("SECRET-BODY-MARKER"))
            .mount(&server)
            .await;
        let err = poll_device_token(&test_config(&server), &test_meta(), "dev")
            .await
            .expect_err("503 必须拒");
        assert_eq!(err, OAUTH_POLL_FAILED);
        assert!(!err.contains("SECRET-BODY-MARKER"), "零 body 回显");

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(kimi::KIMI_TOKEN_PATH))
            .respond_with(ResponseTemplate::new(200).set_body_string("not json"))
            .mount(&server)
            .await;
        assert_eq!(
            poll_device_token(&test_config(&server), &test_meta(), "dev")
                .await
                .expect_err("非 JSON 2xx 必须拒"),
            OAUTH_INVALID_RESPONSE
        );
    }

    // ─── run_device_poll(循环) ────────────────────────────────────────

    /// 401 / 403 / `invalid_client` 是**终态**:不空转到 deadline,
    /// 恰好 1 次请求、零 sleep。其余非 2xx(如 503)仍按可重试处理。
    #[tokio::test]
    async fn poll_client_rejection_is_terminal_not_poll_failed() {
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        for status in [401u16, 403] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path(kimi::KIMI_TOKEN_PATH))
                .respond_with(ResponseTemplate::new(status))
                .expect(1)
                .mount(&server)
                .await;
            let clock = FakeClock::new();
            let err = run_device_poll_with_clock(
                &clock,
                &test_config(&server),
                &test_meta(),
                "dev",
                5,
                Duration::from_secs(900),
            )
            .await
            .expect_err("鉴权拒绝必须是终态错误");
            assert_eq!(err, OAUTH_POLL_REJECTED, "HTTP {status}");
            assert!(clock.sleeps().is_empty(), "终态不得继续轮询");
            server.verify().await;
        }

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(kimi::KIMI_TOKEN_PATH))
            .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
                "error": "invalid_client"
            })))
            .expect(1)
            .mount(&server)
            .await;
        let clock = FakeClock::new();
        assert_eq!(
            run_device_poll_with_clock(
                &clock,
                &test_config(&server),
                &test_meta(),
                "dev",
                5,
                Duration::from_secs(900),
            )
            .await
            .expect_err("invalid_client 必须是终态"),
            OAUTH_POLL_REJECTED
        );
        assert!(clock.sleeps().is_empty());
        server.verify().await;
    }

    /// 远端可控的 `expires_in` 必须夹取:极大值不得溢出(debug 构建会
    /// panic、release 回绕成负数导致包被 validate 拒),`expires_at` 落在
    /// 30 天上限内。
    #[tokio::test]
    async fn poll_clamps_expires_in_to_a_safe_upper_bound() {
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(kimi::KIMI_TOKEN_PATH))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "access-1",
                "refresh_token": "refresh-1",
                "expires_in": u64::MAX,
            })))
            .mount(&server)
            .await;
        let before = chrono::Utc::now().timestamp();
        let DevicePoll::Done(bundle) =
            poll_device_token(&test_config(&server), &test_meta(), "dev")
                .await
                .expect("必须成功")
        else {
            panic!("必须 Done");
        };
        // 构包在异步响应后取整秒，跨秒时不能用请求前的时间作上界。
        let after = chrono::Utc::now().timestamp();
        let ttl = 30 * 24 * 3600;
        assert!(
            (before + ttl..=after + ttl).contains(&bundle.expires_at),
            "expires_at 应为构包时间加 30 天，实际为 {}，请求时间范围 {before}..={after}",
            bundle.expires_at
        );
        bundle.validate().expect("夹取后包必须有效");
    }

    /// 轮询序列:pending → slow_down(+5s)→ success;请求 3 次,
    /// sleep 依次 [1s, 6s](interval=1 起,虚拟时钟零真实等待)。
    #[tokio::test]
    async fn run_device_poll_pending_slow_down_then_success() {
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        // wiremock 匹配序:**同优先级按挂载顺序**(先挂先匹配),故按
        // 响应时序挂载 —— pending / slow_down 各只服务一次,success
        // 不限次数兜底。
        Mock::given(method("POST"))
            .and(path(kimi::KIMI_TOKEN_PATH))
            .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
                "error": "authorization_pending"
            })))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path(kimi::KIMI_TOKEN_PATH))
            .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
                "error": "slow_down"
            })))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path(kimi::KIMI_TOKEN_PATH))
            .respond_with(ResponseTemplate::new(200).set_body_json(success_body()))
            .mount(&server)
            .await;

        let clock = FakeClock::new();
        let poll = run_device_poll_with_clock(
            &clock,
            &test_config(&server),
            &test_meta(),
            "dev-code-secret",
            1,
            Duration::from_secs(3600),
        )
        .await
        .expect("序列应成功");
        assert!(matches!(poll, DevicePoll::Done(_)));
        assert_eq!(
            clock.sleeps(),
            vec![Duration::from_secs(1), Duration::from_secs(6)],
            "slow_down 后 interval +5"
        );
        assert_eq!(
            server.received_requests().await.expect("有请求记录").len(),
            3
        );
    }

    /// interval 夹取:slow_down 后 28 → 33 夹到 30;sleep [28s, 30s]。
    #[tokio::test]
    async fn run_device_poll_clamps_interval_and_slow_down_step() {
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        // 挂载序 = 匹配序(同优先级先挂先匹配):slow_down 一次,success 兜底。
        Mock::given(method("POST"))
            .and(path(kimi::KIMI_TOKEN_PATH))
            .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
                "error": "slow_down"
            })))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path(kimi::KIMI_TOKEN_PATH))
            .respond_with(ResponseTemplate::new(200).set_body_json(success_body()))
            .mount(&server)
            .await;

        let clock = FakeClock::new();
        let poll = run_device_poll_with_clock(
            &clock,
            &test_config(&server),
            &test_meta(),
            "dev",
            28,
            Duration::from_secs(3600),
        )
        .await
        .unwrap();
        assert!(matches!(poll, DevicePoll::Done(_)));
        // 首次响应就是 slow_down:等待发生在响应之后,用的已是
        // +5 后夹取的值(28 + 5 = 33 → 30)。
        assert_eq!(
            clock.sleeps(),
            vec![Duration::from_secs(30)],
            "33 必须夹到 30"
        );
    }

    /// 5xx 重试至 deadline:每次等 interval,到期返回最后错误(固定哨兵)。
    #[tokio::test]
    async fn run_device_poll_retries_5xx_until_deadline() {
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(kimi::KIMI_TOKEN_PATH))
            .respond_with(ResponseTemplate::new(500))
            .expect(5)
            .mount(&server)
            .await;

        let clock = FakeClock::new();
        let err = run_device_poll_with_clock(
            &clock,
            &test_config(&server),
            &test_meta(),
            "dev",
            1,
            Duration::from_secs(5),
        )
        .await
        .expect_err("deadline 到期应给最后错误");
        assert_eq!(err, OAUTH_POLL_FAILED);
        assert_eq!(clock.sleeps(), vec![Duration::from_secs(1); 5]);
        server.verify().await;
    }

    /// 一直 pending:deadline 到期 → `Ok(Expired)`;sleep 被剩余预算截断
    /// (interval 30 > deadline 3)。
    #[tokio::test]
    async fn run_device_poll_deadline_with_pending_is_expired() {
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(kimi::KIMI_TOKEN_PATH))
            .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
                "error": "authorization_pending"
            })))
            .expect(1)
            .mount(&server)
            .await;

        let clock = FakeClock::new();
        let poll = run_device_poll_with_clock(
            &clock,
            &test_config(&server),
            &test_meta(),
            "dev",
            30,
            Duration::from_secs(3),
        )
        .await
        .unwrap();
        assert_eq!(poll, DevicePoll::Expired);
        assert_eq!(clock.sleeps(), vec![Duration::from_secs(3)]);
        server.verify().await;
    }

    /// `access_denied` / `expired_token` 立即收敛:1 次请求、零 sleep。
    #[tokio::test]
    async fn run_device_poll_terminal_codes_stop_immediately() {
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        for (code, expected) in [
            ("access_denied", DevicePoll::Denied),
            ("expired_token", DevicePoll::Expired),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path(kimi::KIMI_TOKEN_PATH))
                .respond_with(
                    ResponseTemplate::new(400).set_body_json(serde_json::json!({"error": code})),
                )
                .expect(1)
                .mount(&server)
                .await;

            let clock = FakeClock::new();
            let poll = run_device_poll_with_clock(
                &clock,
                &test_config(&server),
                &test_meta(),
                "dev",
                5,
                Duration::from_secs(3600),
            )
            .await
            .unwrap();
            assert_eq!(poll, expected);
            assert!(clock.sleeps().is_empty(), "终态不等待");
            server.verify().await;
        }
    }

    /// 2xx 形状非法是终态:不空转到 deadline(恰好 1 次请求、零 sleep)。
    #[tokio::test]
    async fn run_device_poll_invalid_response_does_not_retry() {
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(kimi::KIMI_TOKEN_PATH))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .expect(1)
            .mount(&server)
            .await;

        let clock = FakeClock::new();
        let err = run_device_poll_with_clock(
            &clock,
            &test_config(&server),
            &test_meta(),
            "dev",
            1,
            Duration::from_secs(3600),
        )
        .await
        .expect_err("形状非法必须立即拒");
        assert_eq!(err, OAUTH_INVALID_RESPONSE);
        assert!(clock.sleeps().is_empty());
        server.verify().await;
    }

    // ─── refresh ─────────────────────────────────────────────────────

    /// refresh 请求形状 + 成功轮换:必须拿到新 access + 新 refresh
    /// (绝不复用旧 refresh),`expires_at` = now + expires_in。
    #[tokio::test]
    async fn refresh_rotates_tokens_with_refresh_grant() {
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        with_kimi_headers(
            Mock::given(method("POST"))
                .and(path(kimi::KIMI_TOKEN_PATH))
                .and(body_string_contains("grant_type=refresh_token"))
                .and(body_string_contains("refresh_token=old-refresh")),
        )
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "access_token": "new-access",
            "refresh_token": "new-refresh",
            "expires_in": 3600
        })))
        .expect(1)
        .mount(&server)
        .await;

        let before = chrono::Utc::now().timestamp();
        let bundle = refresh_oauth_token(
            &test_config(&server),
            &test_meta(),
            "old-refresh",
            ProxyScope::Models,
        )
        .await
        .expect("refresh 应成功");
        assert_eq!(bundle.access_token, "new-access");
        assert_eq!(bundle.refresh_token, "new-refresh", "必须是新 refresh");
        assert_ne!(bundle.refresh_token, "old-refresh");
        assert_eq!(bundle.device_id, DEVICE_ID, "device_id 沿用不轮换");
        assert!(bundle.expires_at >= before + 3600 && bundle.expires_at <= before + 3600 + 5);
        assert!(bundle.validate().is_ok());
        server.verify().await;

        let requests = server.received_requests().await.expect("有请求记录");
        assert_kimi_headers(&requests[0]);
        let pairs = form_pairs(&requests[0].body);
        assert!(pairs.contains(&("client_id".to_string(), kimi::KIMI_CLIENT_ID.to_string())));
        assert!(pairs.contains(&("grant_type".to_string(), "refresh_token".to_string())));
        assert!(pairs.contains(&("refresh_token".to_string(), "old-refresh".to_string())));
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
            let config = config_with_endpoints(
                "http://target.test/api/oauth/device_authorization",
                &format!(
                    "http://target.test:{}{}",
                    target.addr.port(),
                    kimi::KIMI_TOKEN_PATH
                ),
            );

            let err = refresh_with_clock(
                &FakeClock::new(),
                &config,
                &test_meta(),
                "old-refresh",
                proxied_scope,
            )
            .await
            .expect_err("录制 target 的非 JSON 响应应按协议错误返回");
            assert_eq!(err, OAUTH_INVALID_RESPONSE);
            assert!(proxy.request().starts_with("POST http://target.test:"));
            assert!(target.request().starts_with("POST http://target.test:"));
            let proxy_hits = proxy.hits.load(std::sync::atomic::Ordering::SeqCst);
            let target_hits = target.hits.load(std::sync::atomic::Ordering::SeqCst);

            let err = refresh_with_clock(
                &FakeClock::new(),
                &config,
                &test_meta(),
                "old-refresh",
                direct_scope,
            )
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

    /// 401 / 403 = 凭据被拒,不重试(恰好 1 次请求)。
    #[tokio::test]
    async fn refresh_rejected_credentials_do_not_retry() {
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        for status in [401u16, 403] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path(kimi::KIMI_TOKEN_PATH))
                .respond_with(ResponseTemplate::new(status))
                .expect(1)
                .mount(&server)
                .await;

            let clock = FakeClock::new();
            let err = refresh_with_clock(
                &clock,
                &test_config(&server),
                &test_meta(),
                "old-refresh",
                ProxyScope::Models,
            )
            .await
            .expect_err("凭据被拒必须报错");
            assert_eq!(err, OAUTH_REFRESH_REJECTED, "HTTP {status}");
            assert!(clock.sleeps().is_empty(), "拒绝不重试");
            server.verify().await;
        }
    }

    /// 2xx 缺新 refresh token:绝不复用旧 token 假装成功(1 次请求、
    /// 零 sleep、错误零 token 片段)。
    #[tokio::test]
    async fn refresh_missing_new_tokens_is_invalid_response() {
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        for body in [
            serde_json::json!({"access_token": "new-access", "expires_in": 3600}),
            serde_json::json!({"refresh_token": "new-refresh", "expires_in": 3600}),
            serde_json::json!({"access_token": "new-access", "refresh_token": "new-refresh"}),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path(kimi::KIMI_TOKEN_PATH))
                .respond_with(ResponseTemplate::new(200).set_body_json(body.clone()))
                .expect(1)
                .mount(&server)
                .await;

            let clock = FakeClock::new();
            let err = refresh_with_clock(
                &clock,
                &test_config(&server),
                &test_meta(),
                "old-refresh",
                ProxyScope::Models,
            )
            .await
            .expect_err("缺 token 必须拒");
            assert_eq!(err, OAUTH_INVALID_RESPONSE, "{body}");
            for secret in ["old-refresh", "new-access", "new-refresh"] {
                assert!(!err.contains(secret), "错误不得含凭据片段: {err}");
            }
            assert!(clock.sleeps().is_empty(), "形状非法不重试");
            server.verify().await;
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn task9_kimi_refresh_rechecks_authority_after_backoff() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        struct RetiringClock(Arc<AtomicBool>);
        impl PollClock for RetiringClock {
            fn now(&self) -> Instant {
                Instant::now()
            }
            fn sleep<'a>(&'a self, _: Duration) -> BoxFuture<'a, ()> {
                self.0.store(false, Ordering::SeqCst);
                Box::pin(async {})
            }
        }

        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let fixture = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(kimi::KIMI_TOKEN_PATH))
            .respond_with(ResponseTemplate::new(429))
            .up_to_n_times(1)
            .mount(&fixture)
            .await;
        Mock::given(method("POST"))
            .and(path(kimi::KIMI_TOKEN_PATH))
            .respond_with(ResponseTemplate::new(200).set_body_json(success_body()))
            .mount(&fixture)
            .await;
        let live = Arc::new(AtomicBool::new(true));
        let clock = RetiringClock(live.clone());
        let authority: crate::net::proxy::SendGate = Arc::new(move |send| {
            if !live.load(Ordering::SeqCst) {
                return false;
            }
            send();
            true
        });
        let result = refresh_with_clock_and_authority(
            &clock,
            &test_config(&fixture),
            &test_meta(),
            "fixture-refresh",
            ProxyScope::Gateway,
            Some(&authority),
        )
        .await;
        assert_eq!(fixture.received_requests().await.unwrap().len(), 1);
        assert_eq!(result.unwrap_err(), OAUTH_REFRESH_FAILED);
    }

    /// 429 / 5xx 有界退避重试:429 → 200(等 1s);持续 500 → 3 次尝试
    /// 后放弃(sleep 1s / 2s)。
    #[tokio::test]
    async fn refresh_retries_with_bounded_backoff() {
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        // 挂载序 = 匹配序:429 一次,success 兜底。
        Mock::given(method("POST"))
            .and(path(kimi::KIMI_TOKEN_PATH))
            .respond_with(ResponseTemplate::new(429))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path(kimi::KIMI_TOKEN_PATH))
            .respond_with(ResponseTemplate::new(200).set_body_json(success_body()))
            .mount(&server)
            .await;

        let clock = FakeClock::new();
        let bundle = refresh_with_clock(
            &clock,
            &test_config(&server),
            &test_meta(),
            "old-refresh",
            ProxyScope::Models,
        )
        .await
        .expect("429 后重试应成功");
        assert_eq!(bundle.access_token, "access-1");
        assert_eq!(clock.sleeps(), vec![Duration::from_secs(1)], "2^0 退避");
        assert_eq!(
            server.received_requests().await.expect("有请求记录").len(),
            2
        );

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(kimi::KIMI_TOKEN_PATH))
            .respond_with(ResponseTemplate::new(503))
            .expect(3)
            .mount(&server)
            .await;

        let clock = FakeClock::new();
        let err = refresh_with_clock(
            &clock,
            &test_config(&server),
            &test_meta(),
            "old-refresh",
            ProxyScope::Models,
        )
        .await
        .expect_err("重试耗尽必须报错");
        assert_eq!(err, OAUTH_REFRESH_FAILED);
        assert_eq!(
            clock.sleeps(),
            vec![Duration::from_secs(1), Duration::from_secs(2)],
            "3 次尝试 = 2 次退避(1s / 2s)"
        );
        server.verify().await;
    }

    /// 其余非 2xx(请求本身非法,如 400)不重试;错误零 body 回显。
    #[tokio::test]
    async fn refresh_fatal_status_does_not_retry() {
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(kimi::KIMI_TOKEN_PATH))
            .respond_with(ResponseTemplate::new(400).set_body_string("SECRET-BODY-MARKER"))
            .expect(1)
            .mount(&server)
            .await;

        let clock = FakeClock::new();
        let err = refresh_with_clock(
            &clock,
            &test_config(&server),
            &test_meta(),
            "old-refresh",
            ProxyScope::Models,
        )
        .await
        .expect_err("400 必须拒");
        assert_eq!(err, OAUTH_REFRESH_FAILED);
        assert!(!err.contains("SECRET-BODY-MARKER"), "零 body 回显");
        assert!(clock.sleeps().is_empty());
        server.verify().await;
    }

    /// RFC 6749 §5.2 的永久失效码(端点回 400 + `invalid_grant` 等)必须
    /// 与瞬时失败分开:1 次请求、零重试,出口是专用哨兵 —— 调用方据此
    /// 置 expired。body 原文绝不回显。
    #[tokio::test]
    async fn refresh_invalid_grant_is_permanent_and_distinct() {
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        for code in ["invalid_grant", "invalid_client", "unauthorized_client"] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path(kimi::KIMI_TOKEN_PATH))
                .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
                    "error": code
                })))
                .expect(1)
                .mount(&server)
                .await;
            let clock = FakeClock::new();
            let err = refresh_with_clock(
                &clock,
                &test_config(&server),
                &test_meta(),
                "old-refresh",
                ProxyScope::Models,
            )
            .await
            .expect_err("永久失效必须报错");
            assert_eq!(err, OAUTH_REFRESH_INVALID_GRANT, "{code}");
            assert!(clock.sleeps().is_empty(), "永久失效不重试");
            server.verify().await;
        }
    }

    // ─── 隐私 / 边界 / 契约 ───────────────────────────────────────────

    /// Debug redacted:device_code / user_code 与 token 本体绝不进任何
    /// `{:?}` 输出(brief 口径:三者皆不落日志)。verification_url 按
    /// **生产形态**取值(query 内嵌 user_code)—— Debug 必须剥 query,
    /// 否则等于绕过 user_code redaction;剥完的 URL 保留可读。
    #[test]
    fn debug_outputs_redact_credentials() {
        let auth = DeviceAuthorization {
            user_code: "ABCD-1234".to_string(),
            device_code: "DEV-CODE-SECRET".to_string(),
            verification_url: "https://www.kimi.com/code/authorize_device?user_code=ABCD-1234"
                .to_string(),
            expires_in_secs: 600,
            interval_secs: 5,
        };
        let dbg = format!("{auth:?}");
        assert!(
            !dbg.contains("DEV-CODE-SECRET"),
            "device_code 必须 redacted"
        );
        assert!(!dbg.contains("ABCD-1234"), "user_code 必须 redacted");
        assert!(!dbg.contains("user_code="), "query 串必须剥掉(防绕过)");
        assert!(dbg.contains("<redacted>"));
        assert!(
            dbg.contains("https://www.kimi.com/code/authorize_device"),
            "剥 query 后的 URL 保留可读"
        );
        assert!(dbg.contains("600") && dbg.contains("5"));

        let poll = DevicePoll::Done(OAuthTokenBundle {
            access_token: "ACCESS-SECRET".to_string(),
            refresh_token: "REFRESH-SECRET".to_string(),
            expires_at: 1,
            device_id: "dev".to_string(),
            account_id: None,
        });
        let dbg = format!("{poll:?}");
        assert!(!dbg.contains("ACCESS-SECRET"));
        assert!(!dbg.contains("REFRESH-SECRET"));
    }

    /// Debug 用的 URL 剥壳:query / fragment 一律剥掉(生产形态 query
    /// 内嵌 user_code);非法 URL 回 `<invalid>`(绝不回显原文)。
    #[test]
    fn debug_url_strips_query_and_fragment() {
        assert_eq!(
            redacted_verification_url(
                "https://www.kimi.com/code/authorize_device?user_code=ABCD-1234"
            ),
            "https://www.kimi.com/code/authorize_device"
        );
        assert_eq!(
            redacted_verification_url("https://www.kimi.com/code/authorize_device"),
            "https://www.kimi.com/code/authorize_device"
        );
        assert_eq!(
            redacted_verification_url("https://www.kimi.com/d#frag"),
            "https://www.kimi.com/d"
        );
        assert_eq!(redacted_verification_url("not a url"), "<invalid>");
    }

    /// interval 夹取边界(0/1/30/60 → 1/1/30/30)。
    #[test]
    fn clamp_interval_bounds() {
        assert_eq!(clamp_interval(0), 1);
        assert_eq!(clamp_interval(1), 1);
        assert_eq!(clamp_interval(5), 5);
        assert_eq!(clamp_interval(30), 30);
        assert_eq!(clamp_interval(60), 30);
    }

    /// 八个固定错误哨兵的字面值 + 轮询总 deadline 常量:Task 3 的 DTO
    /// 错误映射按字符串消费(denied / expired 两个哨兵在本层只作映射
    /// 锚,循环以 `DevicePoll::Denied/Expired` 收敛),改名即破 wire 契约。
    #[test]
    fn error_sentinels_and_deadline_are_stable() {
        assert_eq!(OAUTH_BEGIN_FAILED, "oauth_begin_failed");
        assert_eq!(OAUTH_POLL_FAILED, "oauth_poll_failed");
        assert_eq!(OAUTH_POLL_DENIED, "oauth_poll_denied");
        assert_eq!(OAUTH_POLL_EXPIRED, "oauth_poll_expired");
        assert_eq!(OAUTH_REFRESH_REJECTED, "oauth_refresh_rejected");
        assert_eq!(OAUTH_REFRESH_FAILED, "oauth_refresh_failed");
        assert_eq!(
            OAUTH_INVALID_VERIFICATION_URL,
            "oauth_invalid_verification_url"
        );
        assert_eq!(OAUTH_INVALID_RESPONSE, "oauth_invalid_response");
        assert_eq!(POLL_DEADLINE, Duration::from_secs(15 * 60));
    }

    /// 传输层失败(连接不可达)与 5xx 同属可重试类:按 interval 重试
    /// 至 deadline 返回最后错误(固定哨兵)。
    #[tokio::test]
    async fn run_device_poll_retries_transport_errors_until_deadline() {
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let config = config_with_endpoints(UNREACHABLE_DEVICE_AUTH_URL, UNREACHABLE_TOKEN_URL);
        let clock = FakeClock::new();
        let err = run_device_poll_with_clock(
            &clock,
            &config,
            &test_meta(),
            "dev",
            1,
            Duration::from_secs(5),
        )
        .await
        .expect_err("连接不可达应给最后错误");
        assert_eq!(err, OAUTH_POLL_FAILED);
        assert_eq!(clock.sleeps(), vec![Duration::from_secs(1); 5]);
    }

    /// refresh 传输层失败(连接不可达)与 429 / 5xx 同属可重试类:
    /// 3 次尝试后放弃(退避 1s / 2s)。
    #[tokio::test]
    async fn refresh_retries_transport_errors_with_bounded_backoff() {
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let config = config_with_endpoints(UNREACHABLE_DEVICE_AUTH_URL, UNREACHABLE_TOKEN_URL);
        let clock = FakeClock::new();
        let err = refresh_with_clock(
            &clock,
            &config,
            &test_meta(),
            "old-refresh",
            ProxyScope::Models,
        )
        .await
        .expect_err("重试耗尽必须报错");
        assert_eq!(err, OAUTH_REFRESH_FAILED);
        assert_eq!(
            clock.sleeps(),
            vec![Duration::from_secs(1), Duration::from_secs(2)]
        );
    }

    /// 有界读取 / 非 UTF-8 响应体:归类传输失败(与网络错误同路),
    /// refresh 侧 3 次尝试后 `oauth_refresh_failed`;错误恒为固定哨兵,
    /// 零 body 回显(FakeClock 零真实等待)。
    #[tokio::test]
    async fn oversized_and_non_utf8_bodies_are_transport_failures() {
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let mut oversized = vec![b'x'; MAX_RESPONSE_BYTES + 1];
        oversized[..18].copy_from_slice(b"SECRET-BODY-MARKER");
        for (name, body) in [
            ("超限", oversized),
            ("非 UTF-8", vec![0xFF, 0xFE, 0x00, 0xFD]),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path(kimi::KIMI_TOKEN_PATH))
                .respond_with(ResponseTemplate::new(200).set_body_bytes(body))
                .expect(3)
                .mount(&server)
                .await;

            let clock = FakeClock::new();
            let err = refresh_with_clock(
                &clock,
                &test_config(&server),
                &test_meta(),
                "old-refresh",
                ProxyScope::Models,
            )
            .await
            .expect_err("传输失败必须报错");
            assert_eq!(err, OAUTH_REFRESH_FAILED, "{name}");
            assert!(!err.contains("SECRET-BODY-MARKER"), "{name}:零 body 回显");
            assert_eq!(
                clock.sleeps(),
                vec![Duration::from_secs(1), Duration::from_secs(2)],
                "{name}"
            );
            server.verify().await;
        }
    }

    /// 端点缺失 / 空白 fail-closed:固定哨兵、零网络、不重试(三个入口)。
    #[tokio::test]
    async fn missing_endpoints_fail_closed_without_network() {
        let server = MockServer::start().await;

        let mut config = test_config(&server);
        config.device_authorization_endpoint = None;
        assert_eq!(
            begin_device_authorization(&config, &test_meta())
                .await
                .expect_err("缺设备授权端点必须拒"),
            OAUTH_BEGIN_FAILED
        );

        let mut config = test_config(&server);
        config.token_endpoint = Some(String::new());
        assert_eq!(
            poll_device_token(&config, &test_meta(), "dev")
                .await
                .expect_err("空 token 端点必须拒"),
            OAUTH_POLL_FAILED
        );

        let mut config = test_config(&server);
        config.token_endpoint = Some("   ".to_string());
        let clock = FakeClock::new();
        assert_eq!(
            refresh_with_clock(
                &clock,
                &config,
                &test_meta(),
                "old-refresh",
                ProxyScope::Models,
            )
            .await
            .expect_err("空白 token 端点必须拒"),
            OAUTH_REFRESH_FAILED
        );
        assert!(clock.sleeps().is_empty(), "缺端点不重试");

        assert!(
            server
                .received_requests()
                .await
                .expect("有请求记录")
                .is_empty(),
            "缺端点零网络"
        );
    }

    /// 302 绝不跟随(表单带 device_code / refresh_token,跟去第三方 host
    /// 即泄露):非 2xx → `oauth_begin_failed`,Location 不再发第二跳。
    #[tokio::test]
    async fn begin_does_not_follow_redirects() {
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(kimi::KIMI_DEVICE_AUTHORIZATION_PATH))
            .respond_with(ResponseTemplate::new(302).insert_header("location", "/elsewhere"))
            .mount(&server)
            .await;

        assert_eq!(
            begin_device_authorization(&test_config(&server), &test_meta())
                .await
                .expect_err("302 必须拒"),
            OAUTH_BEGIN_FAILED
        );
        let requests = server.received_requests().await.expect("有请求记录");
        assert_eq!(requests.len(), 1, "禁 redirect:不得跟随 Location 再发请求");
    }

    /// 公开入口 `run_device_poll`(SystemClock)委托正确:首个响应即
    /// 终态时不等待、直接收敛(无真实 sleep)。
    #[tokio::test]
    async fn run_device_poll_public_entry_delegates() {
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(kimi::KIMI_TOKEN_PATH))
            .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
                "error": "access_denied"
            })))
            .expect(1)
            .mount(&server)
            .await;

        let poll = run_device_poll(&test_config(&server), &test_meta(), "dev", 5, POLL_DEADLINE)
            .await
            .expect("access_denied 是协议级结果");
        assert_eq!(poll, DevicePoll::Denied);
        server.verify().await;
    }
}
