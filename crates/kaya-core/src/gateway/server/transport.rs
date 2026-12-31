use std::collections::HashMap;
use std::future::Future;
use std::io::{self, IoSlice};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::task::JoinSet;
use tokio::time::{Instant, Sleep};

/// 同一供应商的所有模型、协议切片及 Agent 共用两个配额。
#[derive(Default)]
pub(super) struct ProviderLoad {
    counts: parking_lot::Mutex<HashMap<String, (usize, usize)>>,
}

impl ProviderLoad {
    pub(super) fn try_acquire(self: &Arc<Self>, provider: &str) -> Option<ProviderPermit> {
        const MAX_ACTIVE: usize = 16;
        const MAX_BUFFERED: usize = 6;
        let mut counts = self.counts.lock();
        let (active, buffered) = counts.entry(provider.to_owned()).or_default();
        if *active >= MAX_ACTIVE || *buffered >= MAX_BUFFERED {
            return None;
        }
        *active += 1;
        *buffered += 1;
        Some(ProviderPermit {
            load: self.clone(),
            provider: provider.to_owned(),
            buffered: true,
        })
    }
}

pub(super) struct ProviderPermit {
    load: Arc<ProviderLoad>,
    provider: String,
    buffered: bool,
}

impl ProviderPermit {
    pub(super) fn release_buffered(&mut self) {
        if std::mem::take(&mut self.buffered) {
            let mut counts = self.load.counts.lock();
            counts.get_mut(&self.provider).expect("permit entry").1 -= 1;
        }
    }
}

impl Drop for ProviderPermit {
    fn drop(&mut self) {
        let mut counts = self.load.counts.lock();
        let (active, buffered) = counts.get_mut(&self.provider).expect("permit entry");
        *active -= 1;
        *buffered -= usize::from(self.buffered);
        if *active == 0 {
            counts.remove(&self.provider);
        }
    }
}

pub(super) enum StreamTimeout {
    ByteIdle(Duration),
    NoProgress(Duration),
}

pub(super) struct StreamReadWatchdog {
    idle: Duration,
    progress: Option<(Duration, Instant)>,
}

impl StreamReadWatchdog {
    pub(super) fn new(idle: Duration, progress: Option<Duration>) -> Self {
        Self {
            idle,
            progress: progress.map(|duration| (duration, Instant::now() + duration)),
        }
    }

    pub(super) fn progressed(&mut self) {
        if let Some((duration, deadline)) = &mut self.progress {
            *deadline = Instant::now() + *duration;
        }
    }

    pub(super) async fn next(
        &self,
        upstream: &mut reqwest::Response,
        prefetched: &mut Option<Bytes>,
    ) -> Result<Result<Option<Bytes>, reqwest::Error>, StreamTimeout> {
        if let Some(chunk) = prefetched.take() {
            return Ok(Ok(Some(chunk)));
        }
        let byte_deadline = Instant::now() + self.idle;
        let (deadline, reason) = self
            .progress
            .filter(|(_, deadline)| *deadline <= byte_deadline)
            .map_or(
                (byte_deadline, StreamTimeout::ByteIdle(self.idle)),
                |(duration, deadline)| (deadline, StreamTimeout::NoProgress(duration)),
            );
        tokio::select! {
            biased;
            _ = tokio::time::sleep_until(deadline) => Err(reason),
            chunk = upstream.chunk() => Ok(chunk),
        }
    }
}

/// 有界短尾排空结束原因：仅 `CleanEof` 可作为预算退款的完整传输证据；
/// 其余原因均收口为未知，保留预留并保守补账已观察到的峰值。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SseDrainOutcome {
    CleanEof,
    TimedOut,
    TrailingLimitExceeded,
    ReadError,
    QueueSaturated,
}

pub(super) trait SseDrainHandler: Send + 'static {
    /// 处理一段短尾字节；返回 `false` 表示已超出 16 KiB 短尾上限，应立即终止读取。
    fn on_chunk(&mut self, chunk: &[u8]) -> bool;
    fn finish(self, outcome: SseDrainOutcome);
}

struct NoopDrainHandler {
    remaining: usize,
}

impl SseDrainHandler for NoopDrainHandler {
    fn on_chunk(&mut self, chunk: &[u8]) -> bool {
        let Some(next) = self.remaining.checked_sub(chunk.len()) else {
            return false;
        };
        self.remaining = next;
        true
    }

    fn finish(self, _outcome: SseDrainOutcome) {}
}

/// 成功终帧可能先于 HTTP 结束标记到达。后台只尝试读完短尾，
/// 让 HTTP/1.1 连接可回到池里，Agent 收尾不等上游；同时驱动分片无关的预算结算。
#[derive(Default)]
pub(super) struct CompletedSseDrains {
    tasks: parking_lot::Mutex<JoinSet<()>>,
}

impl CompletedSseDrains {
    pub(super) const MAX_DRAINS: usize = 8;
    pub(super) const MAX_TRAILING_BYTES: usize = 16 * 1024;
    pub(super) const TIMEOUT: Duration = Duration::from_millis(250);

    pub(super) fn spawn(&self, response: reqwest::Response) {
        self.spawn_with_handler(
            response,
            NoopDrainHandler {
                remaining: Self::MAX_TRAILING_BYTES,
            },
            false,
        );
    }

    pub(super) fn spawn_with_handler<H: SseDrainHandler>(
        &self,
        mut response: reqwest::Response,
        handler: H,
        already_exceeded: bool,
    ) {
        if already_exceeded {
            drop(response);
            handler.finish(SseDrainOutcome::TrailingLimitExceeded);
            return;
        }
        let mut tasks = self.tasks.lock();
        while tasks.try_join_next().is_some() {}
        if tasks.len() >= Self::MAX_DRAINS {
            drop(tasks);
            drop(response);
            handler.finish(SseDrainOutcome::QueueSaturated);
            return;
        }
        tasks.spawn(async move {
            let mut handler = Some(handler);
            let outcome = tokio::time::timeout(Self::TIMEOUT, async {
                loop {
                    match response.chunk().await {
                        Ok(Some(chunk)) => {
                            let h = handler.as_mut().expect("drain handler present");
                            if !h.on_chunk(&chunk) {
                                return SseDrainOutcome::TrailingLimitExceeded;
                            }
                        }
                        Ok(None) => return SseDrainOutcome::CleanEof,
                        Err(_) => return SseDrainOutcome::ReadError,
                    }
                }
            })
            .await
            .unwrap_or(SseDrainOutcome::TimedOut);
            if let Some(h) = handler.take() {
                h.finish(outcome);
            }
        });
    }

    pub(super) async fn shutdown(&self) {
        let mut tasks = std::mem::take(&mut *self.tasks.lock());
        tasks.shutdown().await;
    }

    #[cfg(test)]
    pub(super) async fn wait_for_drains(&self) {
        let mut tasks = std::mem::take(&mut *self.tasks.lock());
        while tasks.join_next().await.is_some() {}
    }
}

/// 只约束已经堵住的下行 socket 写入。上游还未提供数据时不启动计时。
pub(super) struct WriteWatchdog<I> {
    inner: I,
    timeout: Duration,
    stalled: Option<Pin<Box<Sleep>>>,
}

impl<I> WriteWatchdog<I> {
    pub(super) fn new(inner: I, timeout: Duration) -> Self {
        Self {
            inner,
            timeout,
            stalled: None,
        }
    }

    fn watch_write(
        &mut self,
        cx: &mut Context<'_>,
        result: Poll<io::Result<usize>>,
    ) -> Poll<io::Result<usize>> {
        match result {
            Poll::Ready(Ok(written)) if written > 0 => {
                self.stalled = None;
                result
            }
            Poll::Ready(_) => result,
            Poll::Pending => {
                let deadline = self
                    .stalled
                    .get_or_insert_with(|| Box::pin(tokio::time::sleep(self.timeout)));
                if deadline.as_mut().poll(cx).is_ready() {
                    Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "gateway downstream write stalled",
                    )))
                } else {
                    Poll::Pending
                }
            }
        }
    }
}

impl<I: AsyncRead + Unpin> AsyncRead for WriteWatchdog<I> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_read(cx, buffer)
    }
}

impl<I: AsyncWrite + Unpin> AsyncWrite for WriteWatchdog<I> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let result = Pin::new(&mut this.inner).poll_write(cx, buffer);
        this.watch_write(cx, result)
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffers: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let result = Pin::new(&mut this.inner).poll_write_vectored(cx, buffers);
        this.watch_write(cx, result)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn supplier_capacity_is_retained_until_the_stream_permit_drops() {
        let load = Arc::new(ProviderLoad::default());
        let mut streams = Vec::new();
        for _ in 0..16 {
            let mut permit = load.try_acquire("slow").unwrap();
            permit.release_buffered();
            streams.push(permit);
        }
        assert!(load.try_acquire("slow").is_none());
        assert!(load.try_acquire("fast").is_some());
        drop(streams.pop());
        assert!(load.try_acquire("slow").is_some());
        drop(streams);
        assert!(load.counts.lock().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn downstream_deadline_starts_on_backpressure_and_resets_on_progress() {
        let deadline = Duration::from_secs(4);
        let (socket, mut peer) = tokio::io::duplex(1);
        let mut socket = WriteWatchdog::new(socket, deadline);
        tokio::time::advance(Duration::from_secs(100)).await;
        socket.write_all(b"a").await.unwrap();

        {
            let mut blocked = std::pin::pin!(socket.write_all(b"b"));
            assert!(futures::poll!(&mut blocked).is_pending());
            tokio::time::advance(Duration::from_secs(3)).await;
            assert!(futures::poll!(&mut blocked).is_pending());
            assert_eq!(peer.read_u8().await.unwrap(), b'a');
            blocked.await.unwrap();
        }

        let mut blocked = std::pin::pin!(socket.write_all(b"c"));
        assert!(futures::poll!(&mut blocked).is_pending());
        tokio::time::advance(Duration::from_secs(3)).await;
        assert!(futures::poll!(&mut blocked).is_pending());
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(blocked.await.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert_eq!(peer.read_u8().await.unwrap(), b'b');
    }
}
