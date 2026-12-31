//! 浏览器 Authorization Code + PKCE 原语(2026-10-27;供应商无关)。
//!
//! 与 [`super::device_code`](RFC 8628)的分工:device flow 由**服务端**把
//! 用户码交给用户,浏览器 flow 由**用户自己的浏览器**带 authorization
//! code 回调本机 loopback 端口 —— 本模块负责 loopback 监听、PKCE 生成与
//! callback 解析;供应商专属事实(client_id / scope / 额外参数 / token
//! 交换 / JWT 解析)在 [`super::openai`]。
//!
//! 隐私口径(硬约束,与 device flow 同款):
//!   - `state` / `code_verifier` / authorization code **绝不**进错误消息与
//!     Debug 输出;所有错误都是固定 sentinel(零响应体 / query 回显);
//!   - callback 的 query **不记日志**、**不反射** `error_description`
//!     (上游可借此注入钓鱼文案)—— 固定 HTML 回包;
//!   - loopback 只绑 `127.0.0.1`,端口只用官方登记的 1455 → 1457。
//!
//! 流程口径(2026-10-27 终审修复;2026-10-28 复审补强):callback 等待是
//! **循环**而非「accept 一次」—— 只接受 `GET /auth/callback`,其余路径固定
//! 404 后继续等(favicon / 端口探测 / 错误路径不得抢掉真回调);**state 先
//! 校验**,拒绝与缺 code 都不得绕过 state 闸;总等待上限仍是 15 分钟。
//! 2026-10-28 起:失配**有界容忍**(`MAX_STATE_MISMATCHES` —— 本机任意进程
//! 都能往 loopback 端口发请求,一击终止登录等于给它一个拒绝服务开关);
//! 响应页只在 state 通过且拿到 code 时回 200 成功页,失配 / 拒绝 / 缺 code
//! 一律固定失败页 + 非 200,且零回显。
//!
//! 时间口径:callback 最长等待 15 分钟(与 device flow 的 `POLL_DEADLINE`
//! 同值);等待期间任务被 abort(用户取消)即整体丢弃 —— listener 随 future
//! drop 关闭,不留后台监听。

use std::time::Duration;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use sha2::{Digest, Sha256};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use tokio::net::TcpListener;

use super::types::OAuthConfig;

// ─── 固定错误哨兵(零 query / body 回显) ──────────────────────────────

/// begin 失败(端点缺失 / client_id 为空 / 端口全占)。
pub const OAUTH_BROWSER_BEGIN_FAILED: &str = "oauth_browser_begin_failed";
/// callback 的 `state` 与本次会话不符 —— **绝不**发起 token 交换
/// (防 CSRF / 混淆攻击把别的会话的 code 换成本账号的 token)。
pub const OAUTH_BROWSER_STATE_MISMATCH: &str = "oauth_browser_state_mismatch";
/// 用户在授权页拒绝 / 授权服务器报错(callback 带 `error` 参数;**必须
/// 先过 state 校验** —— 拒绝不得绕过 state 闸)。
pub const OAUTH_BROWSER_DENIED: &str = "oauth_browser_denied";
/// callback 到了但没有 `code` 参数(且不是拒绝)。
pub const OAUTH_BROWSER_NO_CODE: &str = "oauth_browser_no_code";
/// 等待 callback 超时(15 分钟 deadline 到期)。
pub const OAUTH_BROWSER_TIMEOUT: &str = "oauth_browser_timeout";
/// callback 传输层失败(连接中断 / 请求行非法 / 超出有界长度)。
pub const OAUTH_BROWSER_CALLBACK_FAILED: &str = "oauth_browser_callback_failed";

// ─── 协议常量 ─────────────────────────────────────────────────────────

/// Codex 官方登记的 loopback 端口(按序尝试;1455 被占才退到 1457)。
pub const LOOPBACK_PORTS: [u16; 2] = [1455, 1457];
/// loopback 回调路径(Codex 官方形态)。
pub const LOOPBACK_CALLBACK_PATH: &str = "/auth/callback";
/// callback 最长等待时长(15 分钟;与 device flow 的 `POLL_DEADLINE` 同值)。
pub const CALLBACK_DEADLINE: Duration = Duration::from_secs(15 * 60);
/// 每条连接独立处理的**并发上限**(2026-10-28 第十一轮 review M1):洪水
/// 连接不无限 spawn,新连接排队等许可(仍受 [`CALLBACK_DEADLINE`] 约束)。
const MAX_INFLIGHT_CONNECTIONS: usize = 16;
/// 结论 channel 的容量(结论都是「该交卷了」的小对象;有界防洪水堆积)。
const CALLBACK_QUEUE_CAP: usize = 32;

/// 单个 callback 请求的有界读取上限(字节)。8 KiB 足够放下带 query 的
/// 请求行 + 少量头;超限即 fail-closed。
const MAX_CALLBACK_REQUEST_BYTES: usize = 8 * 1024;
/// 单个请求行的读取超时(秒)。真实浏览器立刻发请求行;超时的连接按
/// 「坏连接」处理(继续等真正的回调),防一个挂着的连接把整个流程拖死。
const REQUEST_READ_TIMEOUT: Duration = Duration::from_secs(10);
/// `state` 失配的**有界容忍次数**(2026-10-28 复审):loopback 端口对本机
/// 任意进程开放,一次失配就终止登录等于给本机任何程序一个「一击打死正在
/// 进行的登录」的开关(拒绝服务)。失配回固定失败页后继续等真回调,累计
/// 失配达到本上限才 fail-closed —— 真浏览器流程的失配恒为 0,5 次足以
/// 覆盖「遗留标签页 / 旧会话回调」这类正常噪声。
pub const MAX_STATE_MISMATCHES: usize = 5;
/// 合法 callback 的响应状态。
const HTTP_STATUS_OK: u16 = 200;
/// 失败 callback(state 失配 / 用户拒绝 / 缺 code)的响应状态。
const HTTP_STATUS_BAD_REQUEST: u16 = 400;
/// 非法路径(探测 / favicon / 错误路径)的响应状态。
const HTTP_STATUS_NOT_FOUND: u16 = 404;

/// 固定**成功**回调页 HTML(不含任何 query / code 回显)。
const CALLBACK_OK_HTML: &str = "<!doctype html><html><head><meta charset=\"utf-8\"><title>kaya</title></head><body><p> kaya 授权完成,可以关闭本页面。</p></body></html>";
/// 固定**失败**回调页 HTML(零回显:不反射 state / code / error_description)。
/// 只在 `state` 校验**通过**后才代表「用户拒绝」;失配也用它(文案不区分,
/// 免得给本机探测者一个判断 state 是否命中的信号)。
const CALLBACK_FAIL_HTML: &str = "<!doctype html><html><head><meta charset=\"utf-8\"><title>kaya</title></head><body><p> kaya 授权未完成,可以关闭本页面并在应用内重试。</p></body></html>";

// ─── PKCE / state 生成 ───────────────────────────────────────────────

/// PKCE 对(verifier + S256 challenge)。
///
/// RFC 7636:verifier 是 43–128 字符的高熵串;challenge =
/// `BASE64URL(SHA256(ASCII(verifier)))`(无 padding)。
#[derive(Clone, PartialEq, Eq)]
pub struct PkcePair {
    /// code_verifier(敏感:绝不进日志 / Debug / wire)。
    pub verifier: String,
    /// code_challenge(公开:进授权 URL)。
    pub challenge: String,
}

impl std::fmt::Debug for PkcePair {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PkcePair")
            .field("verifier", &"<redacted>")
            .field("challenge", &self.challenge)
            .finish()
    }
}

/// 生成 PKCE 对(verifier 32 随机字节 → base64url 无 padding,43 字符)。
pub fn generate_pkce() -> PkcePair {
    let verifier = random_base64url(32);
    PkcePair {
        challenge: s256_challenge(&verifier),
        verifier,
    }
}

/// `BASE64URL(SHA256(verifier))`(RFC 7636 §4.2)。
pub fn s256_challenge(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(digest)
}

/// 随机 state(32 字节 → base64url 无 padding)。
///
/// state 是 CSRF 闸:callback 必须逐字匹配,失配一律不发 token 请求。
pub fn generate_state() -> String {
    random_base64url(32)
}

/// 随机字节 → base64url(无 padding)。
///
/// 随机源 = `uuid` v4(getrandom;`uuid` 已是既有依赖 —— **不新增 rand
/// 依赖**)。uuid v4 每 16 字节给 ~122 bit 随机(版本 / variant 位固定),
/// 拼够所需长度后 base64url 编码;32 字节 → 43 字符,落在 RFC 7636 的
/// 43–128 区间。
fn random_base64url(len: usize) -> String {
    let mut buf = Vec::with_capacity(len + 16);
    while buf.len() < len {
        buf.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
    }
    buf.truncate(len);
    URL_SAFE_NO_PAD.encode(buf)
}

// ─── 浏览器会话 ───────────────────────────────────────────────────────

/// 已建立的本机 loopback 会话:授权 URL + 待用的 state / verifier +
/// 已绑定的 listener。
///
/// `authorization_url` 交给系统浏览器打开;`await_code` 等回调。
/// Debug 手写 redacted(state / verifier 敏感;**授权 URL 只留
/// `scheme://host/path`** —— 它的 query 里带 state 与 code_challenge,
/// 见 [`debug_safe_url`])。
pub struct BrowserLoopback {
    authorization_url: String,
    state: String,
    verifier: String,
    redirect_uri: String,
    listener: TcpListener,
}

/// Debug 用的**去敏** URL:`scheme://host[:port]/path`(丢弃 query /
/// fragment / userinfo)。授权 URL 的 query 含 `state` 与 `code_challenge`
/// —— 两者都是本次登录的凭据材料(state 是 CSRF 闸,命中即可完成回调),
/// 任何 `{:?}` 输出都不得包含。解析失败一律 `<redacted>`(绝不原样输出)。
///
/// `pub` 供壳层复用(2026-10-28 第八轮 review:browser flow 的 Pending
/// entry 把授权 URL 存进 `verification_url`,其 Debug 同样要过这道)。
/// **只用于 Debug / 日志面** —— wire 与内存里的真实 URL 不变。
pub fn debug_safe_url(url: &str) -> String {
    let Ok(parsed) = url::Url::parse(url) else {
        return "<redacted>".to_string();
    };
    let mut out = String::from(parsed.scheme());
    out.push_str("://");
    if let Some(host) = parsed.host_str() {
        out.push_str(host);
    }
    if let Some(port) = parsed.port() {
        out.push(':');
        out.push_str(&port.to_string());
    }
    out.push_str(parsed.path());
    out
}

impl std::fmt::Debug for BrowserLoopback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BrowserLoopback")
            .field(
                "authorization_url",
                &debug_safe_url(&self.authorization_url),
            )
            .field("state", &"<redacted>")
            .field("verifier", &"<redacted>")
            // redirect_uri 本身无 query(loopback 固定路径),同样过一道去敏
            // —— 零信息损失(端口 / 路径保留),但结构上不可能带出 query。
            .field("redirect_uri", &debug_safe_url(&self.redirect_uri))
            .finish()
    }
}

impl BrowserLoopback {
    /// 上屏授权 URL(交给系统浏览器)。
    pub fn authorization_url(&self) -> &str {
        &self.authorization_url
    }

    /// 本次会话的 redirect_uri(换 token 时必须原样回传)。
    pub fn redirect_uri(&self) -> &str {
        &self.redirect_uri
    }

    /// 本次会话的 code_verifier(换 token 时用;敏感)。
    pub fn verifier(&self) -> &str {
        &self.verifier
    }

    /// 等回调并校验 state;成功返回 authorization code。
    ///
    /// **循环语义(2026-10-27)**:在总 [`CALLBACK_DEADLINE`] 内**反复**
    /// accept —— 此前任意第一连接就结束整个流程,于是 favicon / 探测请求 /
    /// 错误路径会把真正的回调抢掉(登录必然失败)。现在:
    ///   - 只接受 `GET /auth/callback`;其余路径固定 404 回包后**继续等**;
    ///   - **state 先校验**:拒绝(`error=…`)与缺 `code` 都**不得**绕过
    ///     state 闸(别的会话的回调不得打断本次会话);
    ///   - 合法 callback(路径 + method + state 命中)才取 `code`。
    ///
    /// 响应页口径(2026-10-28 复审):**只有 state 通过且拿到 code 才回
    /// 200 成功页**;失配 / 拒绝 / 缺 code 一律回固定失败页 + **非 200**,
    /// 且零回显(state / code / error_description 都不进页面)。
    ///
    /// 失配容忍(2026-10-28 复审,[`MAX_STATE_MISMATCHES`]):loopback 端口
    /// 对本机任意进程开放,「一次失配即终止」等于给本机任何程序一个
    /// **一击打死正在进行的登录**的开关。少量失配(遗留标签页 / 旧会话
    /// 回调 / 本机探测)回失败页后**继续等**,累计失配达到上限才 fail-closed。
    ///
    /// 失败一律固定 sentinel:
    /// - state 失配(超过容忍上限)→ [`OAUTH_BROWSER_STATE_MISMATCH`],
    ///   **零 token 交换**;
    /// - 用户拒绝 → [`OAUTH_BROWSER_DENIED`];
    /// - 无 code → [`OAUTH_BROWSER_NO_CODE`];
    /// - 超时 → [`OAUTH_BROWSER_TIMEOUT`];
    /// - 传输层失败 → [`OAUTH_BROWSER_CALLBACK_FAILED`]。
    pub async fn await_code(self) -> Result<String, String> {
        // 2026-10-28(第十一轮 review M1):**并发处理连接** —— 每条连接
        // 独立 spawn(`REQUEST_READ_TIMEOUT` 只约束它自己),等待侧继续
        // accept / 等结论。此前串行 accept + 每连接 10s 读取:一条静默连接
        // (连上不发字节)就能把真回调挡在它后面,攻击者反复连接即可把登录
        // 拖到 15 分钟 deadline。
        //
        // 结论经**有界 channel** 回到等待侧(成功 / 拒绝 / 缺 code / state
        // 失配);无关连接(非 GET、非回调路径、传输失败)不回消息,只回固定
        // 状态码。并发连接数由 [`MAX_INFLIGHT_CONNECTIONS`] 许可封顶 —— 洪水
        // 下新连接排队等许可(仍受 15min deadline 约束),不无限 spawn。
        //
        // 取消 / drop 安全:`await_code` 的 future 被 drop 时等待侧与 listener
        // 一起消失,已在飞的连接任务读到 EOF / 超时后自然结束(send 失败被
        // 忽略),不留后台监听。
        let Self {
            state, listener, ..
        } = self;
        let deadline = tokio::time::Instant::now() + CALLBACK_DEADLINE;
        let (tx, mut rx) = tokio::sync::mpsc::channel::<CallbackOutcome>(CALLBACK_QUEUE_CAP);
        let slots = Arc::new(tokio::sync::Semaphore::new(MAX_INFLIGHT_CONNECTIONS));
        let expected_state = Arc::new(state);
        let mut mismatches = 0usize;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(OAUTH_BROWSER_TIMEOUT.to_string());
            }
            tokio::select! {
                // ① 某条连接给出的结论;成功 / 拒绝 / 缺 code 立刻交卷,
                //    state 失配按有界容忍继续等。
                outcome = rx.recv() => {
                    match outcome {
                        Some(CallbackOutcome::Code(code)) => return Ok(code),
                        Some(CallbackOutcome::Denied) => {
                            return Err(OAUTH_BROWSER_DENIED.to_string())
                        }
                        Some(CallbackOutcome::NoCode) => {
                            return Err(OAUTH_BROWSER_NO_CODE.to_string())
                        }
                        Some(CallbackOutcome::StateMismatch) => {
                            mismatches += 1;
                            if mismatches >= MAX_STATE_MISMATCHES {
                                return Err(OAUTH_BROWSER_STATE_MISMATCH.to_string());
                            }
                        }
                        // 所有发送端消失(理论上只在等待侧自己 drop 时)—— 按
                        // 传输层失败收口,不无限等。
                        None => return Err(OAUTH_BROWSER_CALLBACK_FAILED.to_string()),
                    }
                }
                // ② accept 新连接;拿到许可后 spawn 独立处理,不阻塞后续 accept。
                accepted = tokio::time::timeout(remaining, listener.accept()) => {
                    let (socket, _peer) = match accepted {
                        Err(_elapsed) => return Err(OAUTH_BROWSER_TIMEOUT.to_string()),
                        Ok(Err(_)) => return Err(OAUTH_BROWSER_CALLBACK_FAILED.to_string()),
                        Ok(Ok(accepted)) => accepted,
                    };
                    let permit = match tokio::time::timeout(
                        remaining,
                        Arc::clone(&slots).acquire_owned(),
                    )
                    .await
                    {
                        Ok(Ok(permit)) => permit,
                        // 信号量关闭(不会发生;等待侧自己持有) → 传输层失败。
                        Ok(Err(_)) => return Err(OAUTH_BROWSER_CALLBACK_FAILED.to_string()),
                        Err(_elapsed) => return Err(OAUTH_BROWSER_TIMEOUT.to_string()),
                    };
                    let tx = tx.clone();
                    let state = Arc::clone(&expected_state);
                    tokio::spawn(async move {
                        // 许可随任务结束归还(洪水下新连接排队等它)。
                        let _permit = permit;
                        if let Some(outcome) = handle_callback_connection(socket, &state).await {
                            // 结论必须送达等待侧(队列有界,drain 侧就在主循环);
                            // 等待侧已走开(`await_code` 返回 / 被 drop)则丢弃。
                            let _ = tx.send(outcome).await;
                        }
                    });
                }
            }
        }
    }
}

/// 单条 loopback 连接的结论(2026-10-28 第十一轮 review M1:连接并发处理,
/// 只有**值得交卷**的结论才回等待侧)。
enum CallbackOutcome {
    /// state 匹配且带合法 code(交卷)。
    Code(String),
    /// 用户拒绝(callback 带 `error`,且 state 已校验通过)。
    Denied,
    /// state 匹配但没有可用 code。
    NoCode,
    /// state 失配(有界容忍的计数在等待侧做)。
    StateMismatch,
}

/// 处理一条 loopback 连接(独立任务)。
///
/// 返回 `Some(outcome)` = 值得交给等待侧的结论;`None` = 与本流程无关
/// (非 `GET` / 非回调路径 / 传输层失败 / 读超时)—— 只回固定状态码后结束,
/// **绝不**影响其它连接或整个登录。
///
/// 隐私口径不变:query **不记日志、不回显**;响应页固定,只有 state 通过
/// 且拿到 code 才回 200。
async fn handle_callback_connection(
    mut socket: tokio::net::TcpStream,
    expected_state: &str,
) -> Option<CallbackOutcome> {
    // 请求行有界读取:只看第一行(方法 + path + query),头与 body 直接丢弃
    // —— 回调只需要 query。
    let request_line =
        match tokio::time::timeout(REQUEST_READ_TIMEOUT, read_request_line(&mut socket)).await {
            Ok(Ok(line)) => line,
            // 传输层失败 / 读超时 / 非法请求行:与本流程无关(坏连接不得把
            // 登录打死)。**只影响这一条连接** —— 这就是并发处理的意义。
            Ok(Err(_)) | Err(_) => return None,
        };
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default();
    let target = parts.next().unwrap_or_default();
    let path = target.split('?').next().unwrap_or("");
    // 只接受 `GET /auth/callback`;其余固定 404 后结束(true callback 不受影响)。
    if !method.eq_ignore_ascii_case("GET") || path != LOOPBACK_CALLBACK_PATH {
        respond(&mut socket, HTTP_STATUS_NOT_FOUND).await;
        return None;
    }
    let query = target.split_once('?').map(|(_, q)| q).unwrap_or("");
    let params = parse_query(query);
    // **state 先校验**:拒绝 / 缺 code 都不得绕过它(duplicate 键取首个
    // 出现者,见 `parse_query`)。失配 → 零 token 交换,交等待侧计数。
    let state = params
        .iter()
        .find(|(k, _)| k == "state")
        .and_then(|(_, v)| v.clone());
    match state {
        Some(state) if state == expected_state => {}
        _ => {
            respond(&mut socket, HTTP_STATUS_BAD_REQUEST).await;
            return Some(CallbackOutcome::StateMismatch);
        }
    }
    // state 通过后才看拒绝标记(上游拒绝时通常不带 code)。
    if params.iter().any(|(k, _)| k == "error") {
        respond(&mut socket, HTTP_STATUS_BAD_REQUEST).await;
        return Some(CallbackOutcome::Denied);
    }
    match params
        .iter()
        .find(|(k, _)| k == "code")
        .and_then(|(_, v)| v.clone())
        .filter(|code| !code.trim().is_empty())
    {
        Some(code) => {
            // 只有成功才回 200 成功页(state 已校验通过)。
            respond(&mut socket, HTTP_STATUS_OK).await;
            Some(CallbackOutcome::Code(code))
        }
        None => {
            respond(&mut socket, HTTP_STATUS_BAD_REQUEST).await;
            Some(CallbackOutcome::NoCode)
        }
    }
}

/// 读取请求行(第一行,CRLF / LF 均可);有界(≤ [`MAX_CALLBACK_REQUEST_BYTES`])。
async fn read_request_line(socket: &mut tokio::net::TcpStream) -> Result<String, String> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        let read = match socket.read(&mut chunk).await {
            Ok(0) => return Err(OAUTH_BROWSER_CALLBACK_FAILED.to_string()),
            Ok(n) => n,
            Err(_) => return Err(OAUTH_BROWSER_CALLBACK_FAILED.to_string()),
        };
        buf.extend_from_slice(&chunk[..read]);
        if buf.len() > MAX_CALLBACK_REQUEST_BYTES {
            return Err(OAUTH_BROWSER_CALLBACK_FAILED.to_string());
        }
        if let Some(pos) = buf.windows(2).position(|w| w == b"\r\n") {
            return Ok(String::from_utf8_lossy(&buf[..pos]).to_string());
        }
        if buf.contains(&b'\n') {
            // 容错:有些客户端只发 \n。
            return match buf.iter().position(|b| *b == b'\n') {
                Some(i) => Ok(String::from_utf8_lossy(&buf[..i]).to_string()),
                None => Err(OAUTH_BROWSER_CALLBACK_FAILED.to_string()),
            };
        }
    }
}

/// 回固定 HTML(零 query / code 回显);`status` 只区分 200 / 400 / 404,
/// 页面按状态选(200 → 成功页,其余 → 失败页;两者都不含任何请求内容)。
async fn respond(socket: &mut tokio::net::TcpStream, status: u16) {
    let (reason, html) = match status {
        HTTP_STATUS_OK => ("OK", CALLBACK_OK_HTML),
        HTTP_STATUS_BAD_REQUEST => ("Bad Request", CALLBACK_FAIL_HTML),
        _ => ("Not Found", CALLBACK_FAIL_HTML),
    };
    let _ = socket
        .write_all(
            format!(
                "HTTP/1.1 {status} {reason}\r\ncontent-type: text/html; charset=utf-8\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                html.len(),
                html
            )
            .as_bytes(),
        )
        .await;
    let _ = socket.flush().await;
    let _ = socket.shutdown().await;
}

/// 开始浏览器会话:绑定 loopback 端口 + 生成 PKCE / state + 组授权 URL。
///
/// 端点与 client_id 缺失 → [`OAUTH_BROWSER_BEGIN_FAILED`](零网络);
/// 端口全占 → 同样 fail-closed(只试官方登记的两个端口,不随意换端口 ——
/// 换端口会让授权服务器的登记 redirect_uri 校验失败)。
pub async fn begin_browser_authorization(
    config: &OAuthConfig,
    extra_params: &[(&str, &str)],
    scope: &str,
) -> Result<BrowserLoopback, String> {
    begin_browser_authorization_with_ports(config, extra_params, scope, &LOOPBACK_PORTS).await
}

/// [`begin_browser_authorization`] 的端口可注入变体(测试用 `0` = 临时端口;
/// 生产恒用官方登记的 1455 → 1457)。
pub async fn begin_browser_authorization_with_ports(
    config: &OAuthConfig,
    extra_params: &[(&str, &str)],
    scope: &str,
    ports: &[u16],
) -> Result<BrowserLoopback, String> {
    let authorization_endpoint = config
        .authorization_endpoint
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .ok_or_else(|| OAUTH_BROWSER_BEGIN_FAILED.to_string())?;
    if config.client_id.trim().is_empty() {
        return Err(OAUTH_BROWSER_BEGIN_FAILED.to_string());
    }
    let pkce = generate_pkce();
    let state = generate_state();
    // 端口:按官方登记顺序尝试(1455 → 1457)。
    let mut listener: Option<TcpListener> = None;
    let mut bound_port: Option<u16> = None;
    for port in ports {
        if let Ok(bound) = TcpListener::bind(("127.0.0.1", *port)).await {
            let local = bound.local_addr().map(|addr| addr.port()).ok();
            if let Some(local) = local {
                listener = Some(bound);
                bound_port = Some(local);
                break;
            }
        }
    }
    let (listener, bound_port) = match (listener, bound_port) {
        (Some(listener), Some(port)) => (listener, port),
        _ => return Err(OAUTH_BROWSER_BEGIN_FAILED.to_string()),
    };
    let redirect_uri = format!("http://127.0.0.1:{bound_port}{LOOPBACK_CALLBACK_PATH}");
    let authorization_url = build_authorization_url(
        authorization_endpoint,
        &config.client_id,
        &redirect_uri,
        scope,
        &state,
        &pkce.challenge,
        extra_params,
    )?;
    Ok(BrowserLoopback {
        authorization_url,
        state,
        verifier: pkce.verifier,
        redirect_uri,
        listener,
    })
}

/// 组授权 URL(参数顺序固定,便于测试断言)。
pub fn build_authorization_url(
    authorization_endpoint: &str,
    client_id: &str,
    redirect_uri: &str,
    scope: &str,
    state: &str,
    code_challenge: &str,
    extra_params: &[(&str, &str)],
) -> Result<String, String> {
    let mut url = url::Url::parse(authorization_endpoint.trim())
        .map_err(|_| OAUTH_BROWSER_BEGIN_FAILED.to_string())?;
    {
        let mut query = url.query_pairs_mut();
        query.append_pair("response_type", "code");
        query.append_pair("client_id", client_id);
        query.append_pair("redirect_uri", redirect_uri);
        query.append_pair("scope", scope);
        query.append_pair("state", state);
        query.append_pair("code_challenge", code_challenge);
        query.append_pair("code_challenge_method", "S256");
        for (key, value) in extra_params {
            query.append_pair(key, value);
        }
    }
    Ok(url.to_string())
}

/// query 解析(百分号解码)。返回**全部**键值对(不去重、不覆盖):调用方
/// 按 `.find(键)` 取用 → **重复键语义 = 取第一个出现者**(`state` / `code`
/// / `error` 三处一致;实现与本文档同步 —— 2026-10-28 修正,此前注释写
/// 「取最后一个」而实现实为首值)。解析失败一律当缺参处理。
fn parse_query(query: &str) -> Vec<(String, Option<String>)> {
    url::form_urlencoded::parse(query.as_bytes())
        .map(|(k, v)| (k.into_owned(), Some(v.into_owned())))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn browser_config() -> OAuthConfig {
        OAuthConfig {
            flow: super::super::OAuthFlow::BrowserLoopback,
            client_id: "app_test".to_string(),
            device_authorization_endpoint: None,
            token_endpoint: Some("https://auth.example.test/oauth/token".to_string()),
            verification_url: None,
            authorization_endpoint: Some("https://auth.example.test/oauth/authorize".to_string()),
            coming: false,
        }
    }

    /// 发一条 callback 请求并读完整个回包(服务端 `respond` 后会 shutdown,
    /// 故 `read_to_end` 必然收敛)。连接失败重试到 listener 就绪。
    async fn send_and_read(port: u16, target: &str) -> String {
        for _ in 0..100 {
            if let Ok(mut stream) = tokio::net::TcpStream::connect(("127.0.0.1", port)).await {
                let _ = stream
                    .write_all(
                        format!("GET {target} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").as_bytes(),
                    )
                    .await;
                let mut buf = Vec::new();
                let _ = stream.read_to_end(&mut buf).await;
                return String::from_utf8_lossy(&buf).to_string();
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        String::new()
    }
    /// S256 challenge = BASE64URL(SHA256(verifier))(RFC 7636 §4.2 的
    /// 官方测试向量)。
    #[test]
    fn s256_challenge_matches_rfc7636_vector() {
        assert_eq!(
            s256_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    /// verifier 43–128 字符、challenge 43 字符(base64url 无 padding),
    /// 两次生成必须不同。
    #[test]
    fn pkce_pair_shape_and_uniqueness() {
        let a = generate_pkce();
        let b = generate_pkce();
        assert!(a.verifier.len() >= 43 && a.verifier.len() <= 128);
        assert_eq!(a.challenge.len(), 43);
        assert_ne!(a.verifier, b.verifier);
        assert_ne!(a.challenge, b.challenge);
        // challenge 必须等于 verifier 的 S256 —— 授权 URL 与换 token 用的是
        // 同一对,算错就是静默 400。
        assert_eq!(a.challenge, s256_challenge(&a.verifier));
    }

    /// state 随机且每次不同(CSRF 闸的基本要求)。
    #[test]
    fn state_is_random() {
        assert_ne!(generate_state(), generate_state());
        assert!(generate_state().len() >= 32);
    }

    /// 授权 URL 必须带:官方 client id、scope、S256 challenge、state 与
    /// 供应商额外参数(Codex:`id_token_add_organizations` /
    /// `codex_cli_simplified_flow` / `originator`)。
    #[tokio::test]
    async fn authorization_url_carries_codex_parameters() {
        let session = begin_browser_authorization_with_ports(
            &browser_config(),
            &[
                ("id_token_add_organizations", "true"),
                ("codex_cli_simplified_flow", "true"),
                ("originator", "codex_cli_rs"),
            ],
            "openid profile email offline_access",
            &[0],
        )
        .await
        .expect("begin 必须成功");
        let url = url::Url::parse(session.authorization_url()).unwrap();
        let params: HashMap<String, String> = url.query_pairs().into_owned().collect();
        assert_eq!(url.path(), "/oauth/authorize");
        assert_eq!(params.get("response_type").unwrap(), "code");
        assert_eq!(params.get("client_id").unwrap(), "app_test");
        assert_eq!(params.get("code_challenge_method").unwrap(), "S256");
        assert_eq!(
            params.get("scope").unwrap(),
            "openid profile email offline_access"
        );
        assert_eq!(params.get("id_token_add_organizations").unwrap(), "true");
        assert_eq!(params.get("codex_cli_simplified_flow").unwrap(), "true");
        assert_eq!(params.get("originator").unwrap(), "codex_cli_rs");
        assert!(params.get("state").unwrap().len() >= 32);
        assert!(params.get("code_challenge").unwrap().len() == 43);
        assert_eq!(
            params.get("redirect_uri").unwrap(),
            &format!(
                "http://127.0.0.1:{}{}",
                session.redirect_uri_port(),
                LOOPBACK_CALLBACK_PATH
            )
        );
    }

    /// 去敏 URL:解析失败 → `<redacted>`(绝不原样输出);可解析 → 只留
    /// `scheme://host[:port]/path`(query / fragment / userinfo 全丢)。
    #[test]
    fn debug_safe_url_drops_query_and_never_echoes_raw() {
        assert_eq!(debug_safe_url("not a url"), "<redacted>");
        assert_eq!(
            debug_safe_url("https://auth.example.test/a/b?state=SECRET&code_challenge=CHAL#frag"),
            "https://auth.example.test/a/b"
        );
        assert_eq!(
            debug_safe_url("http://127.0.0.1:1455/auth/callback"),
            "http://127.0.0.1:1455/auth/callback"
        );
    }

    /// 2026-10-28(review M1):`authorization_url` 的 query 里带 **state** 与
    /// **code_challenge** —— 两者都是本次登录的凭据材料(state 是 CSRF 闸,
    /// 命中即可完成回调),`Debug` 绝不能把它们打出去(误日志 / panic 携带)。
    /// 只允许留下 `scheme://host/path`(可诊断、零 query)。
    #[tokio::test]
    async fn debug_redacts_authorization_url_query() {
        let session =
            begin_browser_authorization_with_ports(&browser_config(), &[], "openid profile", &[0])
                .await
                .expect("begin 必须成功");
        let state = session.state_for_test();
        let verifier = session.verifier().to_string();
        let challenge = s256_challenge(&verifier);
        let url = session.authorization_url().to_string();
        assert!(url.contains(&state), "前置:授权 URL 确实带 state");
        assert!(
            url.contains(&challenge),
            "前置:授权 URL 确实带 code_challenge"
        );
        let dbg = format!("{session:?}");
        assert!(!dbg.contains(&state), "Debug 不得含 state: {dbg}");
        assert!(
            !dbg.contains(&challenge),
            "Debug 不得含 code_challenge: {dbg}"
        );
        assert!(!dbg.contains(&verifier), "Debug 不得含 verifier: {dbg}");
        assert!(!dbg.contains('?'), "Debug 不得输出 query: {dbg}");
        assert!(
            dbg.contains("https://auth.example.test/oauth/authorize"),
            "保留可诊断的 scheme://host/path: {dbg}"
        );
    }

    /// 2026-10-28(第十一轮 review M1):一条**静默连接**(连上但不发任何
    /// 字节)不得把真回调挡在 `REQUEST_READ_TIMEOUT`(10s)之后 —— accept
    /// 之后每个连接独立并发处理,等待侧继续 accept / 等结论。
    ///
    /// 断言用**语义结果 + 宽松上限**(5s,明显小于 10s 读超时),不做墙钟
    /// 硬比较:串行实现下这里会超时失败,并发实现下必然快速返回。
    #[tokio::test]
    async fn silent_connection_does_not_block_real_callback() {
        let session =
            begin_browser_authorization_with_ports(&browser_config(), &[], "openid", &[0])
                .await
                .expect("begin 必须成功");
        let port = session.redirect_uri_port();
        let state = session.state_for_test();
        // 静默连接:连上就挂着,一个字节都不发。
        let silent = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .expect("静默连接必须能建立");
        // 真回调紧随其后。
        let client = tokio::spawn(async move {
            send_and_read(port, &format!("/auth/callback?code=the-code&state={state}")).await
        });
        let code = tokio::time::timeout(std::time::Duration::from_secs(5), session.await_code())
            .await
            .expect("静默连接不得阻塞真回调(5s 上限)")
            .expect("必须拿到 code");
        assert_eq!(code, "the-code");
        drop(silent);
        let response = client.await.expect("回调任务不得 panic");
        assert!(response.contains(" 200 "), "成功页必须 200: {response}");
    }

    /// 缺端点 / 空 client_id → fail-closed(零网络)。
    #[tokio::test]
    async fn begin_fails_closed_without_endpoints() {
        let mut config = browser_config();
        config.authorization_endpoint = None;
        assert_eq!(
            begin_browser_authorization(&config, &[], "")
                .await
                .unwrap_err(),
            OAUTH_BROWSER_BEGIN_FAILED
        );
        let mut config = browser_config();
        config.client_id = String::new();
        assert_eq!(
            begin_browser_authorization(&config, &[], "")
                .await
                .unwrap_err(),
            OAUTH_BROWSER_BEGIN_FAILED
        );
    }

    /// callback 的 state 失配(达到容忍上限)→ 固定哨兵,**不返回 code**
    /// (上层据此绝不发起 token 交换)。
    #[tokio::test]
    async fn state_mismatch_is_rejected_without_code() {
        let session =
            begin_browser_authorization_with_ports(&browser_config(), &[], "openid", &[0])
                .await
                .expect("begin 必须成功");
        let port = session.redirect_uri_port();
        // 单次失配被容忍(见 `single_state_mismatch_does_not_kill_the_login`),
        // 这里发满容忍上限确认最终仍 fail-closed。
        tokio::spawn(async move {
            for _ in 0..MAX_STATE_MISMATCHES {
                let _ = send_and_read(port, "/auth/callback?code=abc&state=wrong").await;
            }
        });
        let err = session.await_code().await.unwrap_err();
        assert_eq!(err, OAUTH_BROWSER_STATE_MISMATCH);
    }

    /// 2026-10-28(复审 Important #2):**state 失配不得被任意本地请求一击
    /// 终止**。loopback 端口对本机任意进程开放,只发一条 `state=wrong` 的
    /// 请求就能把正在进行的登录打死(拒绝服务)。有界容忍:失配回固定失败页
    /// 后**继续等**,真回调随后仍能成功。
    #[tokio::test]
    async fn single_state_mismatch_does_not_kill_the_login() {
        let session =
            begin_browser_authorization_with_ports(&browser_config(), &[], "openid", &[0])
                .await
                .expect("begin 必须成功");
        let port = session.redirect_uri_port();
        let state = session.state_for_test();
        let client = tokio::spawn(async move {
            let bad = send_and_read(port, "/auth/callback?code=evil&state=wrong").await;
            let good =
                send_and_read(port, &format!("/auth/callback?code=the-code&state={state}")).await;
            (bad, good)
        });
        let code = session.await_code().await.expect("失配后真回调必须成功");
        assert_eq!(code, "the-code");
        let (bad_response, good_response) = client.await.expect("client 任务不得 panic");
        assert!(
            bad_response.starts_with("HTTP/1.1 400"),
            "失配回调必须回非 200 固定失败页: {bad_response}"
        );
        assert!(
            good_response.starts_with("HTTP/1.1 200"),
            "state 通过后才回成功页: {good_response}"
        );
        // 零回显:失败页不得反射 query(state / code 都不行)。
        assert!(
            !bad_response.contains("evil") && !bad_response.contains("wrong"),
            "失败页不得回显 query: {bad_response}"
        );
    }

    /// 用户拒绝(state 命中)同样回**非 200** 固定失败页 —— 只有成功才 200。
    #[tokio::test]
    async fn denied_callback_gets_failure_page() {
        let session =
            begin_browser_authorization_with_ports(&browser_config(), &[], "openid", &[0])
                .await
                .expect("begin 必须成功");
        let port = session.redirect_uri_port();
        let state = session.state_for_test();
        let client = tokio::spawn(async move {
            send_and_read(
                port,
                &format!("/auth/callback?error=access_denied&state={state}"),
            )
            .await
        });
        let err = session.await_code().await.unwrap_err();
        assert_eq!(err, OAUTH_BROWSER_DENIED);
        let response = client.await.expect("client 任务不得 panic");
        assert!(
            response.starts_with("HTTP/1.1 400"),
            "拒绝必须回非 200 固定失败页: {response}"
        );
        assert!(
            !response.contains("access_denied"),
            "失败页不得回显 error description: {response}"
        );
    }

    /// 重复 query 键:**取第一个出现者**(实现与注释一致;auth 服务器正常
    /// 不会发重复键,这里锁的是「确定性 + 注释不撒谎」)。
    #[test]
    fn duplicate_query_keys_resolve_to_first_occurrence() {
        let params = parse_query("state=first&state=second&code=a&code=b");
        let first = |key: &str| {
            params
                .iter()
                .find(|(k, _)| k == key)
                .and_then(|(_, v)| v.clone())
        };
        assert_eq!(first("state").as_deref(), Some("first"));
        assert_eq!(first("code").as_deref(), Some("a"));
    }

    /// 用户拒绝(access_denied)→ 固定哨兵。
    ///
    /// 2026-10-27:**state 先校验** —— 拒绝 / 缺 code 都不得绕过 state 闸;
    /// 故本用例的 state 必须是本次会话的真 state(失配另有一例)。
    #[tokio::test]
    async fn denied_callback_maps_to_sentinel() {
        let session =
            begin_browser_authorization_with_ports(&browser_config(), &[], "openid", &[0])
                .await
                .expect("begin 必须成功");
        let port = session.redirect_uri_port();
        let state = session.state_for_test();
        tokio::spawn(async move {
            for _ in 0..100 {
                if let Ok(mut stream) = tokio::net::TcpStream::connect(("127.0.0.1", port)).await {
                    let _ = stream
                        .write_all(
                            format!(
                                "GET /auth/callback?error=access_denied&state={state} HTTP/1.1\r\n\r\n"
                            )
                            .as_bytes(),
                        )
                        .await;
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        });
        let err = session.await_code().await.unwrap_err();
        assert_eq!(err, OAUTH_BROWSER_DENIED);
    }

    /// 2026-10-27:**带 error 但 state 不符 → 仍按 state mismatch**(拒绝
    /// 不得绕过 state 闸 —— 否则别的会话的拒绝可以把本次会话打断)。
    /// 2026-10-28:失配现在**有界容忍**,故发满上限后仍必须是 state mismatch
    /// (而不是被 error 参数抢先判成 denied)。
    #[tokio::test]
    async fn error_with_mismatched_state_is_state_mismatch() {
        let session =
            begin_browser_authorization_with_ports(&browser_config(), &[], "openid", &[0])
                .await
                .expect("begin 必须成功");
        let port = session.redirect_uri_port();
        tokio::spawn(async move {
            for _ in 0..MAX_STATE_MISMATCHES {
                let _ = send_and_read(port, "/auth/callback?error=access_denied&state=wrong").await;
            }
        });
        let err = session.await_code().await.unwrap_err();
        assert_eq!(err, OAUTH_BROWSER_STATE_MISMATCH, "拒绝不得绕过 state 校验");
    }

    /// 2026-10-27:错误路径(favicon / 探测请求)固定 404 后**继续等** ——
    /// 真正的回调随后仍能成功(此前任意第一连接都会结束整个流程)。
    #[tokio::test]
    async fn wrong_path_is_404_then_legal_callback_succeeds() {
        let session =
            begin_browser_authorization_with_ports(&browser_config(), &[], "openid", &[0])
                .await
                .expect("begin 必须成功");
        let port = session.redirect_uri_port();
        let state = session.state_for_test();
        // 探测请求先到:读掉它的回包(证明是 404,而不是「流程已结束」)。
        let probe_done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let probe_flag = probe_done.clone();
        let probe = tokio::spawn(async move {
            let mut response = String::new();
            for _ in 0..100 {
                if let Ok(mut stream) = tokio::net::TcpStream::connect(("127.0.0.1", port)).await {
                    let _ = stream
                        .write_all(b"GET /favicon.ico HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
                        .await;
                    let mut buf = [0u8; 256];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    response = String::from_utf8_lossy(&buf[..n]).to_string();
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            probe_flag.store(true, std::sync::atomic::Ordering::SeqCst);
            response
        });
        // 真正的回调:等探测请求拿到回包后再发(避免两个连接抢 accept 的竞态)。
        let callback = tokio::spawn(async move {
            for _ in 0..500 {
                if probe_done.load(std::sync::atomic::Ordering::SeqCst) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            for _ in 0..200 {
                if let Ok(mut stream) = tokio::net::TcpStream::connect(("127.0.0.1", port)).await {
                    let _ = stream
                        .write_all(
                            format!(
                                "GET /auth/callback?code=the-code&state={state} HTTP/1.1\r\n\r\n"
                            )
                            .as_bytes(),
                        )
                        .await;
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        });
        // 服务器与探测读**并发**推进(顺序 await 会互相等死)。
        let code_fut = session.await_code();
        let (probe_response, code_result) = tokio::join!(probe, code_fut);
        let probe_response = probe_response.unwrap();
        assert!(
            probe_response.starts_with("HTTP/1.1 404"),
            "错误路径必须固定 404: {probe_response}"
        );
        let code = code_result.expect("真正的回调必须成功");
        assert_eq!(code, "the-code");
        let _ = callback.await;
    }

    /// 2026-10-27:state 正确但没有 code → 固定哨兵(不发起 token 交换)。
    #[tokio::test]
    async fn matching_state_without_code_is_no_code() {
        let session =
            begin_browser_authorization_with_ports(&browser_config(), &[], "openid", &[0])
                .await
                .expect("begin 必须成功");
        let port = session.redirect_uri_port();
        let state = session.state_for_test();
        tokio::spawn(async move {
            for _ in 0..100 {
                if let Ok(mut stream) = tokio::net::TcpStream::connect(("127.0.0.1", port)).await {
                    let _ = stream
                        .write_all(
                            format!("GET /auth/callback?state={state} HTTP/1.1\r\n\r\n").as_bytes(),
                        )
                        .await;
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        });
        let err = session.await_code().await.unwrap_err();
        assert_eq!(err, OAUTH_BROWSER_NO_CODE);
    }

    /// state 匹配的 callback → 返回 authorization code(正例)。
    #[tokio::test]
    async fn matching_state_yields_authorization_code() {
        let session =
            begin_browser_authorization_with_ports(&browser_config(), &[], "openid", &[0])
                .await
                .expect("begin 必须成功");
        let port = session.redirect_uri_port();
        let state = session.state_for_test();
        tokio::spawn(async move {
            for _ in 0..100 {
                if let Ok(mut stream) = tokio::net::TcpStream::connect(("127.0.0.1", port)).await {
                    let _ = stream
                        .write_all(
                            format!(
                                "GET /auth/callback?code=the-code&state={state} HTTP/1.1\r\n\r\n"
                            )
                            .as_bytes(),
                        )
                        .await;
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        });
        let code = session.await_code().await.expect("必须拿到 code");
        assert_eq!(code, "the-code");
    }

    impl BrowserLoopback {
        /// 测试辅助:取绑定的 loopback 端口。
        fn redirect_uri_port(&self) -> u16 {
            self.redirect_uri
                .rsplit(':')
                .next()
                .and_then(|p| p.split('/').next())
                .and_then(|p| p.parse().ok())
                .unwrap_or(0)
        }

        /// 测试辅助:取本次会话的 state。
        fn state_for_test(&self) -> String {
            self.state.clone()
        }
    }
}
