//! src-tauri 单元测试共享的代理运行态护栏。
//!
//! 进程级代理运行态是全局的:测试进程启动时处于 `Loading`(`net::proxy`
//! 的 fail-closed 初值),而生产由 Tauri bootstrap 安装真实配置。单元测试
//! 里所有需要构造出口 client 的用例必须先在 `Direct` 运行态下执行,并且
//! 与 `proxy_tauri` 的 mutator 测试共用同一把锁,避免读到对方安装的
//! `Loading` / `Unavailable` 中间态。

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use kaya_core::net::proxy::ResolvedProxyConfig;
use parking_lot::{Mutex, MutexGuard};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// 只在精确匹配的子进程中执行测试体，隔离进程级票锁等全局状态。
/// 返回 true 表示子进程已完成；调用方应立即 return。
pub(crate) fn isolated_test(test: &str) -> bool {
    const CHILD: &str = "KAYA_ISOLATED_TEST_NAME";
    if std::env::var(CHILD).as_deref() == Ok(test) {
        return false;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture"])
        .env(CHILD, test)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && stdout.contains("test result: ok. 1 passed;"),
        "{test}: expected exactly one passing child test\n{stdout}\n{stderr}"
    );
    true
}

static PROXY_RUNTIME_LOCK: Mutex<()> = parking_lot::const_mutex(());

/// 持有期间独占进程级代理运行态并固定为 Direct;drop 时恢复 Direct 后
/// 才释放锁。
///
/// 和 kaya-core 的测试支撑同契约:守卫测试必须是 `current_thread`
/// (`#[tokio::test]` 默认),且不得把守卫跨线程移动。
pub(crate) struct ProxyRuntimeTestGuard {
    _lock: MutexGuard<'static, ()>,
}

impl ProxyRuntimeTestGuard {
    pub(crate) fn direct() -> Self {
        let lock = PROXY_RUNTIME_LOCK.lock();
        kaya_core::net::proxy::install_direct_for_cli();
        Self { _lock: lock }
    }

    /// 启动期代理配置不可用(生产 boot 的 fail-closed 状态)。
    pub(crate) fn unavailable() -> Self {
        let lock = PROXY_RUNTIME_LOCK.lock();
        kaya_core::net::proxy::install_unavailable("proxy unavailable in test".into());
        Self { _lock: lock }
    }

    /// 在同一个守卫内发布新的代理配置(代次 +1)。
    pub(crate) fn install(&self, config: ResolvedProxyConfig) {
        kaya_core::net::proxy::install(config);
    }
}

impl Drop for ProxyRuntimeTestGuard {
    fn drop(&mut self) {
        // 恢复状态时仍持锁,保证等待方醒来看到的必然是 Direct。
        kaya_core::net::proxy::install_direct_for_cli();
    }
}

/// 极简录制 HTTP 代理:收到请求头即记录,并回固定 JSON。
///
/// 只用于 usage upload 的「请求确实经过代理」断言;不做转发 —— 目标域名
/// (`usage.invalid` 等)由调用方保证不可直连,请求能到监听端口就说明走了
/// 应用级代理。
pub(crate) struct RecordingHttpProxy {
    pub(crate) addr: SocketAddr,
    hits: Arc<AtomicUsize>,
    requests: Arc<Mutex<Vec<String>>>,
    _task: tokio::task::JoinHandle<()>,
}

impl RecordingHttpProxy {
    pub(crate) fn hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }

    #[cfg(test)]
    pub(crate) fn requests(&self) -> Vec<String> {
        self.requests.lock().clone()
    }
}

/// 启动录制代理;每个请求都回 `body`(200)。
pub(crate) async fn spawn_recording_http_proxy(body: String) -> RecordingHttpProxy {
    spawn_recording_http_proxy_with_status(body, 200).await
}

pub(crate) async fn spawn_recording_http_proxy_with_status(
    body: String,
    status: u16,
) -> RecordingHttpProxy {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let requests = Arc::new(Mutex::new(Vec::new()));
    let task_hits = hits.clone();
    let task_requests = requests.clone();
    let task = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let body = body.clone();
            let hits = task_hits.clone();
            let requests = task_requests.clone();
            tokio::spawn(async move {
                let mut head = Vec::new();
                let mut chunk = [0_u8; 4096];
                loop {
                    let Ok(read) = stream.read(&mut chunk).await else {
                        return;
                    };
                    if read == 0 {
                        return;
                    }
                    head.extend_from_slice(&chunk[..read]);
                    if head.windows(4).any(|w| w == b"\r\n\r\n") || head.len() > 64 * 1024 {
                        break;
                    }
                }
                hits.fetch_add(1, Ordering::SeqCst);
                requests
                    .lock()
                    .push(String::from_utf8_lossy(&head).into_owned());
                let response = format!(
                    "HTTP/1.1 {status} Test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    RecordingHttpProxy {
        addr,
        hits,
        requests,
        _task: task,
    }
}
