//! 代理运行时状态的测试支撑:互斥 guard + 本地录制 HTTP 代理夹具。
//!
//! `net::proxy` / `net::proxy_reqwest` / 网关 / LLM provider 的测试都会读或
//! 改进程级代理运行时状态,必须共用同一把锁:
//! - 读取或发布运行态的测试均在整个用例生命周期持 [`ProxyRuntimeTestGuard`]
//!   (互斥锁 + drop 恢复 Direct),包括经生产构造器/发送函数间接读取的夹具;
//! - [`wait_for_proxy_runtime_stability`] 仅作防御性有界等待与默认初始化,
//!   返回即释放锁,不能隔离后续操作与其他用例的代理变更;
//! - 同时需要 HOME 锁时先取 runtime guard,并遵守其线程所有权要求。

use std::cell::Cell;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Once};

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use parking_lot::{Mutex, MutexGuard};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio::io::{copy_bidirectional, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_rustls::TlsAcceptor;
use tokio_tungstenite::tungstenite::handshake::server::Request as WsRequest;
use tokio_tungstenite::tungstenite::Message as WsMessage;

use super::proxy::{AppProxyConfig, ProxyProtocol, ResolvedProxyConfig};

// net::proxy 与 net::proxy_reqwest 以及网关 / provider 的测试都会修改进程级
// 运行时状态,必须共用一把锁。
static RUNTIME_TEST_LOCK: Mutex<()> = parking_lot::const_mutex(());

thread_local! {
    /// 当前线程是否正持有 `ProxyRuntimeTestGuard`。mutator 自己的测试(及其
    /// 同线程 tokio 任务)必须跳过稳定性等待,否则自锁。
    static IN_PROXY_TEST_GUARD: Cell<bool> = const { Cell::new(false) };
}

/// 持有期间独占进程级代理运行态,drop 时恢复 Direct。
///
/// 守卫测试必须是 `current_thread`(或保证不在守卫内跨线程构造 client):
/// 守卫线程靠 thread-local 跳过稳定性等待,worker 线程则会走有界等待。
pub(crate) struct ProxyRuntimeTestGuard {
    _lock: MutexGuard<'static, ()>,
}

impl ProxyRuntimeTestGuard {
    pub(crate) fn new() -> Self {
        let lock = RUNTIME_TEST_LOCK.lock();
        // 恢复状态必须同时提升代次,使跨用例的全局client缓存失效。
        // 所有runtime reader均持生命周期guard,不会打断其他用例的长连接。
        super::proxy::install_direct_for_cli();
        IN_PROXY_TEST_GUARD.with(|flag| flag.set(true));
        Self { _lock: lock }
    }
}

impl Drop for ProxyRuntimeTestGuard {
    fn drop(&mut self) {
        // 成功或panic都发布Direct并提升代次,保证旧代理缓存失效。
        // 先恢复状态再摘线程标记/释放锁,下一用例才能看到完整新快照。
        super::proxy::install_direct_for_cli();
        IN_PROXY_TEST_GUARD.with(|flag| flag.set(false));
    }
}

/// 防御性有界等待与测试默认初始化,不提供操作生命周期隔离。
///
/// 返回后其他用例可立即发布新状态,超时也会继续。因此所有真实运行态
/// reader/mutator测试仍须在整个用例持 [`ProxyRuntimeTestGuard`]。
///
/// 单元测试进程启动时代理运行时是 `Loading`(生产由 Tauri bootstrap /
/// kaya-cli 的 `install_direct_for_cli` 初始化)。若从未有测试发布过状态
/// (generation == 0),按测试惯例初始化为 Direct;显式安装过 Loading /
/// Unavailable 的测试(generation > 0)保持 fail-closed 语义不变。
pub(crate) fn wait_for_proxy_runtime_stability() {
    if IN_PROXY_TEST_GUARD.with(Cell::get) {
        return;
    }
    // 守卫测试可能把请求放到 worker 线程执行:worker 不是守卫线程,无权
    // 跳过等待,但若无限等待就会与"测试线程 await worker"互锁。有限等待
    // 覆盖两种情形:其他测试的 mutator 会很快释放;同一守卫测试的 worker
    // 超时后按测试已发布的状态继续(不再等)。守卫测试因此必须是
    // current_thread,或保证不在守卫内跨线程构造 client。
    if let Some(_guard) = RUNTIME_TEST_LOCK.try_lock_for(std::time::Duration::from_secs(5)) {
        // 检查与初始化必须持锁完成,否则 drop 后到 install 之间另一
        // 个 mutator 可抢先发布状态,被这里的初始化覆盖。
        if super::proxy::generation() == 0 {
            super::proxy::install_direct_silently_for_tests();
        }
    }
}

// ─── 录制 HTTP 代理 / target 夹具 ──────────────────────────────────────────

pub(crate) const USERNAME: &str = "proxy-user";
pub(crate) const PASSWORD: &str = "fake-proxy-secret";

#[derive(Clone)]
pub(crate) struct TestCertificate {
    pub(crate) cert_der: Vec<u8>,
    pub(crate) key_der: Vec<u8>,
}

// 仅用于本地 TCP 测试的固定自签证书,SAN 为 target.test/localhost/loopback。
// 365 天有效期兼容 reqwest 0.13 在 macOS 使用的 platform verifier。
// 生产代码不读取该证书,也不提供跳过证书校验的开关。
const CERT_DER_BASE64: &str = "MIIDbDCCAlSgAwIBAgIUPy0P344RD7MMPrLbneKh1kMzbdUwDQYJKoZIhvcNAQELBQAwFjEUMBIGA1UEAwwLdGFyZ2V0LnRlc3QwHhcNMjYxMDMwMDAxOTI2WhcNMjcxMDMwMDAxOTI2WjAWMRQwEgYDVQQDDAt0YXJnZXQudGVzdDCCASIwDQYJKoZIhvcNAQEBBQADggEPADCCAQoCggEBAJgYCCg0FRLj+URC4Yw9OsrxYGkFMxkDAljQxdub+ulANFMqhLdJ/n878ZOVwG6Pg/DJoKgTV07Qps9cbmVq4KHYeSr2JvA6CuECTMSHDGzmBFlWGjHaXtg5qYiyVHwCJh7aoyXDZTDznkn9c4K5zEa06dd1FazNFet/X+dZTU1DiiUCFQXNhuDnjyXcxZXHMf2cp23LY/LZWy1gWsoVfQtNAKsBe0k4TJ+vVI4U8SuwV/575bZwPNYYpPppE003bG1qCA2rSbep7yceG//VA7fwRc4GKEPk3ngj60bO/bKfzIbJgV/6rkU/LrBUvcu6ksTUitnsxILGvDapZLOm0X0CAwEAAaOBsTCBrjAdBgNVHQ4EFgQUo7XHsGehSoUM+Tlf9WXfvUMpkWMwHwYDVR0jBBgwFoAUo7XHsGehSoUM+Tlf9WXfvUMpkWMwOQYDVR0RBDIwMIILdGFyZ2V0LnRlc3SCCWxvY2FsaG9zdIcEfwAAAYcQAAAAAAAAAAAAAAAAAAAAATAMBgNVHRMBAf8EAjAAMA4GA1UdDwEB/wQEAwIFoDATBgNVHSUEDDAKBggrBgEFBQcDATANBgkqhkiG9w0BAQsFAAOCAQEAeTP1RI5ecR3kisyDwE3PXQX53DXo0Gcae24sruYMLe6BhcVGKD6rnB9mhQIuUDQtbXKNCb1y+/T/FBDUA+9NiD1tQPu8z00hd667pITKHGH6/TWmOQQQxV1yqtJCEGMi7OQEXCk2HAlwoLJhg8MUjeIG4MlGXDPPfamP6vizMl/F6ZBmGD19UrMFQaZ8ak/LKO6ug3uK7NjKI7URQT16xwg6m60lVCLIZxbzHF1pJfYsW3oeSOAA32LOxDy4a5/94k2iLF03KI8a+tV0E6+OGbBM6KDP6qIwCkqvscWA/WfgwO5QotXDMlxwZPHJ00QO5EuBfH1XEDVcdmMhU1x2lg==";
const KEY_DER_BASE64: &str = "MIIEvgIBADANBgkqhkiG9w0BAQEFAASCBKgwggSkAgEAAoIBAQCYGAgoNBUS4/lEQuGMPTrK8WBpBTMZAwJY0MXbm/rpQDRTKoS3Sf5/O/GTlcBuj4PwyaCoE1dO0KbPXG5lauCh2Hkq9ibwOgrhAkzEhwxs5gRZVhox2l7YOamIslR8AiYe2qMlw2Uw855J/XOCucxGtOnXdRWszRXrf1/nWU1NQ4olAhUFzYbg548l3MWVxzH9nKdty2Py2VstYFrKFX0LTQCrAXtJOEyfr1SOFPErsFf+e+W2cDzWGKT6aRNNN2xtaggNq0m3qe8nHhv/1QO38EXOBihD5N54I+tGzv2yn8yGyYFf+q5FPy6wVL3LupLE1IrZ7MSCxrw2qWSzptF9AgMBAAECggEALFyqGGvkj69+F7p4Rirf2Kzh5Y/2MP/vMc+nPmB3JYysFmvq7PlAqYTm+BiwWa8zmUp+OTf2+c6jMQ1xR9SOM7bL1MuaXOxZGvtMP/ByH9tRfms+VbcvfdsHx47YVJld3BcCijO9crNEQqmSBRnDawY+xLDqgw4IrDlpVDX4daXfh8tOiTYMoO6hkuIE/2ZfR2sEAUTmIqFYbXh1WSjHkdo6Kr0OYq3rTnk/Xbjw+AQJNM3tHgyV13mm6a9eTZoIHfndiEg8r6kdJ0h6STF6gQE+hqDC3YasAykn6yytoIe2cXZA3uZg5yDy+4PdTzSrUz0ZgTzYBMNGYjK9XCK+wwKBgQDWQ1qG89xYJJu4z/ggQB/V/iLApkpEVGD5jQqQ8wIP/BKZZE8QNAz5Znkmv+6l487i1vQrOKbdl+Kt9/QZ/9gzFI3FwitaqVviPN3tK7F42ZEVTe7zBdbYjr7g4bQglvi3iI9YnQoSLHmlKfpy7Fg1dIOn0lz23yUQRoWtLyvJWwKBgQC1uH0k1w4eY/iA9aevkT6RsnQJZP+x9nN3MnCMcsk/9ZCHZCucKYcyPxcSIWsq/9EaSjwHmrl/ORMvyBipOvCRQrW1jbUg2z4putqMTDlLqf3HxI4H8G7C/G33Knjmc/oTA++1Bf3dMk5Uwn4lXCIwNbTeywYkAt+aLG4Mxj3wBwKBgQDKSm8G6OgJJA8NzvQx5rjn/fdrsdR+bLfeBGaMcZJp6xDYV9c5shrpwPDzP9SeNNXYXx/KSsNohYUTwP1rKp1BpM8xfeAWyb0hfVv+FvmI4sjSt3C5a7LrZOIcSZwaBM+v4DOOcz3V6L20zUxTAodJeMbwRHFW91jz49FDsDyD7wKBgGilMQvB/BNsJnK9BC+KSKnGRiQS0Vw+PAfsN/vpLhNy6iPNf3+SOpSo2DRMolZEsrmc/iyy4RduWqotZGYv1tEPxWwjiqa9GnMVcz1Pt77myYn8mn3f6yjGDN1EzBKJvvysS6HHLYXvrkQJLHN/NwDkLKAP8h1SukkiRM1+a7SJAoGBAKGTVwvh5pRQreoJzvLkJXLFm8HImGJ40tJAd9ZSO6Dn3AYQPeNqkKdsvZ+MRZXJ6hoUotV9PB34FUGSaJ3B4ZE5Xn4zfuLh3uVKy4L0gKz7KGcRvXb6eI6l/O97NJmP6nVx6keC6MoWpFJnrcO9wazv+HYMv5UE/XrwnqbSNqkw";

/// 固定自签证书(测试专用);ring provider 进程内只装一次。
pub(crate) fn test_certificate() -> TestCertificate {
    static INSTALL_CRYPTO: Once = Once::new();
    INSTALL_CRYPTO.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
    TestCertificate {
        cert_der: BASE64.decode(CERT_DER_BASE64).unwrap(),
        key_der: BASE64.decode(KEY_DER_BASE64).unwrap(),
    }
}

impl TestCertificate {
    fn acceptor(&self) -> TlsAcceptor {
        let cert = CertificateDer::from(self.cert_der.clone());
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(self.key_der.clone()));
        let config = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![cert], key)
            .unwrap();
        TlsAcceptor::from(Arc::new(config))
    }

    pub(crate) fn reqwest12_cert(&self) -> reqwest::Certificate {
        reqwest::Certificate::from_der(&self.cert_der).unwrap()
    }

    pub(crate) fn reqwest13_cert(&self) -> reqwest_13::Certificate {
        reqwest_13::Certificate::from_der(&self.cert_der).unwrap()
    }
}

/// 本地录制夹具:被请求的次数 + 每次收到的请求头文本。
pub(crate) struct Fixture {
    pub(crate) addr: SocketAddr,
    pub(crate) requests: mpsc::UnboundedReceiver<String>,
    pub(crate) hits: Arc<AtomicUsize>,
    task: JoinHandle<()>,
}

impl Fixture {
    pub(crate) fn request(&mut self) -> String {
        self.requests.try_recv().expect("夹具应已收到请求")
    }

    pub(crate) fn assert_no_request(&self) {
        assert_eq!(self.hits.load(Ordering::SeqCst), 0);
        assert!(self.requests.is_empty());
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn read_head<S>(stream: &mut S) -> io::Result<Vec<u8>>
where
    S: AsyncRead + Unpin,
{
    let mut bytes = Vec::new();
    let mut byte = [0_u8; 1];
    while bytes.len() < 64 * 1024 {
        let read = stream.read(&mut byte).await?;
        if read == 0 {
            break;
        }
        bytes.push(byte[0]);
        if bytes.ends_with(b"\r\n\r\n") {
            return Ok(bytes);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "请求头不完整或过大",
    ))
}

async fn write_response<S>(stream: &mut S, status: &str, body: &str) -> io::Result<()>
where
    S: AsyncWrite + Unpin,
{
    stream
        .write_all(
            format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .as_bytes(),
        )
        .await?;
    stream.shutdown().await
}

async fn handle_target<S>(mut stream: S, requests: mpsc::UnboundedSender<String>)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    if let Ok(head) = read_head(&mut stream).await {
        let _ = requests.send(String::from_utf8_lossy(&head).into_owned());
        let _ = write_response(&mut stream, "200 OK", "target-ok").await;
    }
}

/// 目标服务器(可选 TLS);收到请求即录制并回 `target-ok`。
pub(crate) async fn spawn_target(certificate: Option<TestCertificate>) -> Fixture {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (request_tx, requests) = mpsc::unbounded_channel();
    let hits = Arc::new(AtomicUsize::new(0));
    let task_hits = hits.clone();
    let task = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            task_hits.fetch_add(1, Ordering::SeqCst);
            let requests = request_tx.clone();
            let certificate = certificate.clone();
            tokio::spawn(async move {
                if let Some(certificate) = certificate {
                    if let Ok(stream) = certificate.acceptor().accept(stream).await {
                        handle_target(stream, requests).await;
                    }
                } else {
                    handle_target(stream, requests).await;
                }
            });
        }
    });
    Fixture {
        addr,
        requests,
        hits,
        task,
    }
}

#[derive(Clone)]
pub(crate) enum ProxyAuth {
    None,
    Require,
    Reject,
}

pub(crate) fn expected_proxy_authorization() -> String {
    format!("Basic {}", BASE64.encode(format!("{USERNAME}:{PASSWORD}")))
}

fn proxy_authorized(head: &str, auth: &ProxyAuth) -> bool {
    match auth {
        ProxyAuth::None => true,
        ProxyAuth::Reject => false,
        ProxyAuth::Require => head.lines().any(|line| {
            let Some((name, value)) = line.split_once(':') else {
                return false;
            };
            name.eq_ignore_ascii_case("proxy-authorization")
                && value.trim() == expected_proxy_authorization()
        }),
    }
}

fn loopback_target(authority: &str) -> io::Result<SocketAddr> {
    let url = if authority.contains("://") {
        url::Url::parse(authority)
    } else {
        url::Url::parse(&format!("http://{authority}"))
    }
    .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "非法目标 authority"))?;
    let port = url
        .port_or_known_default()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "目标缺少端口"))?;
    Ok(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port))
}

async fn handle_http_proxy<S>(
    mut stream: S,
    auth: ProxyAuth,
    requests: mpsc::UnboundedSender<String>,
) where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let Ok(head) = read_head(&mut stream).await else {
        return;
    };
    let head_text = String::from_utf8_lossy(&head).into_owned();
    let _ = requests.send(head_text.clone());
    if !proxy_authorized(&head_text, &auth) {
        let _ = write_response(&mut stream, "407 Proxy Authentication Required", "denied").await;
        return;
    }
    let mut parts = head_text.split_whitespace();
    let method = parts.next().unwrap_or("");
    let destination = parts.next().unwrap_or("");
    if method.eq_ignore_ascii_case("CONNECT") {
        let Ok(addr) = loopback_target(destination) else {
            return;
        };
        let Ok(mut upstream) = TcpStream::connect(addr).await else {
            return;
        };
        if stream
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .await
            .is_err()
        {
            return;
        }
        let _ = copy_bidirectional(&mut stream, &mut upstream).await;
        return;
    }

    let Ok(addr) = loopback_target(destination) else {
        return;
    };
    let Ok(mut upstream) = TcpStream::connect(addr).await else {
        return;
    };
    if upstream.write_all(&head).await.is_err() {
        return;
    }
    let _ = copy_bidirectional(&mut stream, &mut upstream).await;
}

/// HTTP 代理(absolute-form 转发;CONNECT 只是回环透传)。
pub(crate) async fn spawn_http_proxy(
    certificate: Option<TestCertificate>,
    auth: ProxyAuth,
) -> Fixture {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (request_tx, requests) = mpsc::unbounded_channel();
    let hits = Arc::new(AtomicUsize::new(0));
    let task_hits = hits.clone();
    let task = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            task_hits.fetch_add(1, Ordering::SeqCst);
            let requests = request_tx.clone();
            let certificate = certificate.clone();
            let auth = auth.clone();
            tokio::spawn(async move {
                if let Some(certificate) = certificate {
                    if let Ok(stream) = certificate.acceptor().accept(stream).await {
                        handle_http_proxy(stream, auth, requests).await;
                    }
                } else {
                    handle_http_proxy(stream, auth, requests).await;
                }
            });
        }
    });
    Fixture {
        addr,
        requests,
        hits,
        task,
    }
}

async fn read_exact_vec<S>(stream: &mut S, len: usize) -> io::Result<Vec<u8>>
where
    S: AsyncRead + Unpin,
{
    let mut bytes = vec![0; len];
    stream.read_exact(&mut bytes).await?;
    Ok(bytes)
}

async fn handle_socks5(
    mut stream: TcpStream,
    requests: mpsc::UnboundedSender<String>,
) -> io::Result<()> {
    let greeting = read_exact_vec(&mut stream, 2).await?;
    assert_eq!(greeting[0], 5);
    let _methods = read_exact_vec(&mut stream, greeting[1] as usize).await?;
    stream.write_all(&[5, 2]).await?;

    let user_len = read_exact_vec(&mut stream, 2).await?;
    assert_eq!(user_len[0], 1);
    let username = read_exact_vec(&mut stream, user_len[1] as usize).await?;
    let password_len = read_exact_vec(&mut stream, 1).await?;
    let password = read_exact_vec(&mut stream, password_len[0] as usize).await?;
    assert_eq!(username, USERNAME.as_bytes());
    assert_eq!(password, PASSWORD.as_bytes());
    stream.write_all(&[1, 0]).await?;

    let request = read_exact_vec(&mut stream, 4).await?;
    assert_eq!(&request[..2], &[5, 1]);
    let host = match request[3] {
        1 => Ipv4Addr::from(<[u8; 4]>::try_from(read_exact_vec(&mut stream, 4).await?).unwrap())
            .to_string(),
        3 => {
            let len = read_exact_vec(&mut stream, 1).await?[0] as usize;
            String::from_utf8(read_exact_vec(&mut stream, len).await?).unwrap()
        }
        other => panic!("测试只接受 IPv4 或 domain 请求,收到 atyp={other}"),
    };
    let port = u16::from_be_bytes(read_exact_vec(&mut stream, 2).await?.try_into().unwrap());
    let _ = requests.send(host);
    let mut upstream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await?;
    stream.write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 0]).await?;
    let _ = copy_bidirectional(&mut stream, &mut upstream).await;
    Ok(())
}

pub(crate) async fn spawn_socks5_proxy() -> Fixture {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (request_tx, requests) = mpsc::unbounded_channel();
    let hits = Arc::new(AtomicUsize::new(0));
    let task_hits = hits.clone();
    let task = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            task_hits.fetch_add(1, Ordering::SeqCst);
            let requests = request_tx.clone();
            tokio::spawn(async move {
                let _ = handle_socks5(stream, requests).await;
            });
        }
    });
    Fixture {
        addr,
        requests,
        hits,
        task,
    }
}

/// 本地 WebSocket 目标(可选 TLS)。连接器测试用它验证:
/// - 握手请求确实经代理隧道到达目标(录制 method / path / query / headers);
/// - 代理切换后目标只会收到预期数量的连接(去重断言)。
#[derive(Clone, Copy, Debug)]
pub(crate) enum WsTargetBehavior {
    /// 只收不发(飞书 / Slack 连接层在等事件,不需要服务端主动帧)。
    Silence,
    /// 收到任意文本帧即回企微订阅 ack(`errcode: 0`)。
    WecomSubscribeAck,
    /// 收到任意文本帧即回 relay `hello_ok`。
    RelayHelloOk,
}

pub(crate) struct WsFixture {
    pub(crate) addr: SocketAddr,
    pub(crate) requests: mpsc::UnboundedReceiver<String>,
    pub(crate) hits: Arc<AtomicUsize>,
    pub(crate) active: Arc<AtomicUsize>,
    task: JoinHandle<()>,
}

impl WsFixture {
    pub(crate) fn request(&mut self) -> String {
        self.requests.try_recv().expect("WS 目标应已收到握手请求")
    }
}

impl Drop for WsFixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn describe_ws_request(request: &WsRequest) -> String {
    let mut text = format!("{} {}", request.method(), request.uri());
    for (name, value) in request.headers() {
        text.push_str(&format!(
            "\n{}: {}",
            name.as_str(),
            value.to_str().unwrap_or("<binary>")
        ));
    }
    text
}

struct ActiveConnection(Arc<AtomicUsize>);

impl Drop for ActiveConnection {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

async fn serve_ws_target<S>(
    stream: S,
    requests: mpsc::UnboundedSender<String>,
    behavior: WsTargetBehavior,
    active: Arc<AtomicUsize>,
) where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let websocket =
        tokio_tungstenite::accept_hdr_async(stream, move |request: &WsRequest, response| {
            let _ = requests.send(describe_ws_request(request));
            Ok(response)
        })
        .await;
    let Ok(websocket) = websocket else {
        return;
    };
    active.fetch_add(1, Ordering::SeqCst);
    let _active = ActiveConnection(active);
    let (mut sink, mut stream) = websocket.split();
    while let Some(message) = stream.next().await {
        match message {
            Ok(WsMessage::Text(_)) => match behavior {
                WsTargetBehavior::Silence => {}
                WsTargetBehavior::WecomSubscribeAck => {
                    if sink
                        .send(WsMessage::Text(
                            r#"{"body":{"errcode":0,"errmsg":"ok"}}"#.into(),
                        ))
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
                WsTargetBehavior::RelayHelloOk => {
                    if sink
                        .send(WsMessage::Text(
                            r#"{"type":"hello_ok","v":1,"room_devices":[],"server_time":0}"#.into(),
                        ))
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
            },
            Ok(WsMessage::Ping(payload)) => {
                if sink.send(WsMessage::Pong(payload)).await.is_err() {
                    return;
                }
            }
            Ok(WsMessage::Close(_)) | Err(_) => return,
            Ok(_) => {}
        }
    }
}

/// 目标 WebSocket 服务(可选 TLS);可接受多次连接并逐条录制握手请求。
pub(crate) async fn spawn_ws_target(
    certificate: Option<TestCertificate>,
    behavior: WsTargetBehavior,
) -> WsFixture {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (request_tx, requests) = mpsc::unbounded_channel();
    let hits = Arc::new(AtomicUsize::new(0));
    let active = Arc::new(AtomicUsize::new(0));
    let task_hits = hits.clone();
    let task_active = active.clone();
    let task = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            task_hits.fetch_add(1, Ordering::SeqCst);
            let requests = request_tx.clone();
            let certificate = certificate.clone();
            let active = task_active.clone();
            tokio::spawn(async move {
                match certificate {
                    Some(certificate) => {
                        if let Ok(tls) = certificate.acceptor().accept(stream).await {
                            serve_ws_target(tls, requests, behavior, active).await;
                        }
                    }
                    None => serve_ws_target(stream, requests, behavior, active).await,
                }
            });
        }
    });
    WsFixture {
        addr,
        requests,
        hits,
        active,
        task,
    }
}

/// 指向回环代理的 HTTP 运行态配置(测试夹具)。
pub(crate) fn resolved(protocol: ProxyProtocol, port: u16) -> ResolvedProxyConfig {
    ResolvedProxyConfig::new(
        AppProxyConfig {
            enabled: true,
            protocol,
            host: "127.0.0.1".into(),
            port,
            auth_enabled: false,
            username: String::new(),
            bypass: Vec::new(),
            direct_scopes: Vec::new(),
            ..AppProxyConfig::default()
        },
        None,
    )
    .unwrap()
}

/// 给 [`resolved`] 加上基本认证。
pub(crate) fn authenticated(resolved: ResolvedProxyConfig) -> ResolvedProxyConfig {
    let mut config = resolved.config().clone();
    config.auth_enabled = true;
    config.username = USERNAME.into();
    ResolvedProxyConfig::new(config, Some(PASSWORD.into())).unwrap()
}

/// 常规 HTTP 代理运行态(无认证),供网关 / provider 测试安装。
pub(crate) fn http_proxy_config(port: u16) -> ResolvedProxyConfig {
    resolved(ProxyProtocol::Http, port)
}

#[test]
fn guard_direct_reset_invalidates_clients_cached_by_generation() {
    let cached = {
        let _guard = ProxyRuntimeTestGuard::new();
        super::proxy::install(http_proxy_config(9));
        let cached = crate::llm::tools::tavily::client::TavilyClient::new().unwrap();
        assert!(cached.is_current_for_proxy());
        cached
    };
    let _guard = ProxyRuntimeTestGuard::new();
    assert!(!super::proxy::current_public().unwrap().enabled);
    assert!(
        !cached.is_current_for_proxy(),
        "guard恢复Direct也必须提升generation,使前一用例缓存的代理client失效"
    );
}
