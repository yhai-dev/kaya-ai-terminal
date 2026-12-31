//! 有界私有 stdio 传输：tokio duplex 上的测试专用 JSON-RPC 帧泵。
//!
//! 帧编码为真实 Codex App Server 0.169.0 stdio framing：换行分隔 JSON
//! （NDJSON），与上游 `codex-rs/app-server-transport/src/transport/stdio.rs`
//! （入站 `stdin().lock().lines()`，出站 `json.push('\n')`）一致；wire 上
//! 没有长度前缀。所有路径有界：单行 JSON payload 上限 1MiB，读侧用定长
//! chunk 增量扫描、绝不无界 read_line/read_until；pending 32，发送队列 32 条
//! 且 4MiB，事件队列 128 条且 4MiB；条数与字节同时生效，超限即终止连接。
//! 写侧整帧 write+flush 共 5s 总上限，超时走 `timed_out` 并终止连接，保证
//! shutdown 总能实际 join 后台 task。
//! deadline：initialize 10s、turn/interrupt 5s、其它 30s；EOF、截断、超时
//! 一律按固定码失败，绝不补 completed。server notification 只放行冻结
//! `protocol-map.json` 双向锁定的 19 条官方通知：9 条严格验形后投影事件
//! （thread/started、thread/status/changed、turn/started、item/started、
//! item/completed、item/agentMessage/delta、turn/completed、error、
//! thread/tokenUsage/updated）与 10 条严格验形后零内容丢弃的簿记/流式通知
//! （remoteControl/status/changed、warning、account/rateLimits/updated、
//! thread/readState/changed、thread/goal/cleared、deprecationNotice、
//! thread/settings/updated 及 3 条 item/reasoning/*；不生成事件、不记录内容）；
//! 其余通知（含 configWarning、guardianWarning、shell/MCP 与未知方法）fail-closed。

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;

use super::cleanup::{CleanupHandle, CleanupOutcome, CleanupSignal};
use super::protocol::{
    classify_server_request, validate_account_rate_limits_updated, validate_agent_message_delta,
    validate_deprecation_notice, validate_item_completed, validate_item_started,
    validate_reasoning_summary_part_added, validate_reasoning_summary_text_delta,
    validate_reasoning_text_delta, validate_remote_control_status, validate_thread_goal_cleared,
    validate_thread_read_state_changed, validate_thread_settings_updated, validate_thread_started,
    validate_thread_status_changed, validate_token_usage, validate_turn_completed,
    validate_turn_error, validate_turn_started, validate_warning, RequestId, RpcEvent,
    RpcNotification, RpcRequest, RpcResponse, ServerRequestClass,
    ACCOUNT_RATE_LIMITS_UPDATED_METHOD, AGENT_MESSAGE_DELTA_METHOD, DEPRECATION_NOTICE_METHOD,
    ITEM_COMPLETED_METHOD, ITEM_STARTED_METHOD, REASONING_SUMMARY_PART_ADDED_METHOD,
    REASONING_SUMMARY_TEXT_DELTA_METHOD, REASONING_TEXT_DELTA_METHOD, REMOTE_CONTROL_STATUS_METHOD,
    THREAD_GOAL_CLEARED_METHOD, THREAD_READ_STATE_CHANGED_METHOD, THREAD_SETTINGS_UPDATED_METHOD,
    THREAD_STARTED_METHOD, THREAD_STATUS_CHANGED_METHOD, TOKEN_USAGE_METHOD, TURN_COMPLETED_METHOD,
    TURN_ERROR_METHOD, TURN_STARTED_METHOD, WARNING_METHOD,
};
use super::ProbeError;

const MAX_FRAME: usize = 1_048_576;
/// 单帧 write+flush 总上限：peer 不读且 OS 缓冲满时写分支也必须可退出，
/// 否则 shutdown 永远无法 join 后台 task。
const WRITE_TOTAL: Duration = Duration::from_secs(5);
/// 读侧增量扫描的定长 chunk；与行上限配合保证任何时刻内存有界。
const READ_CHUNK: usize = 8192;
const PENDING_MAX: usize = 32;
/// 已使用过（含已取消/超时/完成）的 `RequestId` 墓碑硬上限，超限 fail-closed 终止连接。
const REQUEST_ID_TOMBSTONE_MAX: usize = 4096;
const OUT_QUEUE_MAX: usize = 32;
const OUT_QUEUE_BYTES: usize = 4 * 1024 * 1024;
const EVENT_QUEUE_MAX: usize = 128;
const EVENT_QUEUE_BYTES: usize = 4 * 1024 * 1024;
/// tool call 追踪表（含已回包墓碑）的有界容量。
const TOOL_CALL_TRACK_MAX: usize = 64;

/// Task 5C：冻结官方 `ServerNotification` schema（Codex 0.169.0）的 method
/// 闭集。仅用于把**未支持**的通知映射为固定诊断 token：不在闭集内的
/// method 一律折叠为 `unlisted`，绝不回显任意 wire 字符串；本表不参与
/// 协议放行/拒绝（放行仍由下方严格 match 决定）。
pub(crate) const OFFICIAL_SERVER_NOTIFICATION_METHODS: &[&str] = &[
    "error",
    "thread/started",
    "thread/status/changed",
    "thread/readState/changed",
    "thread/archived",
    "thread/deleted",
    "thread/unarchived",
    "thread/closed",
    "thread/reverted",
    "skills/changed",
    "thread/name/updated",
    "thread/section/changed",
    "thread/attachment/updated",
    "thread/goal/updated",
    "thread/prediction/updated",
    "thread/goal/cleared",
    "thread/queue/changed",
    "project/changed",
    "thread/project/updated",
    "thread/environment/connected",
    "thread/environment/disconnected",
    "thread/settings/updated",
    "thread/tokenUsage/updated",
    "turn/started",
    "hook/started",
    "turn/completed",
    "hook/completed",
    "turn/diff/updated",
    "turn/plan/updated",
    "item/started",
    "item/autoApprovalReview/started",
    "item/autoApprovalReview/completed",
    "autoApprovalReview/strictReviewRequired",
    "item/completed",
    "item/agentMessage/delta",
    "item/plan/delta",
    "command/exec/outputDelta",
    "process/outputDelta",
    "process/exited",
    "item/commandExecution/outputDelta",
    "item/commandExecution/terminalInteraction",
    "item/fileChange/outputDelta",
    "item/fileChange/patchUpdated",
    "serverRequest/resolved",
    "item/mcpToolCall/progress",
    "mcpServer/oauthLogin/completed",
    "mcpServer/startupStatus/updated",
    "mcpServer/event/stream/notification",
    "account/updated",
    "account/gatewayOAuth/changed",
    "account/rateLimits/updated",
    "app/list/updated",
    "remoteControl/status/changed",
    "externalAgentConfig/import/progress",
    "externalAgentConfig/import/completed",
    "fs/changed",
    "item/reasoning/summaryTextDelta",
    "item/reasoning/summaryPartAdded",
    "item/reasoning/textDelta",
    "thread/compacted",
    "model/rerouted",
    "model/verification",
    "modelProvider/authRecoveryStarted",
    "modelProvider/authRecoveryCompleted",
    "turn/moderationMetadata",
    "model/safetyBuffering/updated",
    "warning",
    "guardianWarning",
    "deprecationNotice",
    "configWarning",
    "fuzzyFileSearch/sessionUpdated",
    "fuzzyFileSearch/sessionCompleted",
    "thread/realtime/started",
    "thread/realtime/itemAdded",
    "thread/realtime/item/started",
    "thread/realtime/item/transcript/delta",
    "thread/realtime/item/completed",
    "thread/realtime/transcript/delta",
    "thread/realtime/transcript/done",
    "thread/realtime/outputAudio/delta",
    "thread/realtime/sdp",
    "thread/realtime/error",
    "thread/realtime/closed",
    "windows/worldWritableWarning",
    "windowsSandbox/setupCompleted",
    "account/login/completed",
];

/// Task 5C：把未知通知的 method 映射到冻结闭集内的固定 token；不在闭集
/// 内返回 None（调用方折叠为 `unlisted`），绝不回显任意 wire 字符串。
fn official_notification_token(method: &str) -> Option<&'static str> {
    OFFICIAL_SERVER_NOTIFICATION_METHODS
        .iter()
        .copied()
        .find(|known| *known == method)
}

/// Task 5C：未知通知的固定诊断。只有冻结闭集内的官方 method 可出现在
/// 诊断里；其它（含形状异常/缺失）一律 `unlisted`。
fn unknown_notification_diagnostic(method: Option<&str>) -> String {
    match method.and_then(official_notification_token) {
        Some(method) => format!(
            "DIAGNOSTIC transport: unsupported official server notification method={method}"
        ),
        None => "DIAGNOSTIC transport: unsupported server notification method=unlisted".to_string(),
    }
}

struct OutEnvelope {
    bytes: Vec<u8>,
    len: usize,
}

struct EventEnvelope {
    event: RpcEvent,
    wire_bytes: usize,
}

/// JSON-RPC 错误响应的零内容分类（依据 `JSONRPCErrorError.json` 校验后立即丢弃原始 `message`/`data`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RpcErrorClass {
    MethodNotFound,
    ExplicitUnsupported { code: i64 },
    Other { code: i64 },
}

/// 细分请求错误：区分服务端显式 JSON-RPC 错误分类与传输/协议层固定错误码（零内容）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DetailedRpcError {
    Rpc(RpcErrorClass),
    Transport(ProbeError),
}

fn str_has_unsupported_marker(text: &str) -> bool {
    const MARKERS: &[&str] = &[
        "unsupported",
        "not supported",
        "does not support",
        "capability_unsupported",
    ];
    let lower = text.to_ascii_lowercase();
    MARKERS.iter().any(|marker| lower.contains(marker))
}

fn value_has_unsupported_marker(value: &Value, depth: usize) -> bool {
    if depth > 16 {
        return false;
    }
    match value {
        Value::String(text) => str_has_unsupported_marker(text),
        Value::Array(items) => items
            .iter()
            .any(|item| value_has_unsupported_marker(item, depth + 1)),
        Value::Object(map) => map.iter().any(|(key, val)| {
            str_has_unsupported_marker(key) || value_has_unsupported_marker(val, depth + 1)
        }),
        Value::Null | Value::Bool(_) | Value::Number(_) => false,
    }
}

/// 严格按 `JSONRPCErrorError.json` 校验 `obj["error"]`（必须为含 `code: i64` 与 `message: string` 的对象），
/// 并做零内容分类后立即丢弃原始 `message`/`data`；任意畸形均返回 `Err(ProbeError::MalformedFrame)`。
fn validate_and_classify_rpc_error(error: &Value) -> Result<RpcErrorClass, ProbeError> {
    let err_obj = error.as_object().ok_or(ProbeError::MalformedFrame)?;
    let code = err_obj
        .get("code")
        .and_then(Value::as_i64)
        .ok_or(ProbeError::MalformedFrame)?;
    let message = err_obj
        .get("message")
        .and_then(Value::as_str)
        .ok_or(ProbeError::MalformedFrame)?;
    let has_marker = str_has_unsupported_marker(message)
        || err_obj
            .get("data")
            .is_some_and(|data| value_has_unsupported_marker(data, 0));

    let class = if code == -32603 || code == -32700 {
        RpcErrorClass::Other { code }
    } else if has_marker {
        RpcErrorClass::ExplicitUnsupported { code }
    } else if code == -32601 {
        RpcErrorClass::MethodNotFound
    } else {
        RpcErrorClass::Other { code }
    };
    Ok(class)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ToolCallSlot {
    Awaiting,
    Responded,
}

struct PendingEntry {
    token: u64,
    tx: oneshot::Sender<Result<Value, DetailedRpcError>>,
}

struct Inner {
    epoch: u64,
    closed: bool,
    fail_code: Option<ProbeError>,
    pending: HashMap<RequestId, PendingEntry>,
    seen_request_ids: HashSet<RequestId>,
    next_pending_token: u64,
    tool_calls: HashMap<RequestId, ToolCallSlot>,
}

/// `request()` / `request_detailed()` 的 RAII pending 槽位守卫：
/// 无论入队失败、超时还是 Future 被外部取消/丢弃，均按 `(id, token)` 立即摘除 `pending`
/// 并永久保留 `seen_request_ids` 中的墓碑，防止槽位泄漏与复用 id 误收迟到响应。
struct PendingRequestGuard {
    inner: Arc<Mutex<Inner>>,
    id: RequestId,
    token: u64,
    armed: bool,
}

impl PendingRequestGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PendingRequestGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard
            .pending
            .get(&self.id)
            .is_some_and(|entry| entry.token == self.token)
        {
            guard.pending.remove(&self.id);
        }
    }
}

/// client 侧句柄：request/notify/respond/shutdown。
/// gate 由所有 clone 共享，只有最后一个句柄 drop 时才发停机信号。
#[derive(Clone)]
pub(crate) struct RpcClient {
    inner: Arc<Mutex<Inner>>,
    gate: Arc<ClientGate>,
}

struct ClientGate {
    out_tx: mpsc::Sender<OutEnvelope>,
    out_bytes: Arc<AtomicUsize>,
    term_tx: watch::Sender<bool>,
    cleanup: CleanupHandle<ConnectionCleanup>,
}

struct ConnectionCleanup {
    term_tx: watch::Sender<bool>,
    inner: Arc<Mutex<Inner>>,
    join: JoinHandle<()>,
}

impl ConnectionCleanup {
    async fn reclaim(mut self, mut signal: CleanupSignal) -> CleanupOutcome {
        self.term_tx.send_replace(true);
        let outcome = tokio::select! {
            biased;
            _ = signal.forced() => {
                self.join.abort();
                self.join.await
            }
            outcome = &mut self.join => outcome,
        };
        match outcome {
            Ok(()) => CleanupOutcome::Clean,
            Err(_) => {
                close_connection(&self.inner, ProbeError::ReclaimUnconfirmed);
                CleanupOutcome::ReclaimedAfterFailure(ProbeError::ReclaimUnconfirmed)
            }
        }
    }
}

/// 事件侧句柄：next() 只消费事件，不参与写入。
pub(crate) struct RpcEvents {
    rx: mpsc::Receiver<EventEnvelope>,
    event_bytes: Arc<AtomicUsize>,
    inner: Arc<Mutex<Inner>>,
    /// Task 5K fix round 1：关闭后的终态错误只返回一次；此后 poll 保持
    /// pending，杜绝任何 `Err(_) => continue` 消费者在关闭后空转。
    fused: bool,
}

/// 建立一条有界私有 stdio 连接；epoch 绑定两侧句柄。
pub(crate) fn connect<S>(io: S, epoch: u64) -> (RpcClient, RpcEvents)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (reader, writer) = tokio::io::split(io);
    let inner = Arc::new(Mutex::new(Inner {
        epoch,
        closed: false,
        fail_code: None,
        pending: HashMap::new(),
        seen_request_ids: HashSet::new(),
        next_pending_token: 0,
        tool_calls: HashMap::new(),
    }));
    let (out_tx, out_rx) = mpsc::channel(OUT_QUEUE_MAX);
    let (evt_tx, evt_rx) = mpsc::channel(EVENT_QUEUE_MAX);
    let out_bytes = Arc::new(AtomicUsize::new(0));
    let event_bytes = Arc::new(AtomicUsize::new(0));
    let (term_tx, term_rx) = watch::channel(false);
    let task_inner = inner.clone();
    let task_out_bytes = out_bytes.clone();
    let task_event_bytes = event_bytes.clone();
    let handle = tokio::spawn(async move {
        connection_task(
            reader,
            writer,
            out_rx,
            evt_tx,
            term_rx,
            task_inner,
            task_out_bytes,
            task_event_bytes,
        )
        .await;
    });
    (
        RpcClient {
            inner: inner.clone(),
            gate: Arc::new(ClientGate {
                out_tx,
                out_bytes,
                term_tx: term_tx.clone(),
                cleanup: CleanupHandle::spawn(
                    ConnectionCleanup {
                        term_tx,
                        inner: Arc::clone(&inner),
                        join: handle,
                    },
                    ConnectionCleanup::reclaim,
                ),
            }),
        },
        RpcEvents {
            rx: evt_rx,
            event_bytes,
            inner,
            fused: false,
        },
    )
}

#[allow(clippy::too_many_arguments)]
async fn connection_task<R, W>(
    mut reader: R,
    mut writer: W,
    mut out_rx: mpsc::Receiver<OutEnvelope>,
    evt_tx: mpsc::Sender<EventEnvelope>,
    mut term_rx: watch::Receiver<bool>,
    inner: Arc<Mutex<Inner>>,
    out_bytes: Arc<AtomicUsize>,
    event_bytes: Arc<AtomicUsize>,
) where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut frame_reader = FrameReader::new();
    let reason = loop {
        tokio::select! {
            _ = term_rx.changed() => break ProbeError::Shutdown,
            env = out_rx.recv() => {
                match env {
                    // 所有 client 句柄已丢弃：随 Drop 信号终止。
                    None => break ProbeError::Shutdown,
                    Some(env) => {
                        let res = write_frame(&mut writer, &env.bytes).await;
                        out_bytes.fetch_sub(env.len, Ordering::SeqCst);
                        if let Err(code) = res {
                            break code;
                        }
                    }
                }
            }
            frame = frame_reader.next_frame(&mut reader) => {
                match frame {
                    Err(code) => break code,
                    Ok(value) => {
                        if let Err(code) =
                            dispatch(value, &inner, &evt_tx, &event_bytes).await
                        {
                            break code;
                        }
                    }
                }
            }
        }
    };
    // 失败出口：拒新调用、让所有 pending 以固定码完成；队列预算随句柄释放。
    close_connection(&inner, reason);
}

fn close_connection(inner: &Mutex<Inner>, reason: ProbeError) -> ProbeError {
    let mut guard = inner
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.closed = true;
    let code = guard.fail_code.unwrap_or(reason);
    guard.fail_code = Some(code);
    for (_, entry) in guard.pending.drain() {
        let _ = entry.tx.send(Err(DetailedRpcError::Transport(code)));
    }
    guard.tool_calls.clear();
    inner.clear_poison();
    code
}

/// `turn/completed` 的 status 已由 `validate_turn_completed` 校验落在
/// 正式 TurnStatus 闭集；这里只做 `&'static str` 投影（事件携带静态词表）。
fn completed_status(params: &Value) -> &'static str {
    match params["turn"]["status"].as_str().unwrap_or_default() {
        "completed" => "completed",
        "interrupted" => "interrupted",
        "failed" => "failed",
        _ => "inProgress",
    }
}

/// 有界 NDJSON 帧读侧：增量读入定长 chunk，按 `'\n'` 切帧。
///
/// 与上游 stdio transport 一致，wire 上无长度前缀；行上限在扫描过程中
/// 持续生效（包括一直没有等到换行的超限行），不依赖无界 read_line。
/// clean EOF（无残余字节）报 `eof`，EOF 时残余不完整行报 `malformed_frame`。
struct FrameReader {
    pending: Vec<u8>,
}

impl FrameReader {
    fn new() -> Self {
        Self {
            pending: Vec::new(),
        }
    }

    async fn next_frame<R: AsyncRead + Unpin>(
        &mut self,
        reader: &mut R,
    ) -> Result<Value, ProbeError> {
        loop {
            if let Some(nl) = self.pending.iter().position(|&b| b == b'\n') {
                let line: Vec<u8> = self.pending.drain(..nl).collect();
                // 丢弃换行符本身。
                self.pending.drain(..1);
                if line.is_empty() {
                    // 空行可忽略，继续读下一帧。
                    continue;
                }
                if line.len() > MAX_FRAME {
                    return Err(ProbeError::FrameTooLarge);
                }
                return serde_json::from_slice(&line).map_err(|_| ProbeError::MalformedFrame);
            }
            if self.pending.len() > MAX_FRAME {
                // 超限行且尚未见到换行：立即拒绝，不等待行尾。
                return Err(ProbeError::FrameTooLarge);
            }
            let mut chunk = [0u8; READ_CHUNK];
            let n = reader
                .read(&mut chunk)
                .await
                .map_err(|_| ProbeError::ConnectionClosed)?;
            if n == 0 {
                return if self.pending.is_empty() {
                    Err(ProbeError::Eof)
                } else {
                    // EOF 截断：有无换行是两条路径，残余不完整行按 malformed。
                    Err(ProbeError::MalformedFrame)
                };
            }
            self.pending.extend_from_slice(&chunk[..n]);
        }
    }
}

/// 出站真实 NDJSON framing：JSON payload + `'\n'` 单次写出。
/// 整帧 write+flush 共 `WRITE_TOTAL` 上限；超时走 `timed_out` 并终止连接
/// （由调用方 break），保证 shutdown 能实际 join 后台 task。
async fn write_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    bytes: &[u8],
) -> Result<(), ProbeError> {
    if bytes.len() > MAX_FRAME {
        return Err(ProbeError::FrameTooLarge);
    }
    let mut frame = Vec::with_capacity(bytes.len() + 1);
    frame.extend_from_slice(bytes);
    frame.push(b'\n');
    let res = tokio::time::timeout(WRITE_TOTAL, async {
        writer.write_all(&frame).await?;
        writer.flush().await
    })
    .await;
    match res {
        Ok(Ok(())) => Ok(()),
        Ok(Err(_io)) => Err(ProbeError::ConnectionClosed),
        Err(_elapsed) => Err(ProbeError::TimedOut),
    }
}

async fn push_event(
    evt_tx: &mpsc::Sender<EventEnvelope>,
    event_bytes: &AtomicUsize,
    event: RpcEvent,
    wire_bytes: usize,
) -> Result<(), ProbeError> {
    if evt_tx.is_closed() {
        // 事件消费者已丢弃：跳过发布，不因此终结连接。
        return Ok(());
    }
    let mut cur = event_bytes.load(Ordering::Acquire);
    loop {
        if cur + wire_bytes > EVENT_QUEUE_BYTES {
            return Err(ProbeError::EventsFull);
        }
        match event_bytes.compare_exchange(
            cur,
            cur + wire_bytes,
            Ordering::SeqCst,
            Ordering::Acquire,
        ) {
            Ok(_) => break,
            Err(actual) => cur = actual,
        }
    }
    match evt_tx.try_send(EventEnvelope { event, wire_bytes }) {
        Ok(()) => Ok(()),
        Err(mpsc::error::TrySendError::Full(_)) => Err(ProbeError::EventsFull),
        // 消费者恰在此刻关闭：视为可忽略。
        Err(mpsc::error::TrySendError::Closed(_)) => {
            event_bytes.fetch_sub(wire_bytes, Ordering::SeqCst);
            Ok(())
        }
    }
}

/// 单 reader 分派：request 入追踪表并发布事件；notification 只放行
/// `turn/completed`，其它协议漂移固定码失败；response 按 pending id 匹配，
/// 错 id / 重复 / 迟到响应静默丢弃。
async fn dispatch(
    value: Value,
    inner: &Arc<Mutex<Inner>>,
    evt_tx: &mpsc::Sender<EventEnvelope>,
    event_bytes: &AtomicUsize,
) -> Result<(), ProbeError> {
    // 事件字节预算按**原始帧**计量：投影事件只携带身份，预算口径必须与
    // wire 真实字节一致（否则大 payload 通知的背压上限会失真）。
    let frame_len = serde_json::to_vec(&value)
        .map_err(|_| ProbeError::MalformedFrame)?
        .len();
    let obj = value.as_object().ok_or(ProbeError::MalformedFrame)?;
    if let Some(method) = obj.get("method").and_then(Value::as_str) {
        if obj.contains_key("id") {
            // server request
            let id = RequestId::from_wire(obj.get("id").expect("checked above"))?;
            let params = obj.get("params").cloned().unwrap_or(Value::Null);
            match classify_server_request(method, &params)? {
                ServerRequestClass::Denied(code) => {
                    push_event(
                        evt_tx,
                        event_bytes,
                        RpcEvent::RequestDenied { code },
                        frame_len,
                    )
                    .await
                }
                ServerRequestClass::ToolCall(mut call) => {
                    call.id = id;
                    {
                        let mut guard = inner.lock().unwrap();
                        if !matches!(guard.tool_calls.get(&call.id), Some(ToolCallSlot::Awaiting)) {
                            if guard.tool_calls.len() >= TOOL_CALL_TRACK_MAX {
                                // 有界兜底：淘汰一个已回包墓碑；全在途则按队列上限失败。
                                let evict = guard.tool_calls.iter().find_map(|(k, v)| {
                                    matches!(v, ToolCallSlot::Responded).then(|| k.clone())
                                });
                                match evict {
                                    Some(key) => {
                                        guard.tool_calls.remove(&key);
                                    }
                                    None => return Err(ProbeError::OutQueueFull),
                                }
                            }
                            guard
                                .tool_calls
                                .insert(call.id.clone(), ToolCallSlot::Awaiting);
                        }
                    }
                    push_event(evt_tx, event_bytes, RpcEvent::ToolCall(call), frame_len).await
                }
            }
        } else {
            // server notification：仅放行与冻结 `protocol-map.json` 双向锁定的
            // 19 条官方通知——9 条严格验形后投影事件（7 条核心链路 + `error` +
            // `thread/tokenUsage/updated`）与 10 条严格验形后零内容忽略（不生成
            // 事件、不保留内容）；畸形 params 按 malformed_frame 终结连接；
            // `configWarning`、`guardianWarning`、shell/MCP 与一切其它通知保持
            // fail-closed（unknown_method）。
            let params = obj.get("params").ok_or(ProbeError::MalformedFrame)?;
            let event = match method {
                THREAD_STARTED_METHOD => {
                    let identity = validate_thread_started(params)?;
                    RpcEvent::ThreadStarted {
                        thread_id: identity.thread_id,
                    }
                }
                THREAD_STATUS_CHANGED_METHOD => {
                    let (thread_id, status) = validate_thread_status_changed(params)?;
                    RpcEvent::ThreadStatusChanged { thread_id, status }
                }
                TURN_STARTED_METHOD => {
                    let identity = validate_turn_started(params)?;
                    RpcEvent::TurnStarted {
                        thread_id: identity.thread_id,
                        turn_id: identity.turn_id,
                    }
                }
                ITEM_STARTED_METHOD => RpcEvent::ItemStarted {
                    item: validate_item_started(params)?,
                },
                ITEM_COMPLETED_METHOD => RpcEvent::ItemCompleted {
                    item: validate_item_completed(params)?,
                },
                AGENT_MESSAGE_DELTA_METHOD => {
                    let (identity, item_id, delta) = validate_agent_message_delta(params)?;
                    RpcEvent::AgentMessageDelta {
                        thread_id: identity.thread_id,
                        turn_id: identity.turn_id,
                        item_id,
                        delta,
                    }
                }
                TURN_COMPLETED_METHOD => {
                    let (identity, error_kind) = validate_turn_completed(params)?;
                    RpcEvent::TurnCompleted {
                        thread_id: identity.thread_id,
                        turn_id: identity.turn_id,
                        status: completed_status(params),
                        error_kind,
                    }
                }
                TURN_ERROR_METHOD => {
                    let (thread_id, turn_id, will_retry, error_kind) = validate_turn_error(params)?;
                    RpcEvent::TurnError {
                        thread_id,
                        turn_id,
                        will_retry,
                        error_kind,
                    }
                }
                TOKEN_USAGE_METHOD => {
                    let (thread_id, turn_id, input_tokens, output_tokens) =
                        validate_token_usage(params)?;
                    RpcEvent::TokenUsage {
                        thread_id,
                        turn_id,
                        input_tokens,
                        output_tokens,
                    }
                }
                REMOTE_CONTROL_STATUS_METHOD => {
                    return validate_remote_control_status(params);
                }
                REASONING_SUMMARY_PART_ADDED_METHOD => {
                    return validate_reasoning_summary_part_added(params);
                }
                REASONING_SUMMARY_TEXT_DELTA_METHOD => {
                    return validate_reasoning_summary_text_delta(params);
                }
                REASONING_TEXT_DELTA_METHOD => {
                    return validate_reasoning_text_delta(params);
                }
                WARNING_METHOD => {
                    return validate_warning(params);
                }
                THREAD_SETTINGS_UPDATED_METHOD => {
                    // Task 5E：真实 artifact 的官方设置同步通知；严格校验
                    // 形状后固定忽略（不生成事件、不保留配置值）。
                    return validate_thread_settings_updated(params);
                }
                THREAD_READ_STATE_CHANGED_METHOD => {
                    return validate_thread_read_state_changed(params);
                }
                THREAD_GOAL_CLEARED_METHOD => {
                    return validate_thread_goal_cleared(params);
                }
                DEPRECATION_NOTICE_METHOD => {
                    return validate_deprecation_notice(params);
                }
                ACCOUNT_RATE_LIMITS_UPDATED_METHOD => {
                    return validate_account_rate_limits_updated(params);
                }
                _ => {
                    // Task 5C：官方但当前未支持的通知必须留下固定诊断；
                    // method 只可能来自冻结闭集，否则折叠为 `unlisted`。
                    eprintln!("{}", unknown_notification_diagnostic(Some(method)));
                    return Err(ProbeError::UnknownMethod);
                }
            };
            push_event(evt_tx, event_bytes, event, frame_len).await
        }
    } else if obj.contains_key("id") {
        // response 或 error envelope：先按正式 schema 校验形状（result/error 恰居其一；
        // error 必为含 code:i64 + message:string 的对象，畸形立即按 MalformedFrame 终结连接），
        // 再按 pending id 匹配；错 id / 重复 / 迟到响应静默丢弃。
        let id = RequestId::from_wire(obj.get("id").expect("checked above"))?;
        let has_result = obj.contains_key("result");
        let has_error = obj.contains_key("error");
        if has_result == has_error {
            // 既无 result 也无 error（或两者同时存在）不是合法响应。
            return Err(ProbeError::MalformedFrame);
        }
        let payload = if has_error {
            let class = validate_and_classify_rpc_error(obj.get("error").expect("checked above"))?;
            Err(DetailedRpcError::Rpc(class))
        } else {
            Ok(obj.get("result").cloned().unwrap_or(Value::Null))
        };
        let entry = inner.lock().unwrap().pending.remove(&id);
        if let Some(entry) = entry {
            let _ = entry.tx.send(payload);
        }
        Ok(())
    } else {
        if obj.contains_key("method") {
            // 形如通知但 method 不是字符串：形状异常，固定 `unlisted`。
            eprintln!("{}", unknown_notification_diagnostic(None));
        }
        Err(ProbeError::MalformedFrame)
    }
}

impl RpcClient {
    /// 发送请求并保留零内容 JSON-RPC 错误分类（`DetailedRpcError::Rpc(RpcErrorClass)`）
    /// 与传输错误（`DetailedRpcError::Transport(ProbeError)`）。
    pub(crate) async fn request_detailed(
        &self,
        request: RpcRequest,
    ) -> Result<Value, DetailedRpcError> {
        let wire = request.to_wire();
        let bytes = serde_json::to_vec(&wire)
            .map_err(|_| DetailedRpcError::Transport(ProbeError::MalformedFrame))?;
        if bytes.len() > MAX_FRAME {
            return Err(DetailedRpcError::Transport(ProbeError::FrameTooLarge));
        }
        let (tx, rx) = oneshot::channel();
        let token = {
            let mut guard = self.inner.lock().unwrap();
            if guard.closed {
                return Err(DetailedRpcError::Transport(
                    guard.fail_code.unwrap_or(ProbeError::ConnectionClosed),
                ));
            }
            if request.epoch != guard.epoch {
                return Err(DetailedRpcError::Transport(ProbeError::StaleEpoch));
            }
            if guard.pending.contains_key(&request.id)
                || guard.seen_request_ids.contains(&request.id)
            {
                return Err(DetailedRpcError::Transport(ProbeError::DuplicateRequestId));
            }
            if guard.pending.len() >= PENDING_MAX
                || guard.seen_request_ids.len() >= REQUEST_ID_TOMBSTONE_MAX
            {
                drop(guard);
                self.fail(ProbeError::PendingFull);
                return Err(DetailedRpcError::Transport(ProbeError::PendingFull));
            }
            guard.next_pending_token = guard.next_pending_token.wrapping_add(1);
            let token = guard.next_pending_token;
            guard.seen_request_ids.insert(request.id.clone());
            guard
                .pending
                .insert(request.id.clone(), PendingEntry { token, tx });
            token
        };
        let mut pending_guard = PendingRequestGuard {
            inner: Arc::clone(&self.inner),
            id: request.id.clone(),
            token,
            armed: true,
        };
        if let Err(code) = self.enqueue_out(bytes) {
            return Err(DetailedRpcError::Transport(code));
        }
        match tokio::time::timeout(request.method.deadline(), rx).await {
            Ok(Ok(res)) => {
                pending_guard.disarm();
                res
            }
            Ok(Err(_recv)) => Err(DetailedRpcError::Transport(ProbeError::ConnectionClosed)),
            Err(_elapsed) => {
                // 超时只是本回合失败：RAII guard 摘除 pending，id 墓碑永久保留，迟到响应静默丢弃。
                Err(DetailedRpcError::Transport(ProbeError::TimedOut))
            }
        }
    }

    pub(crate) async fn request(&self, request: RpcRequest) -> Result<Value, ProbeError> {
        self.request_detailed(request)
            .await
            .map_err(|err| match err {
                DetailedRpcError::Rpc(_) => ProbeError::RpcError,
                DetailedRpcError::Transport(code) => code,
            })
    }

    pub(crate) async fn notify(&self, notification: RpcNotification) -> Result<(), ProbeError> {
        let bytes =
            serde_json::to_vec(&notification.to_wire()).map_err(|_| ProbeError::MalformedFrame)?;
        if bytes.len() > MAX_FRAME {
            return Err(ProbeError::FrameTooLarge);
        }
        {
            let guard = self.inner.lock().unwrap();
            if guard.closed {
                return Err(guard.fail_code.unwrap_or(ProbeError::ConnectionClosed));
            }
            if notification.epoch != guard.epoch {
                return Err(ProbeError::StaleEpoch);
            }
        }
        self.enqueue_out(bytes)
    }

    /// 只接受当前 epoch、当前待应答 `item/tool/call` 的一次性固定工具结果；
    /// 未知、重复、旧 epoch 或旧请求一律拒绝且零 wire。
    ///
    /// 检查与一次性状态翻转在同一锁临界区内原子完成，再入队；并发同 id
    /// respond 至多一个成功。入队失败按连接失败收敛，状态不回滚。
    pub(crate) async fn respond(&self, response: RpcResponse) -> Result<(), ProbeError> {
        let bytes =
            serde_json::to_vec(&response.to_wire()).map_err(|_| ProbeError::MalformedFrame)?;
        if bytes.len() > MAX_FRAME {
            return Err(ProbeError::FrameTooLarge);
        }
        {
            let mut guard = self.inner.lock().unwrap();
            if guard.closed {
                return Err(guard.fail_code.unwrap_or(ProbeError::ConnectionClosed));
            }
            if response.epoch != guard.epoch {
                return Err(ProbeError::StaleEpoch);
            }
            match guard.tool_calls.get(&response.request_id) {
                Some(ToolCallSlot::Responded) => return Err(ProbeError::DuplicateResponse),
                Some(ToolCallSlot::Awaiting) => {}
                None => return Err(ProbeError::UnknownRequestId),
            }
            // 发送权占位：先翻转再入队，临界区外并发同 id 只能看到 Responded。
            guard
                .tool_calls
                .insert(response.request_id.clone(), ToolCallSlot::Responded);
        }
        // 入队失败（队列超限/连接已死）按连接失败收敛；槽位保持 Responded，
        // 绝不恢复成可再次发送。
        self.enqueue_out(bytes)
    }

    /// 优雅停机：信号后台 task、join 到完成、清空 pending；可证明无 detached task。
    /// 停机期间连接以任何固定码失败（如写超时 `timed_out`）也如实返回该错误。
    pub(crate) async fn shutdown(&self) -> Result<(), ProbeError> {
        let was_closed = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .closed;
        self.gate.cleanup.stop(false).await?;
        let code = close_connection(&self.inner, ProbeError::Shutdown);
        if was_closed || code != ProbeError::Shutdown {
            Err(code)
        } else {
            Ok(())
        }
    }

    /// 连接级失败：立即拒新调用并失效 epoch；pending 由后台 task 收尾完成。
    fn fail(&self, code: ProbeError) {
        {
            let mut guard = self.inner.lock().unwrap();
            if guard.closed {
                return;
            }
            guard.closed = true;
            guard.fail_code = Some(code);
        }
        let _ = self.gate.term_tx.send(true);
    }

    /// 发送队列条数（channel）与字节（CAS 预留）双闸；超限终止连接。
    fn enqueue_out(&self, bytes: Vec<u8>) -> Result<(), ProbeError> {
        let len = bytes.len();
        let mut cur = self.gate.out_bytes.load(Ordering::Acquire);
        loop {
            if cur + len > OUT_QUEUE_BYTES {
                self.fail(ProbeError::OutQueueFull);
                return Err(ProbeError::OutQueueFull);
            }
            match self.gate.out_bytes.compare_exchange(
                cur,
                cur + len,
                Ordering::SeqCst,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(actual) => cur = actual,
            }
        }
        match self.gate.out_tx.try_send(OutEnvelope { bytes, len }) {
            Ok(()) => Ok(()),
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.gate.out_bytes.fetch_sub(len, Ordering::SeqCst);
                self.fail(ProbeError::OutQueueFull);
                Err(ProbeError::OutQueueFull)
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                self.gate.out_bytes.fetch_sub(len, Ordering::SeqCst);
                let code = self
                    .inner
                    .lock()
                    .unwrap()
                    .fail_code
                    .unwrap_or(ProbeError::ConnectionClosed);
                Err(code)
            }
        }
    }
}

impl RpcEvents {
    /// 关闭后的终态错误只返回一次；后续 poll 保持 pending（fused）。
    /// 首次关闭仍立即返回（既有语义），但任何消费者都不可能在关闭后
    /// 反复拿到 Err 而空转。短 timeout 只用于调用方防挂起。
    pub(crate) async fn next(&mut self) -> Result<RpcEvent, ProbeError> {
        if self.fused {
            return std::future::pending::<Result<RpcEvent, ProbeError>>().await;
        }
        {
            let guard = self.inner.lock().unwrap();
            if guard.closed {
                let code = guard.fail_code.unwrap_or(ProbeError::ConnectionClosed);
                drop(guard);
                self.fused = true;
                return Err(code);
            }
        }
        match self.rx.recv().await {
            Some(env) => {
                self.event_bytes.fetch_sub(env.wire_bytes, Ordering::SeqCst);
                Ok(env.event)
            }
            None => {
                let code = {
                    let guard = self.inner.lock().unwrap();
                    guard.fail_code.unwrap_or(ProbeError::ConnectionClosed)
                };
                self.fused = true;
                Err(code)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use serde_json::{json, Value};
    use tokio::io::{duplex, DuplexStream};
    use tokio::task::JoinSet;

    use super::*;
    use crate::codex_qualification::protocol::ToolCallResult;

    /// Task 5K fix round 1：对端 EOF 后只返回**一次**终态错误；后续 poll
    /// 必须保持 pending（fused），任何 `Err(_) => continue` 消费者都不会在
    /// 关闭后 100% 空转。短 timeout 只作防挂起护栏，不用于证明时序长度。
    #[tokio::test]
    async fn closed_connection_ends_event_consumption_without_a_storm() {
        let (io, peer) = duplex(1 << 16);
        let (client, mut events) = connect(io, 7);
        drop(peer);
        let first = events.next().await;
        assert!(
            matches!(first, Err(ProbeError::ConnectionClosed | ProbeError::Eof)),
            "first poll after close must return the fixed terminal error"
        );
        let second = tokio::time::timeout(Duration::from_millis(100), events.next()).await;
        assert!(
            second.is_err(),
            "fused next must stay pending after the terminal error, got {second:?}"
        );
        let third = tokio::time::timeout(Duration::from_millis(100), events.next()).await;
        assert!(
            third.is_err(),
            "fused next must remain pending on later polls, got {third:?}"
        );
        let request = RpcRequest::initialize(7, RequestId::Int(1), "p", "0");
        assert!(matches!(
            client.request(request).await,
            Err(ProbeError::ConnectionClosed | ProbeError::Eof)
        ));
    }

    /// Task 5C：冻结官方 `ServerNotification` schema 的 method 闭集必须与
    /// 硬编码表逐字一致（防漂移 tripwire）。
    #[test]
    fn official_notification_closed_set_matches_frozen_schema() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures/codex-app-server/v0.169.0/schema/ServerNotification.json");
        let schema: Value = serde_json::from_slice(&std::fs::read(&path).expect("frozen schema"))
            .expect("schema json");
        let mut expected: Vec<String> = schema["oneOf"]
            .as_array()
            .expect("oneOf")
            .iter()
            .filter_map(|branch| branch["properties"]["method"]["enum"][0].as_str())
            .map(str::to_string)
            .collect();
        expected.sort();
        expected.dedup();
        let mut actual: Vec<String> = OFFICIAL_SERVER_NOTIFICATION_METHODS
            .iter()
            .map(|method| method.to_string())
            .collect();
        actual.sort();
        actual.dedup();
        assert_eq!(actual, expected);
    }

    /// Task 5C：未知通知诊断只能输出冻结闭集内的 method 或 `unlisted`；
    /// 任意自由文本（含换行/路径/空串）绝不回显。
    #[test]
    fn unknown_notification_diagnostics_use_only_the_frozen_closed_set() {
        assert_eq!(
            official_notification_token("thread/name/updated"),
            Some("thread/name/updated")
        );
        assert_eq!(
            official_notification_token("turn/diff/updated"),
            Some("turn/diff/updated")
        );
        assert_eq!(official_notification_token("TOP SECRET METHOD"), None);
        assert_eq!(
            unknown_notification_diagnostic(Some("turn/diff/updated")),
            "DIAGNOSTIC transport: unsupported official server notification method=turn/diff/updated"
        );
        for hostile in [
            "TOP SECRET METHOD",
            "method\nwith-newline",
            "../etc/passwd",
            "",
        ] {
            assert_eq!(official_notification_token(hostile), None);
            let line = unknown_notification_diagnostic(Some(hostile));
            assert_eq!(
                line,
                "DIAGNOSTIC transport: unsupported server notification method=unlisted"
            );
            if !hostile.is_empty() {
                assert!(!line.contains(hostile), "{hostile:?} leaked");
            }
        }
        assert_eq!(
            unknown_notification_diagnostic(None),
            "DIAGNOSTIC transport: unsupported server notification method=unlisted"
        );
    }

    /// 真实 NDJSON framing：JSON payload + `'\n'`，wire 上无长度前缀。
    async fn peer_try_write_frame(writer: &mut DuplexStream, value: &Value) -> std::io::Result<()> {
        let mut bytes = serde_json::to_vec(value).expect("test frame must serialize");
        assert!(bytes.len() <= MAX_FRAME, "test frame exceeds wire cap");
        bytes.push(b'\n');
        writer.write_all(&bytes).await
    }

    async fn peer_write_frame(writer: &mut DuplexStream, value: &Value) {
        peer_try_write_frame(writer, value)
            .await
            .expect("peer write frame");
    }

    /// 逐字节写 payload（多字节 UTF-8 字符被切到任意写边界），
    /// 换行符单独一个 write，验证跨任意字节拆分的 framing。
    async fn peer_write_fragmented(writer: &mut DuplexStream, value: &Value) {
        let bytes = serde_json::to_vec(value).expect("test frame must serialize");
        for byte in bytes {
            writer
                .write_all(&[byte])
                .await
                .expect("peer fragmented write");
        }
        writer.write_all(b"\n").await.expect("peer newline write");
    }

    async fn peer_read_frame(reader: &mut DuplexStream) -> Value {
        let mut line = Vec::new();
        let mut byte = [0u8; 1];
        loop {
            reader.read_exact(&mut byte).await.expect("peer read byte");
            if byte[0] == b'\n' {
                break;
            }
            line.push(byte[0]);
            assert!(line.len() <= MAX_FRAME, "peer line exceeds wire cap");
        }
        serde_json::from_slice(&line).expect("peer frame must be json")
    }

    /// 断言对端在窗口内零帧到达。
    async fn peer_assert_silent(reader: &mut DuplexStream, window: Duration) {
        assert!(
            tokio::time::timeout(window, peer_read_frame(reader))
                .await
                .is_err(),
            "denied operation must not write any wire frame"
        );
    }

    async fn wait_closed(client: &RpcClient) {
        for _ in 0..2000 {
            if client.inner.lock().unwrap().closed {
                return;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        panic!(
            "connection did not terminate fail_code={:?}",
            client.inner.lock().unwrap().fail_code
        );
    }

    fn assert_err_code<T>(res: Result<T, ProbeError>, code: ProbeError) {
        match res {
            Err(err) => assert_eq!(err, code, "fixed error code mismatch"),
            Ok(_) => panic!("expected {code:?}, got Ok"),
        }
    }

    async fn spawn_request(
        client: &RpcClient,
        request: RpcRequest,
    ) -> tokio::task::JoinHandle<Result<Value, ProbeError>> {
        let client = client.clone();
        tokio::spawn(async move { client.request(request).await })
    }

    #[tokio::test]
    async fn fragmented_utf8_and_interleaved_responses() {
        let (io, mut peer) = duplex(1 << 16);
        let (client, mut events) = connect(io, 7);

        let init = RpcRequest::initialize(7, RequestId::Int(1), "kaya-probe", "3.3.2");
        let start =
            RpcRequest::thread_start(7, RequestId::Str("开始-b".into()), Some("/tmp/工作区"));
        let f_init = spawn_request(&client, init).await;
        let f_start = spawn_request(&client, start).await;
        tokio::task::yield_now().await;

        let req1 = peer_read_frame(&mut peer).await;
        assert_eq!(req1["method"], "initialize");
        assert_eq!(req1["id"], 1);
        assert_eq!(req1["params"]["clientInfo"]["name"], "kaya-probe");
        let req2 = peer_read_frame(&mut peer).await;
        assert_eq!(req2["method"], "thread/start");
        assert_eq!(req2["id"], "开始-b");
        assert_eq!(req2["params"]["cwd"], "/tmp/工作区");

        // 反序：先响应 thread/start，且逐字节碎片化（结果里含中文）。
        peer_write_fragmented(
            &mut peer,
            &json!({"id": "开始-b", "result": {"threadId": "线程-9"}}),
        )
        .await;
        let start_res = tokio::time::timeout(Duration::from_secs(2), f_start)
            .await
            .expect("thread/start must complete first despite reordering")
            .expect("join")
            .expect("thread/start result");
        assert_eq!(start_res["threadId"], "线程-9");

        // initialize 尚未完成。
        assert!(
            !client.inner.lock().unwrap().pending.is_empty(),
            "initialize must still be pending"
        );

        peer_write_frame(
            &mut peer,
            &json!({"id": 1, "result": {"ok": true, "msg": "中文完成"}}),
        )
        .await;
        let init_res = tokio::time::timeout(Duration::from_secs(2), f_init)
            .await
            .expect("initialize must complete")
            .expect("join")
            .expect("initialize result");
        assert_eq!(init_res["msg"], "中文完成");
        assert!(client.inner.lock().unwrap().pending.is_empty());

        // initialized 通知：无 id 帧，独立验证 notify 路径。
        client
            .notify(RpcNotification::initialized(7))
            .await
            .expect("initialized notify");
        let note = peer_read_frame(&mut peer).await;
        assert_eq!(note, json!({"method": "initialized"}));

        // 错 id 的迟到响应被丢弃，事件队列保持安静，连接仍可服务新请求。
        peer_write_frame(&mut peer, &json!({"id": 999, "result": {"bogus": true}})).await;
        let follow_up = RpcRequest::thread_memory_read(7, RequestId::Int(2), "线程-9");
        let f_next = spawn_request(&client, follow_up).await;
        tokio::task::yield_now().await;
        let req3 = peer_read_frame(&mut peer).await;
        assert_eq!(req3["method"], "thread/memory/read");
        peer_write_frame(&mut peer, &json!({"id": 2, "result": {"memory": null}})).await;
        let next_res = tokio::time::timeout(Duration::from_secs(2), f_next)
            .await
            .expect("follow-up must complete")
            .expect("join")
            .expect("follow-up result");
        assert_eq!(next_res["memory"], Value::Null);
        assert!(
            tokio::time::timeout(Duration::from_millis(100), events.next())
                .await
                .is_err(),
            "stray wire response must not publish events"
        );

        client.shutdown().await.expect("shutdown");
        drop(peer);
    }

    #[tokio::test]
    async fn unknown_request_and_shell_are_denied() {
        let (io, mut peer) = duplex(1 << 16);
        let (client, mut events) = connect(io, 7);

        // 未知 server request：固定码拒绝，零 wire，不杀连接。
        peer_write_frame(
            &mut peer,
            &json!({
                "id": 50,
                "method": "mcpServer/elicitationRequest",
                "params": {"message": "x"},
            }),
        )
        .await;
        match tokio::time::timeout(Duration::from_secs(2), events.next())
            .await
            .expect("denied event")
            .expect("event")
        {
            RpcEvent::RequestDenied { code } => assert_eq!(code, ProbeError::UnknownMethod),
            other => panic!("expected RequestDenied, got {other:?}"),
        }
        // 拒绝的 id 不可应答。
        let denied =
            RpcResponse::tool_call(7, RequestId::Int(50), ToolCallResult::text(true, "不应答"));
        assert_eq!(
            client.respond(denied).await,
            Err(ProbeError::UnknownRequestId)
        );

        // 原生 shell 入口（方法名与 tool 名两个面）固定拒绝。
        peer_write_frame(
            &mut peer,
            &json!({"id": 51, "method": "command/exec", "params": {"cmd": "rm -rf /"}}),
        )
        .await;
        match events.next().await.expect("denied event") {
            RpcEvent::RequestDenied { code } => assert_eq!(code, ProbeError::ShellDenied),
            other => panic!("expected RequestDenied, got {other:?}"),
        }
        peer_write_frame(
            &mut peer,
            &json!({
                "id": 52,
                "method": "item/tool/call",
                "params": {
                    "arguments": {"command": "id"},
                    "callId": "c-shell",
                    "namespace": null,
                    "threadId": "t-1",
                    "tool": "shell",
                    "turnId": "u-1",
                },
            }),
        )
        .await;
        match events.next().await.expect("denied event") {
            RpcEvent::RequestDenied { code } => assert_eq!(code, ProbeError::ShellDenied),
            other => panic!("expected RequestDenied, got {other:?}"),
        }

        // 未登记 function tool 固定拒绝，且绝不转成 shell。
        peer_write_frame(
            &mut peer,
            &json!({
                "id": 53,
                "method": "item/tool/call",
                "params": {
                    "arguments": {},
                    "callId": "c-unknown",
                    "namespace": "function",
                    "threadId": "t-1",
                    "tool": "unknown_fn",
                    "turnId": "u-1",
                },
            }),
        )
        .await;
        match events.next().await.expect("denied event") {
            RpcEvent::RequestDenied { code } => assert_eq!(code, ProbeError::ToolNotAllowlisted),
            other => panic!("expected RequestDenied, got {other:?}"),
        }

        // 零 wire：以上拒绝全部没有自动回包。
        peer_assert_silent(&mut peer, Duration::from_millis(100)).await;
        for id in [51i64, 52, 53] {
            let res =
                RpcResponse::tool_call(7, RequestId::Int(id), ToolCallResult::text(true, "不应答"));
            assert_eq!(
                client.respond(res).await,
                Err(ProbeError::UnknownRequestId),
                "denied request {id} must stay unanswerable"
            );
        }
        peer_assert_silent(&mut peer, Duration::from_millis(100)).await;

        // 拒绝之后连接仍然可用：合法 function tool call 正常发布。
        peer_write_frame(
            &mut peer,
            &json!({
                "id": 60,
                "method": "item/tool/call",
                "params": {
                    "arguments": {"q": "天气"},
                    "callId": "c-ok",
                    "namespace": "function",
                    "threadId": "t-1",
                    "tool": "kaya_probe_function",
                    "turnId": "u-1",
                },
            }),
        )
        .await;
        match tokio::time::timeout(Duration::from_secs(2), events.next())
            .await
            .expect("tool call event")
            .expect("event")
        {
            RpcEvent::ToolCall(call) => {
                assert_eq!(call.id, RequestId::Int(60));
                assert_eq!(call.thread_id, "t-1");
                assert_eq!(call.turn_id, "u-1");
                assert_eq!(call.call_id, "c-ok");
                assert_eq!(call.tool, "kaya_probe_function");
                assert_eq!(call.arguments["q"], "天气");
            }
            other => panic!("expected ToolCall, got {other:?}"),
        }

        client.shutdown().await.expect("shutdown");
        drop(peer);
    }

    #[tokio::test]
    async fn bounded_frame_pending_and_events() {
        // (a) 单帧字节上限（NDJSON 行）：超限行在扫描过程中即拒绝，
        //     包括一直没有等到换行的情况；pending 以固定码完成。
        {
            let (io, mut peer) = duplex(1 << 16);
            let (client, mut events) = connect(io, 7);
            let f = spawn_request(
                &client,
                RpcRequest::initialize(7, RequestId::Int(1), "p", "0"),
            )
            .await;
            tokio::task::yield_now().await;
            // 超限行且不带换行：读者到上限即终止，写失败合法，peer 保持打开。
            let payload = vec![b'x'; MAX_FRAME + 1];
            let _ = peer.write_all(&payload).await;
            let res = tokio::time::timeout(Duration::from_secs(2), f)
                .await
                .expect("join")
                .expect("join");
            assert_err_code(res, ProbeError::FrameTooLarge);
            wait_closed(&client).await;
            assert_eq!(
                client.inner.lock().unwrap().fail_code,
                Some(ProbeError::FrameTooLarge)
            );
            assert_err_code(events.next().await, ProbeError::FrameTooLarge);
            assert_err_code(
                client
                    .request(RpcRequest::initialize(7, RequestId::Int(2), "p", "0"))
                    .await,
                ProbeError::FrameTooLarge,
            );
            assert!(client.inner.lock().unwrap().pending.is_empty());
            drop(peer);
        }

        // (a2) 超限行带换行：同样在上限处拒绝，且先于 JSON 解析。
        {
            let (io, mut peer) = duplex(1 << 16);
            let (client, mut events) = connect(io, 7);
            let f = spawn_request(
                &client,
                RpcRequest::initialize(7, RequestId::Int(1), "p", "0"),
            )
            .await;
            tokio::task::yield_now().await;
            let mut payload = vec![b'x'; MAX_FRAME + 1];
            payload.push(b'\n');
            let _ = peer.write_all(&payload).await;
            assert_err_code(
                tokio::time::timeout(Duration::from_secs(2), f)
                    .await
                    .expect("join")
                    .expect("join"),
                ProbeError::FrameTooLarge,
            );
            wait_closed(&client).await;
            assert_err_code(events.next().await, ProbeError::FrameTooLarge);
            drop(peer);
        }

        // (b) pending 条数上限：第 33 条终止连接，前 32 条全部以错误完成。
        {
            let (io, peer) = duplex(1 << 20);
            let (client, mut events) = connect(io, 7);
            let mut join = JoinSet::new();
            for i in 0..PENDING_MAX as i64 {
                let c = client.clone();
                join.spawn(async move {
                    c.request(RpcRequest::thread_memory_read(7, RequestId::Int(i), "t-1"))
                        .await
                });
            }
            for _ in 0..2000 {
                let full = client.inner.lock().unwrap().pending.len() == PENDING_MAX;
                if full {
                    break;
                }
                tokio::task::yield_now().await;
            }
            assert_eq!(
                client.inner.lock().unwrap().pending.len(),
                PENDING_MAX,
                "32 requests must be parked in pending"
            );
            let overflow = client
                .request(RpcRequest::thread_memory_read(
                    7,
                    RequestId::Int(PENDING_MAX as i64),
                    "t-1",
                ))
                .await;
            assert_err_code(overflow, ProbeError::PendingFull);
            while let Some(res) = join.join_next().await {
                assert_err_code(res.expect("join"), ProbeError::PendingFull);
            }
            assert_err_code(events.next().await, ProbeError::PendingFull);
            assert!(client.inner.lock().unwrap().pending.is_empty());
            drop(peer);
        }

        // (c) 事件队列条数上限：消费者停读，第 129 条通知终止连接，
        //     且 interrupt/shutdown 路径不被事件背压卡死。
        {
            let (io, mut peer) = duplex(1 << 20);
            let (client, mut events) = connect(io, 7);
            for i in 0..EVENT_QUEUE_MAX + 1 {
                peer_write_frame(
                    &mut peer,
                    &json!({
                        "method": "turn/completed",
                        "params": {
                            "threadId": "t-1",
                            "turn": {"id": format!("u-{i}"), "items": [], "status": "completed"},
                        },
                    }),
                )
                .await;
            }
            wait_closed(&client).await;
            assert_eq!(
                client.inner.lock().unwrap().fail_code,
                Some(ProbeError::EventsFull)
            );
            assert_err_code(events.next().await, ProbeError::EventsFull);
            // 事件消费者停读不能卡住 shutdown。
            assert_eq!(
                client.shutdown().await,
                Err(ProbeError::EventsFull),
                "shutdown on a failed connection reports the fixed code promptly"
            );
            drop(peer);
        }

        // (d) 事件队列字节上限：每条 ~48KiB，字节预算先于 128 条触发。
        {
            let (io, mut peer) = duplex(1 << 20);
            let (client, mut events) = connect(io, 7);
            let big = "x".repeat(48 * 1024);
            for i in 0..EVENT_QUEUE_MAX {
                // 连接可能在我们观察到 closed 标志前就已终止：写失败即收手。
                if peer_try_write_frame(
                    &mut peer,
                    &json!({
                        "method": "turn/completed",
                        "params": {
                            "threadId": "t-1",
                            "turn": {
                                "id": format!("u-{i}"),
                                "items": [{"type": "text", "text": big}],
                                "status": "completed",
                            },
                        },
                    }),
                )
                .await
                .is_err()
                {
                    break;
                }
                let closed = client.inner.lock().unwrap().closed;
                if closed {
                    break;
                }
            }
            wait_closed(&client).await;
            assert_eq!(
                client.inner.lock().unwrap().fail_code,
                Some(ProbeError::EventsFull)
            );
            assert_err_code(events.next().await, ProbeError::EventsFull);
            drop(peer);
        }

        // (e) 发送队列条数上限：32 条 64KiB respond 帧堵住单 writer，
        //     第 33 条 respond 触发条数上限（字节预算内）。
        {
            let (io, mut peer) = duplex(16 * 1024);
            let (client, _events) = connect(io, 7);
            let text = "y".repeat(64 * 1024);
            for i in 0..OUT_QUEUE_MAX + 1 {
                send_tool_call(&mut peer, 100 + i as i64).await;
            }
            for _ in 0..2000 {
                let tracked = client.inner.lock().unwrap().tool_calls.len() == OUT_QUEUE_MAX;
                if tracked {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            for i in 0..OUT_QUEUE_MAX {
                let res = RpcResponse::tool_call(
                    7,
                    RequestId::Int(100 + i as i64),
                    ToolCallResult::text(true, text.clone()),
                );
                assert_eq!(client.respond(res).await, Ok(()));
            }
            let overflow = RpcResponse::tool_call(
                7,
                RequestId::Int(100 + OUT_QUEUE_MAX as i64),
                ToolCallResult::text(true, text),
            );
            assert_eq!(
                client.respond(overflow).await,
                Err(ProbeError::OutQueueFull)
            );
            wait_closed(&client).await;
            drop(peer);
        }

        // (f) 发送队列字节上限：4 条约 1MiB 占满 4MiB，第 5 条触发字节上限。
        {
            let (io, mut peer) = duplex(16 * 1024);
            let (client, _events) = connect(io, 7);
            let text = "z".repeat(MAX_FRAME - 200);
            for i in 0..5 {
                send_tool_call(&mut peer, 200 + i as i64).await;
            }
            for _ in 0..2000 {
                let tracked = client.inner.lock().unwrap().tool_calls.len() == 5;
                if tracked {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            for i in 0..4 {
                let res = RpcResponse::tool_call(
                    7,
                    RequestId::Int(200 + i as i64),
                    ToolCallResult::text(true, text.clone()),
                );
                assert_eq!(client.respond(res).await, Ok(()));
            }
            let overflow =
                RpcResponse::tool_call(7, RequestId::Int(204), ToolCallResult::text(true, text));
            assert_eq!(
                client.respond(overflow).await,
                Err(ProbeError::OutQueueFull)
            );
            wait_closed(&client).await;
            drop(peer);
        }
    }

    async fn send_tool_call(peer: &mut DuplexStream, id: i64) {
        peer_write_frame(
            peer,
            &json!({
                "id": id,
                "method": "item/tool/call",
                "params": {
                    "arguments": {},
                    "callId": format!("c-{id}"),
                    "namespace": "function",
                    "threadId": "t-1",
                    "tool": "kaya_probe_function",
                    "turnId": "u-1",
                },
            }),
        )
        .await;
    }

    #[tokio::test(start_paused = true)]
    async fn deadlines_and_eof_are_not_completion() {
        // deadline：initialize 10s、interrupt 5s、其它 30s；超时按固定码失败。
        let (io, mut peer) = duplex(1 << 16);
        let (client, mut events) = connect(io, 7);

        let f_init = spawn_request(
            &client,
            RpcRequest::initialize(7, RequestId::Int(1), "p", "0"),
        )
        .await;
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(9)).await;
        tokio::task::yield_now().await;
        assert_eq!(
            client.inner.lock().unwrap().pending.len(),
            1,
            "initialize must still be pending at t=9s"
        );
        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        assert_err_code(f_init.await.expect("join"), ProbeError::TimedOut);
        assert!(client.inner.lock().unwrap().pending.is_empty());

        let f_interrupt = spawn_request(
            &client,
            RpcRequest::turn_interrupt(7, RequestId::Int(2), "t-1", "u-1"),
        )
        .await;
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(4)).await;
        tokio::task::yield_now().await;
        assert_eq!(
            client.inner.lock().unwrap().pending.len(),
            1,
            "interrupt must still be pending at t=4s"
        );
        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        assert_err_code(f_interrupt.await.expect("join"), ProbeError::TimedOut);

        let f_other = spawn_request(
            &client,
            RpcRequest::turn_start(7, RequestId::Int(3), "t-1", "续跑正文"),
        )
        .await;
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(29)).await;
        tokio::task::yield_now().await;
        assert_eq!(
            client.inner.lock().unwrap().pending.len(),
            1,
            "other request must still be pending at t=29s"
        );
        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        assert_err_code(f_other.await.expect("join"), ProbeError::TimedOut);

        // 超时不清连接：后续请求仍可用。先排空前三个超时请求留下的帧。
        let f_alive = spawn_request(
            &client,
            RpcRequest::initialize(7, RequestId::Int(4), "p", "0"),
        )
        .await;
        tokio::task::yield_now().await;
        for _ in 0..3 {
            peer_read_frame(&mut peer).await;
        }
        let req = peer_read_frame(&mut peer).await;
        assert_eq!(req["id"], 4);
        peer_write_frame(&mut peer, &json!({"id": 4, "result": {"ok": true}})).await;
        // 暂停时钟下用 0 超时立即 poll 不合适；直接 advance 一点让 timeout 走完。
        tokio::time::advance(Duration::from_millis(1)).await;
        tokio::task::yield_now().await;
        let alive = tokio::time::timeout(Duration::from_secs(1), f_alive)
            .await
            .expect("alive request must not hit its 10s deadline early")
            .expect("join")
            .expect("alive result");
        assert_eq!(alive["ok"], true);

        // EOF：pending 以固定码失败，绝不补 completed。
        let f_eof = spawn_request(
            &client,
            RpcRequest::initialize(7, RequestId::Int(5), "p", "0"),
        )
        .await;
        tokio::task::yield_now().await;
        drop(peer);
        assert_err_code(f_eof.await.expect("join"), ProbeError::Eof);
        assert_err_code(events.next().await, ProbeError::Eof);
        assert_err_code(
            client
                .request(RpcRequest::initialize(7, RequestId::Int(6), "p", "0"))
                .await,
            ProbeError::Eof,
        );
        client.shutdown().await.expect_err("failed connection");
    }

    #[tokio::test]
    async fn old_epoch_and_duplicate_ids_cannot_publish() {
        let (io, mut peer) = duplex(1 << 16);
        let (client, mut events) = connect(io, 7);

        // 线缆上的错 id 响应被静默丢弃：原请求按正确 id 完成。
        let f = spawn_request(
            &client,
            RpcRequest::initialize(7, RequestId::Int(1), "p", "0"),
        )
        .await;
        tokio::task::yield_now().await;
        peer_read_frame(&mut peer).await;
        peer_write_frame(&mut peer, &json!({"id": 777, "result": {"wrong": true}})).await;
        peer_write_frame(&mut peer, &json!({"id": 1, "result": {"right": true}})).await;
        // 同一 id 的重复响应同样不得二次发布。
        peer_write_frame(&mut peer, &json!({"id": 1, "result": {"dup": true}})).await;
        let res = tokio::time::timeout(Duration::from_secs(2), f)
            .await
            .expect("join")
            .expect("join")
            .expect("result");
        assert_eq!(res["right"], true);
        match tokio::time::timeout(Duration::from_millis(100), events.next()).await {
            Err(_) => {}
            Ok(Ok(ev)) => panic!("unexpected event published: {ev:?}"),
            Ok(Err(e)) => panic!("events resolved with error: {e:?}"),
        }

        // 旧 epoch 的本地应答：零 wire，固定码拒绝。
        send_tool_call(&mut peer, 42).await;
        match tokio::time::timeout(Duration::from_secs(2), events.next())
            .await
            .expect("tool call event")
            .expect("event")
        {
            RpcEvent::ToolCall(call) => assert_eq!(call.id, RequestId::Int(42)),
            other => panic!("expected ToolCall, got {other:?}"),
        }
        let stale = RpcResponse::tool_call(
            6,
            RequestId::Int(42),
            ToolCallResult::text(true, "旧 epoch"),
        );
        assert_eq!(client.respond(stale).await, Err(ProbeError::StaleEpoch));
        peer_assert_silent(&mut peer, Duration::from_millis(100)).await;
        // 正确 epoch 仍可一次性回包。
        let ok = RpcResponse::tool_call(
            7,
            RequestId::Int(42),
            ToolCallResult::text(true, "新 epoch"),
        );
        assert_eq!(client.respond(ok).await, Ok(()));
        let wire = peer_read_frame(&mut peer).await;
        assert_eq!(wire["id"], 42);
        assert_eq!(wire["result"]["success"], true);

        // shutdown：迟到帧不得影响已终结的连接；pending 清空、task 已 join。
        let f_pending = spawn_request(
            &client,
            RpcRequest::thread_memory_read(7, RequestId::Int(9), "t-1"),
        )
        .await;
        tokio::task::yield_now().await;
        client.shutdown().await.expect("first shutdown");
        {
            let guard = client.inner.lock().unwrap();
            assert!(guard.pending.is_empty(), "pending must be drained");
            assert!(guard.closed);
        }
        assert!(
            client.gate.out_tx.is_closed(),
            "background task must be joined"
        );
        assert_eq!(
            client.shutdown().await,
            Err(ProbeError::Shutdown),
            "second shutdown is a fixed-code error"
        );
        assert_err_code(f_pending.await.expect("join"), ProbeError::Shutdown);
        // shutdown 之后的迟到帧：无 pending、无事件；对端已终结，写失败同样合法。
        let _ = peer_try_write_frame(&mut peer, &json!({"id": 9, "result": {"late": true}})).await;
        assert_err_code(events.next().await, ProbeError::Shutdown);
        let late =
            RpcResponse::tool_call(7, RequestId::Int(42), ToolCallResult::text(true, "迟到"));
        assert_eq!(client.respond(late).await, Err(ProbeError::Shutdown));

        // 新连接不受旧 epoch 句柄影响。
        let (io2, mut peer2) = duplex(1 << 16);
        let (client2, mut events2) = connect(io2, 8);
        let f2 = spawn_request(
            &client2,
            RpcRequest::thread_resume(8, RequestId::Int(1), "t-旧"),
        )
        .await;
        tokio::task::yield_now().await;
        let resume_req = peer_read_frame(&mut peer2).await;
        assert_eq!(resume_req["method"], "thread/resume");
        assert_eq!(resume_req["params"]["threadId"], "t-旧");
        peer_write_frame(&mut peer2, &json!({"id": 1, "result": {"fresh": true}})).await;
        let res2 = tokio::time::timeout(Duration::from_secs(2), f2)
            .await
            .expect("join")
            .expect("join")
            .expect("result");
        assert_eq!(res2["fresh"], true);
        assert!(
            tokio::time::timeout(Duration::from_millis(100), events2.next())
                .await
                .is_err(),
            "new connection must not observe old-connection frames"
        );
        client2.shutdown().await.expect("shutdown");
        drop(peer);
        drop(peer2);
    }

    #[tokio::test]
    async fn tool_reply_is_bound_and_single_use() {
        let (io, mut peer) = duplex(1 << 16);
        let (client, mut events) = connect(io, 7);

        send_tool_call(&mut peer, 42).await;
        let call = match tokio::time::timeout(Duration::from_secs(2), events.next())
            .await
            .expect("tool call event")
            .expect("event")
        {
            RpcEvent::ToolCall(call) => call,
            other => panic!("expected ToolCall, got {other:?}"),
        };
        assert_eq!(call.call_id, "c-42");

        // 伪造 id：固定码拒绝，零 wire。
        let forged =
            RpcResponse::tool_call(7, RequestId::Int(43), ToolCallResult::text(true, "伪造"));
        assert_eq!(
            client.respond(forged).await,
            Err(ProbeError::UnknownRequestId)
        );
        peer_assert_silent(&mut peer, Duration::from_millis(100)).await;

        // 旧 epoch：固定码拒绝，零 wire，原调用仍可应答。
        let stale = RpcResponse::tool_call(
            6,
            RequestId::Int(42),
            ToolCallResult::text(true, "旧 epoch"),
        );
        assert_eq!(client.respond(stale).await, Err(ProbeError::StaleEpoch));
        peer_assert_silent(&mut peer, Duration::from_millis(100)).await;

        // 合法回包：一次性成功，wire 形状逐字匹配 DynamicToolCallResponse。
        let ok =
            RpcResponse::tool_call(7, RequestId::Int(42), ToolCallResult::text(true, "结果-42"));
        assert_eq!(client.respond(ok).await, Ok(()));
        let wire = peer_read_frame(&mut peer).await;
        assert_eq!(wire["id"], 42);
        assert_eq!(wire["result"]["success"], true);
        assert_eq!(
            wire["result"]["contentItems"],
            json!([{"type": "inputText", "text": "结果-42"}])
        );

        // 重复回包：固定码拒绝，零 wire。
        let dup = RpcResponse::tool_call(7, RequestId::Int(42), ToolCallResult::text(true, "重复"));
        assert_eq!(
            client.respond(dup).await,
            Err(ProbeError::DuplicateResponse)
        );
        peer_assert_silent(&mut peer, Duration::from_millis(100)).await;

        // 形状残缺（缺 turnId）的 tool call 按协议错误终结连接。
        let (io2, mut peer2) = duplex(1 << 16);
        let (client2, mut events2) = connect(io2, 8);
        let f_bad = spawn_request(
            &client2,
            RpcRequest::thread_compact_start(8, RequestId::Int(1), "t-1"),
        )
        .await;
        tokio::task::yield_now().await;
        let compact_req = peer_read_frame(&mut peer2).await;
        assert_eq!(compact_req["method"], "thread/compact/start");
        peer_write_frame(
            &mut peer2,
            &json!({
                "id": 7,
                "method": "item/tool/call",
                "params": {
                    "arguments": {},
                    "callId": "c-bad",
                    "namespace": null,
                    "threadId": "t-1",
                    "tool": "kaya_probe_function"
                },
            }),
        )
        .await;
        assert_err_code(
            tokio::time::timeout(Duration::from_secs(2), f_bad)
                .await
                .expect("join")
                .expect("join"),
            ProbeError::MalformedFrame,
        );
        assert_err_code(events2.next().await, ProbeError::MalformedFrame);
        assert_eq!(
            client2
                .respond(RpcResponse::tool_call(
                    8,
                    RequestId::Int(7),
                    ToolCallResult::text(true, "x"),
                ))
                .await,
            Err(ProbeError::MalformedFrame)
        );
        drop(peer);
        drop(peer2);
    }

    #[tokio::test]
    async fn ndjson_framing_boundaries() {
        // 1) 实际 wire 无长度前缀：首字节即 JSON '{'。
        {
            let (io, mut peer) = duplex(1 << 16);
            let (client, _events) = connect(io, 7);
            let f = spawn_request(
                &client,
                RpcRequest::initialize(7, RequestId::Int(1), "p", "0"),
            )
            .await;
            tokio::task::yield_now().await;
            let mut first = [0u8; 1];
            peer.read_exact(&mut first).await.expect("first wire byte");
            assert_eq!(
                first[0], b'{',
                "wire must start with JSON, not a length prefix"
            );
            client.shutdown().await.expect("shutdown");
            assert_err_code(f.await.expect("join"), ProbeError::Shutdown);
            drop(peer);
        }

        // 2) 换行跨任意 write 拆分（切点落在多字节字符内部，'\n' 独立写出）。
        {
            let (io, mut peer) = duplex(1 << 16);
            let (client, _events) = connect(io, 7);
            let f = spawn_request(
                &client,
                RpcRequest::initialize(7, RequestId::Int(1), "p", "0"),
            )
            .await;
            tokio::task::yield_now().await;
            peer_read_frame(&mut peer).await;
            let line = serde_json::to_vec(&json!({"id": 1, "result": {"ok": "中文✓"}}))
                .expect("line serializes");
            let cut = line.len() - 2;
            peer.write_all(&line[..cut]).await.expect("part one");
            peer.write_all(&line[cut..]).await.expect("part two");
            peer.write_all(b"\n").await.expect("standalone newline");
            let res = tokio::time::timeout(Duration::from_secs(2), f)
                .await
                .expect("join")
                .expect("join")
                .expect("result");
            assert_eq!(res["ok"], "中文✓");
            client.shutdown().await.expect("shutdown");
            drop(peer);
        }

        // 3) 无换行的 EOF 截断：partial-line EOF 按 malformed_frame，
        //    与 clean EOF 的 eof 固定码区分（不补 completed）。
        {
            let (io, mut peer) = duplex(1 << 16);
            let (client, mut events) = connect(io, 7);
            let f = spawn_request(
                &client,
                RpcRequest::initialize(7, RequestId::Int(1), "p", "0"),
            )
            .await;
            tokio::task::yield_now().await;
            peer_read_frame(&mut peer).await;
            peer.write_all(b"{\"id\": 1, \"resul")
                .await
                .expect("partial line");
            drop(peer);
            assert_err_code(
                tokio::time::timeout(Duration::from_secs(2), f)
                    .await
                    .expect("join")
                    .expect("join"),
                ProbeError::MalformedFrame,
            );
            assert_err_code(events.next().await, ProbeError::MalformedFrame);
        }
    }

    #[tokio::test]
    async fn concurrent_same_id_responds_are_single_use() {
        let (io, mut peer) = duplex(1 << 16);
        let (client, mut events) = connect(io, 7);
        send_tool_call(&mut peer, 42).await;
        match tokio::time::timeout(Duration::from_secs(2), events.next())
            .await
            .expect("tool call event")
            .expect("event")
        {
            RpcEvent::ToolCall(call) => assert_eq!(call.id, RequestId::Int(42)),
            other => panic!("expected ToolCall, got {other:?}"),
        }
        let first =
            RpcResponse::tool_call(7, RequestId::Int(42), ToolCallResult::text(true, "第一"));
        let second =
            RpcResponse::tool_call(7, RequestId::Int(42), ToolCallResult::text(true, "第二"));
        let c1 = client.clone();
        let c2 = client.clone();
        let h1 = tokio::spawn(async move { c1.respond(first).await });
        let h2 = tokio::spawn(async move { c2.respond(second).await });
        let outcomes = [h1.await.expect("join one"), h2.await.expect("join two")];
        assert_eq!(
            outcomes.iter().filter(|r| r.is_ok()).count(),
            1,
            "exactly one concurrent respond may succeed"
        );
        assert!(
            outcomes
                .iter()
                .any(|r| matches!(r, Err(ProbeError::DuplicateResponse))),
            "the losing respond must be rejected with duplicate_response"
        );
        // 恰好一个 wire 响应。
        let wire = peer_read_frame(&mut peer).await;
        assert_eq!(wire["id"], 42);
        assert_eq!(wire["result"]["success"], true);
        assert_eq!(
            wire["result"]["contentItems"].as_array().map(Vec::len),
            Some(1)
        );
        peer_assert_silent(&mut peer, Duration::from_millis(100)).await;
        client.shutdown().await.expect("shutdown");
        drop(peer);
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_joins_when_peer_never_reads() {
        let (io, mut peer) = duplex(16 * 1024);
        let (client, mut events) = connect(io, 7);
        // 一个在途 request 与一个合法 tool call。
        let f = spawn_request(
            &client,
            RpcRequest::initialize(7, RequestId::Int(1), "p", "0"),
        )
        .await;
        tokio::task::yield_now().await;
        send_tool_call(&mut peer, 42).await;
        for _ in 0..200 {
            let awaiting = matches!(
                client
                    .inner
                    .lock()
                    .unwrap()
                    .tool_calls
                    .get(&RequestId::Int(42)),
                Some(ToolCallSlot::Awaiting)
            );
            if awaiting {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(
            matches!(
                client
                    .inner
                    .lock()
                    .unwrap()
                    .tool_calls
                    .get(&RequestId::Int(42)),
                Some(ToolCallSlot::Awaiting)
            ),
            "tool call must be tracked before respond"
        );
        // 64KiB 回包帧把单 writer 堵死在 OS 缓冲上（peer 永不读取）。
        let big = "y".repeat(64 * 1024);
        client
            .respond(RpcResponse::tool_call(
                7,
                RequestId::Int(42),
                ToolCallResult::text(true, big),
            ))
            .await
            .expect("respond accepted into queue");
        // 等 writer 取走全部待发帧（request + respond），确保它已进入阻塞写，
        // 再请求停机；否则 term 可能与取帧竞争， Graceful 路径就无法覆盖本回归。
        for _ in 0..200 {
            if client.gate.out_tx.capacity() == OUT_QUEUE_MAX {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(
            client.gate.out_tx.capacity(),
            OUT_QUEUE_MAX,
            "writer must have taken both frames and be blocked in write"
        );
        let c = client.clone();
        let shut = tokio::spawn(async move { c.shutdown().await });
        // 整帧 write+flush 5s 总上限：超时按 timed_out 终止连接，shutdown 实际 join。
        tokio::time::advance(Duration::from_secs(6)).await;
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_millis(1)).await;
        tokio::task::yield_now().await;
        assert_err_code(
            shut.await.expect("shutdown task join").map(|_| Value::Null),
            ProbeError::TimedOut,
        );
        // 不依赖 drop(peer)：后台 task 有界退出、句柄已 join、pending 已失败。
        assert!(
            client.gate.out_tx.is_closed(),
            "background task must be joined without dropping the peer"
        );
        assert!(client.inner.lock().unwrap().pending.is_empty());
        assert_eq!(
            client.inner.lock().unwrap().fail_code,
            Some(ProbeError::TimedOut)
        );
        assert_err_code(f.await.expect("join"), ProbeError::TimedOut);
        assert_err_code(events.next().await, ProbeError::TimedOut);
        drop(peer);
    }

    #[tokio::test]
    async fn shutdown_reports_connection_task_panic() {
        use std::pin::Pin;
        use std::task::{Context, Poll};

        struct PanickingReader(Option<oneshot::Sender<()>>);
        impl AsyncRead for PanickingReader {
            fn poll_read(
                mut self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
                _buf: &mut tokio::io::ReadBuf<'_>,
            ) -> Poll<std::io::Result<()>> {
                self.0.take().unwrap().send(()).unwrap();
                panic!("synthetic connection I/O panic");
            }
        }

        let (panicking, started) = oneshot::channel();
        let (client, mut events) = connect(
            tokio::io::join(PanickingReader(Some(panicking)), tokio::io::sink()),
            7,
        );
        started.await.unwrap();
        assert_eq!(client.shutdown().await, Err(ProbeError::ReclaimUnconfirmed));
        assert!(client.gate.out_tx.is_closed());
        assert_err_code(events.next().await, ProbeError::ReclaimUnconfirmed);
    }

    #[tokio::test]
    async fn canceled_shutdown_joins_blocked_writer_while_client_stays_alive() {
        let (io, mut peer) = duplex(16);
        let (client, mut events) = connect(io, 7);
        let pending = spawn_request(
            &client,
            RpcRequest::initialize(7, RequestId::Int(1), "synthetic", "0"),
        )
        .await;
        let mut first_byte = [0];
        tokio::time::timeout(Duration::from_secs(2), peer.read_exact(&mut first_byte))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&first_byte, b"{");

        let mut receipt = client.gate.cleanup.confirmation();
        let mut shutdown = Box::pin(client.shutdown());
        assert!(futures_util::poll!(shutdown.as_mut()).is_pending());
        drop(shutdown);

        let result = tokio::time::timeout(Duration::from_secs(2), receipt.wait())
            .await
            .unwrap();
        assert_eq!(result, Err(ProbeError::ReclaimUnconfirmed));
        assert!(client.gate.out_tx.is_closed());
        assert_err_code(pending.await.unwrap(), ProbeError::ReclaimUnconfirmed);
        assert_err_code(events.next().await, ProbeError::ReclaimUnconfirmed);
        let mut partial = Vec::new();
        tokio::time::timeout(Duration::from_secs(2), peer.read_to_end(&mut partial))
            .await
            .unwrap()
            .unwrap();
        assert!(
            !partial.contains(&b'\n'),
            "aborted write must leave the peer at EOF before a full frame"
        );
    }

    #[tokio::test]
    async fn response_shape_is_validated_before_delivery() {
        let (io, mut peer) = duplex(1 << 16);
        let (client, _events) = connect(io, 7);

        // 合法 {id, result:null}：成功交付 Null。
        let f = spawn_request(
            &client,
            RpcRequest::initialize(7, RequestId::Int(1), "p", "0"),
        )
        .await;
        tokio::task::yield_now().await;
        peer_read_frame(&mut peer).await;
        peer_write_frame(&mut peer, &json!({"id": 1, "result": null})).await;
        let res = tokio::time::timeout(Duration::from_secs(2), f)
            .await
            .expect("join")
            .expect("join")
            .expect("null result");
        assert_eq!(res, Value::Null);

        // 合法 error envelope：rpc_error，且连接保持可用。
        let f2 = spawn_request(
            &client,
            RpcRequest::thread_memory_read(7, RequestId::Int(2), "t-1"),
        )
        .await;
        tokio::task::yield_now().await;
        peer_read_frame(&mut peer).await;
        peer_write_frame(
            &mut peer,
            &json!({"id": 2, "error": {"code": -32603, "message": "boom"}}),
        )
        .await;
        assert_err_code(
            tokio::time::timeout(Duration::from_secs(2), f2)
                .await
                .expect("join")
                .expect("join"),
            ProbeError::RpcError,
        );
        let f3 = spawn_request(
            &client,
            RpcRequest::initialize(7, RequestId::Int(3), "p", "0"),
        )
        .await;
        tokio::task::yield_now().await;
        peer_read_frame(&mut peer).await;
        peer_write_frame(&mut peer, &json!({"id": 3, "result": {"ok": true}})).await;
        let res3 = tokio::time::timeout(Duration::from_secs(2), f3)
            .await
            .expect("join")
            .expect("join")
            .expect("result");
        assert_eq!(res3["ok"], true, "connection must survive an rpc_error");

        // 既无 result 也无 error：malformed_frame 终结连接，绝不交付 Ok(Null)。
        let f4 = spawn_request(
            &client,
            RpcRequest::initialize(7, RequestId::Int(4), "p", "0"),
        )
        .await;
        tokio::task::yield_now().await;
        peer_read_frame(&mut peer).await;
        peer_write_frame(&mut peer, &json!({"id": 4})).await;
        assert_err_code(
            tokio::time::timeout(Duration::from_secs(2), f4)
                .await
                .expect("join")
                .expect("join"),
            ProbeError::MalformedFrame,
        );
        assert_err_code(
            client
                .request(RpcRequest::initialize(7, RequestId::Int(5), "p", "0"))
                .await,
            ProbeError::MalformedFrame,
        );
        client.shutdown().await.expect_err("failed connection");
        drop(peer);
    }

    #[tokio::test]
    async fn canceled_requests_release_pending_slots_and_tombstone_ids() {
        let (io, mut peer) = duplex(1 << 20);
        let (client, mut events) = connect(io, 7);

        // 连续取消 40 个请求（远超 PENDING_MAX=32）：RAII guard 必须立刻摘除 pending，
        // 绝不能累积触发 PendingFull，同时每个 id 保留永久墓碑。
        for i in 1..=40i64 {
            let canceled = tokio::time::timeout(
                Duration::from_millis(5),
                client.request(RpcRequest::thread_memory_read(7, RequestId::Int(i), "t-1")),
            )
            .await;
            assert!(canceled.is_err(), "request {i} should cancel on timeout");
            let wire = peer_read_frame(&mut peer).await;
            assert_eq!(wire["id"], i);
            assert_eq!(
                client.inner.lock().unwrap().pending.len(),
                0,
                "canceled request {i} must immediately release pending slot"
            );
        }
        assert!(!client.inner.lock().unwrap().closed);

        // 复用已取消的 id：必须返回 DuplicateRequestId 且零 wire 字节。
        assert_eq!(
            client
                .request(RpcRequest::thread_memory_read(7, RequestId::Int(1), "t-1"))
                .await,
            Err(ProbeError::DuplicateRequestId)
        );
        assert_eq!(
            client
                .request(RpcRequest::thread_memory_read(7, RequestId::Int(40), "t-1"))
                .await,
            Err(ProbeError::DuplicateRequestId)
        );
        peer_assert_silent(&mut peer, Duration::from_millis(80)).await;

        // 对已取消 id 的迟到响应：静默丢弃、无事件发布，新 id 41 正常完成。
        peer_write_frame(&mut peer, &json!({"id": 1, "result": {"late": true}})).await;
        peer_write_frame(
            &mut peer,
            &json!({"id": 40, "error": {"code": -32601, "message": "late err"}}),
        )
        .await;
        let f_fresh = spawn_request(
            &client,
            RpcRequest::thread_memory_read(7, RequestId::Int(41), "t-1"),
        )
        .await;
        tokio::task::yield_now().await;
        let wire41 = peer_read_frame(&mut peer).await;
        assert_eq!(wire41["id"], 41);
        peer_write_frame(&mut peer, &json!({"id": 41, "result": {"fresh": true}})).await;
        let res41 = tokio::time::timeout(Duration::from_secs(2), f_fresh)
            .await
            .expect("join")
            .expect("join")
            .expect("fresh 41 result");
        assert_eq!(res41["fresh"], true);
        assert!(
            tokio::time::timeout(Duration::from_millis(80), events.next())
                .await
                .is_err(),
            "late responses for canceled ids must not publish events"
        );
        client.shutdown().await.expect("shutdown");
        drop(peer);
    }

    #[tokio::test(start_paused = true)]
    async fn request_id_reuse_is_rejected_after_completion_and_timeout() {
        let (io, mut peer) = duplex(1 << 16);
        let (client, _events) = connect(io, 7);

        // 1) 正常完成后的 id 不得复用（零 wire）。
        let f1 = spawn_request(
            &client,
            RpcRequest::initialize(7, RequestId::Int(1), "p", "0"),
        )
        .await;
        tokio::task::yield_now().await;
        let req1 = peer_read_frame(&mut peer).await;
        assert_eq!(req1["id"], 1);
        peer_write_frame(&mut peer, &json!({"id": 1, "result": {"ok": true}})).await;
        tokio::time::advance(Duration::from_millis(1)).await;
        let res1 = f1.await.expect("join").expect("id 1 ok");
        assert_eq!(res1["ok"], true);
        assert_eq!(
            client
                .request(RpcRequest::initialize(7, RequestId::Int(1), "p", "0"))
                .await,
            Err(ProbeError::DuplicateRequestId)
        );

        // 2) 超时后的 id 不得复用，且迟到响应静默丢弃。
        let f2 = spawn_request(
            &client,
            RpcRequest::initialize(7, RequestId::Int(2), "p", "0"),
        )
        .await;
        tokio::task::yield_now().await;
        let req2 = peer_read_frame(&mut peer).await;
        assert_eq!(req2["id"], 2);
        tokio::time::advance(Duration::from_secs(10)).await;
        tokio::task::yield_now().await;
        assert_err_code(f2.await.expect("join"), ProbeError::TimedOut);
        assert!(client.inner.lock().unwrap().pending.is_empty());
        assert_eq!(
            client
                .request(RpcRequest::initialize(7, RequestId::Int(2), "p", "0"))
                .await,
            Err(ProbeError::DuplicateRequestId)
        );
        peer_write_frame(&mut peer, &json!({"id": 2, "result": {"late": true}})).await;
        // Fresh id 3 仍正常工作，证明零复用帧写出且连接完好。
        let f3 = spawn_request(
            &client,
            RpcRequest::initialize(7, RequestId::Int(3), "p", "0"),
        )
        .await;
        tokio::task::yield_now().await;
        let req3 = peer_read_frame(&mut peer).await;
        assert_eq!(
            req3["id"], 3,
            "rejected duplicate ids must emit zero wire frames"
        );
        peer_write_frame(&mut peer, &json!({"id": 3, "result": {"ok": 3}})).await;
        tokio::time::advance(Duration::from_millis(1)).await;
        let res3 = f3.await.expect("join").expect("id 3 ok");
        assert_eq!(res3["ok"], 3);

        client.shutdown().await.expect("shutdown");
        drop(peer);
    }

    #[tokio::test]
    async fn request_id_tombstone_cap_fails_closed_with_pending_full() {
        let (io, mut peer) = duplex(1 << 16);
        let (client, mut events) = connect(io, 7);
        {
            let mut guard = client.inner.lock().unwrap();
            for i in 0..REQUEST_ID_TOMBSTONE_MAX as i64 {
                guard.seen_request_ids.insert(RequestId::Int(i));
            }
        }
        let res = client
            .request(RpcRequest::initialize(
                7,
                RequestId::Int(REQUEST_ID_TOMBSTONE_MAX as i64),
                "p",
                "0",
            ))
            .await;
        assert_err_code(res, ProbeError::PendingFull);
        wait_closed(&client).await;
        assert_eq!(
            client.inner.lock().unwrap().fail_code,
            Some(ProbeError::PendingFull)
        );
        assert_err_code(events.next().await, ProbeError::PendingFull);
        let mut wire_bytes = Vec::new();
        peer.read_to_end(&mut wire_bytes)
            .await
            .expect("peer eof after close");
        assert!(
            wire_bytes.is_empty(),
            "tombstone cap failure must emit zero wire bytes before closing"
        );
        drop(peer);
    }

    #[tokio::test]
    async fn malformed_error_envelope_closes_connection_with_malformed_frame() {
        for bad_error in [
            json!("not-an-object"),
            json!(null),
            json!([]),
            json!({"code": -32601}),
            json!({"message": "missing code"}),
            json!({"code": "-32601", "message": "string code"}),
            json!({"code": 1.5, "message": "float code"}),
            json!({"code": -32601, "message": 42}),
        ] {
            let (io, mut peer) = duplex(1 << 16);
            let (client, mut events) = connect(io, 7);
            let f = spawn_request(
                &client,
                RpcRequest::initialize(7, RequestId::Int(1), "p", "0"),
            )
            .await;
            tokio::task::yield_now().await;
            peer_read_frame(&mut peer).await;
            peer_write_frame(&mut peer, &json!({"id": 1, "error": bad_error})).await;
            assert_err_code(
                tokio::time::timeout(Duration::from_secs(2), f)
                    .await
                    .expect("join")
                    .expect("join"),
                ProbeError::MalformedFrame,
            );
            assert_err_code(events.next().await, ProbeError::MalformedFrame);
            wait_closed(&client).await;
            drop(peer);
        }
    }

    #[tokio::test]
    async fn request_detailed_classifies_rpc_errors_without_retaining_content() {
        let (io, mut peer) = duplex(1 << 16);
        let (client, _events) = connect(io, 7);

        let cases = [
            (
                1i64,
                json!({"code": -32601, "message": "Method not found"}),
                RpcErrorClass::MethodNotFound,
            ),
            (
                2,
                json!({"code": -32601, "message": "Method is not supported"}),
                RpcErrorClass::ExplicitUnsupported { code: -32601 },
            ),
            (
                3,
                json!({"code": -32602, "message": "model does not support compaction"}),
                RpcErrorClass::ExplicitUnsupported { code: -32602 },
            ),
            (
                4,
                json!({"code": -32001, "message": "rejected", "data": {"reason": "CAPABILITY_UNSUPPORTED"}}),
                RpcErrorClass::ExplicitUnsupported { code: -32001 },
            ),
            (
                5,
                json!({"code": -32002, "message": "Unsupported feature"}),
                RpcErrorClass::ExplicitUnsupported { code: -32002 },
            ),
            (
                6,
                json!({"code": -32603, "message": "Internal error: unsupported"}),
                RpcErrorClass::Other { code: -32603 },
            ),
            (
                7,
                json!({"code": -32700, "message": "Parse error: capability_unsupported"}),
                RpcErrorClass::Other { code: -32700 },
            ),
            (
                8,
                json!({"code": -32602, "message": "SECRET-DO-NOT-LEAK invalid params"}),
                RpcErrorClass::Other { code: -32602 },
            ),
        ];

        for (id, err_payload, expected_class) in cases {
            let c = client.clone();
            let req = RpcRequest::thread_compact_start(7, RequestId::Int(id), "t-1");
            let handle = tokio::spawn(async move { c.request_detailed(req).await });
            tokio::task::yield_now().await;
            let wire = peer_read_frame(&mut peer).await;
            assert_eq!(wire["id"], id);
            peer_write_frame(&mut peer, &json!({"id": id, "error": err_payload})).await;
            let err = tokio::time::timeout(Duration::from_secs(2), handle)
                .await
                .expect("join")
                .expect("join")
                .expect_err("rpc error expected");
            assert_eq!(err, DetailedRpcError::Rpc(expected_class));
            assert!(!format!("{err:?}").contains("SECRET-DO-NOT-LEAK"));
        }

        // `request()` 仍把任意 JSON-RPC 错误映射为 `ProbeError::RpcError` 且连接持续可用。
        let f_plain = spawn_request(
            &client,
            RpcRequest::thread_compact_start(7, RequestId::Int(9), "t-1"),
        )
        .await;
        tokio::task::yield_now().await;
        peer_read_frame(&mut peer).await;
        peer_write_frame(
            &mut peer,
            &json!({"id": 9, "error": {"code": -32601, "message": "Method not found"}}),
        )
        .await;
        assert_err_code(
            tokio::time::timeout(Duration::from_secs(2), f_plain)
                .await
                .expect("join")
                .expect("join"),
            ProbeError::RpcError,
        );
        client.shutdown().await.expect("shutdown");
        drop(peer);
    }
}

#[cfg(test)]
mod ignored_notification_tests {
    use serde_json::json;

    use super::connect;
    use super::ProbeError;
    use super::RpcEvent;
    use crate::codex_qualification::protocol::{RequestId, RpcRequest};
    use std::time::Duration;
    use tokio::io::{duplex, AsyncWriteExt};

    /// 与生产帧上限一致的单帧线帽（测试本地常量，不放宽生产上限）。
    const FRAME_CAP: usize = 1_048_576;

    async fn peer_write_frame(writer: &mut tokio::io::DuplexStream, value: &serde_json::Value) {
        let mut bytes = serde_json::to_vec(value).expect("frame serializes");
        assert!(bytes.len() <= FRAME_CAP);
        bytes.push(b'\n');
        writer.write_all(&bytes).await.expect("peer write");
    }

    fn valid_notification(environment_id: serde_json::Value) -> serde_json::Value {
        json!({
            "method": "remoteControl/status/changed",
            "params": {
                "installationId": "11111111-2222-3333-4444-555555555555",
                "serverName": "fixture-host",
                "status": "disabled",
                "environmentId": environment_id,
            },
        })
    }

    #[tokio::test]
    async fn remote_control_status_is_validated_then_ignored_without_publishing() {
        let (io, mut peer) = duplex(1 << 16);
        let (client, mut events) = connect(io, 7);
        // 两种合法形态（environmentId 缺省 / null / 字符串）都静默丢弃。
        for environment_id in [
            json!(null),
            json!("env-9"),
            json!("ignored-content-marker-42"),
        ] {
            peer_write_frame(&mut peer, &valid_notification(environment_id)).await;
        }
        // 通知被忽略：事件队列安静，连接仍然可用，后续 initialize 正常往返。
        assert!(
            tokio::time::timeout(Duration::from_millis(150), events.next())
                .await
                .is_err(),
            "ignored notification must not publish any event"
        );
        let f = {
            let client = client.clone();
            tokio::spawn(async move {
                client
                    .request(RpcRequest::initialize(7, RequestId::Int(1), "p", "0"))
                    .await
            })
        };
        tokio::task::yield_now().await;
        let wire = peer_read_frame(&mut peer).await;
        assert_eq!(wire["method"], "initialize");
        peer_write_frame(&mut peer, &json!({"id": 1, "result": {"ok": true}})).await;
        let result = tokio::time::timeout(Duration::from_secs(2), f)
            .await
            .expect("initialize completes")
            .expect("join")
            .expect("initialize result after ignored notification");
        assert_eq!(result["ok"], true);
        assert!(
            tokio::time::timeout(Duration::from_millis(150), events.next())
                .await
                .is_err(),
            "still no event published after the round trip"
        );
        client.shutdown().await.expect("shutdown");
        drop(peer);
    }

    async fn peer_read_frame(reader: &mut tokio::io::DuplexStream) -> serde_json::Value {
        let mut line = Vec::new();
        let mut byte = [0u8; 1];
        loop {
            tokio::io::AsyncReadExt::read_exact(reader, &mut byte)
                .await
                .expect("peer read byte");
            if byte[0] == b'\n' {
                break;
            }
            line.push(byte[0]);
            assert!(line.len() <= FRAME_CAP);
        }
        serde_json::from_slice(&line).expect("peer frame is json")
    }

    #[tokio::test]
    async fn remote_control_status_malformed_variants_kill_the_connection() {
        // required 缺字段 / 非字符串 / 枚举外 status / environmentId 类型错 /
        // params 非对象 / 缺 params：全部 malformed_frame 终结连接。
        let malformed_params = [
            json!({"serverName": "h", "status": "disabled"}),
            json!({"installationId": 7, "serverName": "h", "status": "disabled"}),
            json!({"installationId": "i", "serverName": "h", "status": "bogus"}),
            json!({"installationId": "i", "serverName": "h", "status": "disabled", "environmentId": 3}),
            json!([1, 2, 3]),
            json!("not-an-object"),
        ];
        for params in malformed_params {
            let (io, mut peer) = duplex(1 << 16);
            let (client, mut events) = connect(io, 7);
            let mut frame = json!({"method": "remoteControl/status/changed", "params": params});
            if params == json!("not-an-object") {
                frame = json!({"method": "remoteControl/status/changed"});
            }
            peer_write_frame(&mut peer, &frame).await;
            let f = {
                let client = client.clone();
                tokio::spawn(async move {
                    client
                        .request(RpcRequest::initialize(7, RequestId::Int(1), "p", "0"))
                        .await
                })
            };
            tokio::task::yield_now().await;
            assert!(
                matches!(
                    tokio::time::timeout(Duration::from_secs(2), f)
                        .await
                        .expect("join")
                        .expect("join"),
                    Err(ProbeError::MalformedFrame)
                ),
                "malformed remoteControl params must kill the connection: {frame}"
            );
            assert!(
                matches!(events.next().await, Err(ProbeError::MalformedFrame)),
                "events must report malformed_frame"
            );
            drop(peer);
        }
    }

    #[tokio::test]
    async fn other_notifications_stay_fail_closed() {
        let (io, mut peer) = duplex(1 << 16);
        let (client, mut events) = connect(io, 7);
        peer_write_frame(
            &mut peer,
            &json!({"method": "thread/name/updated", "params": {}}),
        )
        .await;
        let f = {
            let client = client.clone();
            tokio::spawn(async move {
                client
                    .request(RpcRequest::initialize(7, RequestId::Int(1), "p", "0"))
                    .await
            })
        };
        tokio::task::yield_now().await;
        assert!(
            matches!(
                tokio::time::timeout(Duration::from_secs(2), f)
                    .await
                    .expect("join")
                    .expect("join"),
                Err(ProbeError::UnknownMethod)
            ),
            "non-registered notifications remain fail-closed"
        );
        assert!(matches!(
            events.next().await,
            Err(ProbeError::UnknownMethod)
        ));
        drop(peer);
    }

    /// Task 5J：reasoning 流式通知（冻结 schema 的三个官方 method）合法
    /// 形状必须被校验后忽略，不杀会话、不发布内容事件；真实 reasoning
    /// item 证据仍来自 item/started/completed 的 type=reasoning。
    #[tokio::test]
    async fn reasoning_stream_notifications_are_schema_checked_and_ignored() {
        let cases = [
            (
                "item/reasoning/summaryPartAdded",
                json!({"threadId":"t-1","turnId":"u-1","itemId":"i-1","summaryIndex":0}),
            ),
            (
                "item/reasoning/summaryTextDelta",
                json!({"threadId":"t-1","turnId":"u-1","itemId":"i-1","summaryIndex":1,"delta":"SENTINEL-DELTA"}),
            ),
            (
                "item/reasoning/textDelta",
                json!({"threadId":"t-1","turnId":"u-1","itemId":"i-1","contentIndex":2,"delta":"SENTINEL-DELTA"}),
            ),
        ];
        for (method, params) in cases {
            let (io, mut peer) = duplex(1 << 16);
            let (client, mut events) = connect(io, 7);
            peer_write_frame(&mut peer, &json!({"method": method, "params": params})).await;
            // 紧随其后的合法内容事件必须到达：证明会话未被 reasoning 通知杀掉。
            peer_write_frame(
                &mut peer,
                &json!({
                    "method": "item/agentMessage/delta",
                    "params": {"threadId":"t-1","turnId":"u-1","itemId":"i-1","delta":"ok"}
                }),
            )
            .await;
            match tokio::time::timeout(Duration::from_secs(2), events.next())
                .await
                .expect("event")
                .expect("event")
            {
                RpcEvent::AgentMessageDelta { delta, .. } => assert_eq!(delta.0, "ok"),
                other => panic!("{method} must be ignored, got {other:?}"),
            }
            assert!(
                tokio::time::timeout(Duration::from_millis(100), events.next())
                    .await
                    .is_err(),
                "{method} must not publish a content event"
            );
            client.shutdown().await.expect("shutdown");
            drop(peer);
        }
    }

    /// Task 5J：三个 reasoning 流通知的非法形状（缺字段 / 错误类型 /
    /// 错误 index）仍按 malformed_frame 终结连接；其它未知通知仍
    /// unknown_method（既有 `other_notifications_stay_fail_closed` 覆盖）。
    #[tokio::test]
    async fn reasoning_stream_notifications_reject_bad_shapes() {
        let cases = [
            (
                "item/reasoning/summaryPartAdded",
                json!({"turnId":"u","itemId":"i","summaryIndex":0}),
            ),
            (
                "item/reasoning/summaryPartAdded",
                json!({"threadId":"t","itemId":"i","summaryIndex":0}),
            ),
            (
                "item/reasoning/summaryPartAdded",
                json!({"threadId":"t","turnId":"u","summaryIndex":0}),
            ),
            (
                "item/reasoning/summaryPartAdded",
                json!({"threadId":"t","turnId":"u","itemId":"i"}),
            ),
            (
                "item/reasoning/summaryPartAdded",
                json!({"threadId":"t","turnId":"u","itemId":"i","summaryIndex":"0"}),
            ),
            (
                "item/reasoning/summaryPartAdded",
                json!({"threadId":"t","turnId":"u","itemId":"i","summaryIndex":0.5}),
            ),
            (
                "item/reasoning/summaryTextDelta",
                json!({"threadId":"t","turnId":"u","itemId":"i","summaryIndex":0}),
            ),
            (
                "item/reasoning/summaryTextDelta",
                json!({"threadId":"t","turnId":"u","itemId":"i","summaryIndex":0,"delta":9}),
            ),
            (
                "item/reasoning/textDelta",
                json!({"threadId":"t","turnId":"u","itemId":"i","summaryIndex":0,"delta":"x"}),
            ),
            (
                "item/reasoning/textDelta",
                json!({"threadId":9,"turnId":"u","itemId":"i","contentIndex":0,"delta":"x"}),
            ),
        ];
        for (method, params) in cases {
            let (io, mut peer) = duplex(1 << 16);
            let (client, mut events) = connect(io, 7);
            peer_write_frame(&mut peer, &json!({"method": method, "params": params})).await;
            let f = {
                let client = client.clone();
                tokio::spawn(async move {
                    client
                        .request(RpcRequest::initialize(7, RequestId::Int(1), "p", "0"))
                        .await
                })
            };
            tokio::task::yield_now().await;
            assert!(
                matches!(
                    tokio::time::timeout(Duration::from_secs(2), f)
                        .await
                        .expect("join")
                        .expect("join"),
                    Err(ProbeError::MalformedFrame)
                ),
                "{method} malformed params must kill the connection: {params}"
            );
            assert!(matches!(
                events.next().await,
                Err(ProbeError::MalformedFrame)
            ));
            drop(peer);
        }
    }

    fn valid_thread_frame() -> serde_json::Value {
        json!({
            "cliVersion": "0.169.0",
            "createdAt": 1,
            "cwd": "/tmp/p0-work",
            "ephemeral": true,
            "id": "thread-1",
            "modelProvider": "p0_fixture",
            "preview": "Synthetic question",
            "projectId": null,
            "sessionId": "session-1",
            "source": "appServer",
            "status": {"type": "idle"},
            "turns": [],
            "updatedAt": 2
        })
    }

    #[tokio::test]
    async fn closed_real_link_notifications_are_validated_and_project_identity() {
        let (io, mut peer) = duplex(1 << 16);
        let (_client, mut events) = connect(io, 7);

        peer_write_frame(
            &mut peer,
            &json!({"method": "thread/started", "params": {"thread": valid_thread_frame()}}),
        )
        .await;
        match tokio::time::timeout(Duration::from_secs(2), events.next())
            .await
            .expect("thread/started event")
            .expect("event")
        {
            RpcEvent::ThreadStarted { thread_id } => assert_eq!(thread_id, "thread-1"),
            other => panic!("expected ThreadStarted, got {other:?}"),
        }

        peer_write_frame(
            &mut peer,
            &json!({"method": "thread/status/changed", "params": {"threadId": "thread-1", "status": {"type": "active", "activeFlags": []}}}),
        )
        .await;
        match tokio::time::timeout(Duration::from_secs(2), events.next())
            .await
            .expect("thread/status/changed event")
            .expect("event")
        {
            RpcEvent::ThreadStatusChanged { thread_id, status } => {
                assert_eq!(thread_id, "thread-1");
                assert_eq!(status, "active");
            }
            other => panic!("expected ThreadStatusChanged, got {other:?}"),
        }

        peer_write_frame(
            &mut peer,
            &json!({"method": "turn/started", "params": {"threadId": "thread-1", "turn": {"id": "turn-1", "items": [], "status": "inProgress"}}}),
        )
        .await;
        match tokio::time::timeout(Duration::from_secs(2), events.next())
            .await
            .expect("turn/started event")
            .expect("event")
        {
            RpcEvent::TurnStarted { thread_id, turn_id } => {
                assert_eq!(thread_id, "thread-1");
                assert_eq!(turn_id, "turn-1");
            }
            other => panic!("expected TurnStarted, got {other:?}"),
        }

        peer_write_frame(
            &mut peer,
            &json!({"method": "item/started", "params": {"item": {"id": "item-1", "type": "agentMessage"}, "startedAtMs": 3, "threadId": "thread-1", "turnId": "turn-1"}}),
        )
        .await;
        match tokio::time::timeout(Duration::from_secs(2), events.next())
            .await
            .expect("item/started event")
            .expect("event")
        {
            RpcEvent::ItemStarted { item } => {
                assert_eq!(item.item_id, "item-1");
                assert_eq!(item.item_type, "agentMessage");
            }
            other => panic!("expected ItemStarted, got {other:?}"),
        }

        peer_write_frame(
            &mut peer,
            &json!({"method": "item/agentMessage/delta", "params": {"delta": "Synthetic answer", "itemId": "item-1", "threadId": "thread-1", "turnId": "turn-1"}}),
        )
        .await;
        match tokio::time::timeout(Duration::from_secs(2), events.next())
            .await
            .expect("delta event")
            .expect("event")
        {
            RpcEvent::AgentMessageDelta {
                thread_id,
                turn_id,
                item_id,
                delta,
            } => {
                assert_eq!(thread_id, "thread-1");
                assert_eq!(turn_id, "turn-1");
                assert_eq!(item_id, "item-1");
                assert_eq!(delta.0, "Synthetic answer");
                let debug = format!("{delta:?}");
                assert!(
                    !debug.contains("Synthetic answer"),
                    "delta text must never enter Debug: {debug}"
                );
            }
            other => panic!("expected AgentMessageDelta, got {other:?}"),
        }

        peer_write_frame(
            &mut peer,
            &json!({"method": "item/completed", "params": {"completedAtMs": 4, "item": {"id": "item-1", "type": "agentMessage"}, "threadId": "thread-1", "turnId": "turn-1"}}),
        )
        .await;
        match tokio::time::timeout(Duration::from_secs(2), events.next())
            .await
            .expect("item/completed event")
            .expect("event")
        {
            RpcEvent::ItemCompleted { item } => assert_eq!(item.item_id, "item-1"),
            other => panic!("expected ItemCompleted, got {other:?}"),
        }

        // turn/completed 同样投影 turn 身份与完成状态。
        peer_write_frame(
            &mut peer,
            &json!({"method": "turn/completed", "params": {"threadId": "thread-1", "turn": {"id": "turn-1", "items": [], "status": "completed"}}}),
        )
        .await;
        match tokio::time::timeout(Duration::from_secs(2), events.next())
            .await
            .expect("turn/completed event")
            .expect("event")
        {
            RpcEvent::TurnCompleted {
                thread_id,
                turn_id,
                status,
                error_kind,
            } => {
                assert_eq!(thread_id, "thread-1");
                assert_eq!(turn_id, "turn-1");
                assert_eq!(status, "completed");
                assert_eq!(error_kind, super::super::protocol::TurnErrorKind::Absent);
            }
            other => panic!("expected TurnCompleted, got {other:?}"),
        }
        drop(peer);
    }

    #[tokio::test]
    async fn malformed_closed_notifications_kill_the_connection() {
        for frame in [
            // thread/started：缺 required thread 字段。
            json!({"method": "thread/started", "params": {"thread": {"id": "t"}}}),
            // thread/status/changed：未知 status type。
            json!({"method": "thread/status/changed", "params": {"threadId": "t", "status": {"type": "paused"}}}),
            // turn/started：未知 turn status。
            json!({"method": "turn/started", "params": {"threadId": "t", "turn": {"id": "u", "items": [], "status": "paused"}}}),
            // item/started：未知 item type + 缺 startedAtMs。
            json!({"method": "item/started", "params": {"item": {"id": "i", "type": "mystery"}, "threadId": "t", "turnId": "u"}}),
            // item/completed：completedAtMs 类型错。
            json!({"method": "item/completed", "params": {"completedAtMs": "now", "item": {"id": "i", "type": "agentMessage"}, "threadId": "t", "turnId": "u"}}),
            // item/agentMessage/delta：缺 delta。
            json!({"method": "item/agentMessage/delta", "params": {"itemId": "i", "threadId": "t", "turnId": "u"}}),
            // turn/completed：turn 缺 items。
            json!({"method": "turn/completed", "params": {"threadId": "t", "turn": {"id": "u", "status": "completed"}}}),
        ] {
            let (io, mut peer) = duplex(1 << 16);
            let (client, mut events) = connect(io, 7);
            peer_write_frame(&mut peer, &frame).await;
            let f = {
                let client = client.clone();
                tokio::spawn(async move {
                    client
                        .request(RpcRequest::initialize(7, RequestId::Int(1), "p", "0"))
                        .await
                })
            };
            tokio::task::yield_now().await;
            assert!(
                matches!(
                    tokio::time::timeout(Duration::from_secs(2), f)
                        .await
                        .expect("join")
                        .expect("join"),
                    Err(ProbeError::MalformedFrame)
                ),
                "malformed closed notification must kill the connection: {frame}"
            );
            assert!(matches!(
                events.next().await,
                Err(ProbeError::MalformedFrame)
            ));
            drop(peer);
        }
    }

    #[tokio::test]
    async fn warning_is_validated_then_ignored_without_publishing() {
        let (io, mut peer) = duplex(1 << 16);
        let (client, mut events) = connect(io, 7);
        peer_write_frame(
            &mut peer,
            &json!({"method": "warning", "params": {"message": "Model metadata missing", "threadId": null}}),
        )
        .await;
        // 合法 warning：连接保持，事件队列不发布。
        assert!(
            tokio::time::timeout(Duration::from_millis(100), events.next())
                .await
                .is_err(),
            "validated warning must not publish an event"
        );
        // 畸形 warning（缺 required message）：按 malformed_frame 终结连接。
        peer_write_frame(
            &mut peer,
            &json!({"method": "warning", "params": {"threadId": "t-1"}}),
        )
        .await;
        assert!(matches!(
            events.next().await,
            Err(ProbeError::MalformedFrame)
        ));
        client.shutdown().await.expect_err("failed connection");
        drop(peer);
    }

    #[tokio::test]
    async fn thread_settings_updated_is_validated_then_ignored_without_publishing() {
        let (io, mut peer) = duplex(1 << 16);
        let (client, mut events) = connect(io, 7);
        peer_write_frame(
            &mut peer,
            &json!({
                "method": "thread/settings/updated",
                "params": {
                    "threadId": "t-1",
                    "threadSettings": {
                        "approvalPolicy": "never",
                        "approvalsReviewer": "user",
                        "collaborationMode": {"mode": "default", "settings": {"model": "gpt-5"}},
                        "cwd": "/tmp",
                        "model": "gpt-5",
                        "modelProvider": "openai",
                        "sandboxPolicy": {"type": "dangerFullAccess"}
                    }
                }
            }),
        )
        .await;
        // 合法通知：连接保持，事件队列不发布。
        assert!(
            tokio::time::timeout(Duration::from_millis(100), events.next())
                .await
                .is_err(),
            "validated thread/settings/updated must not publish an event"
        );
        // 畸形（缺 required threadSettings）：按 malformed_frame 终结连接，
        // 证明前一条合法通知没有杀死会话。
        peer_write_frame(
            &mut peer,
            &json!({"method": "thread/settings/updated", "params": {"threadId": "t-1"}}),
        )
        .await;
        assert!(matches!(
            events.next().await,
            Err(ProbeError::MalformedFrame)
        ));
        client.shutdown().await.expect_err("failed connection");
        drop(peer);
    }

    #[tokio::test]
    async fn config_warning_error_and_shell_notifications_stay_fail_closed() {
        for method in ["configWarning", "turn/diff/updated"] {
            let (io, mut peer) = duplex(1 << 16);
            let (client, mut events) = connect(io, 7);
            peer_write_frame(&mut peer, &json!({"method": method, "params": {}})).await;
            let f = {
                let client = client.clone();
                tokio::spawn(async move {
                    client
                        .request(RpcRequest::initialize(7, RequestId::Int(1), "p", "0"))
                        .await
                })
            };
            tokio::task::yield_now().await;
            assert!(
                matches!(
                    tokio::time::timeout(Duration::from_secs(2), f)
                        .await
                        .expect("join")
                        .expect("join"),
                    Err(ProbeError::UnknownMethod)
                ),
                "non-closed notification {method} must stay fail-closed"
            );
            assert!(matches!(
                events.next().await,
                Err(ProbeError::UnknownMethod)
            ));
            drop(peer);
        }
    }

    #[tokio::test]
    async fn turn_error_notification_projects_identity_and_retry_flag_only() {
        let (io, mut peer) = duplex(1 << 16);
        let (_client, mut events) = connect(io, 7);
        peer_write_frame(
            &mut peer,
            &json!({
                "method": "error",
                "params": {
                    "error": {"message": "redacted", "codexErrorInfo": null,
                              "additionalDetails": null, "misalignment": null},
                    "willRetry": true, "threadId": "t-1", "turnId": "u-1"
                }
            }),
        )
        .await;
        let event = tokio::time::timeout(Duration::from_secs(2), events.next())
            .await
            .expect("turn error event")
            .expect("valid turn error");
        match event {
            RpcEvent::TurnError {
                thread_id,
                turn_id,
                will_retry,
                error_kind,
            } => assert_eq!(
                (thread_id.as_str(), turn_id.as_str(), will_retry, error_kind),
                (
                    "t-1",
                    "u-1",
                    true,
                    super::super::protocol::TurnErrorKind::Absent
                )
            ),
            other => panic!("unexpected event {other:?}"),
        }
        // 带结构化 codexErrorInfo 的 error 与 turn/completed 同样投影零内容错误类别。
        peer_write_frame(
            &mut peer,
            &json!({
                "method": "error",
                "params": {
                    "error": {
                        "message": "SECRET-CONNECT-ERR",
                        "codexErrorInfo": {"httpConnectionFailed": {"httpStatusCode": null}}
                    },
                    "willRetry": true,
                    "threadId": "t-1",
                    "turnId": "u-1"
                }
            }),
        )
        .await;
        match tokio::time::timeout(Duration::from_secs(2), events.next())
            .await
            .expect("structured turn error event")
            .expect("valid structured turn error")
        {
            RpcEvent::TurnError {
                will_retry,
                error_kind,
                ..
            } => {
                assert!(will_retry);
                assert_eq!(
                    error_kind,
                    super::super::protocol::TurnErrorKind::TransportConnectNoHttp
                );
            }
            other => panic!("unexpected event {other:?}"),
        }
        peer_write_frame(
            &mut peer,
            &json!({
                "method": "turn/completed",
                "params": {
                    "threadId": "t-1",
                    "turn": {
                        "id": "u-1",
                        "items": [],
                        "status": "failed",
                        "error": {
                            "message": "SECRET-LOCAL-ERR",
                            "codexErrorInfo": "modelNotFound"
                        }
                    }
                }
            }),
        )
        .await;
        match tokio::time::timeout(Duration::from_secs(2), events.next())
            .await
            .expect("structured turn completed event")
            .expect("valid structured turn completed")
        {
            RpcEvent::TurnCompleted {
                status, error_kind, ..
            } => {
                assert_eq!(status, "failed");
                assert_eq!(
                    error_kind,
                    super::super::protocol::TurnErrorKind::LocalOrConfig
                );
            }
            other => panic!("unexpected event {other:?}"),
        }
        // 畸形（缺 willRetry）：按 malformed_frame 终结连接。
        peer_write_frame(
            &mut peer,
            &json!({
                "method": "error",
                "params": {"error": {"message": "x"}, "threadId": "t-1", "turnId": "u-1"}
            }),
        )
        .await;
        assert!(matches!(
            events.next().await,
            Err(ProbeError::MalformedFrame)
        ));
        drop(peer);
    }

    #[tokio::test]
    async fn token_usage_notification_projects_bounded_counts_only() {
        let (io, mut peer) = duplex(1 << 16);
        let (_client, mut events) = connect(io, 7);
        peer_write_frame(
            &mut peer,
            &json!({
                "method": "thread/tokenUsage/updated",
                "params": {
                    "threadId": "t-1", "turnId": "u-1",
                    "tokenUsage": {
                        "total": {"inputTokens": 5, "outputTokens": 2},
                        "last": {"inputTokens": 3, "outputTokens": 1}
                    }
                }
            }),
        )
        .await;
        let event = tokio::time::timeout(Duration::from_secs(2), events.next())
            .await
            .expect("token usage event")
            .expect("valid token usage");
        match event {
            RpcEvent::TokenUsage {
                thread_id,
                turn_id,
                input_tokens,
                output_tokens,
            } => assert_eq!(
                (
                    thread_id.as_str(),
                    turn_id.as_str(),
                    input_tokens,
                    output_tokens
                ),
                ("t-1", "u-1", 3, 1)
            ),
            other => panic!("unexpected event {other:?}"),
        }
        // 畸形（缺 last）：按 malformed_frame 终结连接。
        peer_write_frame(
            &mut peer,
            &json!({
                "method": "thread/tokenUsage/updated",
                "params": {"threadId": "t-1", "turnId": "u-1", "tokenUsage": {"total": {}}}
            }),
        )
        .await;
        assert!(matches!(
            events.next().await,
            Err(ProbeError::MalformedFrame)
        ));
        drop(peer);
    }

    /// I-1 漂移 tripwire：锁定 Rust `transport.rs` 的 `ServerNotification` 分派闭集
    /// 与冻结 `tests/fixtures/codex-app-server/v0.169.0/protocol-map.json` 逐项同步。
    /// 任一侧单边增删通知（或忘记更新 `protocol-map.json`）都会在此立即失败。
    #[tokio::test]
    async fn pinned_protocol_map_matches_transport_server_notification_allowlist() {
        use std::collections::BTreeSet;
        use std::path::PathBuf;

        use super::super::protocol::{
            ALLOWED_IGNORED_SERVER_NOTIFICATIONS, ALLOWED_PROJECTED_SERVER_NOTIFICATIONS,
        };

        let map_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures/codex-app-server/v0.169.0/protocol-map.json");
        let raw = std::fs::read_to_string(&map_path).expect("read pinned protocol-map.json");
        let doc: serde_json::Value =
            serde_json::from_str(&raw).expect("parse pinned protocol-map.json");
        let rows = doc["server_notifications"]
            .as_array()
            .expect("server_notifications array");

        let mut map_projected = BTreeSet::new();
        let mut map_ignored = BTreeSet::new();
        let mut map_denied = Vec::new();
        for row in rows {
            let method = row["method"].as_str().expect("method string");
            let allowed = row["allowed"].as_bool().expect("allowed bool");
            let reason = row["reason_code"].as_str().expect("reason_code string");
            if allowed {
                if reason == "p0_allowed" {
                    assert!(
                        map_projected.insert(method.to_string()),
                        "duplicate projected {method}"
                    );
                } else {
                    assert!(
                        reason.starts_with("ignored_"),
                        "unexpected allowed reason_code {reason} for {method}"
                    );
                    assert!(
                        map_ignored.insert(method.to_string()),
                        "duplicate ignored {method}"
                    );
                }
            } else {
                map_denied.push(method.to_string());
            }
        }

        let rust_projected: BTreeSet<String> = ALLOWED_PROJECTED_SERVER_NOTIFICATIONS
            .iter()
            .map(|m| (*m).to_string())
            .collect();
        let rust_ignored: BTreeSet<String> = ALLOWED_IGNORED_SERVER_NOTIFICATIONS
            .iter()
            .map(|m| (*m).to_string())
            .collect();
        assert_eq!(
            map_projected, rust_projected,
            "projected ServerNotification set drifted between protocol-map.json and Rust"
        );
        assert_eq!(
            map_ignored, rust_ignored,
            "ignored ServerNotification set drifted between protocol-map.json and Rust"
        );

        // 逐条实测 transport 分派：每条 allowed 通知传入畸形 params 必须进入自身验形
        // 返回 MalformedFrame（绝不误判 UnknownMethod）。
        for method in map_projected.iter().chain(map_ignored.iter()) {
            let (io, mut peer) = duplex(1 << 14);
            let (_client, mut events) = connect(io, 1);
            peer_write_frame(&mut peer, &json!({ "method": method, "params": null })).await;
            let err = tokio::time::timeout(Duration::from_secs(2), events.next())
                .await
                .expect("dispatch result")
                .expect_err("null params must fail validation");
            assert!(
                matches!(err, ProbeError::MalformedFrame),
                "allowed notification {method} must route to its schema validator (MalformedFrame), got {err:?}"
            );
            drop(peer);
        }

        // 每条 denied 通知在 transport 中必须保持 fail-closed（UnknownMethod）。
        assert!(
            !map_denied.is_empty(),
            "pinned protocol-map must contain denied notifications"
        );
        for method in &map_denied {
            let (io, mut peer) = duplex(1 << 14);
            let (_client, mut events) = connect(io, 1);
            peer_write_frame(&mut peer, &json!({ "method": method, "params": {} })).await;
            let err = tokio::time::timeout(Duration::from_secs(2), events.next())
                .await
                .expect("dispatch result")
                .expect_err("denied notification must fail");
            assert!(
                matches!(err, ProbeError::UnknownMethod),
                "denied notification {method} must be rejected as UnknownMethod, got {err:?}"
            );
            drop(peer);
        }
    }
}
