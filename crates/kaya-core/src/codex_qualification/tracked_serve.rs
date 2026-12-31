//! 合成夹具与 live qualification 共用的连接登记和 serve 清理所有权。

use std::collections::HashMap;
use std::net::{Shutdown, SocketAddr};
#[cfg(unix)]
use std::os::fd::{AsRawFd, FromRawFd};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use parking_lot::Mutex;
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::{TcpListener, TcpStream},
    sync::{watch, Notify},
    task::JoinHandle,
};

use super::{
    cleanup::{CleanupHandle, CleanupOutcome, CleanupSignal},
    ProbeError,
};

pub(super) const MAX_ACTIVE_CONNS: usize = 64;
const STOP_WINDOW: Duration = Duration::from_secs(5);
const STOP_FORCE_WINDOW: Duration = Duration::from_secs(2);

/// 单条活跃连接的登记项：持 dup 出的 OS 句柄与关联任务 waker，
/// 强关时双管齐下（`shutdown(Both)` + `waker.wake()`），绝不依赖单一内核唤醒行为。
struct ActiveConnection {
    handle: std::net::TcpStream,
    waker: Arc<futures_util::task::AtomicWaker>,
}

/// 有界活跃连接登记表：仅在连接真实存活期间持有 dup 出的 std 句柄；
/// `TrackedStream::drop` 立即移除并释放句柄，杜绝长跑 FD 泄漏。
/// 超过上限或 `dup` 失败时直接丢弃连接并锁存 `tracking_fault`，绝不放行未追踪连接。
pub(super) struct ConnectionRegistry {
    active: Mutex<HashMap<u64, ActiveConnection>>,
    next_id: AtomicU64,
    max_active: usize,
    tracking_fault: AtomicBool,
    force_close: watch::Sender<bool>,
    pub(super) active_count: Arc<AtomicUsize>,
    idle_notify: Notify,
    #[cfg(test)]
    pub(super) fail_next_dup: AtomicBool,
    #[cfg(test)]
    pub(super) fail_next_close: AtomicBool,
}

impl ConnectionRegistry {
    pub(super) fn new(max_active: usize) -> Arc<Self> {
        let (force_close, _) = watch::channel(false);
        Arc::new(Self {
            active: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            max_active,
            tracking_fault: AtomicBool::new(false),
            force_close,
            active_count: Arc::new(AtomicUsize::new(0)),
            idle_notify: Notify::new(),
            #[cfg(test)]
            fail_next_dup: AtomicBool::new(false),
            #[cfg(test)]
            fail_next_close: AtomicBool::new(false),
        })
    }

    pub(super) fn register(self: &Arc<Self>, io: TcpStream) -> Option<TrackedStream> {
        if *self.force_close.borrow() {
            drop(io);
            return None;
        }
        #[cfg(test)]
        if self.fail_next_dup.swap(false, Ordering::SeqCst) {
            self.tracking_fault.store(true, Ordering::SeqCst);
            drop(io);
            return None;
        }
        let mut guard = self.active.lock();
        if *self.force_close.borrow() {
            return None;
        }
        if guard.len() >= self.max_active {
            self.tracking_fault.store(true, Ordering::SeqCst);
            drop(guard);
            drop(io);
            return None;
        }
        let handle = match duplicate_handle(&io) {
            Ok(handle) => handle,
            Err(_) => {
                self.tracking_fault.store(true, Ordering::SeqCst);
                drop(guard);
                drop(io);
                return None;
            }
        };
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let waker = Arc::new(futures_util::task::AtomicWaker::new());
        guard.insert(
            id,
            ActiveConnection {
                handle,
                waker: Arc::clone(&waker),
            },
        );
        self.active_count.fetch_add(1, Ordering::SeqCst);
        let force_close_rx = self.force_close.subscribe();
        drop(guard);
        Some(TrackedStream {
            io,
            _registration: ConnectionRegistration {
                id,
                registry: Arc::clone(self),
            },
            force_close_rx,
            waker,
        })
    }

    fn unregister(&self, id: u64) {
        let removed = self.active.lock().remove(&id);
        drop(removed);
        let prev = self.active_count.fetch_sub(1, Ordering::SeqCst);
        if prev == 1 {
            self.idle_notify.notify_waiters();
        }
    }

    /// 强制中止所有在途连接：置位 `force_close`，对全部活跃 OS 句柄调用 `shutdown(Both)`
    /// 并显式唤醒对应任务 waker，使卡在请求体读写的连接任务立刻退出并经 `TrackedStream::drop` 回收。
    fn force_close_all(&self) {
        self.force_close.send_replace(true);
        let guard = self.active.lock();
        for conn in guard.values() {
            #[cfg(test)]
            if self.fail_next_close.swap(false, Ordering::SeqCst) {
                self.tracking_fault.store(true, Ordering::SeqCst);
                conn.waker.wake();
                continue;
            }
            if conn.handle.shutdown(Shutdown::Both).is_err() {
                self.tracking_fault.store(true, Ordering::SeqCst);
            }
            conn.waker.wake();
        }
    }

    pub(super) fn active_count(&self) -> usize {
        self.active_count.load(Ordering::SeqCst)
    }

    #[cfg(test)]
    pub(super) fn active_handle_len(&self) -> usize {
        self.active.lock().len()
    }

    pub(super) fn has_tracking_fault(&self) -> bool {
        self.tracking_fault.load(Ordering::SeqCst)
    }

    async fn wait_idle(&self) {
        self.wait_idle_with_hook(|| {}).await;
    }

    async fn wait_idle_with_hook(&self, mut after_enable: impl FnMut()) {
        loop {
            let notified = self.idle_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.active_count() == 0 {
                return;
            }
            after_enable();
            notified.await;
        }
    }
}

/// 受追踪的 TCP 流：在强制收尾时立刻以 `ConnectionAborted` 终止读写，
/// 并在自身 `Drop` 时从 `ConnectionRegistry` 注销并释放 dup 出的 OS 句柄。
pub(super) struct TrackedStream {
    io: TcpStream,
    _registration: ConnectionRegistration,
    force_close_rx: watch::Receiver<bool>,
    waker: Arc<futures_util::task::AtomicWaker>,
}

/// 先释放 TrackedStream 的 io 字段，再注销连接并释放复制的句柄。
struct ConnectionRegistration {
    id: u64,
    registry: Arc<ConnectionRegistry>,
}

impl Drop for ConnectionRegistration {
    fn drop(&mut self) {
        self.registry.unregister(self.id);
    }
}

impl AsyncRead for TrackedStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        self.waker.register(cx.waker());
        if *self.force_close_rx.borrow() {
            return Poll::Ready(Err(std::io::Error::from(
                std::io::ErrorKind::ConnectionAborted,
            )));
        }
        Pin::new(&mut self.io).poll_read(cx, buf)
    }
}

impl AsyncWrite for TrackedStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        self.waker.register(cx.waker());
        if *self.force_close_rx.borrow() {
            return Poll::Ready(Err(std::io::Error::from(
                std::io::ErrorKind::ConnectionAborted,
            )));
        }
        Pin::new(&mut self.io).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        self.waker.register(cx.waker());
        if *self.force_close_rx.borrow() {
            return Poll::Ready(Err(std::io::Error::from(
                std::io::ErrorKind::ConnectionAborted,
            )));
        }
        Pin::new(&mut self.io).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(cx)
    }
}

/// 网关前门 / 合成上游受追踪 listener：仅放行成功登记的 `TrackedStream`，
/// 超限或 `dup` 失败时直接丢弃连接并锁存故障，绝不放行未追踪连接。
pub(super) struct TrackedListener {
    pub(super) listener: TcpListener,
    pub(super) registry: Arc<ConnectionRegistry>,
    pub(super) accepted_count: Option<Arc<AtomicUsize>>,
}

impl axum::serve::Listener for TrackedListener {
    type Io = TrackedStream;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (TrackedStream, SocketAddr) {
        loop {
            match self.listener.accept().await {
                Ok((io, addr)) => {
                    if let Some(counter) = &self.accepted_count {
                        counter.fetch_add(1, Ordering::Relaxed);
                    }
                    if let Some(tracked) = self.registry.register(io) {
                        return (tracked, addr);
                    }
                    // 容量超限或 dup 失败：连接已被丢弃且 tracking_fault 已锁存，绝不放行。
                }
                Err(_) => {
                    // 与 axum 的 accept 退避一致：短暂等待后重试，不空转。
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
        }
    }

    fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.listener.local_addr()
    }
}

/// 复制一条已接收连接的 std 句柄（原子设 `FD_CLOEXEC`，防止被子进程继承）；
/// socket 语义与非阻塞模式都不变。
#[cfg(unix)]
pub(super) fn duplicate_handle(io: &TcpStream) -> std::io::Result<std::net::TcpStream> {
    // SAFETY: F_DUPFD_CLOEXEC 原子复制已打开 socket 的描述符并置 FD_CLOEXEC，
    // 不改变底层 socket 语义与非阻塞状态，也不存在 dup + fcntl 之间的继承竞态窗口。
    let duplicated =
        unsafe { libc::fcntl(io.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0 as libc::c_int) };
    if duplicated < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: duplicated 由本函数新建并独占，交给 std 句柄负责关闭。
    Ok(unsafe { std::net::TcpStream::from_raw_fd(duplicated) })
}

#[cfg(windows)]
pub(super) fn duplicate_handle(io: &TcpStream) -> std::io::Result<std::net::TcpStream> {
    use std::os::windows::io::AsSocket as _;
    io.as_socket().try_clone_to_owned().map(Into::into)
}

#[cfg(not(any(unix, windows)))]
pub(super) fn duplicate_handle(_io: &TcpStream) -> std::io::Result<std::net::TcpStream> {
    Err(std::io::ErrorKind::Unsupported.into())
}

pub(super) struct TrackedServe {
    pub(super) registry: Arc<ConnectionRegistry>,
    cleanup: CleanupHandle<ServeCleanup>,
}

struct ServeCleanup {
    registry: Arc<ConnectionRegistry>,
    shutdown: watch::Sender<bool>,
    join: Option<JoinHandle<std::io::Result<()>>>,
}

impl TrackedServe {
    pub(super) fn new(
        registry: Arc<ConnectionRegistry>,
        shutdown: watch::Sender<bool>,
        join: JoinHandle<std::io::Result<()>>,
    ) -> Self {
        Self {
            registry: Arc::clone(&registry),
            cleanup: CleanupHandle::spawn(
                ServeCleanup {
                    registry,
                    shutdown,
                    join: Some(join),
                },
                ServeCleanup::reclaim,
            ),
        }
    }

    pub(super) async fn stop(self) -> Result<(), ProbeError> {
        self.cleanup.finish(false).await
    }

    #[cfg(test)]
    pub(super) fn confirmation(&self) -> super::cleanup::CleanupReceipt {
        self.cleanup.confirmation()
    }

    #[cfg(test)]
    pub(super) fn abort_for_test(&self) {
        self.cleanup
            .with_resources(|owner| owner.join.as_ref().unwrap().abort());
    }
}

impl ServeCleanup {
    async fn reclaim(mut self, mut signal: CleanupSignal) -> CleanupOutcome {
        self.shutdown.send_replace(true);
        let graceful = tokio::select! {
            biased;
            _ = signal.forced() => false,
            result = async {
                let (joined, idle) = tokio::join!(
                    wait_join(&mut self.join, STOP_WINDOW),
                    tokio::time::timeout(STOP_WINDOW, self.registry.wait_idle()),
                );
                matches!(joined, Some(Ok(Ok(())))) && idle.is_ok()
            } => result,
        };
        if graceful && !self.registry.has_tracking_fault() && self.registry.active_count() == 0 {
            return CleanupOutcome::Clean;
        }

        self.registry.force_close_all();
        let _ = tokio::join!(
            wait_join(&mut self.join, STOP_FORCE_WINDOW),
            tokio::time::timeout(STOP_FORCE_WINDOW, self.registry.wait_idle()),
        );
        if let Some(join) = self.join.take() {
            join.abort();
            let _ = join.await;
        }
        // 保留登记表直到所有真实连接结束。外层证据闸有界等待，超时不签发确认。
        self.registry.wait_idle().await;
        CleanupOutcome::ReclaimedAfterFailure(ProbeError::FixtureStop)
    }
}

/// 有界等待 join；只要还在运行，就由 owner 保留实际句柄。
async fn wait_join(
    slot: &mut Option<JoinHandle<std::io::Result<()>>>,
    window: Duration,
) -> Option<Result<std::io::Result<()>, tokio::task::JoinError>> {
    let handle = slot.as_mut()?;
    match tokio::time::timeout(window, handle).await {
        Ok(result) => {
            slot.take();
            Some(result)
        }
        Err(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "current_thread")]
    async fn wait_idle_captures_unregister_wakeup_between_active_check_and_await() {
        let registry = ConnectionRegistry::new(4);
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let client_fut = TcpStream::connect(addr);
        let (server_res, _client_res) = tokio::join!(listener.accept(), client_fut);
        let (server_io, _) = server_res.expect("accept");

        let mut tracked = Some(registry.register(server_io).expect("register connection"));
        assert_eq!(registry.active_count(), 1);

        // 在 active_count() 返回 1 之后、notified.await 首次轮询之前触发最后一个连接的 Drop -> notify_waiters()；
        // 由于 wait_idle_with_hook 在检查 active_count() 前已 pin + enable() notified，唤醒绝不丢失。
        tokio::time::timeout(
            Duration::from_secs(2),
            registry.wait_idle_with_hook(|| {
                drop(tracked.take());
            }),
        )
        .await
        .expect("wait_idle must not miss wakeup emitted between active_count check and await");
        assert_eq!(registry.active_count(), 0);
    }
}
