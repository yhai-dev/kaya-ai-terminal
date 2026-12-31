//! `RelayTransport` — 方案 B 的传输实现：kaya 主动外连 yunhou relay 的 WSS 客户端。
//!
//! 硬化设计：
//! - **统一出站限流器（`OutboundRateLimiter`）**：默认 75 帧/秒、突发 15 帧、预留控制帧余量
//!   （`CONTROL_HEADROOM = 5`），结合 1s 滑动窗口与有符号令牌欠账统一约束 `Hello` / `Renew` /
//!   `Pong` / `App`，防止重连冲刷或续票撞穿服务端 100 帧/s 滑动窗口。
//! - **三级优先级出站队列**：P0（控制 / `Bye` 队头插队 / `GrantSync` / Read / Write / Hello）
//!   > P1（关键边沿 `AgentEvent` / SPA 授权卡）> P2（按 `(target_device_id, pane_id)` 就地合并的遥测与 SPA 增量）。
//! - **有界写超时**：全部 `sink.send`（含 `Hello`、`Renew`、`Pong`、`Close` 与 app 帧）均受 10s 写超时保护。
//! - **取消与排空**：WS 建连与首帧握手包裹在 `shutdown` 等待中；`supervisor` 退出时主动 `close_and_drain()` 失败全部挂起 `ack`。
//! - **终态分类**：`ClosedReason::Replaced` 归类为冲突终态 `AuthFailed`，杜绝克隆 `device.json` 互相踢连风暴。
//! - **节流与续票安全**：`Undeliverable` 按设备冷却去重避免打爆 `presence_tx`；`TicketExpiring` 必传 `force_refresh = true`，
//!   且后台续票 task 受连接作用域 `Drop` guard 保护，断连即中止。

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures_util::{Sink, SinkExt, StreamExt};
use tokio::sync::{broadcast, mpsc, oneshot, watch, Notify};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message as WsMessage;

use super::protocol::{
    classify_app_frame, AppFrame, ClosedReason, CoalesceKey, Envelope, HelloFrame,
    OutboundPriority, PeerStreamKind, PresenceFrame, RenewFrame, Role, SpaStreamKey,
    MAX_FRAME_BYTES, MAX_FRAME_RATE_PER_SEC, PROTOCOL_VERSION,
};
use super::transport::{
    OutboundFrameMeta, PreSendGuard, RemoteError, RemoteTransport, TransportStatus,
    TransportWriteAck,
};
use crate::channels::{jittered_backoff, BackoffJitter, ConnErrorLog, LivenessTracker};

/// TokenProvider 的错误分类。
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum TokenError {
    /// 传输级 / 临时失败：按退避重试。
    #[error("{0}")]
    Transient(String),
    /// entitlement 不足（relay ticket 签发 403）：终态，不重试。
    #[error("{0}")]
    Entitlement(String),
}

/// relay ticket 提供者：`force_refresh = true` 时强制向服务端重签（`TicketExpiring` 场景）。
pub type TokenProvider = Arc<dyn Fn(bool) -> TokenFuture + Send + Sync>;

pub type TokenFuture = Pin<Box<dyn Future<Output = Result<String, TokenError>> + Send>>;

pub const DEFAULT_OUTBOUND_CAPACITY: usize = 1000;
pub const DEFAULT_RATE_LIMIT_PER_SEC: u32 = 75;
pub const DEFAULT_RATE_LIMIT_BURST: u32 = 15;
pub const DEFAULT_WRITE_TIMEOUT: Duration = Duration::from_secs(10);

/// 为 `Hello` / `Renew` / `Pong` 等控制帧保留的服务端 1s 滑动窗口余量，确保 `App` 帧无法独自占满 100 帧/s 窗口。
const CONTROL_HEADROOM: usize = 5;
const RATE_LIMIT_WINDOW: Duration = Duration::from_secs(1);
/// 滑动窗口过期安全余量：确保闭合窗口 `[ts_i, ts_i + 1s]` 边界上的帧不会被提前逐出。
const RATE_LIMIT_WINDOW_EXPIRY_MARGIN: Duration = Duration::from_millis(1);

const RECONNECT_MIN: Duration = Duration::from_secs(1);
const RECONNECT_MAX: Duration = Duration::from_secs(30);
const STABLE_RESET: Duration = Duration::from_secs(60);
const READ_TIMEOUT: Duration = Duration::from_secs(90);
const HELLO_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const PROXY_CHANGED_REASON: &str = "relay 代理配置已变更,重连";
const WATCHDOG_TICK: Duration = Duration::from_secs(1);
const INBOUND_BROADCAST_CAPACITY: usize = 256;
const PRESENCE_BROADCAST_CAPACITY: usize = 16;
const UNDELIVERABLE_THROTTLE_COOLDOWN: Duration = Duration::from_secs(5);
const UNDELIVERABLE_THROTTLE_MAX_ENTRIES: usize = 256;

/// RelayTransport 配置。
pub struct RelayTransportConfig {
    pub ws_url: String,
    pub device_id: String,
    pub device_name: String,
    pub app_version: String,
    pub token_provider: TokenProvider,
    pub outbound_capacity: usize,
    pub reconnect_min: Duration,
    pub reconnect_max: Duration,
    pub stable_reset: Duration,
    pub read_timeout: Duration,
    pub hello_timeout: Duration,
    pub connect_timeout: Duration,
    pub write_timeout: Duration,
    pub watchdog_tick: Duration,
    pub rate_limit_per_sec: u32,
    pub rate_limit_burst: u32,
}

impl RelayTransportConfig {
    pub fn new(
        ws_url: String,
        device_id: String,
        device_name: String,
        app_version: String,
        token_provider: TokenProvider,
    ) -> Self {
        Self {
            ws_url,
            device_id,
            device_name,
            app_version,
            token_provider,
            outbound_capacity: DEFAULT_OUTBOUND_CAPACITY,
            reconnect_min: RECONNECT_MIN,
            reconnect_max: RECONNECT_MAX,
            stable_reset: STABLE_RESET,
            read_timeout: READ_TIMEOUT,
            hello_timeout: HELLO_TIMEOUT,
            connect_timeout: CONNECT_TIMEOUT,
            write_timeout: DEFAULT_WRITE_TIMEOUT,
            watchdog_tick: WATCHDOG_TICK,
            rate_limit_per_sec: DEFAULT_RATE_LIMIT_PER_SEC,
            rate_limit_burst: DEFAULT_RATE_LIMIT_BURST,
        }
    }
}

// ─── 本地出站令牌桶与统一滑动窗口限流器（75 帧/秒，突发 15，预留控制帧余量）────

#[cfg(test)]
#[derive(Debug)]
struct TokenBucket {
    enabled: bool,
    token_cost_ns: u128,
    max_ns: u128,
    available_ns: u128,
    last_refill: tokio::time::Instant,
}

#[cfg(test)]
impl TokenBucket {
    fn new(rate_per_sec: u32, burst: u32) -> Self {
        if rate_per_sec == 0 || burst == 0 {
            return Self {
                enabled: false,
                token_cost_ns: 0,
                max_ns: 0,
                available_ns: 0,
                last_refill: tokio::time::Instant::now(),
            };
        }
        let token_cost_ns = 1_000_000_000u128 / u128::from(rate_per_sec);
        let max_ns = token_cost_ns.saturating_mul(u128::from(burst));
        Self {
            enabled: true,
            token_cost_ns,
            max_ns,
            available_ns: max_ns,
            last_refill: tokio::time::Instant::now(),
        }
    }

    fn refill(&mut self, now: tokio::time::Instant) {
        if !self.enabled {
            return;
        }
        let elapsed = now.saturating_duration_since(self.last_refill).as_nanos();
        self.available_ns = self.available_ns.saturating_add(elapsed).min(self.max_ns);
        self.last_refill = now;
    }

    fn wait_duration(&mut self, now: tokio::time::Instant) -> Option<Duration> {
        if !self.enabled {
            return None;
        }
        self.refill(now);
        if self.available_ns >= self.token_cost_ns {
            None
        } else {
            let deficit = self.token_cost_ns - self.available_ns;
            Some(Duration::from_nanos(deficit.max(1) as u64))
        }
    }

    fn consume(&mut self, now: tokio::time::Instant) {
        if !self.enabled {
            return;
        }
        self.refill(now);
        self.available_ns = self.available_ns.saturating_sub(self.token_cost_ns);
    }
}

/// 统一出站限流器：同时维护精确 1s 滑动窗口（含 1ms 边界安全余量）与有符号令牌欠账。
///
/// - `app_window_cap` 为控制帧（`Hello` / `Renew` / `Pong`）预留至少 `CONTROL_HEADROOM` 槽位，
///   确保 `App` 帧无法独自占满服务端 `MAX_FRAME_RATE_PER_SEC`（100 帧/s）窗口；
/// - 控制帧通过 [`Self::record_control`] 记入滑动窗口并扣除有符号令牌欠账（下限 `-max_ns`），
///   使紧随其后的 `App` 帧立即让出时间片而不是经 `saturating_sub` 丢失扣费；
/// - `hard_window_cap = MAX_FRAME_RATE_PER_SEC - 1` 兜底全连接硬上限，确保任意闭合 1s 窗口
///   `[ts_i, ts_i + 1s]` 内总帧数严格 `< 100`。
#[derive(Debug)]
struct OutboundRateLimiter {
    enabled: bool,
    token_cost_ns: i128,
    max_ns: i128,
    available_ns: i128,
    last_refill: tokio::time::Instant,
    app_window_cap: usize,
    hard_window_cap: usize,
    sent_window: VecDeque<tokio::time::Instant>,
}

impl OutboundRateLimiter {
    fn new(rate_per_sec: u32, burst: u32) -> Self {
        let now = tokio::time::Instant::now();
        if rate_per_sec == 0 || burst == 0 {
            return Self {
                enabled: false,
                token_cost_ns: 0,
                max_ns: 0,
                available_ns: 0,
                last_refill: now,
                app_window_cap: usize::MAX,
                hard_window_cap: usize::MAX,
                sent_window: VecDeque::new(),
            };
        }
        let server_cap = MAX_FRAME_RATE_PER_SEC as usize;
        let hard_window_cap = server_cap.saturating_sub(1).max(1);
        let max_app_cap = server_cap.saturating_sub(CONTROL_HEADROOM).max(1);
        let app_window_cap = (rate_per_sec.saturating_add(burst) as usize)
            .min(max_app_cap)
            .max(1);
        let token_cost_ns = 1_000_000_000u128.div_ceil(u128::from(rate_per_sec)) as i128;
        let max_ns = token_cost_ns.saturating_mul(i128::from(burst));
        Self {
            enabled: true,
            token_cost_ns,
            max_ns,
            available_ns: max_ns,
            last_refill: now,
            app_window_cap,
            hard_window_cap,
            sent_window: VecDeque::with_capacity(server_cap),
        }
    }

    fn evict_expired(&mut self, now: tokio::time::Instant) {
        let cutoff = RATE_LIMIT_WINDOW + RATE_LIMIT_WINDOW_EXPIRY_MARGIN;
        while let Some(&oldest) = self.sent_window.front() {
            if now.saturating_duration_since(oldest) >= cutoff {
                self.sent_window.pop_front();
            } else {
                break;
            }
        }
    }

    fn refill(&mut self, now: tokio::time::Instant) {
        if !self.enabled {
            return;
        }
        let elapsed = now.saturating_duration_since(self.last_refill).as_nanos() as i128;
        self.available_ns = self.available_ns.saturating_add(elapsed).min(self.max_ns);
        self.last_refill = now;
    }

    fn window_wait(&self, now: tokio::time::Instant, cap: usize) -> Option<Duration> {
        if self.sent_window.len() < cap {
            return None;
        }
        let idx = self.sent_window.len() - cap;
        let expiry_target =
            self.sent_window[idx] + RATE_LIMIT_WINDOW + RATE_LIMIT_WINDOW_EXPIRY_MARGIN;
        let wait = expiry_target.saturating_duration_since(now);
        Some(wait.max(Duration::from_nanos(1)))
    }

    fn control_wait_duration(&mut self, now: tokio::time::Instant) -> Option<Duration> {
        if !self.enabled {
            return None;
        }
        self.evict_expired(now);
        self.window_wait(now, self.hard_window_cap)
    }

    fn app_wait_duration(&mut self, now: tokio::time::Instant) -> Option<Duration> {
        if !self.enabled {
            return None;
        }
        self.evict_expired(now);
        self.refill(now);
        let bucket_wait = if self.available_ns >= self.token_cost_ns {
            None
        } else {
            let deficit = (self.token_cost_ns - self.available_ns).max(1);
            Some(Duration::from_nanos(
                deficit.min(i128::from(u64::MAX)) as u64
            ))
        };
        let win_wait = self.window_wait(now, self.app_window_cap);
        match (bucket_wait, win_wait) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }

    fn record_control(&mut self, now: tokio::time::Instant) {
        if !self.enabled {
            return;
        }
        self.evict_expired(now);
        self.refill(now);
        self.sent_window.push_back(now);
        self.available_ns = self
            .available_ns
            .saturating_sub(self.token_cost_ns)
            .max(-self.max_ns);
    }

    fn record_app(&mut self, now: tokio::time::Instant) {
        if !self.enabled {
            return;
        }
        self.evict_expired(now);
        self.refill(now);
        self.sent_window.push_back(now);
        self.available_ns = self
            .available_ns
            .saturating_sub(self.token_cost_ns)
            .max(-self.max_ns);
    }
}

// ─── 连接作用域续票取消守卫 ──────────────────────────────────────────────────

#[derive(Default)]
struct RenewTaskGuard(Option<JoinHandle<()>>);

impl RenewTaskGuard {
    fn replace(&mut self, handle: JoinHandle<()>) {
        if let Some(prev) = self.0.take() {
            prev.abort();
        }
        self.0 = Some(handle);
    }

    fn clear(&mut self) {
        if let Some(prev) = self.0.take() {
            prev.abort();
        }
    }
}

impl Drop for RenewTaskGuard {
    fn drop(&mut self) {
        self.clear();
    }
}

// ─── 三级优先级出站缓冲（有界 + 分通道 P2 合并 + 因果驱逐 + 出队序号）──────

#[derive(Debug)]
enum QueuedPayload {
    Text(String),
    PeerV2(Box<AppFrame>),
}

struct RawQueuedFrame {
    payload: QueuedPayload,
    droppable: bool,
    coalesce: Option<CoalesceKey>,
    peer_stream: Option<PeerStreamKind>,
    peer_target_device: Option<String>,
    peer_pane_id: Option<String>,
    sensitive_peer_content: bool,
    protected_peer_control: bool,
    guard: Option<PreSendGuard>,
    spa_stream: Option<SpaStreamKey>,
    spa_epoch: Option<u64>,
    enqueue_seq: u64,
    ack: Option<oneshot::Sender<Result<(), String>>>,
}

impl fmt::Debug for RawQueuedFrame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RawQueuedFrame")
            .field("droppable", &self.droppable)
            .field("peer_stream", &self.peer_stream)
            .field("peer_target_device", &self.peer_target_device)
            .field("peer_pane_id", &self.peer_pane_id)
            .field("sensitive_peer_content", &self.sensitive_peer_content)
            .field("spa_stream", &self.spa_stream)
            .field("spa_epoch", &self.spa_epoch)
            .field("enqueue_seq", &self.enqueue_seq)
            .field("has_guard", &self.guard.is_some())
            .finish()
    }
}

struct QueuedFrame {
    text: String,
    ack: Option<oneshot::Sender<Result<(), String>>>,
    guard: Option<PreSendGuard>,
}

impl fmt::Debug for QueuedFrame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QueuedFrame")
            .field("text_len", &self.text.len())
            .field("has_ack", &self.ack.is_some())
            .field("has_guard", &self.guard.is_some())
            .finish()
    }
}

#[derive(Debug, Default)]
struct QueueInner {
    p0: VecDeque<RawQueuedFrame>,
    p1: VecDeque<RawQueuedFrame>,
    p2: VecDeque<RawQueuedFrame>,
    closed: bool,
    dropped_total: u64,
    coalesced_total: u64,
    next_enqueue_seq: u64,
    /// 按 `stream_id` 在**实际出队写 wire 前**单调递增的 `stream_seq`，防止优先级插队造成序倒挂。
    peer_stream_seqs: HashMap<String, u64>,
}

impl QueueInner {
    fn total_len(&self) -> usize {
        self.p0.len() + self.p1.len() + self.p2.len()
    }

    fn pop_next(&mut self) -> Option<RawQueuedFrame> {
        if let Some(f) = self.p0.pop_front() {
            return Some(f);
        }
        // P1 与 P2 的因果栅栏：保持同 SPA 流（conversation_id, generation）在 P1 内的相对 FIFO，
        // 且任意带 `spa_stream` 的 P1 帧（tool_call_started / grant / assistant_finished /
        // chat_finished 等）都必须等 P2 中同流更早入队的增量全部出队后才允许放行，保证严格同流因果序。
        let mut blocked_streams: HashSet<SpaStreamKey> = HashSet::new();
        let mut ready_p1_idx: Option<usize> = None;
        for (idx, item) in self.p1.iter().enumerate() {
            if let Some(ref stream) = item.spa_stream {
                if blocked_streams.contains(stream) {
                    continue;
                }
                if self.p2.iter().any(|p2_item| {
                    p2_item.spa_stream.as_ref() == Some(stream)
                        && p2_item.enqueue_seq < item.enqueue_seq
                }) {
                    blocked_streams.insert(stream.clone());
                    continue;
                }
            }
            ready_p1_idx = Some(idx);
            break;
        }
        if let Some(idx) = ready_p1_idx {
            return self.p1.remove(idx);
        }
        // 优先级继承：当 P1 全部被同流更早 P2 增量阻塞时，优先弹出属于受阻流的 earliest P2 项，
        // 避免其他流的大量 P2 流量长时间饿死受阻的 P1 关键帧。
        if !blocked_streams.is_empty() {
            if let Some(idx) = self.p2.iter().position(|p2_item| {
                p2_item
                    .spa_stream
                    .as_ref()
                    .is_some_and(|stream| blocked_streams.contains(stream))
            }) {
                return self.p2.remove(idx);
            }
        }
        self.p2.pop_front()
    }

    fn evict_matching(
        q: &mut VecDeque<RawQueuedFrame>,
        reason: &'static str,
        evicted: &mut Vec<(oneshot::Sender<Result<(), String>>, &'static str)>,
        mut pred: impl FnMut(&RawQueuedFrame) -> bool,
    ) -> u64 {
        let mut count = 0u64;
        let mut idx = 0;
        while idx < q.len() {
            if pred(&q[idx]) {
                if let Some(mut item) = q.remove(idx) {
                    if let Some(tx) = item.ack.take() {
                        evicted.push((tx, reason));
                    }
                    count += 1;
                }
            } else {
                idx += 1;
            }
        }
        count
    }
}

fn flush_evicted_acks(evicted: Vec<(oneshot::Sender<Result<(), String>>, &'static str)>) {
    for (tx, reason) in evicted {
        let _ = tx.send(Err(reason.into()));
    }
}

/// 三级优先级出站队列（P0 > P1 > P2）。
#[derive(Debug)]
struct OutboundQueue {
    inner: parking_lot::Mutex<QueueInner>,
    notify: Notify,
    capacity: usize,
}

impl OutboundQueue {
    fn new(capacity: usize) -> Self {
        Self {
            inner: parking_lot::Mutex::new(QueueInner::default()),
            notify: Notify::new(),
            capacity,
        }
    }

    #[cfg(test)]
    fn push(&self, frame: AppFrame) -> Result<(), RemoteError> {
        self.push_with_ack(frame, None)
    }

    fn push_with_ack(
        &self,
        frame: AppFrame,
        ack: Option<oneshot::Sender<Result<(), String>>>,
    ) -> Result<(), RemoteError> {
        self.push_checked_with_ack(frame, OutboundFrameMeta::default(), None, ack)
    }

    fn push_checked_with_ack(
        &self,
        frame: AppFrame,
        meta_override: OutboundFrameMeta,
        guard: Option<PreSendGuard>,
        ack: Option<oneshot::Sender<Result<(), String>>>,
    ) -> Result<(), RemoteError> {
        // 先在队列锁外检查守卫，避免与业务回调产生锁反转，同时在已撤权/退出时立即拒绝入队。
        if let Some(ref check) = guard {
            if !check() {
                if let Some(tx) = ack {
                    let _ = tx.send(Err("pre_send_guard_rejected".into()));
                }
                return Err(RemoteError::Closed("pre_send_guard_rejected".into()));
            }
        }

        let meta = classify_app_frame(&frame);
        let envelope = Envelope::App(frame);
        let text = match serde_json::to_string(&envelope) {
            Ok(t) => t,
            Err(e) => {
                let msg = format!("app 帧序列化失败: {e}");
                if let Some(tx) = ack {
                    let _ = tx.send(Err(msg.clone()));
                }
                return Err(RemoteError::Closed(msg));
            }
        };
        let Envelope::App(frame) = envelope else {
            unreachable!();
        };

        let (actual_len, payload) = if meta.is_peer_v2 {
            let cur_seq_len = frame
                .payload
                .get("stream_seq")
                .and_then(|v| v.as_str())
                .map_or(0, str::len);
            // 预留 `u64::MAX`（20 字节 ASCII）或补字段开销，确保出队重写 `stream_seq` 后不会越过帧上限。
            let reserve = if frame.payload.get("stream_seq").is_some() {
                20usize.saturating_sub(cur_seq_len)
            } else {
                36
            };
            (text.len() + reserve, QueuedPayload::PeerV2(Box::new(frame)))
        } else {
            (text.len(), QueuedPayload::Text(text))
        };

        if actual_len > MAX_FRAME_BYTES {
            let err = RemoteError::FrameTooLarge {
                actual: actual_len,
                max: MAX_FRAME_BYTES,
            };
            if let Some(tx) = ack {
                let _ = tx.send(Err(err.to_string()));
            }
            return Err(err);
        }

        let peer_target_device = meta_override
            .peer_target_device_id
            .or(meta.peer_target_device);
        let peer_pane_id = meta_override.peer_pane_id.or(meta.peer_pane_id);
        let sensitive_peer_content = (meta_override.sensitive_peer_content
            || meta.sensitive_peer_content)
            && !meta.protected_peer_control;
        let effective_priority = if meta_override.force_non_droppable
            && meta.priority == OutboundPriority::P2Telemetry
        {
            OutboundPriority::P1Edge
        } else {
            meta.priority
        };
        let droppable = if meta_override.force_non_droppable {
            false
        } else {
            meta.droppable
        };
        let coalesce = if meta_override.force_non_droppable {
            None
        } else {
            meta.coalesce
        };
        let spa_epoch = if meta.is_peer_v2 {
            None
        } else {
            meta_override.spa_epoch
        };

        let mut queued = RawQueuedFrame {
            payload,
            droppable,
            coalesce,
            peer_stream: meta.peer_stream,
            peer_target_device,
            peer_pane_id,
            sensitive_peer_content,
            protected_peer_control: meta.protected_peer_control,
            guard,
            spa_stream: meta.spa_stream,
            spa_epoch,
            enqueue_seq: 0,
            ack,
        };

        let mut g = self.inner.lock();
        if g.closed {
            drop(g);
            if let Some(tx) = queued.ack {
                let _ = tx.send(Err("出站队列已关闭".into()));
            }
            return Err(RemoteError::Closed("出站队列已关闭".into()));
        }

        g.next_enqueue_seq = g.next_enqueue_seq.saturating_add(1);
        queued.enqueue_seq = g.next_enqueue_seq;

        let mut evicted_acks = Vec::new();

        // 1) Bye 因果驱逐：插队到 P0 队头前，先清理同目标设备尚在队列中的旧 Hello / AgentEvent，
        //    避免旧流事件或快照晚于 Bye 发出导致对端投影复活。
        if matches!(queued.peer_stream, Some(PeerStreamKind::Bye)) {
            if let Some(ref dev) = queued.peer_target_device {
                let reason = "被同一设备的更新 Bye 帧因果驱逐";
                let removed =
                    QueueInner::evict_matching(&mut g.p0, reason, &mut evicted_acks, |item| {
                        item.peer_target_device.as_deref() == Some(dev.as_str())
                            && matches!(
                                item.peer_stream,
                                Some(PeerStreamKind::Hello | PeerStreamKind::AgentEvent)
                            )
                    }) + QueueInner::evict_matching(&mut g.p1, reason, &mut evicted_acks, |item| {
                        item.peer_target_device.as_deref() == Some(dev.as_str())
                            && matches!(item.peer_stream, Some(PeerStreamKind::AgentEvent))
                    }) + QueueInner::evict_matching(&mut g.p2, reason, &mut evicted_acks, |item| {
                        item.peer_target_device.as_deref() == Some(dev.as_str())
                            && matches!(item.peer_stream, Some(PeerStreamKind::AgentEvent))
                    });
                g.coalesced_total += removed;
            }
        }

        // 2) P1 边沿因果驱逐：同 `(target_device_id, pane_id)` 的关键边沿（如 Exited/Waiting
        //    或强制非可丢的权限变更 StatusUpdate）入队前先清理尚未发送的 P2 遥测，
        //    避免旧 Busy/StatusUpdate 在边沿之后重放或复活。
        if effective_priority == OutboundPriority::P1Edge
            && matches!(queued.peer_stream, Some(PeerStreamKind::AgentEvent))
        {
            if let (Some(ref dev), Some(ref pane)) =
                (&queued.peer_target_device, &queued.peer_pane_id)
            {
                let removed = QueueInner::evict_matching(
                    &mut g.p2,
                    "被同 pane 更新的 P1 AgentEvent 因果驱逐",
                    &mut evicted_acks,
                    |item| {
                        item.peer_target_device.as_deref() == Some(dev.as_str())
                            && item.peer_pane_id.as_deref() == Some(pane.as_str())
                            && matches!(item.peer_stream, Some(PeerStreamKind::AgentEvent))
                    },
                );
                g.coalesced_total += removed;
            }
        }

        // 3) P2 同 `(target_device_id, pane_id, channel)` 合并：先移除旧项并在后面按时序推入 P2 队尾，
        //    确保不同通道间（RunState vs StatusUpdate）的相对时序不被旧槽位打乱。
        if effective_priority == OutboundPriority::P2Telemetry {
            if let Some(ref key) = queued.coalesce {
                let removed = QueueInner::evict_matching(
                    &mut g.p2,
                    "P2 遥测被更新帧合并覆盖",
                    &mut evicted_acks,
                    |item| item.coalesce.as_ref() == Some(key),
                );
                g.coalesced_total += removed;
            }
        }

        if g.total_len() >= self.capacity {
            if self.capacity > 0 {
                if let Some(mut evicted) = g.p2.pop_front() {
                    g.dropped_total += 1;
                    if let Some(tx) = evicted.ack.take() {
                        evicted_acks.push((tx, "出站缓冲已满,该帧被丢弃"));
                    }
                } else if queued.droppable {
                    g.dropped_total += 1;
                    let report_full = meta.is_peer_v2 || queued.ack.is_some();
                    drop(g);
                    flush_evicted_acks(evicted_acks);
                    if let Some(tx) = queued.ack {
                        let _ = tx.send(Err("出站缓冲已满,该帧被丢弃".into()));
                    }
                    return if report_full {
                        Err(RemoteError::BufferFull)
                    } else {
                        Ok(())
                    };
                } else {
                    drop(g);
                    flush_evicted_acks(evicted_acks);
                    if let Some(tx) = queued.ack {
                        let _ = tx.send(Err("出站缓冲已满,该帧被丢弃".into()));
                    }
                    return Err(RemoteError::BufferFull);
                }
            } else {
                drop(g);
                flush_evicted_acks(evicted_acks);
                if let Some(tx) = queued.ack {
                    let _ = tx.send(Err("出站缓冲已满,该帧被丢弃".into()));
                }
                return Err(RemoteError::BufferFull);
            }
        }

        match effective_priority {
            OutboundPriority::P0Control => {
                if meta.front {
                    g.p0.push_front(queued);
                } else {
                    g.p0.push_back(queued);
                }
            }
            OutboundPriority::P1Edge => g.p1.push_back(queued),
            OutboundPriority::P2Telemetry => g.p2.push_back(queued),
        }
        drop(g);
        flush_evicted_acks(evicted_acks);
        self.notify.notify_one();
        Ok(())
    }

    fn is_empty(&self) -> bool {
        self.inner.lock().total_len() == 0
    }

    async fn wait_available(&self) -> bool {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let g = self.inner.lock();
                if g.total_len() > 0 {
                    return true;
                }
                if g.closed {
                    return false;
                }
            }
            notified.await;
        }
    }

    /// 立即移除跨所有优先级队列中发往 `target_device_id`（可选限定 `pane_id`）的敏感对端内容帧，
    /// 绝不移除 `Bye` / `Exited` / `GrantSync` 等控制帧；被清除帧的 `ack` 立即收口为 `Err`。
    fn purge_peer_queued(&self, target_device_id: &str, pane_id: Option<&str>) -> u64 {
        let mut evicted_acks = Vec::new();
        let reason = "出站敏感内容帧已被撤权/退出清理";
        let removed = {
            let mut g = self.inner.lock();
            let mut pred = |item: &RawQueuedFrame| {
                item.sensitive_peer_content
                    && !item.protected_peer_control
                    && item.peer_target_device.as_deref() == Some(target_device_id)
                    && pane_id.is_none_or(|p| item.peer_pane_id.as_deref() == Some(p))
            };
            let removed =
                QueueInner::evict_matching(&mut g.p0, reason, &mut evicted_acks, &mut pred)
                    + QueueInner::evict_matching(&mut g.p1, reason, &mut evicted_acks, &mut pred)
                    + QueueInner::evict_matching(&mut g.p2, reason, &mut evicted_acks, &mut pred);
            g.dropped_total += removed;
            removed
        };
        flush_evicted_acks(evicted_acks);
        removed
    }

    /// 登出/切号时立即移除跨所有优先级队列中全部非 `Bye` 的 peer 业务帧（含请求/回执/授权/Hello/事件），
    /// 绝不移除 `Bye` 优雅退场帧与 SPA 帧；被清除帧的 `ack` 立即收口为 `"pre_send_guard_rejected"`。
    fn purge_peer_queued_all(&self) -> u64 {
        let mut evicted_acks = Vec::new();
        let reason = "pre_send_guard_rejected";
        let removed = {
            let mut g = self.inner.lock();
            let mut pred = |item: &RawQueuedFrame| {
                (matches!(item.payload, QueuedPayload::PeerV2(_))
                    || item.peer_target_device.is_some())
                    && !matches!(item.peer_stream, Some(PeerStreamKind::Bye))
            };
            let removed =
                QueueInner::evict_matching(&mut g.p0, reason, &mut evicted_acks, &mut pred)
                    + QueueInner::evict_matching(&mut g.p1, reason, &mut evicted_acks, &mut pred)
                    + QueueInner::evict_matching(&mut g.p2, reason, &mut evicted_acks, &mut pred);
            g.dropped_total += removed;
            removed
        };
        flush_evicted_acks(evicted_acks);
        removed
    }

    /// 立即移除跨所有优先级队列中 `spa_epoch` 匹配（`Some(e)` 且 `max_epoch.is_none_or(|m| e <= m)`）
    /// 的 SPA 出站帧，绝不碰 `spa_epoch.is_none()` 的 peer 帧；被清除帧的 `ack` 收口为 `"spa_revoked"`。
    fn purge_spa_queued(&self, max_epoch: Option<u64>) -> u64 {
        let mut evicted_acks = Vec::new();
        let reason = "spa_revoked";
        let removed = {
            let mut g = self.inner.lock();
            let mut pred = |item: &RawQueuedFrame| {
                item.spa_epoch
                    .is_some_and(|e| max_epoch.is_none_or(|m| e <= m))
            };
            let removed =
                QueueInner::evict_matching(&mut g.p0, reason, &mut evicted_acks, &mut pred)
                    + QueueInner::evict_matching(&mut g.p1, reason, &mut evicted_acks, &mut pred)
                    + QueueInner::evict_matching(&mut g.p2, reason, &mut evicted_acks, &mut pred);
            g.dropped_total += removed;
            removed
        };
        flush_evicted_acks(evicted_acks);
        removed
    }

    async fn pop(&self) -> Option<QueuedFrame> {
        loop {
            let popped = {
                let notified = self.notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                let maybe = {
                    let mut g = self.inner.lock();
                    if let Some(item) = g.pop_next() {
                        Some(item)
                    } else if g.closed {
                        return None;
                    } else {
                        None
                    }
                };
                if let Some(res) = maybe {
                    Some(res)
                } else {
                    notified.await;
                    None
                }
            };
            let Some(mut item) = popped else {
                continue;
            };
            match item.payload {
                QueuedPayload::Text(text) => {
                    return Some(QueuedFrame {
                        text,
                        ack: item.ack,
                        guard: item.guard,
                    });
                }
                QueuedPayload::PeerV2(mut frame) => {
                    let assigned_seq = {
                        let stream_id = frame
                            .payload
                            .get("stream_id")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_owned();
                        let mut g = self.inner.lock();
                        let entry = g.peer_stream_seqs.entry(stream_id).or_insert(0);
                        *entry = entry.saturating_add(1);
                        *entry
                    };
                    if let Some(obj) = frame.payload.as_object_mut() {
                        obj.insert(
                            "stream_seq".into(),
                            serde_json::Value::String(assigned_seq.to_string()),
                        );
                    }
                    match serde_json::to_string(&Envelope::App(*frame)) {
                        Ok(text) => {
                            return Some(QueuedFrame {
                                text,
                                ack: item.ack,
                                guard: item.guard,
                            });
                        }
                        Err(e) => {
                            if let Some(tx) = item.ack.take() {
                                let _ = tx.send(Err(format!("peer app 帧出队序列化失败: {e}")));
                            }
                            continue;
                        }
                    }
                }
            }
        }
    }

    #[cfg(test)]
    fn close(&self) {
        {
            let mut g = self.inner.lock();
            g.closed = true;
        }
        self.notify.notify_waiters();
    }

    /// 关闭并主动排空所有分级队列，将挂起 `ack` 全部收口为 `Err(...)`。
    fn close_and_drain(&self) {
        let drained = {
            let mut g = self.inner.lock();
            g.closed = true;
            let mut out = Vec::with_capacity(g.total_len());
            out.extend(g.p0.drain(..));
            out.extend(g.p1.drain(..));
            out.extend(g.p2.drain(..));
            out
        };
        for item in drained {
            if let Some(tx) = item.ack {
                let _ = tx.send(Err("出站队列已关闭".into()));
            }
        }
        self.notify.notify_waiters();
    }

    fn dropped_total(&self) -> u64 {
        self.inner.lock().dropped_total
    }

    #[cfg(test)]
    fn coalesced_total(&self) -> u64 {
        self.inner.lock().coalesced_total
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.inner.lock().total_len()
    }
}

async fn send_ws_with_timeout<Si>(
    sink: &mut Si,
    msg: WsMessage,
    timeout: Duration,
    label: &str,
) -> Result<(), String>
where
    Si: futures_util::Sink<WsMessage> + Unpin,
    Si::Error: std::fmt::Display,
{
    match tokio::time::timeout(timeout, sink.send(msg)).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => Err(format!("{label}失败: {e}")),
        Err(_) => Err(format!("{label}超时({}s)", timeout.as_secs())),
    }
}

#[cfg(test)]
async fn write_frame_with_ack<Si>(
    sink: &mut Si,
    f: QueuedFrame,
    write_timeout: Duration,
) -> Result<(), String>
where
    Si: futures_util::Sink<WsMessage> + Unpin,
    Si::Error: std::fmt::Display,
{
    write_frame_with_ack_checked(sink, f, write_timeout)
        .await
        .map(|_| ())
}

async fn write_frame_with_ack_checked<Si>(
    sink: &mut Si,
    f: QueuedFrame,
    write_timeout: Duration,
) -> Result<bool, String>
where
    Si: futures_util::Sink<WsMessage> + Unpin,
    Si::Error: std::fmt::Display,
{
    let QueuedFrame { text, ack, guard } = f;
    let deadline = tokio::time::Instant::now() + write_timeout;

    // Step 1: 进 poll_ready 前先检查实时守卫：返回 false 即静默丢弃并收口 ack Err，
    // 不触发 ws 写入也不中断健康连接。
    if let Some(ref check) = guard {
        if !check() {
            if let Some(tx) = ack {
                let _ = tx.send(Err("pre_send_guard_rejected".into()));
            }
            return Ok(false);
        }
    }

    // Step 2: 等待 sink 具备写入能力（共用总写超时 deadline）；此处尚未调用 start_send，零字节离机。
    match tokio::time::timeout_at(
        deadline,
        std::future::poll_fn(|cx| Sink::poll_ready(Pin::new(&mut *sink), cx)),
    )
    .await
    {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            let msg = format!("pre_start_send_failed: relay app 帧发送失败: {e}");
            if let Some(tx) = ack {
                let _ = tx.send(Err(msg.clone()));
            }
            return Err(msg);
        }
        Err(_) => {
            let msg = format!(
                "pre_start_send_failed: relay app 帧发送超时({}s)",
                write_timeout.as_secs()
            );
            if let Some(tx) = ack {
                let _ = tx.send(Err(msg.clone()));
            }
            return Err(msg);
        }
    }

    // Step 3: poll_ready 返回 Ready 后、start_send 之前（零 .await 间隔）最后一次复核守卫，
    // 消除 poll_ready 等待窗口内的撤权竞态；被拒时不调用 start_send，保持健康连接打开。
    if let Some(ref check) = guard {
        if !check() {
            if let Some(tx) = ack {
                let _ = tx.send(Err("pre_send_guard_rejected".into()));
            }
            return Ok(false);
        }
    }

    // Step 4: 同步塞帧 start_send 并等待 poll_flush 在同一 deadline 内完成；
    // 一旦进入 start_send，任何失败或超时均标记为 post_start_send_failed，调用方须保守按 Ambiguous 处理。
    if let Err(e) = Sink::start_send(Pin::new(&mut *sink), WsMessage::Text(text.into())) {
        let msg = format!("post_start_send_failed: relay app 帧发送失败: {e}");
        if let Some(tx) = ack {
            let _ = tx.send(Err(msg.clone()));
        }
        return Err(msg);
    }

    match tokio::time::timeout_at(
        deadline,
        std::future::poll_fn(|cx| Sink::poll_flush(Pin::new(&mut *sink), cx)),
    )
    .await
    {
        Ok(Ok(())) => {
            if let Some(tx) = ack {
                let _ = tx.send(Ok(()));
            }
            Ok(true)
        }
        Ok(Err(e)) => {
            let msg = format!("post_start_send_failed: relay app 帧发送失败: {e}");
            if let Some(tx) = ack {
                let _ = tx.send(Err(msg.clone()));
            }
            Err(msg)
        }
        Err(_) => {
            let msg = format!(
                "post_start_send_failed: relay app 帧发送超时({}s)",
                write_timeout.as_secs()
            );
            if let Some(tx) = ack {
                let _ = tx.send(Err(msg.clone()));
            }
            Err(msg)
        }
    }
}

// ─── RelayTransport ────────────────────────────────────────────────────────

struct RelayInner {
    queue: OutboundQueue,
    status_tx: watch::Sender<TransportStatus>,
    inbound_tx: broadcast::Sender<AppFrame>,
    presence_tx: broadcast::Sender<PresenceFrame>,
    liveness: LivenessTracker,
    last_error: Arc<parking_lot::Mutex<Option<String>>>,
}

/// 方案 B 传输：主动外连 yunhou relay 的 WSS 客户端。
pub struct RelayTransport {
    inner: Arc<RelayInner>,
    first_inbound: parking_lot::Mutex<Option<broadcast::Receiver<AppFrame>>>,
    first_presence: parking_lot::Mutex<Option<broadcast::Receiver<PresenceFrame>>>,
}

/// 延迟启动的 `RelayTransport` 监督器句柄（#8）：
/// 允许调用方先完成被动的候选装配与最终代次提交，再显式启动网络连接与 `Hello` 握手；
/// 若候选在提交前被取消直接 drop，零网络连接、零后台 task。
pub struct RelaySupervisorStarter {
    config: RelayTransportConfig,
    inner: Arc<RelayInner>,
    shutdown: watch::Receiver<bool>,
}

impl RelaySupervisorStarter {
    pub fn start(self) -> JoinHandle<()> {
        let Self {
            config,
            inner,
            shutdown,
        } = self;
        tokio::spawn(async move {
            supervisor(config, inner, shutdown).await;
        })
    }
}

impl RelayTransport {
    /// 被动构造 `RelayTransport` 及其延迟监督器启动句柄（不建立网络连接、不 spawn task）。
    pub fn prepare(
        config: RelayTransportConfig,
        shutdown: watch::Receiver<bool>,
    ) -> (Self, RelaySupervisorStarter) {
        let inner = Arc::new(RelayInner {
            queue: OutboundQueue::new(config.outbound_capacity),
            status_tx: watch::channel(TransportStatus::Connecting).0,
            inbound_tx: broadcast::channel(INBOUND_BROADCAST_CAPACITY).0,
            presence_tx: broadcast::channel(PRESENCE_BROADCAST_CAPACITY).0,
            liveness: LivenessTracker::new(),
            last_error: Arc::new(parking_lot::Mutex::new(None)),
        });
        let first_inbound = inner.inbound_tx.subscribe();
        let first_presence = inner.presence_tx.subscribe();
        let starter = RelaySupervisorStarter {
            config,
            inner: inner.clone(),
            shutdown,
        };
        (
            Self {
                inner,
                first_inbound: parking_lot::Mutex::new(Some(first_inbound)),
                first_presence: parking_lot::Mutex::new(Some(first_presence)),
            },
            starter,
        )
    }

    pub fn start(
        config: RelayTransportConfig,
        shutdown: watch::Receiver<bool>,
    ) -> (Self, JoinHandle<()>) {
        let (transport, starter) = Self::prepare(config, shutdown);
        (transport, starter.start())
    }

    pub fn liveness(&self) -> LivenessTracker {
        self.inner.liveness.clone()
    }

    pub fn last_error(&self) -> Option<String> {
        self.inner.last_error.lock().clone()
    }

    pub fn dropped_outbound(&self) -> u64 {
        self.inner.queue.dropped_total()
    }

    pub fn purge_peer_queued(&self, target_device_id: &str, pane_id: Option<&str>) -> u64 {
        self.inner
            .queue
            .purge_peer_queued(target_device_id, pane_id)
    }

    pub fn purge_peer_queued_all(&self) -> u64 {
        self.inner.queue.purge_peer_queued_all()
    }

    pub fn purge_spa_queued(&self, max_epoch: Option<u64>) -> u64 {
        self.inner.queue.purge_spa_queued(max_epoch)
    }
}

#[async_trait]
impl RemoteTransport for RelayTransport {
    async fn send(&self, frame: AppFrame) -> Result<(), RemoteError> {
        self.inner.queue.push_with_ack(frame, None)
    }

    async fn send_acked(&self, frame: AppFrame) -> Result<TransportWriteAck, RemoteError> {
        let (tx, rx) = oneshot::channel();
        self.inner.queue.push_with_ack(frame, Some(tx))?;
        Ok(rx)
    }

    fn try_send_acked(&self, frame: AppFrame) -> Option<Result<TransportWriteAck, RemoteError>> {
        let (tx, rx) = oneshot::channel();
        Some(self.inner.queue.push_with_ack(frame, Some(tx)).map(|()| rx))
    }

    fn try_send_checked_acked(
        &self,
        frame: AppFrame,
        meta: OutboundFrameMeta,
        guard: Option<PreSendGuard>,
    ) -> Option<Result<TransportWriteAck, RemoteError>> {
        let (tx, rx) = oneshot::channel();
        Some(
            self.inner
                .queue
                .push_checked_with_ack(frame, meta, guard, Some(tx))
                .map(|()| rx),
        )
    }

    async fn send_checked(
        &self,
        frame: AppFrame,
        meta: OutboundFrameMeta,
        guard: Option<PreSendGuard>,
    ) -> Result<(), RemoteError> {
        self.inner
            .queue
            .push_checked_with_ack(frame, meta, guard, None)
    }

    fn purge_peer_queued(&self, target_device_id: &str, pane_id: Option<&str>) {
        let _ = self
            .inner
            .queue
            .purge_peer_queued(target_device_id, pane_id);
    }

    fn purge_peer_queued_all(&self) {
        let _ = self.inner.queue.purge_peer_queued_all();
    }

    fn purge_spa_queued(&self, max_epoch: Option<u64>) {
        let _ = self.inner.queue.purge_spa_queued(max_epoch);
    }

    fn subscribe(&self) -> broadcast::Receiver<AppFrame> {
        self.first_inbound
            .lock()
            .take()
            .unwrap_or_else(|| self.inner.inbound_tx.subscribe())
    }

    fn subscribe_presence(&self) -> broadcast::Receiver<PresenceFrame> {
        self.first_presence
            .lock()
            .take()
            .unwrap_or_else(|| self.inner.presence_tx.subscribe())
    }

    fn status(&self) -> watch::Receiver<TransportStatus> {
        self.inner.status_tx.subscribe()
    }
}

// ─── supervisor: 连接 / 重连 / 终态 ────────────────────────────────────────

enum ConnEnd {
    Shutdown,
    AuthFailed(String),
    Reconnect(String),
    ProxyChanged,
}

fn set_status(inner: &RelayInner, status: TransportStatus) {
    let _ = inner.status_tx.send_replace(status);
}

async fn note_conn_error(inner: &RelayInner, conn_log: &mut ConnErrorLog, err: &str) {
    eprintln!("[remote] relay: {err}");
    *inner.last_error.lock() = Some(err.to_string());
    if !cfg!(test) {
        conn_log.log_on_change("remote", err).await;
    }
}

async fn wait_shutdown(shutdown: &mut watch::Receiver<bool>) {
    while !*shutdown.borrow_and_update() {
        if shutdown.changed().await.is_err() {
            return;
        }
    }
}

async fn sleep_or_shutdown(d: Duration, shutdown: &mut watch::Receiver<bool>) -> bool {
    tokio::select! {
        _ = tokio::time::sleep(d) => true,
        _ = wait_shutdown(shutdown) => false,
    }
}

fn next_backoff(cur: Duration, max: Duration) -> Duration {
    (cur * 2).min(max)
}

async fn supervisor(
    cfg: RelayTransportConfig,
    inner: Arc<RelayInner>,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut backoff = cfg.reconnect_min;
    let mut jitter = BackoffJitter::new();
    let mut conn_log = ConnErrorLog::default();
    loop {
        if *shutdown.borrow_and_update() {
            break;
        }
        set_status(&inner, TransportStatus::Connecting);
        let ticket = tokio::select! {
            _ = wait_shutdown(&mut shutdown) => break,
            res = (cfg.token_provider)(false) => match res {
                Ok(t) => t,
                Err(TokenError::Entitlement(e)) => {
                    let reason = format!("relay ticket 签发被拒(entitlement): {e}");
                    note_conn_error(&inner, &mut conn_log, &reason).await;
                    set_status(&inner, TransportStatus::AuthFailed { reason });
                    break;
                }
                Err(TokenError::Transient(e)) => {
                    let err = format!("relay ticket 获取失败: {e}");
                    note_conn_error(&inner, &mut conn_log, &err).await;
                    set_status(&inner, TransportStatus::Offline { reason: err });
                    if !sleep_or_shutdown(jittered_backoff(backoff, jitter.next01()), &mut shutdown).await {
                        break;
                    }
                    backoff = next_backoff(backoff, cfg.reconnect_max);
                    continue;
                }
            },
        };
        let started = Instant::now();
        let end = run_connection(&cfg, &inner, ticket, &mut shutdown).await;
        match end {
            ConnEnd::Shutdown => break,
            ConnEnd::AuthFailed(reason) => {
                note_conn_error(&inner, &mut conn_log, &reason).await;
                set_status(&inner, TransportStatus::AuthFailed { reason });
                break;
            }
            ConnEnd::Reconnect(reason) => {
                if started.elapsed() >= cfg.stable_reset {
                    backoff = cfg.reconnect_min;
                    conn_log.reset();
                }
                note_conn_error(&inner, &mut conn_log, &reason).await;
                set_status(&inner, TransportStatus::Offline { reason });
                if !sleep_or_shutdown(jittered_backoff(backoff, jitter.next01()), &mut shutdown)
                    .await
                {
                    break;
                }
                backoff = next_backoff(backoff, cfg.reconnect_max);
            }
            ConnEnd::ProxyChanged => {
                if started.elapsed() >= cfg.stable_reset {
                    backoff = cfg.reconnect_min;
                    conn_log.reset();
                }
                set_status(
                    &inner,
                    TransportStatus::Offline {
                        reason: PROXY_CHANGED_REASON.into(),
                    },
                );
                if !sleep_or_shutdown(jittered_backoff(backoff, jitter.next01()), &mut shutdown)
                    .await
                {
                    break;
                }
                backoff = next_backoff(backoff, cfg.reconnect_max);
            }
        }
    }
    inner.queue.close_and_drain();
    let keep = matches!(
        *inner.status_tx.borrow(),
        TransportStatus::AuthFailed { .. }
    );
    if !keep {
        set_status(
            &inner,
            TransportStatus::Offline {
                reason: "shutdown".into(),
            },
        );
    }
}

// ─── 单条连接: 握手 → 服务循环 ──────────────────────────────────────────────

async fn run_connection(
    cfg: &RelayTransportConfig,
    inner: &Arc<RelayInner>,
    ticket: String,
    shutdown: &mut watch::Receiver<bool>,
) -> ConnEnd {
    let mut ws_config = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default();
    ws_config.max_message_size = Some(MAX_FRAME_BYTES);
    ws_config.max_frame_size = Some(MAX_FRAME_BYTES);

    let mut proxy_changes = if crate::net::proxy_ws::target_bypasses_proxy(cfg.ws_url.as_str()) {
        None
    } else {
        let (proxy_changed, changes) =
            crate::net::proxy::subscribe_proxy_changes_since(crate::net::proxy::generation());
        if proxy_changed {
            return ConnEnd::ProxyChanged;
        }
        Some(changes)
    };

    let conn = tokio::select! {
        _ = wait_shutdown(shutdown) => return ConnEnd::Shutdown,
        res = tokio::time::timeout(
            cfg.connect_timeout,
            crate::net::proxy_ws::connect_proxy_ws_for_with_config(
                crate::net::proxy::ProxyScope::Remote,
                cfg.ws_url.as_str(),
                Some(ws_config),
            ),
        ) => match res {
            Ok(Ok(c)) => c,
            Ok(Err(e)) => return ConnEnd::Reconnect(format!("relay ws 连接失败: {e}")),
            Err(_) => {
                return ConnEnd::Reconnect(format!(
                    "relay ws 连接超时({}s)",
                    cfg.connect_timeout.as_secs()
                ))
            }
        }
    };

    eprintln!("[remote] relay ws connected");
    let (mut sink, mut stream) = conn.split();
    let mut rate_limiter = OutboundRateLimiter::new(cfg.rate_limit_per_sec, cfg.rate_limit_burst);

    let hello = Envelope::Hello(HelloFrame {
        v: PROTOCOL_VERSION,
        ticket,
        role: Role::Device,
        device_id: Some(cfg.device_id.clone()),
        device_name: Some(cfg.device_name.clone()),
        app_version: Some(cfg.app_version.clone()),
        client_id: None,
        client_name: None,
    });
    let hello_text = match serde_json::to_string(&hello) {
        Ok(t) => t,
        Err(e) => return ConnEnd::Reconnect(format!("relay hello 序列化失败: {e}")),
    };
    tokio::select! {
        _ = wait_shutdown(shutdown) => {
            let _ = send_ws_with_timeout(
                &mut sink,
                WsMessage::Close(None),
                cfg.write_timeout,
                "relay shutdown close 发送",
            ).await;
            return ConnEnd::Shutdown;
        }
        res = send_ws_with_timeout(
            &mut sink,
            WsMessage::Text(hello_text.into()),
            cfg.write_timeout,
            "relay hello 发送",
        ) => {
            if let Err(msg) = res {
                return ConnEnd::Reconnect(msg);
            }
            rate_limiter.record_control(tokio::time::Instant::now());
        }
    }

    match wait_hello_ok(
        &mut sink,
        &mut stream,
        cfg,
        inner,
        shutdown,
        &mut rate_limiter,
    )
    .await
    {
        HelloOutcome::Ok => {}
        HelloOutcome::End(end) => return end,
    }

    *inner.last_error.lock() = None;
    set_status(inner, TransportStatus::Online);

    let mut last_seen = Instant::now();
    let mut watchdog = tokio::time::interval(cfg.watchdog_tick);
    let mut misroute_log = ConnErrorLog::default();
    let mut undeliverable_throttled: HashMap<String, tokio::time::Instant> = HashMap::new();

    let (renew_tx, mut renew_rx) = mpsc::unbounded_channel::<Result<String, TokenError>>();
    let mut renew_in_flight = false;
    let mut renew_task_guard = RenewTaskGuard::default();

    loop {
        let rate_wait = if !inner.queue.is_empty() {
            rate_limiter.app_wait_duration(tokio::time::Instant::now())
        } else {
            None
        };

        enum OutboundReady {
            Ready(Option<QueuedFrame>),
            WaitToken,
            WaitQueue(bool),
        }

        let outbound_fut = async {
            if let Some(delay) = rate_wait {
                tokio::time::sleep(delay).await;
                OutboundReady::WaitToken
            } else if !inner.queue.is_empty() {
                OutboundReady::Ready(inner.queue.pop().await)
            } else {
                OutboundReady::WaitQueue(inner.queue.wait_available().await)
            }
        };

        tokio::select! {
            _ = wait_shutdown(shutdown) => {
                let _ = send_ws_with_timeout(
                    &mut sink,
                    WsMessage::Close(None),
                    cfg.write_timeout,
                    "relay shutdown close 发送",
                ).await;
                return ConnEnd::Shutdown;
            }
            changed = crate::net::proxy_ws::wait_proxy_change(&mut proxy_changes) => {
                if !changed {
                    return ConnEnd::Reconnect("relay 代理配置监听已关闭".into());
                }
                let _ = send_ws_with_timeout(
                    &mut sink,
                    WsMessage::Close(None),
                    cfg.write_timeout,
                    "relay proxy-change close 发送",
                ).await;
                return ConnEnd::ProxyChanged;
            }
            _ = watchdog.tick() => {
                if last_seen.elapsed() > cfg.read_timeout {
                    return ConnEnd::Reconnect(format!(
                        "relay 读超时({}s 无任何帧),判死重连",
                        cfg.read_timeout.as_secs()
                    ));
                }
            }
            res = renew_rx.recv() => {
                renew_in_flight = false;
                renew_task_guard.clear();
                match res {
                    Some(Ok(new_ticket)) => {
                        let renew = Envelope::Renew(RenewFrame {
                            v: PROTOCOL_VERSION,
                            ticket: new_ticket,
                        });
                        let text = match serde_json::to_string(&renew) {
                            Ok(t) => t,
                            Err(e) => {
                                return ConnEnd::Reconnect(format!(
                                    "relay renew 序列化失败: {e}"
                                ))
                            }
                        };
                        while let Some(delay) =
                            rate_limiter.control_wait_duration(tokio::time::Instant::now())
                        {
                            tokio::select! {
                                _ = wait_shutdown(shutdown) => {
                                    let _ = send_ws_with_timeout(
                                        &mut sink,
                                        WsMessage::Close(None),
                                        cfg.write_timeout,
                                        "relay shutdown close 发送",
                                    ).await;
                                    return ConnEnd::Shutdown;
                                }
                                _ = tokio::time::sleep(delay) => {}
                            }
                        }
                        if let Err(msg) = send_ws_with_timeout(
                            &mut sink,
                            WsMessage::Text(text.into()),
                            cfg.write_timeout,
                            "relay renew 发送",
                        ).await {
                            return ConnEnd::Reconnect(msg);
                        }
                        rate_limiter.record_control(tokio::time::Instant::now());
                    }
                    Some(Err(e)) => {
                        let err = format!("relay ticket 续期取票失败: {e}");
                        eprintln!("[remote] {err}");
                        *inner.last_error.lock() = Some(err);
                    }
                    None => {}
                }
            }
            out = outbound_fut => {
                match out {
                    OutboundReady::WaitToken | OutboundReady::WaitQueue(true) => {}
                    OutboundReady::WaitQueue(false) | OutboundReady::Ready(None) => {
                        return ConnEnd::Shutdown;
                    }
                    OutboundReady::Ready(Some(f)) => {
                        match write_frame_with_ack_checked(&mut sink, f, cfg.write_timeout).await {
                            Ok(true) => {
                                rate_limiter.record_app(tokio::time::Instant::now());
                            }
                            Ok(false) => {}
                            Err(e) => return ConnEnd::Reconnect(e),
                        }
                    }
                }
            }
            item = stream.next() => {
                let msg = match item {
                    None => return ConnEnd::Reconnect("relay 连接已被对端关闭".into()),
                    Some(Err(e)) => return ConnEnd::Reconnect(format!("relay 读帧失败: {e}")),
                    Some(Ok(m)) => m,
                };
                last_seen = Instant::now();
                inner.liveness.note_frame();
                match msg {
                    WsMessage::Ping(d) => {
                        if let Err(msg) = send_ws_with_timeout(
                            &mut sink,
                            WsMessage::Pong(d),
                            cfg.write_timeout,
                            "relay 回 Pong",
                        ).await {
                            return ConnEnd::Reconnect(msg);
                        }
                        rate_limiter.record_control(tokio::time::Instant::now());
                    }
                    WsMessage::Text(t) => {
                        let env: Envelope = match serde_json::from_str(t.as_str()) {
                            Ok(e) => e,
                            Err(_) => {
                                return ConnEnd::Reconnect(
                                    "relay 帧解析失败(协议错误),断开重连".into(),
                                )
                            }
                        };
                        if envelope_v(&env) != PROTOCOL_VERSION {
                            return ConnEnd::AuthFailed(format!(
                                "relay 协议版本不兼容(v={},本端 v={PROTOCOL_VERSION}),需升级后重新启用",
                                envelope_v(&env)
                            ));
                        }
                        match env {
                            Envelope::App(f) => {
                                if let Some(target) = &f.target_device_id {
                                    if target != &cfg.device_id {
                                        let msg = "relay 投来定向其他设备的 app 帧,已丢弃(路由异常)";
                                        if misroute_log.should_log(msg) {
                                            eprintln!("[remote] {msg}");
                                        }
                                        if !cfg!(test) {
                                            misroute_log
                                                .log_event_on_change(
                                                    "inbound_misroute_dropped",
                                                    "remote",
                                                    msg,
                                                )
                                                .await;
                                        }
                                        continue;
                                    }
                                }
                                inner.liveness.note_inbound();
                                if super::peer_diag::enabled() {
                                    if let Some(mut payload) =
                                        super::peer_diag::peer_app_metadata(&f)
                                    {
                                        payload["inbound_receivers"] =
                                            serde_json::json!(inner.inbound_tx.receiver_count());
                                        super::peer_diag::emit("relay_peer_app_rx", payload).await;
                                    }
                                }
                                let _ = inner.inbound_tx.send(f);
                            }
                            Envelope::TicketExpiring(te) => {
                                if !renew_in_flight {
                                    renew_in_flight = true;
                                    let provider = cfg.token_provider.clone();
                                    let tx = renew_tx.clone();
                                    renew_task_guard.replace(tokio::spawn(async move {
                                        tokio::time::sleep(Duration::from_millis(
                                            te.retry_after_ms,
                                        ))
                                        .await;
                                        let _ = tx.send(provider(true).await);
                                    }));
                                }
                            }
                            Envelope::Closed(c) => return classify_closed(c.reason),
                            Envelope::Presence(p) => {
                                if p.online {
                                    undeliverable_throttled.remove(&p.device_id);
                                }
                                if super::peer_diag::enabled() {
                                    let mut payload = super::peer_diag::presence_metadata(&p);
                                    payload["presence_receivers"] = serde_json::json!(
                                        inner.presence_tx.receiver_count()
                                    );
                                    super::peer_diag::emit("relay_presence_rx", payload).await;
                                }
                                let _ = inner.presence_tx.send(p);
                            }
                            Envelope::Undeliverable(u) => {
                                let now = tokio::time::Instant::now();
                                if undeliverable_throttled.len() >= UNDELIVERABLE_THROTTLE_MAX_ENTRIES {
                                    undeliverable_throttled.retain(|_, ts| {
                                        now.saturating_duration_since(*ts) < UNDELIVERABLE_THROTTLE_COOLDOWN
                                    });
                                    if undeliverable_throttled.len() >= UNDELIVERABLE_THROTTLE_MAX_ENTRIES {
                                        undeliverable_throttled.clear();
                                    }
                                }
                                let suppressed = undeliverable_throttled
                                    .get(&u.target_device_id)
                                    .is_some_and(|ts| {
                                        now.saturating_duration_since(*ts)
                                            < UNDELIVERABLE_THROTTLE_COOLDOWN
                                    });
                                if !suppressed {
                                    undeliverable_throttled.insert(u.target_device_id.clone(), now);
                                    let _ = inner.presence_tx.send(PresenceFrame {
                                        v: PROTOCOL_VERSION,
                                        device_id: u.target_device_id,
                                        online: false,
                                        meta: None,
                                    });
                                }
                            }
                            _ => {}
                        }
                    }
                    WsMessage::Close(_) => {
                        return ConnEnd::Reconnect("relay 收到 Close 帧".into())
                    }
                    _ => {}
                }
            }
        }
    }
}

enum HelloOutcome {
    Ok,
    End(ConnEnd),
}

async fn wait_hello_ok<S>(
    sink: &mut futures_util::stream::SplitSink<tokio_tungstenite::WebSocketStream<S>, WsMessage>,
    stream: &mut futures_util::stream::SplitStream<tokio_tungstenite::WebSocketStream<S>>,
    cfg: &RelayTransportConfig,
    inner: &Arc<RelayInner>,
    shutdown: &mut watch::Receiver<bool>,
    rate_limiter: &mut OutboundRateLimiter,
) -> HelloOutcome
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let deadline = tokio::time::sleep(cfg.hello_timeout);
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = wait_shutdown(shutdown) => {
                let _ = send_ws_with_timeout(
                    sink,
                    WsMessage::Close(None),
                    cfg.write_timeout,
                    "relay 握手 shutdown close",
                ).await;
                return HelloOutcome::End(ConnEnd::Shutdown);
            }
            _ = &mut deadline => {
                return HelloOutcome::End(ConnEnd::Reconnect(format!(
                    "relay hello 超时({}s 未收到 hello_ok)",
                    cfg.hello_timeout.as_secs()
                )));
            }
            item = stream.next() => {
                let msg = match item {
                    None => {
                        return HelloOutcome::End(ConnEnd::Reconnect(
                            "relay 握手前连接已关闭".into(),
                        ))
                    }
                    Some(Err(e)) => {
                        return HelloOutcome::End(ConnEnd::Reconnect(format!(
                            "relay 握手读帧失败: {e}"
                        )))
                    }
                    Some(Ok(m)) => m,
                };
                inner.liveness.note_frame();
                match msg {
                    WsMessage::Ping(d) => {
                        if let Err(msg) = send_ws_with_timeout(
                            sink,
                            WsMessage::Pong(d),
                            cfg.write_timeout,
                            "relay 握手回 Pong",
                        ).await {
                            return HelloOutcome::End(ConnEnd::Reconnect(msg));
                        }
                        rate_limiter.record_control(tokio::time::Instant::now());
                    }
                    WsMessage::Text(t) => match serde_json::from_str::<Envelope>(t.as_str()) {
                        Ok(Envelope::HelloOk(h)) => {
                            if h.v != PROTOCOL_VERSION {
                                return HelloOutcome::End(ConnEnd::AuthFailed(format!(
                                    "relay 协议版本不兼容(v={},本端 v={PROTOCOL_VERSION}),需升级后重新启用",
                                    h.v
                                )));
                            }
                            if super::peer_diag::enabled() {
                                let mut payload = super::peer_diag::hello_ok_metadata(&h);
                                payload["presence_receivers"] =
                                    serde_json::json!(inner.presence_tx.receiver_count());
                                payload["inbound_receivers"] =
                                    serde_json::json!(inner.inbound_tx.receiver_count());
                                super::peer_diag::emit("relay_hello_ok", payload).await;
                            }
                            return HelloOutcome::Ok;
                        }
                        Ok(Envelope::Closed(c)) => {
                            return HelloOutcome::End(classify_closed(c.reason));
                        }
                        Ok(env) => {
                            if envelope_v(&env) != PROTOCOL_VERSION {
                                return HelloOutcome::End(ConnEnd::AuthFailed(format!(
                                    "relay 协议版本不兼容(v={},本端 v={PROTOCOL_VERSION}),需升级后重新启用",
                                    envelope_v(&env)
                                )));
                            }
                        }
                        Err(_) => {
                            return HelloOutcome::End(ConnEnd::Reconnect(
                                "relay 握手帧解析失败(协议错误)".into(),
                            ))
                        }
                    },
                    WsMessage::Close(_) => {
                        return HelloOutcome::End(ConnEnd::Reconnect(
                            "relay 握手前收到 Close 帧".into(),
                        ))
                    }
                    _ => {}
                }
            }
        }
    }
}

/// closed reason 分类：auth | entitlement | replaced 均为不可自动重连终态。
fn classify_closed(reason: ClosedReason) -> ConnEnd {
    match reason {
        ClosedReason::Auth => ConnEnd::AuthFailed("relay 鉴权失败(closed reason=auth)".into()),
        ClosedReason::Entitlement => {
            ConnEnd::AuthFailed("relay 付费权限不足(closed reason=entitlement)".into())
        }
        ClosedReason::Replaced => {
            ConnEnd::AuthFailed("同设备 ID 在他处登录或配置重复(closed reason=replaced)".into())
        }
        other => ConnEnd::Reconnect(format!(
            "relay 主动关闭(reason={}),按可重连断开处理",
            closed_reason_str(&other)
        )),
    }
}

fn closed_reason_str(reason: &ClosedReason) -> &'static str {
    match reason {
        ClosedReason::Auth => "auth",
        ClosedReason::Entitlement => "entitlement",
        ClosedReason::Replaced => "replaced",
        ClosedReason::Shutdown => "shutdown",
        ClosedReason::SlowConsumer => "slow_consumer",
        ClosedReason::Protocol => "protocol",
        ClosedReason::IdleTimeout => "idle_timeout",
        ClosedReason::Unknown => "unknown",
    }
}

fn envelope_v(env: &Envelope) -> u32 {
    match env {
        Envelope::Hello(f) => f.v,
        Envelope::Renew(f) => f.v,
        Envelope::App(f) => f.v,
        Envelope::HelloOk(f) => f.v,
        Envelope::Presence(f) => f.v,
        Envelope::TicketExpiring(f) => f.v,
        Envelope::Undeliverable(f) => f.v,
        Envelope::Closed(f) => f.v,
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod c2_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::task::{Context, Poll};

    use super::super::peer_protocol::{
        encode_peer_envelope, PeerByeReason, PeerByeV2, PeerEnvelopeV2, PeerFrameV2,
        PeerGrantAction, PeerGrantSync, PeerReadOp, PeerReadRequest, PeerWriteOp, PeerWriteRequest,
    };

    struct PhaseFailSink {
        fail_poll_ready: bool,
        fail_start_send: bool,
        fail_poll_flush: bool,
        start_send_called: Arc<AtomicBool>,
        ready_gate: Option<oneshot::Receiver<()>>,
    }

    impl Sink<WsMessage> for PhaseFailSink {
        type Error = &'static str;

        fn poll_ready(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            if let Some(gate) = self.ready_gate.as_mut() {
                match Pin::new(gate).poll(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(_) => {
                        self.ready_gate = None;
                    }
                }
            }
            if self.fail_poll_ready {
                Poll::Ready(Err("ready_err"))
            } else {
                Poll::Ready(Ok(()))
            }
        }

        fn start_send(self: Pin<&mut Self>, _item: WsMessage) -> Result<(), Self::Error> {
            self.start_send_called.store(true, Ordering::SeqCst);
            if self.fail_start_send {
                Err("start_send_err")
            } else {
                Ok(())
            }
        }

        fn poll_flush(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            if self.fail_poll_flush {
                Poll::Ready(Err("flush_err"))
            } else {
                Poll::Ready(Ok(()))
            }
        }

        fn poll_close(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }
    }

    fn peer_app(target: &str, frame: PeerFrameV2) -> AppFrame {
        AppFrame {
            v: PROTOCOL_VERSION,
            target_device_id: Some(target.into()),
            from_device_id: None,
            from_client_id: None,
            payload: encode_peer_envelope(&PeerEnvelopeV2::new("s1", 1, frame)).unwrap(),
        }
    }

    #[tokio::test]
    async fn purge_peer_queued_all_clears_peer_business_frames_and_keeps_bye_and_spa() {
        let q = OutboundQueue::new(16);

        let (tx_read, mut rx_read) = oneshot::channel();
        q.push_checked_with_ack(
            peer_app(
                "dev-b",
                PeerFrameV2::ReadRequest(PeerReadRequest {
                    request_id: "r1".into(),
                    pane_id: "p1".into(),
                    agent_id: "claude-code".into(),
                    generation: "1:1".into(),
                    op: PeerReadOp::Screen,
                    tail_kb: None,
                    strict_scrub: false,
                }),
            ),
            OutboundFrameMeta::default(),
            None,
            Some(tx_read),
        )
        .unwrap();

        let (tx_write, mut rx_write) = oneshot::channel();
        q.push_checked_with_ack(
            peer_app(
                "dev-b",
                PeerFrameV2::WriteRequest(PeerWriteRequest {
                    request_id: "w1".into(),
                    pane_id: "p1".into(),
                    agent_id: "claude-code".into(),
                    generation: "1:1".into(),
                    op: PeerWriteOp::Input {
                        text: Some("hi".into()),
                        key: None,
                        submit: true,
                        queue_on_grant: false,
                        require_existing_grant: false,
                    },
                }),
            ),
            OutboundFrameMeta::default(),
            None,
            Some(tx_write),
        )
        .unwrap();

        let (tx_grant, mut rx_grant) = oneshot::channel();
        q.push_checked_with_ack(
            peer_app(
                "dev-b",
                PeerFrameV2::GrantSync(PeerGrantSync {
                    grant_id: "g1".into(),
                    pane_id: "p1".into(),
                    agent_id: "claude-code".into(),
                    generation: "1:1".into(),
                    action: PeerGrantAction::Decision { approved: false },
                }),
            ),
            OutboundFrameMeta::default(),
            None,
            Some(tx_grant),
        )
        .unwrap();

        let (tx_bye, mut rx_bye) = oneshot::channel();
        q.push_checked_with_ack(
            peer_app(
                "dev-b",
                PeerFrameV2::Bye(PeerByeV2 {
                    reason: PeerByeReason::Shutdown,
                }),
            ),
            OutboundFrameMeta::default(),
            None,
            Some(tx_bye),
        )
        .unwrap();

        let (tx_spa, mut rx_spa) = oneshot::channel();
        q.push_checked_with_ack(
            AppFrame {
                v: PROTOCOL_VERSION,
                target_device_id: None,
                from_device_id: None,
                from_client_id: None,
                payload: serde_json::json!({ "kind": "ack", "cmd_id": "c1" }),
            },
            OutboundFrameMeta {
                spa_epoch: Some(1),
                ..Default::default()
            },
            None,
            Some(tx_spa),
        )
        .unwrap();

        let removed = q.purge_peer_queued_all();
        assert_eq!(removed, 3, "应清除全部 3 条非 Bye peer 业务帧");
        assert_eq!(
            rx_read.try_recv().unwrap(),
            Err("pre_send_guard_rejected".into())
        );
        assert_eq!(
            rx_write.try_recv().unwrap(),
            Err("pre_send_guard_rejected".into())
        );
        assert_eq!(
            rx_grant.try_recv().unwrap(),
            Err("pre_send_guard_rejected".into())
        );
        assert!(rx_bye.try_recv().is_err(), "Bye 不得被清除");
        assert!(rx_spa.try_recv().is_err(), "SPA 帧不得被 peer 清理误删");
        assert_eq!(q.len(), 2);
    }

    #[tokio::test]
    async fn write_frame_with_ack_checked_distinguishes_pre_vs_post_start_send() {
        // 1) poll_ready 失败 -> pre_start_send_failed 且 start_send 未调用
        let called = Arc::new(AtomicBool::new(false));
        let mut sink = PhaseFailSink {
            fail_poll_ready: true,
            fail_start_send: false,
            fail_poll_flush: false,
            start_send_called: called.clone(),
            ready_gate: None,
        };
        let (tx, rx) = oneshot::channel();
        let err = write_frame_with_ack_checked(
            &mut sink,
            QueuedFrame {
                text: "{}".into(),
                ack: Some(tx),
                guard: None,
            },
            Duration::from_secs(1),
        )
        .await
        .unwrap_err();
        assert!(err.starts_with("pre_start_send_failed:"), "got: {err}");
        assert!(!called.load(Ordering::SeqCst));
        assert!(rx
            .await
            .unwrap()
            .unwrap_err()
            .starts_with("pre_start_send_failed:"));

        // 2) poll_ready 等待窗口内守卫翻 false -> pre_send_guard_rejected 且 start_send 未调用
        let called2 = Arc::new(AtomicBool::new(false));
        let (gate_tx, gate_rx) = oneshot::channel();
        let live = Arc::new(AtomicBool::new(true));
        let live_g = live.clone();
        let mut sink2 = PhaseFailSink {
            fail_poll_ready: false,
            fail_start_send: false,
            fail_poll_flush: false,
            start_send_called: called2.clone(),
            ready_gate: Some(gate_rx),
        };
        let (tx2, rx2) = oneshot::channel();
        let write_task = tokio::spawn(async move {
            write_frame_with_ack_checked(
                &mut sink2,
                QueuedFrame {
                    text: "{}".into(),
                    ack: Some(tx2),
                    guard: Some(Arc::new(move || live_g.load(Ordering::SeqCst))),
                },
                Duration::from_secs(2),
            )
            .await
        });
        tokio::task::yield_now().await;
        live.store(false, Ordering::SeqCst);
        let _ = gate_tx.send(());
        let wrote = write_task.await.unwrap().unwrap();
        assert!(!wrote);
        assert!(!called2.load(Ordering::SeqCst));
        assert_eq!(rx2.await.unwrap(), Err("pre_send_guard_rejected".into()));

        // 3) start_send / poll_flush 失败 -> post_start_send_failed 且 start_send 已调用
        for (fail_start, fail_flush) in [(true, false), (false, true)] {
            let called3 = Arc::new(AtomicBool::new(false));
            let mut sink3 = PhaseFailSink {
                fail_poll_ready: false,
                fail_start_send: fail_start,
                fail_poll_flush: fail_flush,
                start_send_called: called3.clone(),
                ready_gate: None,
            };
            let (tx3, rx3) = oneshot::channel();
            let err3 = write_frame_with_ack_checked(
                &mut sink3,
                QueuedFrame {
                    text: "{}".into(),
                    ack: Some(tx3),
                    guard: None,
                },
                Duration::from_secs(1),
            )
            .await
            .unwrap_err();
            assert!(err3.starts_with("post_start_send_failed:"), "got: {err3}");
            assert!(called3.load(Ordering::SeqCst));
            assert!(rx3
                .await
                .unwrap()
                .unwrap_err()
                .starts_with("post_start_send_failed:"));
        }
    }
}
