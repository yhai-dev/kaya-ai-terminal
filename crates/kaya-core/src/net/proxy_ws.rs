//! 应用代理下的 WebSocket 连接器。
//!
//! 统一入口 [`connect_proxy_ws`] 按运行时代理状态选择出口:
//! - 代理 disabled / 目标命中 bypass → 直连(`TcpStream`);`wss` 再做目标 TLS。
//! - 代理 enabled + `Http` → TCP 到代理 → `CONNECT host:port` → (`wss` 目标 TLS)。
//! - 代理 enabled + `Https` → 先对代理完成 TLS → `CONNECT` → (`wss` 目标 TLS)。
//! - 代理 enabled + `Socks5` → TCP 到代理 → SOCKS5 协商/可选 RFC 1929 认证 →
//!   `CONNECT`(域名按远端 DNS 发送)→ (`wss` 目标 TLS)。
//!
//! 信任模型与既有 `tokio_tungstenite::connect_async` 完全一致:目标与
//! HTTPS 代理的 TLS 都只信任 **webpki-roots**(tokio-tungstenite 的
//! `rustls-tls-webpki-roots` feature),**不**读取系统根证书,也不提供
//! 跳过证书校验的开关。
//!
//! 隐私红线:所有错误都是固定脱敏文案,绝不拼接代理 URL / 用户名 /
//! 密码 / 配置路径;代理运行态不可用时 fail closed,绝不回退直连。
//! IM(飞书 / Slack / 企微)与 Remote relay 的长连接 WSS 升级都经由本模块。

use std::net::IpAddr;
use std::sync::{Arc, Once, OnceLock};
use std::time::Duration;

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use rustls::pki_types::ServerName;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio_rustls::client::TlsStream;
use tokio_rustls::TlsConnector;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::WebSocketStream;
use url::{Host, Url};

use super::proxy::{
    current_resolved, current_resolved_for_scope, host_bypasses_proxy, normalize_proxy_host,
    AppProxyConfig, ProxyProtocol, ProxyScope, ProxyTargetScheme, PROXY_UNAVAILABLE_USER_MESSAGE,
};

/// 建连(含 TCP / TLS / CONNECT)阶段超时。与 `feishu_ws` / `slack` /
/// `wecom` 的 `CONNECT_TIMEOUT` 对齐:对端半开时不能无限挂起。
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// CONNECT 响应头上限(16 KiB);超过即协议错误,防止恶意代理撑大内存。
const CONNECT_RESPONSE_LIMIT: usize = 16 * 1024;

const PROXY_TCP_ERROR: &str = "无法连接代理服务器";
const PROXY_CONNECT_ERROR: &str = "HTTP 代理 CONNECT 超时";
const PROXY_SOCKS5_TIMEOUT: &str = "SOCKS5 代理连接超时";
const PROXY_TLS_ERROR: &str = "代理服务器 TLS 握手失败";
const TARGET_TCP_ERROR: &str = "无法连接 WebSocket 目标";
const TARGET_TLS_ERROR: &str = "WebSocket 目标 TLS 握手失败";
#[cfg(test)]
const TLS_TRUST_ERROR: &str = "TLS 信任库初始化失败";
const INVALID_PROXY_ADDRESS: &str = "代理地址非法";
const INVALID_WS_URL: &str = "WebSocket 地址非法";
const UNSUPPORTED_WS_SCHEME: &str = "WebSocket 仅支持 ws/wss";
const MISSING_WS_HOST: &str = "WebSocket 地址缺少主机";
const REQUEST_BUILD_ERROR: &str = "WebSocket 握手请求构造失败";
const HANDSHAKE_ERROR: &str = "WebSocket 握手失败";

// SOCKS5 错误全部是固定文案:不拼接目标 / 代理 host / 用户名 / 密码。
const SOCKS5_HANDSHAKE_ERROR: &str = "SOCKS5 代理握手失败";
const SOCKS5_AUTH_METHOD_ERROR: &str = "SOCKS5 代理未接受认证方式";
const SOCKS5_AUTH_ERROR: &str = "SOCKS5 代理认证失败";
const SOCKS5_CREDENTIALS_TOO_LONG: &str = "SOCKS5 代理认证信息过长";
const SOCKS5_REQUEST_ERROR: &str = "SOCKS5 代理 CONNECT 请求发送失败";
const SOCKS5_REPLY_ERROR: &str = "SOCKS5 代理响应非法";
const SOCKS5_TARGET_ERROR: &str = "SOCKS5 目标地址非法";
const SOCKS5_TARGET_TOO_LONG: &str = "SOCKS5 目标地址过长";

// SOCKS5 reply code 的分类文案(RFC 1928 §6);同样只含固定词,不含目标信息。
const SOCKS5_REPLY_GENERAL_FAILURE: &str = "SOCKS5 代理连接失败";
const SOCKS5_REPLY_NOT_ALLOWED: &str = "SOCKS5 代理规则不允许连接";
const SOCKS5_REPLY_NETWORK_UNREACHABLE: &str = "SOCKS5 代理网络不可达";
const SOCKS5_REPLY_HOST_UNREACHABLE: &str = "SOCKS5 代理目标主机不可达";
const SOCKS5_REPLY_REFUSED: &str = "SOCKS5 代理拒绝连接";
const SOCKS5_REPLY_TTL_EXPIRED: &str = "SOCKS5 代理 TTL 过期";
const SOCKS5_REPLY_COMMAND_UNSUPPORTED: &str = "SOCKS5 代理不支持 CONNECT 命令";
const SOCKS5_REPLY_ADDRESS_UNSUPPORTED: &str = "SOCKS5 代理不支持该地址类型";

const SOCKS5_VERSION: u8 = 0x05;
const SOCKS5_AUTH_VERSION: u8 = 0x01;
const SOCKS5_METHOD_NO_AUTH: u8 = 0x00;
const SOCKS5_METHOD_USERPASS: u8 = 0x02;
const SOCKS5_CMD_CONNECT: u8 = 0x01;
const SOCKS5_ATYP_IPV4: u8 = 0x01;
const SOCKS5_ATYP_DOMAIN: u8 = 0x03;
const SOCKS5_ATYP_IPV6: u8 = 0x04;

// ─── boxed stream ─────────────────────────────────────────────────────────

/// 隧道/直连统一后的读写流。`tokio_tungstenite::client_async` 需要具体
/// 类型,直连 TCP、HTTP CONNECT 隧道、HTTPS 代理 TLS 与目标 TLS 叠加后
/// 类型各不相同,因此统一装箱。
pub trait AsyncProxyStream: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send {}
impl<T> AsyncProxyStream for T where T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send {}

pub type BoxedProxyStream = Box<dyn AsyncProxyStream>;

// ─── HTTP CONNECT ─────────────────────────────────────────────────────────

/// 在已建立的代理连接上执行 `CONNECT authority`。
///
/// `authority` 必须是 `host:port`(IPv6 使用方括号),即远端 DNS 形态:
/// 调用方绝不把目标 hostname 在本地解析后再发 IP。
///
/// 本函数只做协议读写,**不提供总超时**:调用方负责用
/// `tokio::time::timeout` 包住 TCP/TLS 之后的 CONNECT 阶段。
pub(crate) async fn http_connect<Stream>(
    stream: &mut Stream,
    authority: &str,
    auth: Option<(&str, &str)>,
) -> Result<(), String>
where
    Stream: AsyncRead + AsyncWrite + Unpin,
{
    let mut request = format!(
        "CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\nProxy-Connection: Keep-Alive\r\n"
    );
    if let Some((username, password)) = auth {
        let token = BASE64.encode(format!("{username}:{password}"));
        request.push_str(&format!("Proxy-Authorization: Basic {token}\r\n"));
    }
    request.push_str("\r\n");
    stream
        .write_all(request.as_bytes())
        .await
        .map_err(|_| "HTTP 代理 CONNECT 请求发送失败".to_string())?;

    // 只把 header terminator 之前的字节视为响应头。若**同一次读取**在
    // terminator 之后还带回了隧道数据(代理提前推送),说明代理违反
    // CONNECT 语义 —— 拒绝,不能把已到达的字节悄悄丢出 WebSocket 流。
    // 注意:跨读取边界到达的后续分片无法在这里检查,它们会留在 socket
    // 中由后续 WebSocket 握手读取。
    let mut response = Vec::with_capacity(512);
    let mut chunk = [0_u8; 1024];
    let header_end = loop {
        if let Some(position) = response.windows(4).position(|window| window == b"\r\n\r\n") {
            let header_end = position + 4;
            if header_end > CONNECT_RESPONSE_LIMIT {
                return Err("HTTP 代理 CONNECT 响应头过大".into());
            }
            break header_end;
        }
        if response.len() >= CONNECT_RESPONSE_LIMIT {
            return Err("HTTP 代理 CONNECT 响应头过大".into());
        }
        let read = stream
            .read(&mut chunk)
            .await
            .map_err(|_| "HTTP 代理 CONNECT 响应读取失败".to_string())?;
        if read == 0 {
            return Err("HTTP 代理在 CONNECT 响应前关闭连接".into());
        }
        response.extend_from_slice(&chunk[..read]);
    };

    let header = std::str::from_utf8(&response[..header_end])
        .map_err(|_| "HTTP 代理 CONNECT 响应非法".to_string())?;
    let status_line = header.lines().next().unwrap_or("");
    let mut parts = status_line.split_whitespace();
    let version = parts.next().unwrap_or("");
    let status = parts
        .next()
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| "HTTP 代理 CONNECT 响应非法".to_string())?;
    if !version.starts_with("HTTP/") {
        return Err("HTTP 代理 CONNECT 响应非法".into());
    }

    match status {
        // 只有 200 才建立隧道:若同一次读取在 terminator 之后还带了字节,
        // 说明代理提前发送了隧道数据,必须拒绝而不是悄悄丢弃(否则
        // WebSocket 会丢帧/错位)。
        200 if response.len() != header_end => {
            Err("HTTP 代理在 CONNECT 确认前发送了隧道数据".into())
        }
        200 => Ok(()),
        // 非 200 响应允许带 body(fixture 与真实代理都可能返回 `denied`
        // 之类的内容),我们立即报错,不消费后续字节。
        407 => Err("HTTP 代理认证失败 (407)".into()),
        code => Err(format!("HTTP 代理拒绝 CONNECT ({code})")),
    }
}

// ─── SOCKS5 ───────────────────────────────────────────────────────────────

/// 在已建立的 SOCKS5 代理连接上完成 method 协商、可选 RFC 1929 认证与
/// `CONNECT` 请求。
///
/// 目标 host 原样按 SOCKS5 的域名字段发送(ATYP `0x03`),**绝不在本机
/// DNS 解析**;只有 IP 字面量才使用 ATYP `0x01` / `0x04`。与
/// [`http_connect`] 一样,本函数不提供总超时,调用方负责包一层
/// `tokio::time::timeout`。
///
/// 认证降级说明:配置了凭据时 greeting 仍同时声明 `0x00`(no-auth)与
/// `0x02`(username/password),与服务端自由选择;若代理选择 `0x00`,
/// 本次连接会按 RFC 1928 **合法地静默不使用已配置凭据**(curl 同款
/// 行为)。需要强制认证时应由代理侧拒绝 no-auth,而不是客户端假设。
pub(crate) async fn socks5_connect<S>(
    stream: &mut S,
    target_host: &str,
    target_port: u16,
    auth: Option<(&str, &str)>,
) -> Result<(), String>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    // 只声明实际支持的方法:有凭据时同时支持 no-auth 与 username/password。
    let methods: &[u8] = if auth.is_some() {
        &[SOCKS5_METHOD_NO_AUTH, SOCKS5_METHOD_USERPASS]
    } else {
        &[SOCKS5_METHOD_NO_AUTH]
    };
    let mut greeting = Vec::with_capacity(2 + methods.len());
    greeting.push(SOCKS5_VERSION);
    greeting.push(methods.len() as u8);
    greeting.extend_from_slice(methods);
    stream
        .write_all(&greeting)
        .await
        .map_err(|_| SOCKS5_HANDSHAKE_ERROR.to_string())?;

    let mut method_reply = [0_u8; 2];
    stream
        .read_exact(&mut method_reply)
        .await
        .map_err(|_| SOCKS5_HANDSHAKE_ERROR.to_string())?;
    if method_reply[0] != SOCKS5_VERSION {
        return Err(SOCKS5_HANDSHAKE_ERROR.into());
    }
    match method_reply[1] {
        SOCKS5_METHOD_NO_AUTH => {}
        SOCKS5_METHOD_USERPASS => {
            let Some((username, password)) = auth else {
                // 服务端选了客户端没有声明的方法。
                return Err(SOCKS5_AUTH_METHOD_ERROR.into());
            };
            if username.len() > u8::MAX as usize || password.len() > u8::MAX as usize {
                return Err(SOCKS5_CREDENTIALS_TOO_LONG.into());
            }
            let mut credentials = Vec::with_capacity(3 + username.len() + password.len());
            credentials.push(SOCKS5_AUTH_VERSION);
            credentials.push(username.len() as u8);
            credentials.extend_from_slice(username.as_bytes());
            credentials.push(password.len() as u8);
            credentials.extend_from_slice(password.as_bytes());
            stream
                .write_all(&credentials)
                .await
                .map_err(|_| SOCKS5_AUTH_ERROR.to_string())?;

            let mut auth_reply = [0_u8; 2];
            stream
                .read_exact(&mut auth_reply)
                .await
                .map_err(|_| SOCKS5_AUTH_ERROR.to_string())?;
            if auth_reply[0] != SOCKS5_AUTH_VERSION || auth_reply[1] != 0x00 {
                return Err(SOCKS5_AUTH_ERROR.into());
            }
        }
        // 0xFF 或客户端未声明的其他方法。
        _ => return Err(SOCKS5_AUTH_METHOD_ERROR.into()),
    }

    let mut request = Vec::with_capacity(7 + target_host.len());
    request.extend_from_slice(&SOCKS5_VERSION.to_be_bytes());
    request.push(SOCKS5_CMD_CONNECT);
    request.push(0x00); // RSV
    request.extend_from_slice(&socks5_address(target_host)?);
    request.extend_from_slice(&target_port.to_be_bytes());
    stream
        .write_all(&request)
        .await
        .map_err(|_| SOCKS5_REQUEST_ERROR.to_string())?;

    // 先完整读取 reply(4 字节头 + 可变地址 + 2 字节端口),再判断 code;
    // 任一短读都映射为固定错误,不 panic。
    let mut reply_header = [0_u8; 4];
    stream
        .read_exact(&mut reply_header)
        .await
        .map_err(|_| SOCKS5_REPLY_ERROR.to_string())?;
    if reply_header[0] != SOCKS5_VERSION || reply_header[2] != 0x00 {
        return Err(SOCKS5_REPLY_ERROR.into());
    }
    let address_len = match reply_header[3] {
        SOCKS5_ATYP_IPV4 => 4,
        SOCKS5_ATYP_IPV6 => 16,
        SOCKS5_ATYP_DOMAIN => {
            let mut length = [0_u8; 1];
            stream
                .read_exact(&mut length)
                .await
                .map_err(|_| SOCKS5_REPLY_ERROR.to_string())?;
            usize::from(length[0])
        }
        _ => return Err(SOCKS5_REPLY_ERROR.into()),
    };
    let mut address = vec![0_u8; address_len];
    stream
        .read_exact(&mut address)
        .await
        .map_err(|_| SOCKS5_REPLY_ERROR.to_string())?;
    let mut bound_port = [0_u8; 2];
    stream
        .read_exact(&mut bound_port)
        .await
        .map_err(|_| SOCKS5_REPLY_ERROR.to_string())?;

    if reply_header[1] != 0x00 {
        return Err(socks5_reply_error(reply_header[1]).into());
    }
    Ok(())
}

/// 把 SOCKS5 reply code 映射为固定分类文案(RFC 1928 §6)。
fn socks5_reply_error(code: u8) -> &'static str {
    match code {
        0x01 => SOCKS5_REPLY_GENERAL_FAILURE,
        0x02 => SOCKS5_REPLY_NOT_ALLOWED,
        0x03 => SOCKS5_REPLY_NETWORK_UNREACHABLE,
        0x04 => SOCKS5_REPLY_HOST_UNREACHABLE,
        0x05 => SOCKS5_REPLY_REFUSED,
        0x06 => SOCKS5_REPLY_TTL_EXPIRED,
        0x07 => SOCKS5_REPLY_COMMAND_UNSUPPORTED,
        0x08 => SOCKS5_REPLY_ADDRESS_UNSUPPORTED,
        _ => SOCKS5_REPLY_ERROR,
    }
}

/// 把目标 host 编码成 SOCKS5 地址字段:IP 字面量用 ATYP `0x01`/`0x04`,
/// 其余一律按域名的长度前缀 + UTF-8 发送(远端 DNS)。
fn socks5_address(host: &str) -> Result<Vec<u8>, String> {
    let host = host.trim();
    let host = host
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or(host);
    if host.is_empty() {
        return Err(SOCKS5_TARGET_ERROR.into());
    }
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(address)) => {
            let mut encoded = Vec::with_capacity(5);
            encoded.push(SOCKS5_ATYP_IPV4);
            encoded.extend_from_slice(&address.octets());
            Ok(encoded)
        }
        Ok(IpAddr::V6(address)) => {
            let mut encoded = Vec::with_capacity(17);
            encoded.push(SOCKS5_ATYP_IPV6);
            encoded.extend_from_slice(&address.octets());
            Ok(encoded)
        }
        Err(_) => {
            let bytes = host.as_bytes();
            if bytes.len() > u8::MAX as usize {
                return Err(SOCKS5_TARGET_TOO_LONG.into());
            }
            let mut encoded = Vec::with_capacity(2 + bytes.len());
            encoded.push(SOCKS5_ATYP_DOMAIN);
            encoded.push(bytes.len() as u8);
            encoded.extend_from_slice(bytes);
            Ok(encoded)
        }
    }
}

// ─── 统一入口 ─────────────────────────────────────────────────────────────

/// 解析后的 WebSocket 目标。
#[derive(Debug)]
struct WsTarget {
    url: Url,
    /// 裸 host(IPv6 不带方括号),用于 TCP 连接 / SNI / bypass 匹配。
    host: String,
    /// `host:port`(IPv6 带方括号),用于 CONNECT 与 `Host` 头。
    authority: String,
    port: u16,
    secure: bool,
}

fn parse_ws_target(raw: &str) -> Result<WsTarget, String> {
    let url = Url::parse(raw).map_err(|_| INVALID_WS_URL.to_string())?;
    let secure = match url.scheme() {
        "ws" => false,
        "wss" => true,
        _ => return Err(UNSUPPORTED_WS_SCHEME.into()),
    };
    let (host, authority_host) = match url.host() {
        Some(Host::Domain(domain)) => (domain.to_string(), domain.to_string()),
        Some(Host::Ipv4(address)) => (address.to_string(), address.to_string()),
        Some(Host::Ipv6(address)) => (address.to_string(), format!("[{address}]")),
        _ => return Err(MISSING_WS_HOST.into()),
    };
    if host.is_empty() {
        return Err(MISSING_WS_HOST.into());
    }
    let port = url
        .port_or_known_default()
        .ok_or_else(|| MISSING_WS_HOST.to_string())?;
    Ok(WsTarget {
        url,
        host,
        authority: format!("{authority_host}:{port}"),
        port,
        secure,
    })
}

/// 应用内 WebSocket 统一入口:代理 disabled / bypass 直连,enabled 走
/// HTTP(S) CONNECT 隧道或 SOCKS5;`wss` 在出口(直连或隧道)之上再做目标 TLS。
pub async fn connect_proxy_ws(url: &str) -> Result<WebSocketStream<BoxedProxyStream>, String> {
    connect_proxy_ws_inner(url, None, None, &[]).await
}

pub async fn connect_proxy_ws_for(
    scope: ProxyScope,
    url: &str,
) -> Result<WebSocketStream<BoxedProxyStream>, String> {
    connect_proxy_ws_inner(url, None, Some(scope), &[]).await
}

/// 与 [`connect_proxy_ws`] 相同,但允许传入 tungstenite 的
/// [`WebSocketConfig`](如 IM relay 的 `max_message_size` / `max_frame_size`)。
///
/// `config` 只在 `client_async_with_config` 中使用;`None` 保持既有
/// `connect_async` 的默认值。
pub async fn connect_proxy_ws_with_config(
    url: &str,
    config: Option<WebSocketConfig>,
) -> Result<WebSocketStream<BoxedProxyStream>, String> {
    connect_proxy_ws_inner(url, config, None, &[]).await
}

pub async fn connect_proxy_ws_for_with_config(
    scope: ProxyScope,
    url: &str,
    config: Option<WebSocketConfig>,
) -> Result<WebSocketStream<BoxedProxyStream>, String> {
    connect_proxy_ws_inner(url, config, Some(scope), &[]).await
}

/// 测试钩子:允许在 webpki-roots 之外追加测试自签根证书。
///
/// `#[cfg(test)]` 的追加逻辑保证了生产二进制即便误传证书也不会变更信任
/// 根;公开入口恒传空切片。
#[cfg(test)]
async fn connect_proxy_ws_with_roots(
    url: &str,
    extra_roots: &[&[u8]],
) -> Result<WebSocketStream<BoxedProxyStream>, String> {
    connect_proxy_ws_inner(url, None, None, extra_roots).await
}

#[cfg(test)]
thread_local! {
    /// 连接器测试(IM / relay)通过 [`trust_test_certificate`] 让当前线程
    /// 的 `connect_proxy_ws` 额外信任夹具自签证书。thread-local 保证与
    /// `target_certificate_errors_are_not_ignored` 等「必须失败」的用例
    /// 并行时互不影响(`#[tokio::test]` 默认 current_thread,任务与测试
    /// 同线程)。
    static TEST_TRUST_ROOTS: std::cell::RefCell<Vec<Vec<u8>>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// 让当前线程后续的代理感知 WS 连接额外信任测试夹具证书;guard drop
/// 时撤销。仅测试构建可见。
#[cfg(test)]
pub(crate) fn trust_test_certificate() -> TestTrustRootGuard {
    let certificate = super::proxy_test_support::test_certificate().cert_der;
    TEST_TRUST_ROOTS.with(|roots| roots.borrow_mut().push(certificate));
    TestTrustRootGuard
}

#[cfg(test)]
pub(crate) struct TestTrustRootGuard;

#[cfg(test)]
impl Drop for TestTrustRootGuard {
    fn drop(&mut self) {
        TEST_TRUST_ROOTS.with(|roots| {
            roots.borrow_mut().pop();
        });
    }
}

/// 目标是否命中隐式直连(localhost / 回环)。命中的长连接路由永不经过
/// 代理,调用方无需订阅代理代次:代理设置变化不可能改变它的路由。
pub(crate) fn target_bypasses_proxy(url: &str) -> bool {
    parse_ws_target(url)
        .map(|target| host_bypasses_proxy(&target.host, &AppProxyConfig::default()))
        .unwrap_or(false)
}

/// 等待代理代次变化;`changes` 为 None(目标隐式直连)时永不就绪。
/// 返回 true = 发生变化,false = 监听通道关闭。
pub(crate) async fn wait_proxy_change(changes: &mut Option<watch::Receiver<u64>>) -> bool {
    match changes {
        Some(changes) => changes.changed().await.is_ok(),
        None => std::future::pending::<bool>().await,
    }
}

async fn connect_proxy_ws_inner(
    url: &str,
    websocket_config: Option<WebSocketConfig>,
    scope: Option<ProxyScope>,
    extra_roots: &[&[u8]],
) -> Result<WebSocketStream<BoxedProxyStream>, String> {
    let target = parse_ws_target(url)?;

    // 测试进程里其他用例可能正持有代理运行态写锁;先等到稳定再读全局状态。
    #[cfg(test)]
    super::proxy_test_support::wait_for_proxy_runtime_stability();
    // Loading / Unavailable / 损坏配置一律 fail closed,绝不回退直连。
    // 原始错误可能带路径 / 用户名,统一映射为固定脱敏文案。
    let resolved = match scope {
        Some(scope) => current_resolved_for_scope(scope),
        None => current_resolved(),
    }
    .map_err(|_| PROXY_UNAVAILABLE_USER_MESSAGE.to_string())?;
    let config = resolved.config();
    let connector = connector_for(extra_roots)?;

    if !config.enabled || host_bypasses_proxy(&target.host, config) {
        let stream = connect_tcp(&target.host, target.port, TARGET_TCP_ERROR).await?;
        return finish_websocket(target, Box::new(stream), &connector, websocket_config).await;
    }

    let selected = resolved
        .endpoint_for_target(if target.secure {
            ProxyTargetScheme::Https
        } else {
            ProxyTargetScheme::Http
        })
        .map_err(|_| PROXY_UNAVAILABLE_USER_MESSAGE.to_string())?;
    let endpoint = &selected.endpoint;
    let auth = if endpoint.auth_enabled {
        let password = selected
            .password
            .ok_or_else(|| "HTTP 代理认证信息不可用".to_string())?;
        Some((endpoint.username.as_str(), password))
    } else {
        None
    };

    match selected.protocol {
        ProxyProtocol::Socks5 => {
            // 代理 host 本地解析(与 reqwest 的 socks5h 一致:只有目标
            // hostname 交给代理解析,代理服务器本身仍需本地可达)。
            let proxy_host = normalize_proxy_host(&endpoint.host)
                .map_err(|_| INVALID_PROXY_ADDRESS.to_string())?;
            let mut stream: BoxedProxyStream =
                Box::new(connect_tcp(&proxy_host, endpoint.port, PROXY_TCP_ERROR).await?);
            tokio::time::timeout(
                CONNECT_TIMEOUT,
                socks5_connect(&mut stream, &target.host, target.port, auth),
            )
            .await
            .map_err(|_| PROXY_SOCKS5_TIMEOUT.to_string())??;
            finish_websocket(target, stream, &connector, websocket_config).await
        }
        ProxyProtocol::Http | ProxyProtocol::Https => {
            // 与 reqwest adapter 共用同一份 host 归一化 / 校验:内嵌端口、
            // `%`、`\` 等非法形态在这里就失败,不会拖到 DNS/TLS 阶段。
            let proxy_host = normalize_proxy_host(&endpoint.host)
                .map_err(|_| INVALID_PROXY_ADDRESS.to_string())?;
            let mut stream: BoxedProxyStream =
                Box::new(connect_tcp(&proxy_host, endpoint.port, PROXY_TCP_ERROR).await?);
            if matches!(selected.protocol, ProxyProtocol::Https) {
                // HTTPS 代理:先对代理自身完成 TLS,再在 TLS 内发 CONNECT。
                let tls = tls_connect(&connector, &proxy_host, stream, PROXY_TLS_ERROR).await?;
                stream = Box::new(tls);
            }
            tokio::time::timeout(
                CONNECT_TIMEOUT,
                http_connect(&mut stream, &target.authority, auth),
            )
            .await
            .map_err(|_| PROXY_CONNECT_ERROR.to_string())??;
            finish_websocket(target, stream, &connector, websocket_config).await
        }
    }
}

/// 在直连 / 隧道出口之上补目标 TLS(仅 `wss`),然后执行 WebSocket 握手。
async fn finish_websocket(
    target: WsTarget,
    stream: BoxedProxyStream,
    connector: &TlsConnector,
    websocket_config: Option<WebSocketConfig>,
) -> Result<WebSocketStream<BoxedProxyStream>, String> {
    let stream: BoxedProxyStream = if target.secure {
        Box::new(tls_connect(connector, &target.host, stream, TARGET_TLS_ERROR).await?)
    } else {
        stream
    };
    let request = target
        .url
        .into_client_request()
        .map_err(|_| REQUEST_BUILD_ERROR.to_string())?;
    // config=None 时与既有 connect_async 的握手默认值完全一致。
    let (websocket, _response) =
        tokio_tungstenite::client_async_with_config(request, stream, websocket_config)
            .await
            .map_err(|_| HANDSHAKE_ERROR.to_string())?;
    Ok(websocket)
}

async fn connect_tcp(host: &str, port: u16, error: &'static str) -> Result<TcpStream, String> {
    tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect((host, port)))
        .await
        .map_err(|_| error.to_string())?
        .map_err(|_| error.to_string())
}

async fn tls_connect<IO>(
    connector: &TlsConnector,
    host: &str,
    stream: IO,
    error: &'static str,
) -> Result<TlsStream<IO>, String>
where
    IO: AsyncRead + AsyncWrite + Unpin,
{
    // `ServerName::try_from(String)` 同时接受 DNS 名与 IP(IPv6 传裸地址)。
    let server_name = ServerName::try_from(host.to_string()).map_err(|_| error.to_string())?;
    tokio::time::timeout(CONNECT_TIMEOUT, connector.connect(server_name, stream))
        .await
        .map_err(|_| error.to_string())?
        .map_err(|_| error.to_string())
}

/// 默认信任库连接器(webpki-roots)进程内只构建一次;`ws://` 直连
/// 也会走到这里,避免每条连接都重建根证书集合。
fn connector_for(extra_roots: &[&[u8]]) -> Result<TlsConnector, String> {
    // 连接器测试(IM / relay)可能在当前线程登记夹具自签根;这类连接器
    // 不能进默认缓存(信任集合与生产不同)。
    #[cfg(test)]
    {
        let thread_roots: Vec<Vec<u8>> = TEST_TRUST_ROOTS.with(|roots| roots.borrow().clone());
        if !thread_roots.is_empty() {
            let mut roots: Vec<&[u8]> = thread_roots.iter().map(Vec::as_slice).collect();
            roots.extend(extra_roots.iter().copied());
            return build_tls_connector(&roots);
        }
    }
    if extra_roots.is_empty() {
        static DEFAULT_CONNECTOR: OnceLock<TlsConnector> = OnceLock::new();
        if let Some(connector) = DEFAULT_CONNECTOR.get() {
            return Ok(connector.clone());
        }
        let connector = build_tls_connector(&[])?;
        return Ok(DEFAULT_CONNECTOR.get_or_init(|| connector).clone());
    }
    // 仅测试会传入额外根证书;这种连接器不能共享缓存。
    build_tls_connector(extra_roots)
}

/// 与 tokio-tungstenite 的 `rustls-tls-webpki-roots` feature 完全相同的
/// 信任库:webpki-roots,而非系统根证书。
fn build_tls_connector(extra_roots: &[&[u8]]) -> Result<TlsConnector, String> {
    ensure_crypto_provider();
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    // 生产构建里这一段被编译掉:不存在任何运行时追加信任根的开关。
    #[cfg(test)]
    for certificate in extra_roots {
        roots
            .add(rustls::pki_types::CertificateDer::from(
                (*certificate).to_vec(),
            ))
            .map_err(|_| TLS_TRUST_ERROR.to_string())?;
    }
    #[cfg(not(test))]
    let _ = extra_roots;

    let config = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(TlsConnector::from(Arc::new(config)))
}

/// ring provider 与应用 / kaya-cli 的选择一致;进程内只装一次。
fn ensure_crypto_provider() {
    static INSTALL_PROVIDER: Once = Once::new();
    INSTALL_PROVIDER.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, VecDeque};
    use std::net::{Ipv4Addr, SocketAddr};
    use std::pin::Pin;
    use std::sync::Arc;
    use std::task::{Context, Poll};
    use std::time::Duration;

    use futures_util::{SinkExt, StreamExt};
    use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
    use tokio::io::{AsyncReadExt, AsyncWriteExt, ReadBuf};
    use tokio::net::TcpListener;
    use tokio::task::JoinHandle;
    use tokio_rustls::TlsAcceptor;
    use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
    use tokio_tungstenite::tungstenite::Message;

    use super::{
        connect_proxy_ws, connect_proxy_ws_with_config, connect_proxy_ws_with_roots, http_connect,
        parse_ws_target, socks5_connect, AsyncProxyStream, PROXY_UNAVAILABLE_USER_MESSAGE,
        SOCKS5_AUTH_ERROR, SOCKS5_AUTH_METHOD_ERROR, SOCKS5_CREDENTIALS_TOO_LONG,
        SOCKS5_HANDSHAKE_ERROR, SOCKS5_REPLY_ADDRESS_UNSUPPORTED, SOCKS5_REPLY_COMMAND_UNSUPPORTED,
        SOCKS5_REPLY_ERROR, SOCKS5_REPLY_GENERAL_FAILURE, SOCKS5_REPLY_HOST_UNREACHABLE,
        SOCKS5_REPLY_NETWORK_UNREACHABLE, SOCKS5_REPLY_NOT_ALLOWED, SOCKS5_REPLY_REFUSED,
        SOCKS5_REPLY_TTL_EXPIRED, SOCKS5_TARGET_ERROR, SOCKS5_TARGET_TOO_LONG,
    };
    use crate::net::proxy::{
        install, install_unavailable, AppProxyConfig, ProxyEndpointConfig, ProxyProtocol,
        ResolvedProxyConfig,
    };
    use crate::net::proxy_test_support::{
        authenticated, expected_proxy_authorization, resolved, spawn_http_proxy,
        spawn_socks5_proxy, spawn_target, spawn_ws_target, test_certificate, ProxyAuth,
        ProxyRuntimeTestGuard, TestCertificate, WsTargetBehavior, PASSWORD, USERNAME,
    };

    // ─── 夹具 ─────────────────────────────────────────────────────────────

    struct RawResponder {
        addr: SocketAddr,
        task: JoinHandle<()>,
    }

    impl Drop for RawResponder {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    /// 收到任意请求头后原样写出 `response` 的裸 TCP 服务(构建畸形 CONNECT
    /// 响应,录制夹具不覆盖这些分支)。
    async fn spawn_raw_responder(response: Vec<u8>) -> RawResponder {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let mut request = [0_u8; 1024];
            let _ = stream.read(&mut request).await;
            let _ = stream.write_all(&response).await;
            let _ = stream.flush().await;
            // 显式关闭写端:不再用固定 sleep 维持连接,客户端读完缓冲数据
            // 后立即看到 EOF。
            let _ = stream.shutdown().await;
        });
        RawResponder { addr, task }
    }

    /// 按预置分块返回数据的读写流,用于确定性地制造读取边界
    /// (`\r\n\r\n` 跨 chunk),不依赖 TCP 合包时机。
    struct ChunkedStream {
        chunks: VecDeque<Vec<u8>>,
        written: Vec<u8>,
    }

    impl ChunkedStream {
        fn new(chunks: Vec<Vec<u8>>) -> Self {
            Self {
                chunks: chunks.into(),
                written: Vec::new(),
            }
        }

        /// 尚未被 `http_connect` 读走的字节。
        fn pending(&self) -> Vec<u8> {
            self.chunks.iter().flatten().copied().collect()
        }
    }

    impl tokio::io::AsyncRead for ChunkedStream {
        fn poll_read(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            let this = self.get_mut();
            let Some(chunk) = this.chunks.pop_front() else {
                return Poll::Ready(Ok(()));
            };
            let count = chunk.len().min(buf.remaining());
            buf.put_slice(&chunk[..count]);
            if count < chunk.len() {
                this.chunks.push_front(chunk[count..].to_vec());
            }
            Poll::Ready(Ok(()))
        }
    }

    impl tokio::io::AsyncWrite for ChunkedStream {
        fn poll_write(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            self.written.extend_from_slice(buf);
            Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    /// 脚本化 SOCKS5 服务端:按固定字节序列回应,并录制客户端 methods /
    /// RFC 1929 凭据 / CONNECT 请求。空 reply 表示写完(或未写)即关闭。
    #[derive(Clone)]
    struct Socks5Script {
        greeting_reply: Vec<u8>,
        auth_reply: Vec<u8>,
        connect_reply: Vec<u8>,
    }

    impl Socks5Script {
        fn success() -> Self {
            Self {
                greeting_reply: vec![5, 0],
                auth_reply: vec![1, 0],
                connect_reply: vec![5, 0, 0, 1, 0, 0, 0, 0, 0, 0],
            }
        }

        fn auth_success() -> Self {
            Self {
                greeting_reply: vec![5, 2],
                ..Self::success()
            }
        }
    }

    #[derive(Clone, Default)]
    struct Socks5Captured {
        methods: Vec<u8>,
        auth: Option<(Vec<u8>, Vec<u8>)>,
        request: Vec<u8>,
    }

    struct Socks5Recorder {
        addr: SocketAddr,
        captured: Arc<std::sync::Mutex<Socks5Captured>>,
        task: JoinHandle<()>,
    }

    impl Socks5Recorder {
        fn captured(&self) -> Socks5Captured {
            self.captured.lock().unwrap().clone()
        }
    }

    impl Drop for Socks5Recorder {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    async fn spawn_socks5_script(script: Socks5Script) -> Socks5Recorder {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let captured = Arc::new(std::sync::Mutex::new(Socks5Captured::default()));
        let task_captured = captured.clone();
        let task = tokio::spawn(async move {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let _ = serve_socks5_script(&mut stream, script, task_captured).await;
        });
        Socks5Recorder {
            addr,
            captured,
            task,
        }
    }

    async fn serve_socks5_script(
        stream: &mut tokio::net::TcpStream,
        script: Socks5Script,
        captured: Arc<std::sync::Mutex<Socks5Captured>>,
    ) -> std::io::Result<()> {
        let mut greeting_header = [0_u8; 2];
        stream.read_exact(&mut greeting_header).await?;
        let mut methods = vec![0_u8; greeting_header[1] as usize];
        stream.read_exact(&mut methods).await?;
        captured.lock().unwrap().methods = methods;

        if script.greeting_reply.is_empty() {
            let _ = stream.shutdown().await;
            return Ok(());
        }
        stream.write_all(&script.greeting_reply).await?;
        // 不完整的 greeting reply(例如只回 1 字节)必须立即关连接,
        // 否则双方都在等对方发下一段数据。
        if script.greeting_reply.len() < 2 {
            let _ = stream.shutdown().await;
            return Ok(());
        }

        if script.greeting_reply.get(1) == Some(&2) {
            let mut auth_header = [0_u8; 2];
            stream.read_exact(&mut auth_header).await?;
            let mut username = vec![0_u8; auth_header[1] as usize];
            stream.read_exact(&mut username).await?;
            let mut password_len = [0_u8; 1];
            stream.read_exact(&mut password_len).await?;
            let mut password = vec![0_u8; password_len[0] as usize];
            stream.read_exact(&mut password).await?;
            captured.lock().unwrap().auth = Some((username, password));

            if script.auth_reply.is_empty() {
                let _ = stream.shutdown().await;
                return Ok(());
            }
            stream.write_all(&script.auth_reply).await?;
            if script.auth_reply.as_slice() != [1, 0] {
                let _ = stream.shutdown().await;
                return Ok(());
            }
        }

        let mut request_header = [0_u8; 4];
        stream.read_exact(&mut request_header).await?;
        let mut request = request_header.to_vec();
        let address_len = match request_header[3] {
            1 => 4,
            4 => 16,
            3 => {
                let mut length = [0_u8; 1];
                stream.read_exact(&mut length).await?;
                request.push(length[0]);
                usize::from(length[0])
            }
            _ => return Ok(()),
        };
        let mut address = vec![0_u8; address_len];
        stream.read_exact(&mut address).await?;
        let mut port = [0_u8; 2];
        stream.read_exact(&mut port).await?;

        request.extend_from_slice(&address);
        request.extend_from_slice(&port);
        captured.lock().unwrap().request = request;

        stream.write_all(&script.connect_reply).await?;
        let _ = stream.shutdown().await;
        Ok(())
    }

    async fn run_socks5(
        auth: Option<(&str, &str)>,
        host: &str,
        port: u16,
        script: Socks5Script,
    ) -> (Result<(), String>, Socks5Captured) {
        let recorder = spawn_socks5_script(script).await;
        let mut stream = tokio::net::TcpStream::connect(recorder.addr).await.unwrap();
        // 回归时协议/夹具若互相等待,这里必须有界失败,不能挂住整套测试。
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            socks5_connect(&mut stream, host, port, auth),
        )
        .await
        .expect("SOCKS5 测试握手超时(疑似协议/夹具死锁)");
        let captured = recorder.captured();
        drop(recorder);
        (result, captured)
    }

    fn assert_socks5_error_sanitized(error: &str) {
        assert_sanitized(error);
        assert!(
            !error.contains("target.test"),
            "错误泄露了目标 host: {error}"
        );
        assert!(!error.contains("/Users/"), "错误泄露了配置路径: {error}");
    }

    struct WsServer {
        addr: SocketAddr,
        hits: Arc<std::sync::atomic::AtomicUsize>,
        task: JoinHandle<()>,
    }
    impl WsServer {
        fn assert_no_connections(&self) {
            assert_eq!(
                self.hits.load(std::sync::atomic::Ordering::SeqCst),
                0,
                "目标不应收到连接"
            );
        }
    }

    impl Drop for WsServer {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    fn tls_acceptor(certificate: &TestCertificate) -> TlsAcceptor {
        let cert = rustls::pki_types::CertificateDer::from(certificate.cert_der.clone());
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(certificate.key_der.clone()));
        let config = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![cert], key)
            .unwrap();
        TlsAcceptor::from(Arc::new(config))
    }

    /// 单连接 WebSocket echo 服务;可选 TLS(证明 `wss` 目标确实做了 TLS)。
    async fn spawn_ws_echo(certificate: Option<TestCertificate>) -> WsServer {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let task_hits = hits.clone();
        let task = tokio::spawn(async move {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            task_hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            match certificate {
                Some(certificate) => {
                    let Ok(tls) = tls_acceptor(&certificate).accept(stream).await else {
                        return;
                    };
                    let Ok(websocket) = tokio_tungstenite::accept_async(tls).await else {
                        return;
                    };
                    echo_websocket(websocket).await;
                }
                None => {
                    let Ok(websocket) = tokio_tungstenite::accept_async(stream).await else {
                        return;
                    };
                    echo_websocket(websocket).await;
                }
            }
        });
        WsServer { addr, hits, task }
    }

    async fn echo_websocket<S>(websocket: tokio_tungstenite::WebSocketStream<S>)
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    {
        let (mut sink, mut stream) = websocket.split();
        while let Some(Ok(message)) = stream.next().await {
            if message.is_text() && sink.send(message).await.is_err() {
                return;
            }
        }
    }

    fn assert_sanitized(error: &str) {
        assert!(!error.contains(PASSWORD), "错误泄露了代理密码: {error}");
        assert!(!error.contains(USERNAME), "错误泄露了代理用户名: {error}");
    }

    // ─── CONNECT 协议 ─────────────────────────────────────────────────────

    #[tokio::test]
    async fn connect_request_has_target_authority_and_host_header() {
        let _target = spawn_target(None).await;
        let mut proxy = spawn_http_proxy(None, ProxyAuth::None).await;
        let authority = format!("target.test:{}", _target.addr.port());

        let mut stream = tokio::net::TcpStream::connect(proxy.addr).await.unwrap();
        http_connect(&mut stream, &authority, None).await.unwrap();

        let request = proxy.request();
        assert!(
            request.starts_with(&format!("CONNECT {authority} HTTP/1.1\r\n")),
            "CONNECT 行不正确: {request}"
        );
        assert!(
            request.contains(&format!("\r\nHost: {authority}\r\n")),
            "Host 头不正确: {request}"
        );
        assert!(!request.contains("Proxy-Authorization"));
    }

    #[tokio::test]
    async fn connect_request_carries_basic_auth_when_configured() {
        let _target = spawn_target(None).await;
        let mut proxy = spawn_http_proxy(None, ProxyAuth::Require).await;
        let authority = format!("target.test:{}", _target.addr.port());

        let mut stream = tokio::net::TcpStream::connect(proxy.addr).await.unwrap();
        http_connect(&mut stream, &authority, Some((USERNAME, PASSWORD)))
            .await
            .unwrap();

        let request = proxy.request();
        assert!(request.contains(&expected_proxy_authorization()));
        assert!(!request.contains(PASSWORD));
    }

    #[tokio::test]
    async fn http_407_is_reported_as_explicit_auth_error() {
        let _target = spawn_target(None).await;
        let proxy = spawn_http_proxy(None, ProxyAuth::Reject).await;
        let authority = format!("target.test:{}", _target.addr.port());

        let mut stream = tokio::net::TcpStream::connect(proxy.addr).await.unwrap();
        let error = http_connect(&mut stream, &authority, Some((USERNAME, PASSWORD)))
            .await
            .unwrap_err();

        assert!(error.contains("407"), "应包含 407: {error}");
        assert!(error.contains("认证"), "应说明认证失败: {error}");
        assert_sanitized(&error);
    }

    #[tokio::test]
    async fn non_200_connect_reply_does_not_fall_back_to_direct() {
        let target = spawn_target(None).await;
        let responder =
            spawn_raw_responder(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n".to_vec())
                .await;

        let mut stream = tokio::net::TcpStream::connect(responder.addr)
            .await
            .unwrap();
        let error = http_connect(
            &mut stream,
            &format!("target.test:{}", target.addr.port()),
            None,
        )
        .await
        .unwrap_err();

        assert!(error.contains("502"), "应包含代理状态码: {error}");
        target.assert_no_request();
    }

    #[tokio::test]
    async fn oversized_connect_response_headers_are_rejected() {
        let mut response = b"HTTP/1.1 200 Connection Established\r\nX-Fill: ".to_vec();
        response.resize(17 * 1024, b'a');
        let responder = spawn_raw_responder(response).await;

        let mut stream = tokio::net::TcpStream::connect(responder.addr)
            .await
            .unwrap();
        let error = http_connect(&mut stream, "target.test:443", None)
            .await
            .unwrap_err();

        assert!(error.contains("过大"), "应说明响应头超限: {error}");
    }

    #[tokio::test]
    async fn tunnel_bytes_before_header_end_are_rejected() {
        let responder =
            spawn_raw_responder(b"HTTP/1.1 200 Connection Established\r\n\r\nEARLY-DATA".to_vec())
                .await;

        let mut stream = tokio::net::TcpStream::connect(responder.addr)
            .await
            .unwrap();
        let error = http_connect(&mut stream, "target.test:443", None)
            .await
            .unwrap_err();

        assert!(
            error.contains("隧道数据"),
            "应拒绝提前到达的隧道字节: {error}"
        );
    }

    #[tokio::test]
    async fn header_terminator_may_span_read_chunks() {
        // 关键边界:`\r\n\r\n` 被拆到两次读取(第一块以 `\r\n\r` 结尾)。
        let response = b"HTTP/1.1 200 Connection Established\r\nX-Split: yes\r\n\r\n";
        let split = response.len() - 1;
        let mut stream =
            ChunkedStream::new(vec![response[..split].to_vec(), response[split..].to_vec()]);

        http_connect(&mut stream, "target.test:443", None)
            .await
            .unwrap();

        assert!(
            stream
                .written
                .starts_with(b"CONNECT target.test:443 HTTP/1.1\r\n"),
            "应先写出 CONNECT 请求"
        );
    }

    #[tokio::test]
    async fn tunnel_bytes_in_a_later_chunk_stay_for_the_websocket_handshake() {
        // 与上面的注释契约一致:跨读取边界到达的字节不被消费,留在 socket。
        let mut stream = ChunkedStream::new(vec![
            b"HTTP/1.1 200 Connection Established\r\n\r\n".to_vec(),
            b"EARLY-DATA".to_vec(),
        ]);

        http_connect(&mut stream, "target.test:443", None)
            .await
            .unwrap();

        assert_eq!(stream.pending(), b"EARLY-DATA".to_vec());
    }

    // ─── SOCKS5 协议 ──────────────────────────────────────────────────────

    #[tokio::test]
    async fn socks5_without_credentials_only_offers_the_no_auth_method() {
        let (result, captured) =
            run_socks5(None, "target.test", 8080, Socks5Script::success()).await;

        result.unwrap();
        assert_eq!(captured.methods, vec![0x00]);
    }

    #[tokio::test]
    async fn socks5_with_credentials_offers_both_methods_and_sends_rfc1929() {
        let (result, captured) = run_socks5(
            Some((USERNAME, PASSWORD)),
            "target.test",
            8080,
            Socks5Script::auth_success(),
        )
        .await;

        result.unwrap();
        assert_eq!(captured.methods, vec![0x00, 0x02]);
        let (username, password) = captured.auth.expect("必须发送 RFC 1929 凭据");
        assert_eq!(username, USERNAME.as_bytes());
        assert_eq!(password, PASSWORD.as_bytes());
    }

    #[tokio::test]
    async fn socks5_server_may_choose_no_auth_even_when_credentials_are_configured() {
        // RFC 1928 合法降级:客户端同时声明 0x00/0x02,服务端选 0x00,
        // 本次连接不再发送 RFC 1929 凭据(curl 同款行为)。
        let (result, captured) = run_socks5(
            Some((USERNAME, PASSWORD)),
            "target.test",
            8080,
            Socks5Script::success(),
        )
        .await;

        result.unwrap();
        assert_eq!(captured.methods, vec![0x00, 0x02]);
        assert!(captured.auth.is_none(), "服务端选 no-auth 时不应发送凭据");
        assert_eq!(captured.request[3], 0x03, "仍应按域名发送 CONNECT");
    }

    #[tokio::test]
    async fn socks5_authentication_failure_is_reported_without_leaking_credentials() {
        let script = Socks5Script {
            greeting_reply: vec![5, 2],
            auth_reply: vec![1, 1],
            connect_reply: Vec::new(),
        };
        let (result, captured) =
            run_socks5(Some((USERNAME, PASSWORD)), "target.test", 8080, script).await;

        let error = result.unwrap_err();
        assert_eq!(error, SOCKS5_AUTH_ERROR);
        assert_socks5_error_sanitized(&error);
        assert!(captured.auth.is_some(), "认证失败前凭据必须已按协议发送");
    }

    #[tokio::test]
    async fn socks5_unacceptable_or_unoffered_auth_method_is_rejected() {
        // 服务端返回 0xFF。
        let script = Socks5Script {
            greeting_reply: vec![5, 0xFF],
            connect_reply: Vec::new(),
            ..Socks5Script::success()
        };
        let (result, _) = run_socks5(Some((USERNAME, PASSWORD)), "target.test", 8080, script).await;
        let error = result.unwrap_err();
        assert_eq!(error, SOCKS5_AUTH_METHOD_ERROR);
        assert_socks5_error_sanitized(&error);

        // 客户端未声明 username/password,服务端却选中 0x02。
        let script = Socks5Script {
            greeting_reply: vec![5, 2],
            connect_reply: Vec::new(),
            ..Socks5Script::success()
        };
        let (result, _) = run_socks5(None, "target.test", 8080, script).await;
        let error = result.unwrap_err();
        assert_eq!(error, SOCKS5_AUTH_METHOD_ERROR);
        assert_socks5_error_sanitized(&error);
    }

    #[tokio::test]
    async fn socks5_connect_request_encodes_ipv4_ipv6_and_domain_targets() {
        let ipv4_port = 8080_u16;
        let ipv4 = vec![
            5,
            1,
            0,
            1,
            192,
            0,
            2,
            10,
            (ipv4_port >> 8) as u8,
            (ipv4_port & 0xff) as u8,
        ];

        let ipv6_port = 8443_u16;
        let mut ipv6: Vec<u8> = vec![
            5, 1, 0, 4, 0x20, 0x01, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x01,
        ];
        ipv6.extend_from_slice(&ipv6_port.to_be_bytes());

        let domain_port = 443_u16;
        let mut domain: Vec<u8> = vec![5, 1, 0, 3, 11];
        domain.extend_from_slice(b"target.test");
        domain.extend_from_slice(&domain_port.to_be_bytes());

        for (host, port, expected) in [
            ("192.0.2.10", ipv4_port, ipv4),
            ("2001:db8::1", ipv6_port, ipv6.clone()),
            ("[2001:db8::1]", ipv6_port, ipv6),
            ("target.test", domain_port, domain),
        ] {
            let (result, captured) = run_socks5(None, host, port, Socks5Script::success()).await;
            result.unwrap();
            assert_eq!(captured.request, expected, "host={host}");
        }

        // 空主机(含只有方括号的形态)必须在发送 CONNECT 前拒绝。
        for host in ["", "[]"] {
            let (result, _) = run_socks5(None, host, 8080, Socks5Script::success()).await;
            let error = result.unwrap_err();
            assert_eq!(error, SOCKS5_TARGET_ERROR, "host={host:?}");
            assert_socks5_error_sanitized(&error);
        }
    }

    #[tokio::test]
    async fn socks5_non_zero_reply_codes_are_rejected_with_classified_messages() {
        let expected = [
            (1_u8, SOCKS5_REPLY_GENERAL_FAILURE),
            (2, SOCKS5_REPLY_NOT_ALLOWED),
            (3, SOCKS5_REPLY_NETWORK_UNREACHABLE),
            (4, SOCKS5_REPLY_HOST_UNREACHABLE),
            (5, SOCKS5_REPLY_REFUSED),
            (6, SOCKS5_REPLY_TTL_EXPIRED),
            (7, SOCKS5_REPLY_COMMAND_UNSUPPORTED),
            (8, SOCKS5_REPLY_ADDRESS_UNSUPPORTED),
        ];
        for (code, message) in expected {
            let script = Socks5Script {
                greeting_reply: vec![5, 0],
                connect_reply: vec![5, code, 0, 1, 127, 0, 0, 1, 0, 0],
                ..Socks5Script::success()
            };
            let (result, _) = run_socks5(None, "target.test", 8080, script).await;
            let error = result.unwrap_err();
            assert_eq!(error, message, "reply code={code}");
            assert_socks5_error_sanitized(&error);
        }
        assert_eq!(
            SOCKS5_REPLY_COMMAND_UNSUPPORTED, "SOCKS5 代理不支持 CONNECT 命令",
            "0x07 必须明确表示命令不支持"
        );
    }

    #[tokio::test]
    async fn socks5_non_zero_reply_reserved_byte_is_rejected() {
        let script = Socks5Script {
            greeting_reply: vec![5, 0],
            connect_reply: vec![5, 0, 1, 1, 127, 0, 0, 1, 0, 0],
            ..Socks5Script::success()
        };
        let (result, _) = run_socks5(None, "target.test", 8080, script).await;
        let error = result.unwrap_err();
        assert_eq!(error, SOCKS5_REPLY_ERROR);
        assert_socks5_error_sanitized(&error);
    }

    #[tokio::test]
    async fn socks5_unknown_reply_address_type_is_rejected() {
        let script = Socks5Script {
            greeting_reply: vec![5, 0],
            connect_reply: vec![5, 0, 0, 5, 0, 0, 0, 0],
            ..Socks5Script::success()
        };
        let (result, _) = run_socks5(None, "target.test", 8080, script).await;
        let error = result.unwrap_err();
        assert_eq!(error, SOCKS5_REPLY_ERROR);
        assert_socks5_error_sanitized(&error);
    }

    #[tokio::test]
    async fn socks5_short_reads_return_errors_without_panicking() {
        let cases = [
            // greeting 阶段 EOF / 只读到一半。
            (
                Socks5Script {
                    greeting_reply: Vec::new(),
                    ..Socks5Script::success()
                },
                SOCKS5_HANDSHAKE_ERROR,
            ),
            (
                Socks5Script {
                    greeting_reply: vec![5],
                    ..Socks5Script::success()
                },
                SOCKS5_HANDSHAKE_ERROR,
            ),
            // RFC 1929 认证 reply 只读到一半。
            (
                Socks5Script {
                    greeting_reply: vec![5, 2],
                    auth_reply: vec![1],
                    ..Socks5Script::success()
                },
                SOCKS5_AUTH_ERROR,
            ),
            // CONNECT reply:头 / IPv4 地址 / 变长 domain 中途 EOF。
            (
                Socks5Script {
                    greeting_reply: vec![5, 0],
                    connect_reply: vec![5],
                    ..Socks5Script::success()
                },
                SOCKS5_REPLY_ERROR,
            ),
            (
                Socks5Script {
                    greeting_reply: vec![5, 0],
                    connect_reply: vec![5, 0, 0, 1, 127, 0],
                    ..Socks5Script::success()
                },
                SOCKS5_REPLY_ERROR,
            ),
            (
                Socks5Script {
                    greeting_reply: vec![5, 0],
                    connect_reply: vec![5, 0, 0, 3, 5, b'a', b'b'],
                    ..Socks5Script::success()
                },
                SOCKS5_REPLY_ERROR,
            ),
        ];

        for (script, expected) in cases {
            let (result, _) =
                run_socks5(Some((USERNAME, PASSWORD)), "target.test", 8080, script).await;
            let error = result.unwrap_err();
            assert_eq!(error, expected);
            assert_socks5_error_sanitized(&error);
        }
    }

    #[tokio::test]
    async fn socks5_rejects_oversized_credentials_and_domain_targets() {
        let oversized = "a".repeat(256);

        let (result, _) = run_socks5(
            Some((&oversized, PASSWORD)),
            "target.test",
            8080,
            Socks5Script::auth_success(),
        )
        .await;
        let error = result.unwrap_err();
        assert_eq!(error, SOCKS5_CREDENTIALS_TOO_LONG);
        assert_socks5_error_sanitized(&error);

        let (result, _) = run_socks5(None, &oversized, 8080, Socks5Script::success()).await;
        let error = result.unwrap_err();
        assert_eq!(error, SOCKS5_TARGET_TOO_LONG);
        assert_socks5_error_sanitized(&error);
    }

    // ─── 统一入口 ─────────────────────────────────────────────────────────

    #[tokio::test]
    async fn websocket_handshake_completes_through_http_connect_tunnel() {
        let _runtime = ProxyRuntimeTestGuard::new();
        let target = spawn_ws_echo(None).await;
        let mut proxy = spawn_http_proxy(None, ProxyAuth::None).await;
        install(resolved(ProxyProtocol::Http, proxy.addr.port()));

        let url = format!("ws://target.test:{}/chat", target.addr.port());
        let mut websocket = connect_proxy_ws(&url).await.unwrap();
        websocket
            .send(Message::Text("through-tunnel".into()))
            .await
            .unwrap();
        let echoed = websocket.next().await.unwrap().unwrap();
        assert_eq!(echoed, Message::Text("through-tunnel".into()));

        let request = proxy.request();
        assert!(
            request.starts_with(&format!(
                "CONNECT target.test:{} HTTP/1.1",
                target.addr.port()
            )),
            "代理应收到 CONNECT: {request}"
        );
        assert!(!request.contains("Proxy-Authorization"));
    }

    #[tokio::test]
    async fn websocket_config_is_forwarded_to_the_handshake() {
        let _runtime = ProxyRuntimeTestGuard::new();
        let target = spawn_ws_echo(None).await;
        let mut proxy = spawn_http_proxy(None, ProxyAuth::None).await;
        install(resolved(ProxyProtocol::Http, proxy.addr.port()));

        // 只给 4 字节上限:服务端回显 5 字节消息时必须被 tungstenite 拒绝,
        // 证明 config 真的传到了 client_async_with_config。
        let websocket_config = WebSocketConfig::default().max_message_size(Some(4));
        let url = format!("ws://target.test:{}/configured", target.addr.port());
        let mut websocket = connect_proxy_ws_with_config(&url, Some(websocket_config))
            .await
            .unwrap();
        websocket.send(Message::Text("hello".into())).await.unwrap();
        let received = websocket.next().await.expect("应产生消息事件");
        assert!(received.is_err(), "超过 max_message_size 应返回错误");

        assert!(proxy.request().starts_with(&format!(
            "CONNECT target.test:{} HTTP/1.1",
            target.addr.port()
        )));
    }

    #[tokio::test]
    async fn wss_through_http_proxy_adds_target_tls() {
        let _runtime = ProxyRuntimeTestGuard::new();
        let certificate = test_certificate();
        let target = spawn_ws_echo(Some(certificate.clone())).await;
        let mut proxy = spawn_http_proxy(None, ProxyAuth::None).await;
        install(resolved(ProxyProtocol::Http, proxy.addr.port()));

        let url = format!("wss://target.test:{}/secure", target.addr.port());
        let mut websocket = connect_proxy_ws_with_roots(&url, &[&certificate.cert_der])
            .await
            .unwrap();
        websocket
            .send(Message::Text("secure".into()))
            .await
            .unwrap();
        let echoed = websocket.next().await.unwrap().unwrap();
        assert_eq!(echoed, Message::Text("secure".into()));
        assert!(proxy.request().starts_with("CONNECT target.test:"));
    }

    #[tokio::test]
    async fn ws_through_socks5_uses_remote_dns_and_completes_handshake() {
        let _runtime = ProxyRuntimeTestGuard::new();
        let target = spawn_ws_echo(None).await;
        let mut proxy = spawn_socks5_proxy().await;
        install(authenticated(resolved(
            ProxyProtocol::Socks5,
            proxy.addr.port(),
        )));

        // target.test 在本机不可解析:只有 SOCKS5 代理按域名(远端 DNS)
        // 转发才能成功。若实现退化为本地解析,这里会直接失败。
        let url = format!("ws://target.test:{}/socks", target.addr.port());
        let mut websocket = connect_proxy_ws(&url).await.unwrap();
        websocket
            .send(Message::Text("through-socks5".into()))
            .await
            .unwrap();
        let echoed = websocket.next().await.unwrap().unwrap();
        assert_eq!(echoed, Message::Text("through-socks5".into()));

        assert_eq!(proxy.request(), "target.test");
        assert_eq!(
            target.hits.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "目标应恰好收到一次连接"
        );
    }

    #[tokio::test]
    async fn wss_through_socks5_adds_target_tls() {
        let _runtime = ProxyRuntimeTestGuard::new();
        let certificate = test_certificate();
        let target = spawn_ws_echo(Some(certificate.clone())).await;
        let mut proxy = spawn_socks5_proxy().await;
        install(authenticated(resolved(
            ProxyProtocol::Socks5,
            proxy.addr.port(),
        )));

        let url = format!("wss://target.test:{}/secure", target.addr.port());
        let mut websocket = connect_proxy_ws_with_roots(&url, &[&certificate.cert_der])
            .await
            .unwrap();
        websocket
            .send(Message::Text("socks5-tls".into()))
            .await
            .unwrap();
        let echoed = websocket.next().await.unwrap().unwrap();
        assert_eq!(echoed, Message::Text("socks5-tls".into()));

        // SOCKS5 之后仍以域名完成目标 TLS(证书 SAN=target.test)。
        assert_eq!(proxy.request(), "target.test");
    }

    #[tokio::test]
    async fn https_proxy_terminates_tls_before_sending_connect() {
        let _runtime = ProxyRuntimeTestGuard::new();
        let certificate = test_certificate();
        let target = spawn_ws_echo(None).await;
        let mut proxy = spawn_http_proxy(Some(certificate.clone()), ProxyAuth::None).await;
        let mut config = resolved(ProxyProtocol::Https, proxy.addr.port())
            .config()
            .clone();
        // 测试证书 SAN 含 localhost;生产仍严格校验代理自身的 TLS。
        config.host = "localhost".into();
        install(ResolvedProxyConfig::new(config, None).unwrap());

        let url = format!("ws://target.test:{}/via-tls-proxy", target.addr.port());
        let mut websocket = connect_proxy_ws_with_roots(&url, &[&certificate.cert_der])
            .await
            .unwrap();
        websocket
            .send(Message::Text("tls-proxy".into()))
            .await
            .unwrap();
        let echoed = websocket.next().await.unwrap().unwrap();
        assert_eq!(echoed, Message::Text("tls-proxy".into()));

        assert!(
            proxy.request().starts_with("CONNECT target.test:"),
            "TLS 代理必须先完成握手再收到 CONNECT"
        );
    }

    #[tokio::test]
    async fn advanced_ws_targets_use_specific_endpoints_then_socks5_fallback() {
        let _runtime = ProxyRuntimeTestGuard::new();
        let certificate = test_certificate();
        let mut plain = spawn_ws_target(None, WsTargetBehavior::Silence).await;
        let mut secure =
            spawn_ws_target(Some(certificate.clone()), WsTargetBehavior::Silence).await;
        let mut http_proxy = spawn_http_proxy(None, ProxyAuth::None).await;
        let mut https_proxy = spawn_http_proxy(Some(certificate.clone()), ProxyAuth::None).await;
        let mut socks_proxy = spawn_socks5_proxy().await;
        let http_port = http_proxy.addr.port();
        let https_port = https_proxy.addr.port();
        let socks_port = socks_proxy.addr.port();
        let endpoint =
            |protocol: ProxyProtocol, enabled: bool, port: u16, auth: bool| ProxyEndpointConfig {
                enabled,
                host: if protocol == ProxyProtocol::Https {
                    "localhost".into()
                } else {
                    "127.0.0.1".into()
                },
                port,
                auth_enabled: auth,
                username: if auth { USERNAME.into() } else { String::new() },
            };
        let install_advanced = |http_enabled: bool, https_enabled: bool, socks_enabled: bool| {
            install(
                ResolvedProxyConfig::new_with_passwords(
                    AppProxyConfig {
                        enabled: true,
                        per_protocol: true,
                        http: endpoint(ProxyProtocol::Http, http_enabled, http_port, false),
                        https: endpoint(ProxyProtocol::Https, https_enabled, https_port, false),
                        socks5: endpoint(ProxyProtocol::Socks5, socks_enabled, socks_port, true),
                        ..AppProxyConfig::default()
                    },
                    None,
                    BTreeMap::from([(ProxyProtocol::Socks5, PASSWORD.into())]),
                )
                .unwrap(),
            );
        };
        install_advanced(true, true, true);

        let ws = connect_proxy_ws_with_roots(
            &format!("ws://plain.test:{}/advanced-http", plain.addr.port()),
            &[&certificate.cert_der],
        )
        .await
        .unwrap();
        drop(ws);
        let wss = connect_proxy_ws_with_roots(
            &format!("wss://target.test:{}/advanced-https", secure.addr.port()),
            &[&certificate.cert_der],
        )
        .await
        .unwrap();
        drop(wss);
        assert!(http_proxy.request().starts_with("CONNECT plain.test:"));
        assert!(https_proxy.request().starts_with("CONNECT target.test:"));
        socks_proxy.assert_no_request();
        assert!(plain.request().starts_with("GET /advanced-http"));
        assert!(secure.request().starts_with("GET /advanced-https"));

        // HTTP + SOCKS5：HTTPS 目标走通用 SOCKS5，而不是 HTTP 端点。
        install_advanced(true, false, true);
        let socks_over_http = connect_proxy_ws_with_roots(
            &format!(
                "wss://target.test:{}/advanced-socks-precedence",
                secure.addr.port()
            ),
            &[&certificate.cert_der],
        )
        .await
        .unwrap();
        drop(socks_over_http);
        assert_eq!(socks_proxy.request(), "target.test");
        assert!(secure
            .request()
            .starts_with("GET /advanced-socks-precedence"));
        assert!(http_proxy.requests.is_empty());

        // 没有 SOCKS5 时，HTTP 端点作为 HTTPS 目标的最后回退。
        install_advanced(true, false, false);
        let http_fallback = connect_proxy_ws_with_roots(
            &format!(
                "wss://target.test:{}/advanced-http-connect",
                secure.addr.port()
            ),
            &[&certificate.cert_der],
        )
        .await
        .unwrap();
        drop(http_fallback);
        assert!(http_proxy.request().starts_with("CONNECT target.test:"));
        assert!(secure.request().starts_with("GET /advanced-http-connect"));

        install_advanced(false, false, true);
        let socks_fallback = connect_proxy_ws_with_roots(
            &format!("wss://target.test:{}/advanced-socks", secure.addr.port()),
            &[&certificate.cert_der],
        )
        .await
        .unwrap();
        drop(socks_fallback);
        assert_eq!(socks_proxy.request(), "target.test");
        assert!(secure.request().starts_with("GET /advanced-socks"));
        assert_eq!(
            https_proxy.hits.load(std::sync::atomic::Ordering::SeqCst),
            1
        );
    }

    #[tokio::test]
    async fn target_certificate_errors_are_not_ignored() {
        let _runtime = ProxyRuntimeTestGuard::new();
        let certificate = test_certificate();
        let target = spawn_ws_echo(Some(certificate)).await;
        let mut proxy = spawn_http_proxy(None, ProxyAuth::Require).await;
        install(authenticated(resolved(
            ProxyProtocol::Http,
            proxy.addr.port(),
        )));

        let url = format!("wss://target.test:{}/untrusted", target.addr.port());
        let error = connect_proxy_ws(&url).await.err().expect("连接应失败");

        assert!(error.contains("TLS"), "应为目标 TLS 错误: {error}");
        assert_sanitized(&error);
        // 认证凭据确实发给了代理,但错误字符串里不出现。
        assert!(proxy.request().contains(&expected_proxy_authorization()));
    }

    #[tokio::test]
    async fn loopback_target_bypasses_enabled_proxy() {
        let _runtime = ProxyRuntimeTestGuard::new();
        let target = spawn_ws_echo(None).await;
        let proxy = spawn_http_proxy(None, ProxyAuth::None).await;
        install(authenticated(resolved(
            ProxyProtocol::Http,
            proxy.addr.port(),
        )));

        let url = format!("ws://127.0.0.1:{}/loopback", target.addr.port());
        let mut websocket = connect_proxy_ws(&url).await.unwrap();
        websocket
            .send(Message::Text("direct".into()))
            .await
            .unwrap();
        let echoed = websocket.next().await.unwrap().unwrap();
        assert_eq!(echoed, Message::Text("direct".into()));

        proxy.assert_no_request();
    }

    #[tokio::test]
    async fn loopback_target_bypasses_enabled_socks5_proxy() {
        let _runtime = ProxyRuntimeTestGuard::new();
        let target = spawn_ws_echo(None).await;
        let proxy = spawn_socks5_proxy().await;
        install(authenticated(resolved(
            ProxyProtocol::Socks5,
            proxy.addr.port(),
        )));

        let url = format!("ws://127.0.0.1:{}/loopback-socks", target.addr.port());
        let mut websocket = connect_proxy_ws(&url).await.unwrap();
        websocket
            .send(Message::Text("direct-socks".into()))
            .await
            .unwrap();
        let echoed = websocket.next().await.unwrap().unwrap();
        assert_eq!(echoed, Message::Text("direct-socks".into()));

        proxy.assert_no_request();
    }

    #[tokio::test]
    async fn disabled_proxy_connects_directly_without_touching_the_proxy() {
        // Guard 在 Drop 时也恢复 Direct;这里显式保持 disabled 语义。
        let _runtime = ProxyRuntimeTestGuard::new();
        let target = spawn_ws_echo(None).await;
        let proxy = spawn_http_proxy(None, ProxyAuth::None).await;

        let url = format!("ws://127.0.0.1:{}/direct", target.addr.port());
        let mut websocket = connect_proxy_ws(&url).await.unwrap();
        websocket
            .send(Message::Text("disabled".into()))
            .await
            .unwrap();
        let echoed = websocket.next().await.unwrap().unwrap();
        assert_eq!(echoed, Message::Text("disabled".into()));

        // disabled 是显式 direct:配置的代理完全不参与。
        proxy.assert_no_request();
    }

    #[tokio::test]
    async fn wss_direct_connects_with_target_tls_when_proxy_disabled() {
        let _runtime = ProxyRuntimeTestGuard::new();
        let certificate = test_certificate();
        let target = spawn_ws_echo(Some(certificate.clone())).await;

        let url = format!("wss://localhost:{}/direct-tls", target.addr.port());
        let mut websocket = connect_proxy_ws_with_roots(&url, &[&certificate.cert_der])
            .await
            .unwrap();
        websocket.send(Message::Text("tls".into())).await.unwrap();
        let echoed = websocket.next().await.unwrap().unwrap();
        assert_eq!(echoed, Message::Text("tls".into()));
    }

    #[tokio::test]
    async fn unavailable_proxy_state_fails_closed_with_sanitized_message() {
        let _runtime = ProxyRuntimeTestGuard::new();
        let target = spawn_ws_echo(None).await;
        let proxy = spawn_http_proxy(None, ProxyAuth::None).await;
        install_unavailable("proxy.json at /Users/alice/secret".into());

        // 即使目标是回环也必须 fail closed,不能因为 bypass 而直连。
        let url = format!("ws://127.0.0.1:{}/fail-closed", target.addr.port());
        let error = connect_proxy_ws(&url).await.err().expect("连接应失败");

        assert_eq!(error, PROXY_UNAVAILABLE_USER_MESSAGE);
        assert!(!error.contains("/Users/alice/secret"));
        proxy.assert_no_request();
        target.assert_no_connections();
    }

    #[tokio::test]
    async fn direct_scope_websocket_survives_proxy_unavailable_without_opening_others() {
        let _runtime = ProxyRuntimeTestGuard::new();
        let target = spawn_ws_echo(None).await;
        crate::net::proxy::install_unavailable_with_direct_scopes(
            "proxy credentials unavailable".into(),
            vec![crate::net::proxy::ProxyScope::Channels],
        );

        let url = format!("ws://127.0.0.1:{}/scope-direct", target.addr.port());
        let mut websocket =
            super::connect_proxy_ws_for(crate::net::proxy::ProxyScope::Channels, &url)
                .await
                .unwrap();
        websocket
            .send(Message::Text("direct".into()))
            .await
            .unwrap();
        assert_eq!(
            websocket.next().await.unwrap().unwrap(),
            Message::Text("direct".into())
        );
        let error = super::connect_proxy_ws_for(crate::net::proxy::ProxyScope::Remote, &url)
            .await
            .err()
            .expect("其他范围仍须 fail closed");
        assert_eq!(error, PROXY_UNAVAILABLE_USER_MESSAGE);
    }

    #[tokio::test]
    async fn proxy_credentials_never_appear_in_any_error_path() {
        let _runtime = ProxyRuntimeTestGuard::new();
        let _target = spawn_target(None).await;

        // 407
        let mut rejecting = spawn_http_proxy(None, ProxyAuth::Reject).await;
        install(authenticated(resolved(
            ProxyProtocol::Http,
            rejecting.addr.port(),
        )));
        let error = connect_proxy_ws(&format!("ws://target.test:{}/denied", _target.addr.port()))
            .await
            .err()
            .expect("连接应失败");
        assert_sanitized(&error);
        assert!(rejecting
            .request()
            .contains(&expected_proxy_authorization()));

        // 代理不可达
        let closed = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let closed_port = closed.local_addr().unwrap().port();
        drop(closed);
        install(authenticated(resolved(ProxyProtocol::Http, closed_port)));
        let error = connect_proxy_ws(&format!("ws://target.test:{}/refused", _target.addr.port()))
            .await
            .err()
            .expect("连接应失败");
        assert_sanitized(&error);

        // 运行态不可用
        install_unavailable("secret path /Users/alice".into());
        let error = connect_proxy_ws(&format!(
            "ws://target.test:{}/unavailable",
            _target.addr.port()
        ))
        .await
        .err()
        .expect("连接应失败");
        assert_sanitized(&error);
    }

    // ─── 解析 / bypass ────────────────────────────────────────────────────

    #[test]
    fn ws_url_parsing_requires_host_and_supported_scheme() {
        let target = parse_ws_target("wss://target.test/chat").unwrap();
        assert!(target.secure);
        assert_eq!(target.host, "target.test");
        assert_eq!(target.authority, "target.test:443");
        assert_eq!(target.port, 443);

        let target = parse_ws_target("ws://[::1]:8080/chat").unwrap();
        assert!(!target.secure);
        assert_eq!(target.host, "::1");
        assert_eq!(target.authority, "[::1]:8080");

        for (url, expected) in [
            ("http://target.test/", "ws/wss"),
            // 空 host 在 Url 解析阶段即失败,映射为统一的脱敏文案。
            ("ws://", "非法"),
            ("not a url", "非法"),
        ] {
            let error = parse_ws_target(url).unwrap_err();
            assert!(error.contains(expected), "{url} → {error}");
        }
    }

    // 编译期锁:boxed stream 必须满足 client_async 的 IO 约束。
    fn _boxed_stream_is_usable<S: AsyncProxyStream + 'static>(
        stream: S,
    ) -> Box<dyn AsyncProxyStream> {
        Box::new(stream)
    }
}
