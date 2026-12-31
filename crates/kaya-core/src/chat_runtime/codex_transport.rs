//! 生产级 Codex App Server 0.169.0 有界 NDJSON stdio 传输层。
//!
//! 帧编码严格遵循 Codex App Server 0.169.0 stdio framing：换行分隔 JSON
//! （NDJSON，`'\n'` 结尾、无长度前缀、无 `jsonrpc` 字段）。
//! 全路径硬上限：
//! - 单行帧上限 1 MiB（`MAX_FRAME_BYTES = 1_048_576`），读侧定长 8 KiB chunk
//!   增量扫描，绝不使用无界 `read_line`/`read_until`；唯一例外是携带图片的出站
//!   `turn/start`（`MAX_IMAGE_TURN_START_FRAME_BYTES = 32 MiB`，独占单一大帧槽位、15s 写超时），
//!   入站帧与 `respond_tool_call` 永远 1 MiB；
//! - pending 请求上限 32，出站队列上限 32 条 / 4 MiB，事件队列上限 128 条 / 4 MiB；
//! - 写侧整帧 write + flush 总上限 5s，超时以 `TimedOut` 终止连接；
//! - 入站 `item/tool/call` 追踪槽上限 64（满槽优先淘汰已回包墓碑，全在途 fail-closed）；
//! - `CodexRpcEvents::next()` 关闭后返回一次终态 `Err(RuntimeError)`，后续永久 pending（fused）；
//! - 被拒入站 `ServerRequest` 立即向 sidecar 回传 JSON-RPC error 并投影 `RequestDenied`，
//!   不占用 `tool_calls` 槽位。

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use parking_lot::{Mutex, RwLock};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;

use crate::chat_runtime::codex_protocol::{
    classify_server_request_with_mode, rpc_error_to_wire, rpc_result_to_wire,
    rpc_unsupported_method_to_wire, validate_account_rate_limits_updated,
    validate_agent_message_delta, validate_deprecation_notice, validate_item_completed_with_mode,
    validate_item_started_with_mode, validate_native_output_delta,
    validate_reasoning_summary_part_added, validate_reasoning_summary_text_delta,
    validate_reasoning_text_delta, validate_remote_control_status, validate_thread_goal_cleared,
    validate_thread_read_state_changed, validate_thread_settings_updated, validate_thread_started,
    validate_thread_status_changed, validate_token_usage, validate_turn_completed,
    validate_turn_error, validate_turn_started, validate_warning, ClientMethod,
    CodexOutputDeltaKind, CodexRpcEvent, RequestId, RpcNotification, RpcRequest, RpcResponse,
    ServerRequestClass, ACCOUNT_RATE_LIMITS_UPDATED_METHOD, AGENT_MESSAGE_DELTA_METHOD,
    COMMAND_EXECUTION_OUTPUT_DELTA_METHOD, DEPRECATION_NOTICE_METHOD,
    FILE_CHANGE_OUTPUT_DELTA_METHOD, ITEM_COMPLETED_METHOD, ITEM_STARTED_METHOD, PLAN_DELTA_METHOD,
    REASONING_SUMMARY_PART_ADDED_METHOD, REASONING_SUMMARY_TEXT_DELTA_METHOD,
    REASONING_TEXT_DELTA_METHOD, REMOTE_CONTROL_STATUS_METHOD, THREAD_GOAL_CLEARED_METHOD,
    THREAD_READ_STATE_CHANGED_METHOD, THREAD_SETTINGS_UPDATED_METHOD, THREAD_STARTED_METHOD,
    THREAD_STATUS_CHANGED_METHOD, TOKEN_USAGE_METHOD, TURN_COMPLETED_METHOD, TURN_ERROR_METHOD,
    TURN_STARTED_METHOD, WARNING_METHOD,
};
use crate::chat_runtime::RuntimeError;

/// 单行 JSON payload 硬上限（1 MiB）：全部入站帧与除带图 `turn/start` 外的全部出站帧。
pub const MAX_FRAME_BYTES: usize = 1_048_576;
/// 携带图片输入的出站 `turn/start` 单帧上限（32 MiB）；壳层预检须与本常量同源。
/// 入站帧、`respond_tool_call` 与其余出站 RPC 仍严格执行 `MAX_FRAME_BYTES`。
pub const MAX_IMAGE_TURN_START_FRAME_BYTES: usize = 32 * 1024 * 1024;
/// 写侧整帧 write+flush 总超时上限。
const WRITE_TOTAL_TIMEOUT: Duration = Duration::from_secs(5);
/// 超过 `MAX_FRAME_BYTES` 的带图 `turn/start` 大帧 write+flush 总超时上限。
const LARGE_WRITE_TOTAL_TIMEOUT: Duration = Duration::from_secs(15);
/// 读侧定长增量块大小（8 KiB）。
const READ_CHUNK_BYTES: usize = 8192;
/// 在途 client request 上限。
const PENDING_MAX: usize = 32;
/// 单连接 epoch 内已签发非连续 `RequestId` 墓碑上限：防取消/超时后复用 ID 误收迟到响应，同时保持有界内存。
const REQUEST_ID_TOMBSTONE_MAX: usize = 4096;
/// 出站帧队列条数与字节上限。
const OUT_QUEUE_MAX: usize = 32;
const OUT_QUEUE_BYTES: usize = 4 * 1024 * 1024;
/// 入站事件队列条数与字节上限。
const EVENT_QUEUE_MAX: usize = 128;
const EVENT_QUEUE_BYTES: usize = 4 * 1024 * 1024;
/// `item/tool/call` 单次应答追踪槽上限（含已回包墓碑）。
const TOOL_CALL_TRACK_MAX: usize = 64;

#[derive(Clone, Debug, PartialEq, Eq)]
enum ReplySlot {
    ToolCall(RequestId),
    ServerRequest(RequestId),
}

struct OutEnvelope {
    bytes: Vec<u8>,
    len: usize,
    /// 带图 `turn/start` 大帧：不计入常规 4 MiB 出站字节预算，而是独占唯一大帧槽位。
    large: bool,
    /// 对应已入队待写出的入站请求应答槽位；仅在 `write_frame` 成功后才转为可淘汰的 `Responded`。
    reply_slot: Option<ReplySlot>,
}

/// 出站 client request 的单帧上限：仅携带图片输入的 `turn/start` 放宽到
/// `MAX_IMAGE_TURN_START_FRAME_BYTES`，其余方法一律 `MAX_FRAME_BYTES`。
fn outbound_request_frame_limit(request: &RpcRequest) -> usize {
    if request.method != ClientMethod::TurnStart {
        return MAX_FRAME_BYTES;
    }
    let has_image = request
        .params
        .get("input")
        .and_then(Value::as_array)
        .is_some_and(|items| {
            items
                .iter()
                .any(|item| item.get("type").and_then(Value::as_str) == Some("image"))
        });
    if has_image {
        MAX_IMAGE_TURN_START_FRAME_BYTES
    } else {
        MAX_FRAME_BYTES
    }
}

struct EventEnvelope {
    event: CodexRpcEvent,
    wire_bytes: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ToolCallSlot {
    Awaiting,
    /// 应答已入出站队列但尚未完成 `write_frame`，仍属在途，禁止淘汰。
    Queued,
    /// 应答已完成 `write_frame` 写出，满槽时允许淘汰。
    Responded,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CloseReason {
    CleanShutdown,
    Failed(RuntimeError),
}

struct PendingEntry {
    token: u64,
    tx: oneshot::Sender<Result<RpcReply, RuntimeError>>,
}

// 相同的 ProtocolError 也可能来自损坏的传输，只有对端明确拒绝才能撤销提交。
enum RpcReply {
    Result(Value),
    Rejected,
}

struct Inner {
    epoch: u64,
    closed: bool,
    close_reason: Option<CloseReason>,
    close_tx: watch::Sender<Option<CloseReason>>,
    next_pending_token: u64,
    pending: HashMap<RequestId, PendingEntry>,
    contiguous_int_floor: i64,
    above_floor_int_ids: BTreeSet<i64>,
    non_positive_int_ids: HashSet<i64>,
    seen_str_ids: HashSet<String>,
    tool_calls: HashMap<RequestId, ToolCallSlot>,
    server_requests: HashMap<RequestId, ToolCallSlot>,
}

fn register_inbound_slot(
    target: &mut HashMap<RequestId, ToolCallSlot>,
    other: &HashMap<RequestId, ToolCallSlot>,
    id: &RequestId,
) -> Result<(), RuntimeError> {
    if target.contains_key(id) || other.contains_key(id) {
        return Err(RuntimeError::ProtocolError);
    }
    if target.len() >= TOOL_CALL_TRACK_MAX {
        let evict = target
            .iter()
            .find_map(|(k, v)| matches!(v, ToolCallSlot::Responded).then(|| k.clone()));
        match evict {
            Some(key) => {
                target.remove(&key);
            }
            None => return Err(RuntimeError::ProtocolError),
        }
    }
    target.insert(id.clone(), ToolCallSlot::Awaiting);
    Ok(())
}

/// 在途 client request 的 RAII 守卫：无论因入队失败、超时还是 Future 被取消丢弃，
/// 都只按唯一 `token` 精准摘除自身槽位，绝不误删后续复用的同名 `RequestId`。
struct PendingRequestGuard {
    inner: Arc<Mutex<Inner>>,
    id: RequestId,
    token: u64,
    active: bool,
}

impl PendingRequestGuard {
    fn new(inner: Arc<Mutex<Inner>>, id: RequestId, token: u64) -> Self {
        Self {
            inner,
            id,
            token,
            active: true,
        }
    }

    fn defuse(&mut self) {
        self.active = false;
    }
}

impl Drop for PendingRequestGuard {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        let mut guard = self.inner.lock();
        if let Some(entry) = guard.pending.get(&self.id) {
            if entry.token == self.token {
                guard.pending.remove(&self.id);
            }
        }
    }
}

impl Inner {
    fn close(&mut self, reason: CloseReason) -> CloseReason {
        self.closed = true;
        if let Some(existing) = self.close_reason {
            return existing;
        }
        self.close_reason = Some(reason);
        self.close_tx.send_replace(Some(reason));
        reason
    }

    fn terminal_error(&self) -> RuntimeError {
        match self.close_reason {
            Some(CloseReason::Failed(code)) => code,
            Some(CloseReason::CleanShutdown) | None => RuntimeError::TransportClosed,
        }
    }

    fn has_seen_request_id(&self, id: &RequestId) -> bool {
        match id {
            RequestId::Int(n) if *n > 0 => {
                *n <= self.contiguous_int_floor || self.above_floor_int_ids.contains(n)
            }
            RequestId::Int(n) => self.non_positive_int_ids.contains(n),
            RequestId::Str(s) => self.seen_str_ids.contains(s),
        }
    }

    fn tombstone_count(&self) -> usize {
        self.above_floor_int_ids.len() + self.non_positive_int_ids.len() + self.seen_str_ids.len()
    }

    fn record_request_id(&mut self, id: &RequestId) {
        match id {
            RequestId::Int(n) if *n > 0 => {
                if *n > self.contiguous_int_floor {
                    self.above_floor_int_ids.insert(*n);
                    while self
                        .contiguous_int_floor
                        .checked_add(1)
                        .is_some_and(|next| self.above_floor_int_ids.remove(&next))
                    {
                        self.contiguous_int_floor += 1;
                    }
                }
            }
            RequestId::Int(n) => {
                self.non_positive_int_ids.insert(*n);
            }
            RequestId::Str(s) => {
                self.seen_str_ids.insert(s.clone());
            }
        }
    }
}

struct ClientGate {
    out_tx: mpsc::Sender<OutEnvelope>,
    out_bytes: Arc<AtomicUsize>,
    /// 唯一带图大帧槽位：同一时刻至多 1 条 >1 MiB 出站帧在队列/写出中。
    out_large_busy: Arc<AtomicBool>,
    term_tx: watch::Sender<bool>,
    handle: Mutex<Option<JoinHandle<()>>>,
}

/// 生产级 Codex JSON-RPC 客户端句柄。
///
/// 所有 clone 共享同一个 `ClientGate`，仅最后一个句柄 drop 时触发后台停机信号。
#[derive(Clone)]
pub struct CodexRpcClient {
    inner: Arc<Mutex<Inner>>,
    gate: Arc<ClientGate>,
    allowed_wire_tools: Arc<RwLock<HashSet<String>>>,
    emit_reasoning_deltas: Arc<AtomicBool>,
    native_protocol: Arc<AtomicBool>,
}

/// 生产级 Codex JSON-RPC 事件流句柄。
pub struct CodexRpcEvents {
    rx: mpsc::Receiver<EventEnvelope>,
    event_bytes: Arc<AtomicUsize>,
    inner: Arc<Mutex<Inner>>,
    /// 关闭后仅返回一次终态错误，后续 `next()` 永久 pending（fused），防止调用方空转。
    fused: bool,
}

/// 建立一条有界 NDJSON stdio 连接，绑定 `epoch`、动态工具白名单与 reasoning 增量开关。
pub fn connect_stdio<S>(
    io: S,
    epoch: u64,
    allowed_wire_tools: Arc<RwLock<HashSet<String>>>,
    emit_reasoning_deltas: Arc<AtomicBool>,
) -> (CodexRpcClient, CodexRpcEvents)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (reader, writer) = tokio::io::split(io);
    let inner = Arc::new(Mutex::new(Inner {
        epoch,
        closed: false,
        close_reason: None,
        close_tx: watch::channel(None).0,
        next_pending_token: 0,
        pending: HashMap::new(),
        contiguous_int_floor: 0,
        above_floor_int_ids: BTreeSet::new(),
        non_positive_int_ids: HashSet::new(),
        seen_str_ids: HashSet::new(),
        tool_calls: HashMap::new(),
        server_requests: HashMap::new(),
    }));
    let (out_tx, out_rx) = mpsc::channel(OUT_QUEUE_MAX);
    let (evt_tx, evt_rx) = mpsc::channel(EVENT_QUEUE_MAX);
    let out_bytes = Arc::new(AtomicUsize::new(0));
    let out_large_busy = Arc::new(AtomicBool::new(false));
    let event_bytes = Arc::new(AtomicUsize::new(0));
    let (term_tx, term_rx) = watch::channel(false);
    let native_protocol = Arc::new(AtomicBool::new(false));

    let task_inner = inner.clone();
    let task_out_bytes = out_bytes.clone();
    let task_out_large_busy = out_large_busy.clone();
    let task_event_bytes = event_bytes.clone();
    let task_allowed = allowed_wire_tools.clone();
    let task_reasoning = emit_reasoning_deltas.clone();
    let task_native = native_protocol.clone();

    let handle = tokio::spawn(async move {
        connection_task(
            reader,
            writer,
            out_rx,
            evt_tx,
            term_rx,
            task_inner,
            task_out_bytes,
            task_out_large_busy,
            task_event_bytes,
            task_allowed,
            task_reasoning,
            task_native,
        )
        .await;
    });

    (
        CodexRpcClient {
            inner: inner.clone(),
            gate: Arc::new(ClientGate {
                out_tx,
                out_bytes,
                out_large_busy,
                term_tx,
                handle: Mutex::new(Some(handle)),
            }),
            allowed_wire_tools,
            emit_reasoning_deltas,
            native_protocol,
        },
        CodexRpcEvents {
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
    out_large_busy: Arc<AtomicBool>,
    event_bytes: Arc<AtomicUsize>,
    allowed_wire_tools: Arc<RwLock<HashSet<String>>>,
    emit_reasoning_deltas: Arc<AtomicBool>,
    native_protocol: Arc<AtomicBool>,
) where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut frame_reader = FrameReader::new();
    let reason = loop {
        if *term_rx.borrow() {
            break CloseReason::CleanShutdown;
        }
        tokio::select! {
            _ = term_rx.changed() => break CloseReason::CleanShutdown,
            env = out_rx.recv() => {
                match env {
                    None => break CloseReason::CleanShutdown,
                    Some(env) => {
                        let limit = if env.large {
                            MAX_IMAGE_TURN_START_FRAME_BYTES
                        } else {
                            MAX_FRAME_BYTES
                        };
                        let res = write_frame(&mut writer, &env.bytes, limit).await;
                        if env.large {
                            out_large_busy.store(false, Ordering::Release);
                        } else {
                            out_bytes.fetch_sub(env.len, Ordering::SeqCst);
                        }
                        if let Err(code) = res {
                            break CloseReason::Failed(code);
                        }
                        if let Some(slot) = env.reply_slot {
                            let mut guard = inner.lock();
                            match slot {
                                ReplySlot::ToolCall(id) => {
                                    if matches!(guard.tool_calls.get(&id), Some(ToolCallSlot::Queued)) {
                                        guard.tool_calls.insert(id, ToolCallSlot::Responded);
                                    }
                                }
                                ReplySlot::ServerRequest(id) => {
                                    if matches!(
                                        guard.server_requests.get(&id),
                                        Some(ToolCallSlot::Queued)
                                    ) {
                                        guard.server_requests.insert(id, ToolCallSlot::Responded);
                                    }
                                }
                            }
                        }
                    }
                }
            }
            frame = frame_reader.next_frame(&mut reader) => {
                match frame {
                    Err(code) => break CloseReason::Failed(code),
                    Ok((value, frame_len)) => {
                        if let Err(code) = dispatch(
                            value,
                            frame_len,
                            &mut writer,
                            &inner,
                            &evt_tx,
                            &event_bytes,
                            &allowed_wire_tools,
                            &emit_reasoning_deltas,
                            &native_protocol,
                        )
                        .await
                        {
                            break CloseReason::Failed(code);
                        }
                    }
                }
            }
        }
    };

    let mut guard = inner.lock();
    guard.close(reason);
    let terminal = guard.terminal_error();
    for (_, entry) in guard.pending.drain() {
        let _ = entry.tx.send(Err(terminal));
    }
    guard.tool_calls.clear();
    guard.server_requests.clear();
}

/// 有界 NDJSON 帧读侧：定长 8 KiB chunk 增量读入、按 `'\n'` 切帧，全程执行 1 MiB 上限。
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
    ) -> Result<(Value, usize), RuntimeError> {
        loop {
            if let Some(nl) = self.pending.iter().position(|&b| b == b'\n') {
                if nl > MAX_FRAME_BYTES {
                    return Err(RuntimeError::ProtocolError);
                }
                if nl == 0 {
                    self.pending.drain(..1);
                    continue;
                }
                let line: Vec<u8> = self.pending.drain(..nl).collect();
                self.pending.drain(..1);
                let value =
                    serde_json::from_slice(&line).map_err(|_| RuntimeError::ProtocolError)?;
                return Ok((value, line.len()));
            }
            if self.pending.len() > MAX_FRAME_BYTES {
                return Err(RuntimeError::ProtocolError);
            }
            let mut chunk = [0u8; READ_CHUNK_BYTES];
            let n = reader
                .read(&mut chunk)
                .await
                .map_err(|_| RuntimeError::TransportClosed)?;
            if n == 0 {
                return if self.pending.is_empty() {
                    Err(RuntimeError::TransportClosed)
                } else {
                    Err(RuntimeError::ProtocolError)
                };
            }
            self.pending.extend_from_slice(&chunk[..n]);
        }
    }
}

/// 出站 NDJSON framing：JSON payload + `'\n'` 单次写出并在总超时内完成 flush。
///
/// `max_bytes` 由调用方按帧类别给定（常规 `MAX_FRAME_BYTES`，带图 `turn/start`
/// 为 `MAX_IMAGE_TURN_START_FRAME_BYTES`）；超过 `MAX_FRAME_BYTES` 的大帧使用放宽的 15s 总超时。
async fn write_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    bytes: &[u8],
    max_bytes: usize,
) -> Result<(), RuntimeError> {
    if bytes.len() > max_bytes {
        return Err(RuntimeError::ProtocolError);
    }
    let timeout = if bytes.len() > MAX_FRAME_BYTES {
        LARGE_WRITE_TOTAL_TIMEOUT
    } else {
        WRITE_TOTAL_TIMEOUT
    };
    let mut frame = Vec::with_capacity(bytes.len() + 1);
    frame.extend_from_slice(bytes);
    frame.push(b'\n');
    let res = tokio::time::timeout(timeout, async {
        writer.write_all(&frame).await?;
        writer.flush().await
    })
    .await;
    match res {
        Ok(Ok(())) => Ok(()),
        Ok(Err(_io)) => Err(RuntimeError::TransportClosed),
        Err(_elapsed) => Err(RuntimeError::TimedOut),
    }
}

async fn push_event(
    evt_tx: &mpsc::Sender<EventEnvelope>,
    event_bytes: &AtomicUsize,
    event: CodexRpcEvent,
    wire_bytes: usize,
) -> Result<(), RuntimeError> {
    if evt_tx.is_closed() {
        return Ok(());
    }
    let mut cur = event_bytes.load(Ordering::Acquire);
    loop {
        if cur.saturating_add(wire_bytes) > EVENT_QUEUE_BYTES {
            return Err(RuntimeError::ProtocolError);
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
        Err(mpsc::error::TrySendError::Full(_)) => {
            event_bytes.fetch_sub(wire_bytes, Ordering::SeqCst);
            Err(RuntimeError::ProtocolError)
        }
        Err(mpsc::error::TrySendError::Closed(_)) => {
            event_bytes.fetch_sub(wire_bytes, Ordering::SeqCst);
            Ok(())
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn dispatch<W: AsyncWrite + Unpin>(
    value: Value,
    frame_len: usize,
    writer: &mut W,
    inner: &Arc<Mutex<Inner>>,
    evt_tx: &mpsc::Sender<EventEnvelope>,
    event_bytes: &AtomicUsize,
    allowed_wire_tools: &Arc<RwLock<HashSet<String>>>,
    emit_reasoning_deltas: &Arc<AtomicBool>,
    native_protocol: &Arc<AtomicBool>,
) -> Result<(), RuntimeError> {
    let obj = value.as_object().ok_or(RuntimeError::ProtocolError)?;

    if obj.contains_key("method") {
        let method = obj
            .get("method")
            .and_then(Value::as_str)
            .ok_or(RuntimeError::ProtocolError)?;
        let native_mode = native_protocol.load(Ordering::Acquire);

        if obj.contains_key("id") {
            // 入站 ServerRequest
            let id = RequestId::from_wire(obj.get("id").ok_or(RuntimeError::ProtocolError)?)?;
            {
                let guard = inner.lock();
                if guard.tool_calls.contains_key(&id) || guard.server_requests.contains_key(&id) {
                    return Err(RuntimeError::ProtocolError);
                }
            }
            let params = obj.get("params").unwrap_or(&Value::Null);
            let class = {
                let allowed = allowed_wire_tools.read();
                classify_server_request_with_mode(method, params, &allowed, native_mode)?
            };
            match class {
                ServerRequestClass::Denied(code) => {
                    // 立即向 sidecar 回传 JSON-RPC error 防止对端挂死，且不登记追踪槽位。
                    let err_wire = rpc_error_to_wire(&id, code);
                    let err_bytes =
                        serde_json::to_vec(&err_wire).map_err(|_| RuntimeError::ProtocolError)?;
                    write_frame(writer, &err_bytes, MAX_FRAME_BYTES).await?;
                    push_event(
                        evt_tx,
                        event_bytes,
                        CodexRpcEvent::RequestDenied { code },
                        frame_len,
                    )
                    .await
                }
                ServerRequestClass::UnsupportedMethod => {
                    let err_wire = rpc_unsupported_method_to_wire(&id);
                    let err_bytes =
                        serde_json::to_vec(&err_wire).map_err(|_| RuntimeError::ProtocolError)?;
                    write_frame(writer, &err_bytes, MAX_FRAME_BYTES).await
                }
                ServerRequestClass::ToolCall(mut call) => {
                    call.id = id;
                    {
                        let mut guard = inner.lock();
                        let Inner {
                            tool_calls,
                            server_requests,
                            ..
                        } = &mut *guard;
                        register_inbound_slot(tool_calls, server_requests, &call.id)?;
                    }
                    push_event(
                        evt_tx,
                        event_bytes,
                        CodexRpcEvent::ToolCall(call),
                        frame_len,
                    )
                    .await
                }
                ServerRequestClass::NativeInteraction(mut req) => {
                    req.id = id;
                    {
                        let mut guard = inner.lock();
                        let Inner {
                            tool_calls,
                            server_requests,
                            ..
                        } = &mut *guard;
                        register_inbound_slot(server_requests, tool_calls, &req.id)?;
                    }
                    push_event(
                        evt_tx,
                        event_bytes,
                        CodexRpcEvent::NativeInteractionRequest(req),
                        frame_len,
                    )
                    .await
                }
            }
        } else {
            // 入站 ServerNotification：严格模式仅放行冻结 19 条，原生模式前向兼容未知通知并消费原生输出增量。
            let req_params = || obj.get("params").ok_or(RuntimeError::ProtocolError);
            let event = match method {
                THREAD_STARTED_METHOD => {
                    let identity = validate_thread_started(req_params()?)?;
                    CodexRpcEvent::ThreadStarted {
                        thread_id: identity.thread_id,
                    }
                }
                THREAD_STATUS_CHANGED_METHOD => {
                    let (thread_id, status) = validate_thread_status_changed(req_params()?)?;
                    CodexRpcEvent::ThreadStatusChanged { thread_id, status }
                }
                TURN_STARTED_METHOD => {
                    let identity = validate_turn_started(req_params()?)?;
                    CodexRpcEvent::TurnStarted {
                        thread_id: identity.thread_id,
                        turn_id: identity.turn_id,
                    }
                }
                ITEM_STARTED_METHOD => {
                    let (item, agent_text, native) =
                        validate_item_started_with_mode(req_params()?, native_mode)?;
                    match native {
                        Some(native) => CodexRpcEvent::NativeItemStarted { item, native },
                        None => CodexRpcEvent::ItemStarted { item, agent_text },
                    }
                }
                ITEM_COMPLETED_METHOD => {
                    let (item, agent_text, native) =
                        validate_item_completed_with_mode(req_params()?, native_mode)?;
                    match native {
                        Some(native) => CodexRpcEvent::NativeItemCompleted { item, native },
                        None => CodexRpcEvent::ItemCompleted { item, agent_text },
                    }
                }
                AGENT_MESSAGE_DELTA_METHOD => {
                    let (identity, item_id, delta) = validate_agent_message_delta(req_params()?)?;
                    CodexRpcEvent::AgentMessageDelta {
                        thread_id: identity.thread_id,
                        turn_id: identity.turn_id,
                        item_id,
                        delta,
                    }
                }
                COMMAND_EXECUTION_OUTPUT_DELTA_METHOD
                | FILE_CHANGE_OUTPUT_DELTA_METHOD
                | PLAN_DELTA_METHOD
                    if native_mode =>
                {
                    let kind = match method {
                        COMMAND_EXECUTION_OUTPUT_DELTA_METHOD => {
                            CodexOutputDeltaKind::CommandExecution
                        }
                        FILE_CHANGE_OUTPUT_DELTA_METHOD => CodexOutputDeltaKind::FileChange,
                        _ => CodexOutputDeltaKind::Plan,
                    };
                    let (identity, item_id, delta) = validate_native_output_delta(req_params()?)?;
                    CodexRpcEvent::NativeOutputDelta {
                        thread_id: identity.thread_id,
                        turn_id: identity.turn_id,
                        item_id,
                        kind,
                        delta,
                    }
                }
                TURN_COMPLETED_METHOD => {
                    let (identity, status, error_code) = validate_turn_completed(req_params()?)?;
                    CodexRpcEvent::TurnCompleted {
                        thread_id: identity.thread_id,
                        turn_id: identity.turn_id,
                        status,
                        error_code,
                    }
                }
                TURN_ERROR_METHOD => {
                    let (thread_id, turn_id, will_retry, error_code) =
                        validate_turn_error(req_params()?)?;
                    CodexRpcEvent::TurnError {
                        thread_id,
                        turn_id,
                        will_retry,
                        error_code,
                    }
                }
                TOKEN_USAGE_METHOD => {
                    let (thread_id, turn_id, input_tokens, output_tokens) =
                        validate_token_usage(req_params()?)?;
                    CodexRpcEvent::TokenUsage {
                        thread_id,
                        turn_id,
                        input_tokens,
                        output_tokens,
                    }
                }
                REASONING_SUMMARY_TEXT_DELTA_METHOD => {
                    // 始终严格验形，仅在开启开关时向上投影 ReasoningDelta。
                    let (identity, item_id, delta) =
                        validate_reasoning_summary_text_delta(req_params()?)?;
                    if !emit_reasoning_deltas.load(Ordering::Acquire) {
                        return Ok(());
                    }
                    CodexRpcEvent::ReasoningDelta {
                        thread_id: identity.thread_id,
                        turn_id: identity.turn_id,
                        item_id,
                        delta,
                    }
                }
                REASONING_TEXT_DELTA_METHOD => {
                    // 始终严格验形，仅在开启开关时向上投影 ReasoningDelta。
                    let (identity, item_id, delta) = validate_reasoning_text_delta(req_params()?)?;
                    if !emit_reasoning_deltas.load(Ordering::Acquire) {
                        return Ok(());
                    }
                    CodexRpcEvent::ReasoningDelta {
                        thread_id: identity.thread_id,
                        turn_id: identity.turn_id,
                        item_id,
                        delta,
                    }
                }
                REASONING_SUMMARY_PART_ADDED_METHOD => {
                    return validate_reasoning_summary_part_added(req_params()?);
                }
                REMOTE_CONTROL_STATUS_METHOD => {
                    return validate_remote_control_status(req_params()?);
                }
                WARNING_METHOD => {
                    return validate_warning(req_params()?);
                }
                ACCOUNT_RATE_LIMITS_UPDATED_METHOD => {
                    return validate_account_rate_limits_updated(req_params()?);
                }
                THREAD_READ_STATE_CHANGED_METHOD => {
                    return validate_thread_read_state_changed(req_params()?);
                }
                THREAD_GOAL_CLEARED_METHOD => {
                    return validate_thread_goal_cleared(req_params()?);
                }
                DEPRECATION_NOTICE_METHOD => {
                    return validate_deprecation_notice(req_params()?);
                }
                THREAD_SETTINGS_UPDATED_METHOD => {
                    return validate_thread_settings_updated(req_params()?);
                }
                _ if native_mode => return Ok(()),
                _ => return Err(RuntimeError::ProtocolError),
            };
            push_event(evt_tx, event_bytes, event, frame_len).await
        }
    } else if obj.contains_key("id") {
        // 入站 JSON-RPC response / error envelope
        let id = RequestId::from_wire(obj.get("id").ok_or(RuntimeError::ProtocolError)?)?;
        let has_result = obj.contains_key("result");
        let has_error = obj.contains_key("error");
        if has_result == has_error {
            return Err(RuntimeError::ProtocolError);
        }
        // 损坏的回包不能当成对端明确拒绝，按断连收口并保留发送状态。
        if obj
            .get("error")
            .is_some_and(|error| !error["code"].is_i64() || !error["message"].is_string())
        {
            return Err(RuntimeError::ProtocolError);
        }
        let entry = inner.lock().pending.remove(&id);
        if let Some(entry) = entry {
            let outcome = if has_error {
                // 不回显、不存储原始错误正文。
                RpcReply::Rejected
            } else {
                RpcReply::Result(obj.get("result").cloned().unwrap_or(Value::Null))
            };
            let _ = entry.tx.send(Ok(outcome));
        }
        Ok(())
    } else {
        Err(RuntimeError::ProtocolError)
    }
}

impl CodexRpcClient {
    pub(super) fn subscribe_close(&self) -> watch::Receiver<Option<CloseReason>> {
        self.inner.lock().close_tx.subscribe()
    }

    pub(super) fn is_closed(&self) -> bool {
        self.inner.lock().closed
    }

    /// 返回当前连接绑定的 epoch。
    pub fn epoch(&self) -> u64 {
        self.inner.lock().epoch
    }

    /// 发送闭集 client request 并按方法截止时间等待响应。
    ///
    /// 单帧上限按方法区分：带图 `turn/start` 为 `MAX_IMAGE_TURN_START_FRAME_BYTES`，其余 `MAX_FRAME_BYTES`。
    pub async fn request(&self, request: RpcRequest) -> Result<Value, RuntimeError> {
        let mut ignored = false;
        self.request_tracked(request, &mut ignored).await
    }

    /// 只有入队成功且未获明确拒绝时，取消、超时或断连才可能留下对端已执行的请求。
    pub(super) async fn request_tracked(
        &self,
        request: RpcRequest,
        may_have_started: &mut bool,
    ) -> Result<Value, RuntimeError> {
        *may_have_started = false;
        let bytes =
            serde_json::to_vec(&request.to_wire()).map_err(|_| RuntimeError::ProtocolError)?;
        if bytes.len() > outbound_request_frame_limit(&request) {
            return Err(RuntimeError::ProtocolError);
        }
        let (tx, rx) = oneshot::channel();
        let token = {
            let mut guard = self.inner.lock();
            if guard.closed {
                return Err(guard.terminal_error());
            }
            if request.epoch != guard.epoch {
                return Err(RuntimeError::ProtocolError);
            }
            if guard.pending.contains_key(&request.id) || guard.has_seen_request_id(&request.id) {
                return Err(RuntimeError::ProtocolError);
            }
            if guard.pending.len() >= PENDING_MAX
                || guard.tombstone_count() >= REQUEST_ID_TOMBSTONE_MAX
            {
                drop(guard);
                self.fail(RuntimeError::ProtocolError);
                return Err(RuntimeError::ProtocolError);
            }
            guard.next_pending_token = guard.next_pending_token.wrapping_add(1);
            let token = guard.next_pending_token;
            guard.record_request_id(&request.id);
            guard
                .pending
                .insert(request.id.clone(), PendingEntry { token, tx });
            token
        };
        let mut pending_guard =
            PendingRequestGuard::new(self.inner.clone(), request.id.clone(), token);
        self.enqueue_out(bytes, None)?;
        *may_have_started = true;
        match tokio::time::timeout(request.method.deadline(), rx).await {
            Ok(res) => {
                pending_guard.defuse();
                match res.map_err(|_| self.inner.lock().terminal_error())?? {
                    RpcReply::Result(value) => Ok(value),
                    RpcReply::Rejected => {
                        *may_have_started = false;
                        Err(RuntimeError::ProtocolError)
                    }
                }
            }
            Err(_elapsed) => Err(RuntimeError::TimedOut),
        }
    }

    /// 发送闭集 client notification（`initialized`），校验 epoch 与帧上限。
    pub async fn notify(&self, notification: RpcNotification) -> Result<(), RuntimeError> {
        let bytes =
            serde_json::to_vec(&notification.to_wire()).map_err(|_| RuntimeError::ProtocolError)?;
        if bytes.len() > MAX_FRAME_BYTES {
            return Err(RuntimeError::ProtocolError);
        }
        {
            let guard = self.inner.lock();
            if guard.closed {
                return Err(guard.terminal_error());
            }
            if notification.epoch != guard.epoch {
                return Err(RuntimeError::ProtocolError);
            }
        }
        self.enqueue_out(bytes, None)
    }

    /// 发送当前 epoch 的 `initialized` 握手确认通知。
    pub async fn notify_initialized(&self) -> Result<(), RuntimeError> {
        self.notify(RpcNotification::initialized(self.epoch()))
            .await
    }

    /// 对当前 epoch 的待应答 `item/tool/call` 发送单次原子应答。
    ///
    /// 未知 ID、重复应答或旧 epoch 一律 fail-closed 且零 wire；并发同 ID 调用至多一次成功。
    pub async fn respond_tool_call(&self, response: RpcResponse) -> Result<(), RuntimeError> {
        self.enqueue_tool_call_response(response)
    }

    pub(crate) fn enqueue_tool_call_response(
        &self,
        response: RpcResponse,
    ) -> Result<(), RuntimeError> {
        let bytes =
            serde_json::to_vec(&response.to_wire()).map_err(|_| RuntimeError::ProtocolError)?;
        if bytes.len() > MAX_FRAME_BYTES {
            return Err(RuntimeError::ProtocolError);
        }
        {
            let mut guard = self.inner.lock();
            if guard.closed {
                return Err(guard.terminal_error());
            }
            if response.epoch != guard.epoch {
                return Err(RuntimeError::ProtocolError);
            }
            match guard.tool_calls.get(&response.request_id) {
                Some(ToolCallSlot::Awaiting) => {}
                Some(ToolCallSlot::Queued | ToolCallSlot::Responded) | None => {
                    return Err(RuntimeError::ProtocolError);
                }
            }
            // 先在临界区内原子翻转槽位为 Queued（待写出完成再转 Responded），杜绝并发双发与提前淘汰。
            guard
                .tool_calls
                .insert(response.request_id.clone(), ToolCallSlot::Queued);
        }
        self.enqueue_out(bytes, Some(ReplySlot::ToolCall(response.request_id)))
    }

    /// 对当前 epoch 的待应答原生交互 `ServerRequest` 发送单次原子应答（与 `tool_calls` 槽位物理隔离）。
    pub async fn respond_server_request(
        &self,
        epoch: u64,
        request_id: RequestId,
        result: Value,
    ) -> Result<(), RuntimeError> {
        let bytes = serde_json::to_vec(&rpc_result_to_wire(&request_id, result))
            .map_err(|_| RuntimeError::ProtocolError)?;
        if bytes.len() > MAX_FRAME_BYTES {
            return Err(RuntimeError::ProtocolError);
        }
        {
            let mut guard = self.inner.lock();
            if guard.closed {
                return Err(guard.terminal_error());
            }
            if epoch != guard.epoch {
                return Err(RuntimeError::ProtocolError);
            }
            match guard.server_requests.get(&request_id) {
                Some(ToolCallSlot::Awaiting) => {}
                Some(ToolCallSlot::Queued | ToolCallSlot::Responded) | None => {
                    return Err(RuntimeError::ProtocolError);
                }
            }
            guard
                .server_requests
                .insert(request_id.clone(), ToolCallSlot::Queued);
        }
        self.enqueue_out(bytes, Some(ReplySlot::ServerRequest(request_id)))
    }

    /// 动态开关原生前向兼容协议模式（默认 `false`，保持冻结 19 条严格语义）。
    pub fn set_native_protocol(&self, enabled: bool) {
        self.native_protocol.store(enabled, Ordering::Release);
    }

    /// 动态替换当前回合允许放行的 wire 工具名闭集（无需重启 sidecar）。
    pub fn set_allowed_wire_tools(&self, tools: HashSet<String>) {
        *self.allowed_wire_tools.write() = tools;
    }

    /// 动态开关 `item/reasoning/*Delta` 向 `CodexRpcEvent::ReasoningDelta` 的投影。
    pub fn set_emit_reasoning_deltas(&self, enabled: bool) {
        self.emit_reasoning_deltas.store(enabled, Ordering::Release);
    }

    /// 优雅停机：通知后台任务、join 到完成并清空 pending；若连接此前已异常失败则如实返回该错误。
    pub async fn shutdown(&self) -> Result<(), RuntimeError> {
        let _ = self.gate.term_tx.send(true);
        let handle = self.gate.handle.lock().take();
        if let Some(handle) = handle {
            let _ = handle.await;
        }
        let mut guard = self.inner.lock();
        let reason = guard.close(CloseReason::CleanShutdown);
        let terminal = guard.terminal_error();
        for (_, entry) in guard.pending.drain() {
            let _ = entry.tx.send(Err(terminal));
        }
        guard.tool_calls.clear();
        guard.server_requests.clear();
        drop(guard);
        match reason {
            CloseReason::CleanShutdown => Ok(()),
            CloseReason::Failed(code) => Err(code),
        }
    }

    fn fail(&self, code: RuntimeError) {
        {
            let mut guard = self.inner.lock();
            if guard.closed {
                return;
            }
            guard.close(CloseReason::Failed(code));
        }
        let _ = self.gate.term_tx.send(true);
    }

    fn enqueue_out(
        &self,
        bytes: Vec<u8>,
        reply_slot: Option<ReplySlot>,
    ) -> Result<(), RuntimeError> {
        let len = bytes.len();
        if len > MAX_FRAME_BYTES {
            return self.enqueue_large_out(bytes);
        }
        let mut cur = self.gate.out_bytes.load(Ordering::Acquire);
        loop {
            if cur.saturating_add(len) > OUT_QUEUE_BYTES {
                self.fail(RuntimeError::ProtocolError);
                return Err(RuntimeError::ProtocolError);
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
        match self.gate.out_tx.try_send(OutEnvelope {
            bytes,
            len,
            large: false,
            reply_slot,
        }) {
            Ok(()) => Ok(()),
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.gate.out_bytes.fetch_sub(len, Ordering::SeqCst);
                self.fail(RuntimeError::ProtocolError);
                Err(RuntimeError::ProtocolError)
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                self.gate.out_bytes.fetch_sub(len, Ordering::SeqCst);
                Err(self.inner.lock().terminal_error())
            }
        }
    }

    /// 带图 `turn/start` 大帧入队：仅由 `request()` 在方法级上限校验通过后到达。
    /// 独占唯一大帧槽位（不占常规 4 MiB 出站预算，内存上界 = 4 MiB + 32 MiB）；
    /// 槽位被占时本次请求 fail-closed，但不终结健康连接。
    fn enqueue_large_out(&self, bytes: Vec<u8>) -> Result<(), RuntimeError> {
        let len = bytes.len();
        if len > MAX_IMAGE_TURN_START_FRAME_BYTES {
            return Err(RuntimeError::ProtocolError);
        }
        if self
            .gate
            .out_large_busy
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(RuntimeError::ProtocolError);
        }
        match self.gate.out_tx.try_send(OutEnvelope {
            bytes,
            len,
            large: true,
            reply_slot: None,
        }) {
            Ok(()) => Ok(()),
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.gate.out_large_busy.store(false, Ordering::Release);
                self.fail(RuntimeError::ProtocolError);
                Err(RuntimeError::ProtocolError)
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                self.gate.out_large_busy.store(false, Ordering::Release);
                Err(self.inner.lock().terminal_error())
            }
        }
    }
}

impl Drop for CodexRpcClient {
    fn drop(&mut self) {
        if Arc::strong_count(&self.gate) == 1 {
            let _ = self.gate.term_tx.send(true);
        }
    }
}

impl CodexRpcEvents {
    /// 读取下一条事件；连接关闭后按 release/acquire 顺序排空所有已缓冲尾部事件，
    /// 仅返回一次终态错误，后续永久 pending（fused）。
    pub async fn next(&mut self) -> Result<CodexRpcEvent, RuntimeError> {
        if self.fused {
            return std::future::pending::<Result<CodexRpcEvent, RuntimeError>>().await;
        }
        let closed_code = {
            let guard = self.inner.lock();
            guard.closed.then(|| guard.terminal_error())
        };
        if let Some(code) = closed_code {
            // 先观察 closed == true 再调用 try_recv()，借助互斥锁 release/acquire 顺序
            // 保证后台任务置 closed 前入队的全部尾部事件均可见，绝不因 TOCTOU 丢帧。
            if let Ok(env) = self.rx.try_recv() {
                self.event_bytes.fetch_sub(env.wire_bytes, Ordering::SeqCst);
                return Ok(env.event);
            }
            self.fused = true;
            return Err(code);
        }
        match self.rx.recv().await {
            Some(env) => {
                self.event_bytes.fetch_sub(env.wire_bytes, Ordering::SeqCst);
                Ok(env.event)
            }
            None => {
                let code = self.inner.lock().terminal_error();
                self.fused = true;
                Err(code)
            }
        }
    }
}

#[cfg(test)]
#[path = "codex_transport_native_test.rs"]
mod native_test;

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::Duration;

    use serde_json::json;
    use tokio::io::{duplex, AsyncReadExt, AsyncWriteExt, DuplexStream};

    use super::*;
    use crate::chat_runtime::codex_protocol::{
        encode_wire_tool_name, EventText, RequestId, ToolCallResult,
        ALLOWED_IGNORED_SERVER_NOTIFICATIONS, ALLOWED_PROJECTED_SERVER_NOTIFICATIONS,
    };

    async fn peer_write_frame(writer: &mut DuplexStream, value: &Value) {
        let mut bytes = serde_json::to_vec(value).expect("serialize test frame");
        bytes.push(b'\n');
        writer.write_all(&bytes).await.expect("peer write frame");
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
        }
        serde_json::from_slice(&line).expect("parse peer frame")
    }

    #[tokio::test]
    async fn transport_enforces_dynamic_tool_allowlist_single_use_reply_and_fused_eof() {
        let (io, mut peer) = duplex(1 << 16);
        let allowed = Arc::new(RwLock::new(
            [encode_wire_tool_name("probe_env")].into_iter().collect(),
        ));
        let emit_reasoning = Arc::new(AtomicBool::new(false));
        let (client, mut events) = connect_stdio(io, 7, allowed, emit_reasoning);
        assert_eq!(client.epoch(), 7);

        // 1. 允许的动态工具调用：收到 ToolCall 事件。
        peer_write_frame(
            &mut peer,
            &json!({
                "id": 42,
                "method": "item/tool/call",
                "params": {
                    "arguments": {"detail": true},
                    "callId": "call-42",
                    "namespace": null,
                    "threadId": "thr-1",
                    "tool": "kaya_tool__probe_env",
                    "turnId": "turn-1"
                }
            }),
        )
        .await;

        let ev = tokio::time::timeout(Duration::from_secs(2), events.next())
            .await
            .expect("tool call event timeout")
            .expect("tool call event ok");
        match ev {
            CodexRpcEvent::ToolCall(req) => {
                assert_eq!(req.id, RequestId::Int(42));
                assert_eq!(req.wire_tool, "kaya_tool__probe_env");
                assert_eq!(req.kaya_tool, "probe_env");
                assert_eq!(req.call_id, "call-42");
            }
            other => panic!("expected ToolCall, got {other:?}"),
        }

        // 旧 epoch 拒绝且不消耗单次应答权。
        let stale = client
            .respond_tool_call(RpcResponse::tool_call(
                6,
                RequestId::Int(42),
                ToolCallResult::text(true, "stale"),
            ))
            .await;
        assert_eq!(stale, Err(RuntimeError::ProtocolError));

        // 首次合法应答成功，对端收到 DynamicToolCallResponse。
        client
            .respond_tool_call(RpcResponse::tool_call(
                7,
                RequestId::Int(42),
                ToolCallResult::text(true, "env-ok"),
            ))
            .await
            .expect("first tool reply must succeed");
        let reply_wire = tokio::time::timeout(Duration::from_secs(2), peer_read_frame(&mut peer))
            .await
            .expect("peer read tool reply");
        assert_eq!(reply_wire["id"], json!(42));
        assert_eq!(reply_wire["result"]["success"], json!(true));
        assert_eq!(
            reply_wire["result"]["contentItems"],
            json!([{"type": "inputText", "text": "env-ok"}])
        );

        // 二次应答与未知 ID 均 fail-closed 且零 wire。
        assert_eq!(
            client
                .respond_tool_call(RpcResponse::tool_call(
                    7,
                    RequestId::Int(42),
                    ToolCallResult::text(true, "dup"),
                ))
                .await,
            Err(RuntimeError::ProtocolError)
        );
        assert_eq!(
            client
                .respond_tool_call(RpcResponse::tool_call(
                    7,
                    RequestId::Int(999),
                    ToolCallResult::text(true, "unknown"),
                ))
                .await,
            Err(RuntimeError::ProtocolError)
        );

        // 2. 动态收紧 allowlist 为空后，同一工具再次调用被拒绝，并立即回传 JSON-RPC error 给 sidecar。
        client.set_allowed_wire_tools(HashSet::new());
        peer_write_frame(
            &mut peer,
            &json!({
                "id": 43,
                "method": "item/tool/call",
                "params": {
                    "arguments": {},
                    "callId": "call-43",
                    "namespace": null,
                    "threadId": "thr-1",
                    "tool": "kaya_tool__probe_env",
                    "turnId": "turn-1"
                }
            }),
        )
        .await;
        let denied_ev = tokio::time::timeout(Duration::from_secs(2), events.next())
            .await
            .expect("denied event timeout")
            .expect("denied event ok");
        assert_eq!(
            denied_ev,
            CodexRpcEvent::RequestDenied {
                code: RuntimeError::ToolNotAllowlisted
            }
        );
        let denied_wire = tokio::time::timeout(Duration::from_secs(2), peer_read_frame(&mut peer))
            .await
            .expect("peer must receive immediate JSON-RPC error on denied server request");
        assert_eq!(
            denied_wire,
            json!({
                "id": 43,
                "error": {
                    "code": -32601,
                    "message": "tool_not_allowlisted"
                }
            })
        );
        // 被拒请求未登记 tool_calls 槽位，调用 respond_tool_call 必须失败。
        assert_eq!(
            client
                .respond_tool_call(RpcResponse::tool_call(
                    7,
                    RequestId::Int(43),
                    ToolCallResult::text(true, "late"),
                ))
                .await,
            Err(RuntimeError::ProtocolError)
        );

        // 3. 对端关闭后：events.next() 返回一次 Err(TransportClosed)，后续保持 pending（fused）。
        drop(peer);
        let eof = tokio::time::timeout(Duration::from_secs(2), events.next())
            .await
            .expect("eof result");
        assert_eq!(eof, Err(RuntimeError::TransportClosed));
        let second = tokio::time::timeout(Duration::from_millis(100), events.next()).await;
        assert!(
            second.is_err(),
            "fused events.next() must stay pending after terminal error, got {second:?}"
        );
    }

    #[tokio::test]
    async fn transport_emits_reasoning_delta_only_when_enabled_and_validates_schema_always() {
        // 场景 A：emit_reasoning_deltas == false 时，合法 reasoning delta 不投影，summaryPartAdded 不投影；
        // 打开开关后 textDelta 与 summaryTextDelta 投影为 ReasoningDelta（Debug 脱敏），summaryPartAdded 仍不投影。
        let (io, mut peer) = duplex(1 << 16);
        let allowed = Arc::new(RwLock::new(HashSet::new()));
        let emit_reasoning = Arc::new(AtomicBool::new(false));
        let (client, mut events) = connect_stdio(io, 1, allowed, emit_reasoning);

        peer_write_frame(
            &mut peer,
            &json!({
                "method": "item/reasoning/summaryPartAdded",
                "params": {"threadId": "t-1", "turnId": "u-1", "itemId": "i-1", "summaryIndex": 0}
            }),
        )
        .await;
        peer_write_frame(
            &mut peer,
            &json!({
                "method": "item/reasoning/textDelta",
                "params": {"threadId": "t-1", "turnId": "u-1", "itemId": "i-1", "contentIndex": 0, "delta": "hidden-thought"}
            }),
        )
        .await;
        peer_write_frame(
            &mut peer,
            &json!({
                "method": "item/reasoning/summaryTextDelta",
                "params": {"threadId": "t-1", "turnId": "u-1", "itemId": "i-1", "summaryIndex": 0, "delta": "hidden-summary"}
            }),
        )
        .await;
        assert!(
            tokio::time::timeout(Duration::from_millis(100), events.next())
                .await
                .is_err(),
            "reasoning notifications must be ignored when emit_reasoning_deltas is false"
        );

        // 开启 reasoning delta 投影。
        client.set_emit_reasoning_deltas(true);
        peer_write_frame(
            &mut peer,
            &json!({
                "method": "item/reasoning/summaryPartAdded",
                "params": {"threadId": "t-1", "turnId": "u-1", "itemId": "i-2", "summaryIndex": 1}
            }),
        )
        .await;
        peer_write_frame(
            &mut peer,
            &json!({
                "method": "item/reasoning/textDelta",
                "params": {"threadId": "t-1", "turnId": "u-1", "itemId": "i-2", "contentIndex": 0, "delta": "secret-step-1"}
            }),
        )
        .await;
        peer_write_frame(
            &mut peer,
            &json!({
                "method": "item/reasoning/summaryTextDelta",
                "params": {"threadId": "t-1", "turnId": "u-1", "itemId": "i-2", "summaryIndex": 1, "delta": "secret-summary-2"}
            }),
        )
        .await;

        let ev1 = tokio::time::timeout(Duration::from_secs(2), events.next())
            .await
            .expect("textDelta timeout")
            .expect("textDelta ok");
        assert_eq!(
            ev1,
            CodexRpcEvent::ReasoningDelta {
                thread_id: "t-1".to_string(),
                turn_id: "u-1".to_string(),
                item_id: "i-2".to_string(),
                delta: EventText("secret-step-1".to_string()),
            }
        );
        let dbg1 = format!("{ev1:?}");
        assert!(
            !dbg1.contains("secret-step-1"),
            "ReasoningDelta Debug must redact text: {dbg1}"
        );

        let ev2 = tokio::time::timeout(Duration::from_secs(2), events.next())
            .await
            .expect("summaryTextDelta timeout")
            .expect("summaryTextDelta ok");
        assert_eq!(
            ev2,
            CodexRpcEvent::ReasoningDelta {
                thread_id: "t-1".to_string(),
                turn_id: "u-1".to_string(),
                item_id: "i-2".to_string(),
                delta: EventText("secret-summary-2".to_string()),
            }
        );
        client.shutdown().await.expect("clean shutdown");
        drop(peer);

        // 场景 B：即使 emit_reasoning_deltas == false，畸形 reasoning 通知也必须按 ProtocolError 终结连接。
        for malformed in [
            json!({
                "method": "item/reasoning/textDelta",
                "params": {"threadId": "t-1", "turnId": "u-1", "itemId": "i-1", "contentIndex": "bad", "delta": "x"}
            }),
            json!({
                "method": "item/reasoning/summaryTextDelta",
                "params": {"threadId": "t-1", "turnId": "u-1", "itemId": "i-1", "summaryIndex": 0}
            }),
            json!({
                "method": "item/reasoning/summaryPartAdded",
                "params": {"threadId": "t-1", "turnId": "u-1", "itemId": "i-1"}
            }),
        ] {
            let (io, mut peer) = duplex(1 << 16);
            let (_client, mut events) = connect_stdio(
                io,
                2,
                Arc::new(RwLock::new(HashSet::new())),
                Arc::new(AtomicBool::new(false)),
            );
            peer_write_frame(&mut peer, &malformed).await;
            let res = tokio::time::timeout(Duration::from_secs(2), events.next())
                .await
                .expect("malformed reasoning timeout");
            assert_eq!(
                res,
                Err(RuntimeError::ProtocolError),
                "malformed reasoning frame must kill connection even when disabled: {malformed}"
            );
            drop(peer);
        }
    }

    #[tokio::test]
    async fn image_turn_with_real_user_item_echo_respects_inbound_frame_cap() {
        use crate::chat_runtime::codex_protocol::TurnStartSpec;
        use crate::llm::types::ImageAttachment;
        use base64::{engine::general_purpose::STANDARD, Engine};

        let (io, mut peer) = duplex(1 << 16);
        let (client, mut events) = connect_stdio(
            io,
            3,
            Arc::new(RwLock::new(HashSet::new())),
            Arc::new(AtomicBool::new(false)),
        );
        // GIF 1x1，利用合法的注释扩展把回显推近入站上限。
        let mut gif = STANDARD
            .decode("R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7")
            .unwrap();
        assert_eq!(gif.pop(), Some(0x3b));
        gif.extend([0x21, 0xfe]);
        for _ in 0..2800 {
            gif.push(255);
            gif.extend([b'x'; 255]);
        }
        gif.extend([0, 0x3b]);
        let images = [ImageAttachment {
            mime: "image/gif".into(),
            data_base64: STANDARD.encode(gif),
        }];
        let request = RpcRequest::turn_start(
            3,
            RequestId::Int(18),
            &TurnStartSpec {
                thread_id: "thread-image",
                text: r#"describe "this""#,
                images: &images,
                effort: None,
                reply_language: None,
            },
        );
        assert!(request.image_user_item_fits_inbound_frame());
        let requester = {
            let client = client.clone();
            tokio::spawn(async move { client.request(request).await })
        };
        let wire: Value =
            serde_json::from_slice(&peer_read_line_chunked(&mut peer, &mut Vec::new()).await)
                .unwrap();
        assert_eq!(wire["method"], "turn/start");
        let image_url = wire["params"]["input"][1]["url"].as_str().unwrap();
        let user_item = json!({
            "id": "user-item", "type": "userMessage", "clientId": null,
            "content": [
                {"type":"text", "text":wire["params"]["input"][0]["text"], "text_elements":[]},
                {"type":"image", "url":image_url, "detail":null}
            ]
        });
        peer_write_frame(
            &mut peer,
            &json!({
                "id": 18, "result": {"turn": {"id":"turn-image", "items":[], "status":"inProgress"}}
            }),
        )
        .await;
        assert_eq!(
            requester.await.unwrap().unwrap()["turn"]["id"],
            "turn-image"
        );
        for (method, stamp) in [
            ("item/started", "startedAtMs"),
            ("item/completed", "completedAtMs"),
        ] {
            peer_write_frame(&mut peer, &json!({
                "method": method, "params": {
                    "threadId":"thread-image", "turnId":"turn-image", (stamp):1, "item":user_item,
                }
            })).await;
            let event = tokio::time::timeout(Duration::from_secs(2), events.next())
                .await
                .unwrap()
                .expect("fixed user item must fit");
            match event {
                CodexRpcEvent::ItemStarted { item, agent_text }
                | CodexRpcEvent::ItemCompleted { item, agent_text } => {
                    assert_eq!(item.item_type, "userMessage");
                    assert!(agent_text.is_none());
                }
                other => panic!("unexpected image event: {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn transport_rejects_oversized_frame_and_unknown_notification_fail_closed() {
        // 1. 超过 1 MiB 的单行帧（即便尚未出现换行符）立即以 ProtocolError 终结连接。
        {
            let (io, mut peer) = duplex(1 << 20);
            let (_client, mut events) = connect_stdio(
                io,
                1,
                Arc::new(RwLock::new(HashSet::new())),
                Arc::new(AtomicBool::new(false)),
            );
            let oversized = vec![b'a'; MAX_FRAME_BYTES + 128];
            let writer_task = tokio::spawn(async move {
                let _ = peer.write_all(&oversized).await;
                let _ = peer.flush().await;
                peer
            });
            let res = tokio::time::timeout(Duration::from_secs(2), events.next())
                .await
                .expect("oversized frame timeout");
            assert_eq!(res, Err(RuntimeError::ProtocolError));
            let _ = writer_task.await;
        }

        // 2. 非白名单官方通知（configWarning / guardianWarning / shell / MCP）与未知通知均 fail-closed。
        for method in [
            "configWarning",
            "guardianWarning",
            "command/exec/outputDelta",
            "item/mcpToolCall/progress",
            "unlisted/customNotification",
        ] {
            let (io, mut peer) = duplex(1 << 16);
            let (_client, mut events) = connect_stdio(
                io,
                2,
                Arc::new(RwLock::new(HashSet::new())),
                Arc::new(AtomicBool::new(false)),
            );
            peer_write_frame(&mut peer, &json!({"method": method, "params": {}})).await;
            let res = tokio::time::timeout(Duration::from_secs(2), events.next())
                .await
                .expect("unknown notification timeout");
            assert_eq!(
                res,
                Err(RuntimeError::ProtocolError),
                "non-allowlisted notification {method} must fail closed with ProtocolError"
            );
            drop(peer);
        }
    }

    /// 分块读取对端一整行（大帧场景避免逐字节读取的低效）。
    async fn peer_read_line_chunked(reader: &mut DuplexStream, carry: &mut Vec<u8>) -> Vec<u8> {
        loop {
            if let Some(pos) = carry.iter().position(|&b| b == b'\n') {
                let line: Vec<u8> = carry.drain(..pos).collect();
                carry.drain(..1);
                return line;
            }
            let mut chunk = vec![0u8; 64 * 1024];
            let n = reader.read(&mut chunk).await.expect("peer chunk read");
            assert!(n > 0, "peer stream closed before newline");
            carry.extend_from_slice(&chunk[..n]);
        }
    }

    #[tokio::test]
    async fn transport_allows_large_image_turn_start_but_keeps_1mib_cap_elsewhere() {
        use crate::chat_runtime::codex_protocol::TurnStartSpec;
        use crate::llm::types::ImageAttachment;

        assert_eq!(MAX_FRAME_BYTES, 1_048_576);
        assert_eq!(MAX_IMAGE_TURN_START_FRAME_BYTES, 32 * 1024 * 1024);
        assert_eq!(
            crate::chat_runtime::MAX_IMAGE_TURN_START_FRAME_BYTES,
            MAX_IMAGE_TURN_START_FRAME_BYTES
        );

        let (io, mut peer) = duplex(1 << 16);
        let (client, _events) = connect_stdio(
            io,
            3,
            Arc::new(RwLock::new(HashSet::new())),
            Arc::new(AtomicBool::new(false)),
        );

        // 1. 超过 1 MiB 的非图片 turn/start（纯文本）仍在入队前以 ProtocolError 拒绝，且不杀连接。
        let big_text = "x".repeat(MAX_FRAME_BYTES + 1024);
        let text_only = RpcRequest::turn_start(
            3,
            RequestId::Int(1),
            &TurnStartSpec {
                thread_id: "thr-big",
                text: &big_text,
                images: &[],
                effort: None,
                reply_language: None,
            },
        );
        assert_eq!(
            client.request(text_only).await,
            Err(RuntimeError::ProtocolError)
        );

        // 2. 超过 1 MiB 的非 turn/start RPC（thread/resume 携带超长 id）同样拒绝。
        let huge_thread = "t".repeat(MAX_FRAME_BYTES + 16);
        assert_eq!(
            client
                .request(RpcRequest::thread_resume(
                    3,
                    RequestId::Int(2),
                    &huge_thread
                ))
                .await,
            Err(RuntimeError::ProtocolError)
        );

        // 3. 携带图片、总帧 > 1 MiB（且 > 常规 4 MiB 出站预算）的 turn/start 成功写出并收到响应。
        let images = vec![ImageAttachment {
            mime: "image/png".to_string(),
            data_base64: "A".repeat(5 * 1024 * 1024),
        }];
        let image_req = RpcRequest::turn_start(
            3,
            RequestId::Int(3),
            &TurnStartSpec {
                thread_id: "thr-big",
                text: "describe",
                images: &images,
                effort: None,
                reply_language: None,
            },
        );
        let expected_len = serde_json::to_vec(&image_req.to_wire()).unwrap().len();
        assert!(expected_len > 4 * MAX_FRAME_BYTES);
        let req_task = {
            let client = client.clone();
            tokio::spawn(async move { client.request(image_req).await })
        };
        let mut carry = Vec::new();
        let line = tokio::time::timeout(
            Duration::from_secs(10),
            peer_read_line_chunked(&mut peer, &mut carry),
        )
        .await
        .expect("peer must receive the large image turn/start frame");
        assert_eq!(line.len(), expected_len);
        let wire: Value = serde_json::from_slice(&line).expect("parse large frame");
        assert_eq!(wire["method"], json!("turn/start"));
        assert_eq!(wire["id"], json!(3));
        peer_write_frame(
            &mut peer,
            &json!({"id": 3, "result": {"turn": {"id": "turn-big", "items": [], "status": "inProgress"}}}),
        )
        .await;
        let resp = tokio::time::timeout(Duration::from_secs(5), req_task)
            .await
            .expect("large turn/start response timeout")
            .expect("join large turn/start")
            .expect("large image turn/start must succeed");
        assert_eq!(resp["turn"]["id"], json!("turn-big"));

        // 4. 大帧槽位已释放、常规出站预算未被污染：后续小请求仍正常往返。
        let small_task = {
            let client = client.clone();
            tokio::spawn(async move {
                client
                    .request(RpcRequest::thread_resume(3, RequestId::Int(4), "thr-big"))
                    .await
            })
        };
        let small_line = tokio::time::timeout(
            Duration::from_secs(5),
            peer_read_line_chunked(&mut peer, &mut carry),
        )
        .await
        .expect("small frame after large frame");
        let small_wire: Value = serde_json::from_slice(&small_line).unwrap();
        assert_eq!(small_wire["method"], json!("thread/resume"));
        peer_write_frame(&mut peer, &json!({"id": 4, "result": {}})).await;
        tokio::time::timeout(Duration::from_secs(5), small_task)
            .await
            .expect("small response timeout")
            .expect("join small")
            .expect("small request after large frame must succeed");

        // 5. 超过 32 MiB 的带图 turn/start 仍在入队前拒绝。
        let too_big = vec![ImageAttachment {
            mime: "image/png".to_string(),
            data_base64: "A".repeat(MAX_IMAGE_TURN_START_FRAME_BYTES),
        }];
        assert_eq!(
            client
                .request(RpcRequest::turn_start(
                    3,
                    RequestId::Int(5),
                    &TurnStartSpec {
                        thread_id: "thr-big",
                        text: "describe",
                        images: &too_big,
                        effort: None,
                        reply_language: None,
                    },
                ))
                .await,
            Err(RuntimeError::ProtocolError)
        );

        // 6. respond_tool_call 超过 1 MiB 永远拒绝（不享受大帧放宽）。
        assert_eq!(
            client
                .respond_tool_call(RpcResponse::tool_call(
                    3,
                    RequestId::Int(77),
                    ToolCallResult::text(true, "y".repeat(MAX_FRAME_BYTES + 1)),
                ))
                .await,
            Err(RuntimeError::ProtocolError)
        );
        client.shutdown().await.expect("clean shutdown");

        // 7. 入站 > 1 MiB 帧（即使是合法 JSON 响应）仍以 ProtocolError 终结连接。
        let (io, mut peer) = duplex(1 << 16);
        let (_client, mut events) = connect_stdio(
            io,
            4,
            Arc::new(RwLock::new(HashSet::new())),
            Arc::new(AtomicBool::new(false)),
        );
        let mut inbound = serde_json::to_vec(&json!({
            "id": 1,
            "result": {"blob": "z".repeat(MAX_FRAME_BYTES + 64)}
        }))
        .unwrap();
        inbound.push(b'\n');
        let writer_task = tokio::spawn(async move {
            let _ = peer.write_all(&inbound).await;
            let _ = peer.flush().await;
            peer
        });
        let res = tokio::time::timeout(Duration::from_secs(5), events.next())
            .await
            .expect("oversized inbound frame timeout");
        assert_eq!(res, Err(RuntimeError::ProtocolError));
        let _ = writer_task.await;
    }

    #[tokio::test]
    async fn transport_roundtrips_handshake_and_all_pinned_notifications() {
        let (io, mut peer) = duplex(1 << 16);
        let (client, mut events) = connect_stdio(
            io,
            9,
            Arc::new(RwLock::new(HashSet::new())),
            Arc::new(AtomicBool::new(false)),
        );

        // 1. initialize 请求 + initialized 通知往返。
        let init_req = {
            let client = client.clone();
            tokio::spawn(async move {
                client
                    .request(RpcRequest::initialize(
                        9,
                        RequestId::Int(1),
                        "kaya",
                        "3.3.2",
                    ))
                    .await
            })
        };
        let wire_init = tokio::time::timeout(Duration::from_secs(2), peer_read_frame(&mut peer))
            .await
            .expect("peer read initialize");
        assert_eq!(wire_init["id"], json!(1));
        assert_eq!(wire_init["method"], json!("initialize"));
        assert_eq!(
            wire_init["params"]["capabilities"]["experimentalApi"],
            json!(true)
        );
        peer_write_frame(&mut peer, &json!({"id": 1, "result": {"ok": true}})).await;
        let init_res = init_req.await.expect("join init").expect("init ok");
        assert_eq!(init_res, json!({"ok": true}));

        client
            .notify_initialized()
            .await
            .expect("notify initialized ok");
        let wire_notif = tokio::time::timeout(Duration::from_secs(2), peer_read_frame(&mut peer))
            .await
            .expect("peer read initialized");
        assert_eq!(wire_notif, json!({"method": "initialized"}));

        // 2. 所有 7 条零内容忽略通知合法形态均不终结连接、不发射事件。
        for ignored in [
            json!({
                "method": "remoteControl/status/changed",
                "params": {"installationId": "i", "serverName": "s", "status": "disabled", "environmentId": null}
            }),
            json!({"method": "warning", "params": {"message": "metadata missing", "threadId": null}}),
            json!({"method": "account/rateLimits/updated", "params": {"rateLimits": {}}}),
            json!({"method": "thread/readState/changed", "params": {"threadId": "t-1", "readState": {}}}),
            json!({"method": "thread/goal/cleared", "params": {"threadId": "t-1"}}),
            json!({"method": "deprecationNotice", "params": {"summary": "old field", "details": null}}),
            json!({
                "method": "thread/settings/updated",
                "params": {
                    "threadId": "t-1",
                    "threadSettings": {
                        "approvalPolicy": "never",
                        "approvalsReviewer": "user",
                        "collaborationMode": {"mode": "default", "settings": {"model": "kaya/ds"}},
                        "cwd": "/tmp",
                        "model": "kaya/ds",
                        "modelProvider": "kaya_gateway",
                        "sandboxPolicy": {"type": "readOnly"}
                    }
                }
            }),
        ] {
            peer_write_frame(&mut peer, &ignored).await;
        }

        // 3. 紧随其后的一条合法核心生命周期通知正常到达，证明前 7 条全部通过校验且连接存活。
        peer_write_frame(
            &mut peer,
            &json!({
                "method": "turn/completed",
                "params": {
                    "threadId": "t-1",
                    "turn": {"id": "u-1", "items": [], "status": "completed"}
                }
            }),
        )
        .await;
        let completed = tokio::time::timeout(Duration::from_secs(2), events.next())
            .await
            .expect("turn completed timeout")
            .expect("turn completed ok");
        assert_eq!(
            completed,
            CodexRpcEvent::TurnCompleted {
                thread_id: "t-1".to_string(),
                turn_id: "u-1".to_string(),
                status: "completed",
                error_code: None,
            }
        );

        // 4. 核对 pinned protocol-map.json 中每一条 denied 通知都确实在传输层 fail-closed。
        let map_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures/codex-app-server/v0.169.0/protocol-map.json");
        let doc: Value = serde_json::from_str(
            &std::fs::read_to_string(&map_path).expect("read protocol-map.json"),
        )
        .expect("parse protocol-map.json");
        let denied_methods: Vec<&str> = doc["server_notifications"]
            .as_array()
            .expect("server_notifications")
            .iter()
            .filter(|row| !row["allowed"].as_bool().unwrap_or(false))
            .map(|row| row["method"].as_str().expect("method"))
            .collect();
        assert!(!denied_methods.is_empty());
        assert_eq!(
            ALLOWED_PROJECTED_SERVER_NOTIFICATIONS.len()
                + ALLOWED_IGNORED_SERVER_NOTIFICATIONS.len(),
            19
        );
        for method in denied_methods {
            let (io2, mut peer2) = duplex(1 << 14);
            let (_c2, mut e2) = connect_stdio(
                io2,
                1,
                Arc::new(RwLock::new(HashSet::new())),
                Arc::new(AtomicBool::new(false)),
            );
            peer_write_frame(&mut peer2, &json!({"method": method, "params": {}})).await;
            let err = tokio::time::timeout(Duration::from_secs(2), e2.next())
                .await
                .expect("denied notification timeout");
            assert_eq!(
                err,
                Err(RuntimeError::ProtocolError),
                "pinned denied notification {method} must fail closed"
            );
            drop(peer2);
        }

        client.shutdown().await.expect("clean shutdown");
        drop(peer);
    }

    #[tokio::test]
    async fn transport_concurrent_tool_reply_is_atomic_and_truncated_eof_is_protocol_error() {
        // 并发同 ID respond_tool_call 至多成功一次，对端只收到一帧响应。
        let (io, mut peer) = duplex(1 << 16);
        let allowed = Arc::new(RwLock::new(
            [encode_wire_tool_name("list_dir")].into_iter().collect(),
        ));
        let (client, mut events) = connect_stdio(io, 3, allowed, Arc::new(AtomicBool::new(false)));
        peer_write_frame(
            &mut peer,
            &json!({
                "id": "call-req-1",
                "method": "item/tool/call",
                "params": {
                    "arguments": {"path": "."},
                    "callId": "c-1",
                    "namespace": null,
                    "threadId": "t-1",
                    "tool": "kaya_tool__list_dir",
                    "turnId": "u-1"
                }
            }),
        )
        .await;
        let _ = tokio::time::timeout(Duration::from_secs(2), events.next())
            .await
            .expect("tool call event")
            .expect("tool call ok");

        let c1 = client.clone();
        let c2 = client.clone();
        let (r1, r2) = tokio::join!(
            c1.respond_tool_call(RpcResponse::tool_call(
                3,
                RequestId::Str("call-req-1".to_string()),
                ToolCallResult::text(true, "first"),
            )),
            c2.respond_tool_call(RpcResponse::tool_call(
                3,
                RequestId::Str("call-req-1".to_string()),
                ToolCallResult::text(true, "second"),
            ))
        );
        assert_eq!(usize::from(r1.is_ok()) + usize::from(r2.is_ok()), 1);
        assert_eq!(
            usize::from(r1 == Err(RuntimeError::ProtocolError))
                + usize::from(r2 == Err(RuntimeError::ProtocolError)),
            1
        );
        let wire = tokio::time::timeout(Duration::from_secs(2), peer_read_frame(&mut peer))
            .await
            .expect("single wire reply");
        assert_eq!(wire["id"], json!("call-req-1"));
        assert!(
            tokio::time::timeout(Duration::from_millis(80), peer_read_frame(&mut peer))
                .await
                .is_err(),
            "concurrent loser must emit zero wire frames"
        );
        client.shutdown().await.expect("clean shutdown");
        drop(peer);

        // 截断 EOF（无换行残余字节）必须返回 ProtocolError 而非干净 TransportClosed。
        let (io2, mut peer2) = duplex(1 << 14);
        let (_c2, mut e2) = connect_stdio(
            io2,
            4,
            Arc::new(RwLock::new(HashSet::new())),
            Arc::new(AtomicBool::new(false)),
        );
        peer2
            .write_all(br#"{"method":"turn/completed""#)
            .await
            .expect("write truncated");
        drop(peer2);
        let err = tokio::time::timeout(Duration::from_secs(2), e2.next())
            .await
            .expect("truncated eof timeout");
        assert_eq!(err, Err(RuntimeError::ProtocolError));
    }

    #[tokio::test]
    async fn transport_enforces_queue_bounds_shell_error_reply_and_core_event_projections() {
        // 1. 全部 9 条核心投影通知 + command/exec 拒绝立即回包。
        {
            let (io, mut peer) = duplex(1 << 16);
            let (client, mut events) = connect_stdio(
                io,
                5,
                Arc::new(RwLock::new(HashSet::new())),
                Arc::new(AtomicBool::new(false)),
            );
            // 旧 epoch request / notify 必须零 wire 拒绝。
            assert_eq!(
                client
                    .request(RpcRequest::config_read(4, RequestId::Int(1)))
                    .await,
                Err(RuntimeError::ProtocolError)
            );
            assert_eq!(
                client.notify(RpcNotification::initialized(4)).await,
                Err(RuntimeError::ProtocolError)
            );

            peer_write_frame(
                &mut peer,
                &json!({"id": 77, "method": "command/exec", "params": {"command": ["id"]}}),
            )
            .await;
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(2), events.next())
                    .await
                    .expect("shell denied ev")
                    .expect("ok"),
                CodexRpcEvent::RequestDenied {
                    code: RuntimeError::ShellDenied
                }
            );
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(2), peer_read_frame(&mut peer))
                    .await
                    .expect("shell denied wire"),
                json!({"id": 77, "error": {"code": -32601, "message": "shell_denied"}})
            );

            for frame in [
                json!({
                    "method": "thread/started",
                    "params": {
                        "thread": {
                            "cliVersion": "0.169.0",
                            "createdAt": 1,
                            "cwd": "/tmp",
                            "ephemeral": true,
                            "id": "thr-9",
                            "modelProvider": "kaya_gateway",
                            "preview": "hi",
                            "projectId": null,
                            "sessionId": "s-1",
                            "source": "appServer",
                            "status": {"type": "idle"},
                            "turns": [],
                            "updatedAt": 2
                        }
                    }
                }),
                json!({
                    "method": "thread/status/changed",
                    "params": {"threadId": "thr-9", "status": {"type": "active", "activeFlags": []}}
                }),
                json!({
                    "method": "turn/started",
                    "params": {"threadId": "thr-9", "turn": {"id": "turn-9", "items": [], "status": "inProgress"}}
                }),
                json!({
                    "method": "item/started",
                    "params": {"threadId": "thr-9", "turnId": "turn-9", "startedAtMs": 10, "item": {"id": "item-9", "type": "agentMessage"}}
                }),
                json!({
                    "method": "item/agentMessage/delta",
                    "params": {"threadId": "thr-9", "turnId": "turn-9", "itemId": "item-9", "delta": "hello"}
                }),
                json!({
                    "method": "item/completed",
                    "params": {"threadId": "thr-9", "turnId": "turn-9", "completedAtMs": 11, "contentTokenCount": 2, "item": {"id": "item-9", "type": "agentMessage"}}
                }),
                json!({
                    "method": "thread/tokenUsage/updated",
                    "params": {"threadId": "thr-9", "turnId": "turn-9", "tokenUsage": {"last": {"inputTokens": 12, "outputTokens": 4}}}
                }),
                json!({
                    "method": "error",
                    "params": {"threadId": "thr-9", "turnId": "turn-9", "willRetry": false, "error": {"message": "upstream secret detail", "codexErrorInfo": {"responseStreamDisconnected": {"httpStatusCode": 502}}}}
                }),
                json!({
                    "method": "turn/completed",
                    "params": {"threadId": "thr-9", "turn": {"id": "turn-9", "items": [], "status": "failed",
                        "error": {"message": "vendor private error text", "codexErrorInfo": "contextWindowExceeded"}}}
                }),
            ] {
                peer_write_frame(&mut peer, &frame).await;
            }

            let mut received = Vec::new();
            for _ in 0..9 {
                received.push(
                    tokio::time::timeout(Duration::from_secs(2), events.next())
                        .await
                        .expect("core event timeout")
                        .expect("core event ok"),
                );
            }
            assert!(
                matches!(received[0], CodexRpcEvent::ThreadStarted { ref thread_id } if thread_id == "thr-9")
            );
            assert!(matches!(
                received[1],
                CodexRpcEvent::ThreadStatusChanged {
                    status: "active",
                    ..
                }
            ));
            assert!(matches!(received[2], CodexRpcEvent::TurnStarted { .. }));
            assert!(matches!(received[3], CodexRpcEvent::ItemStarted { .. }));
            assert!(
                matches!(received[4], CodexRpcEvent::AgentMessageDelta { ref delta, .. } if delta.0 == "hello")
            );
            assert!(matches!(received[5], CodexRpcEvent::ItemCompleted { .. }));
            assert!(matches!(
                received[6],
                CodexRpcEvent::TokenUsage {
                    input_tokens: 12,
                    output_tokens: 4,
                    ..
                }
            ));
            assert!(matches!(
                received[7],
                CodexRpcEvent::TurnError {
                    will_retry: false,
                    error_code: "stream_disconnected",
                    ..
                }
            ));
            assert!(matches!(
                received[8],
                CodexRpcEvent::TurnCompleted {
                    status: "failed",
                    error_code: Some("context_window_exceeded"),
                    ..
                }
            ));

            client.shutdown().await.expect("clean shutdown");
            drop(peer);
        }

        // 2. tool_calls 64 槽位边界：满 64 个全在途时第 65 个必须 fail-closed（ProtocolError）。
        {
            let (io, mut peer) = duplex(1 << 18);
            let allowed = Arc::new(RwLock::new(
                [encode_wire_tool_name("probe_env")].into_iter().collect(),
            ));
            let (_client, mut events) =
                connect_stdio(io, 6, allowed, Arc::new(AtomicBool::new(false)));
            for i in 0..=TOOL_CALL_TRACK_MAX {
                peer_write_frame(
                    &mut peer,
                    &json!({
                        "id": i as i64,
                        "method": "item/tool/call",
                        "params": {
                            "arguments": {},
                            "callId": format!("c-{i}"),
                            "namespace": null,
                            "threadId": "t-1",
                            "tool": "kaya_tool__probe_env",
                            "turnId": "u-1"
                        }
                    }),
                )
                .await;
            }
            // 前 64 条事件正常出队，第 65 条溢出槽位后连接以 ProtocolError 终止。
            for _ in 0..TOOL_CALL_TRACK_MAX {
                let ev = tokio::time::timeout(Duration::from_secs(2), events.next())
                    .await
                    .expect("tool call drain timeout")
                    .expect("tool call ok");
                assert!(matches!(ev, CodexRpcEvent::ToolCall(_)));
            }
            let overflow = tokio::time::timeout(Duration::from_secs(2), events.next())
                .await
                .expect("tool call overflow timeout");
            assert_eq!(overflow, Err(RuntimeError::ProtocolError));
            drop(peer);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn transport_delivers_trailing_buffered_events_before_eof_without_toctou_drop() {
        // 场景 A：后台任务先入队多条尾部事件并读到 EOF 置 closed == true，
        // 消费端在此之后才调用 events.next()，必须按 FIFO 完整交付所有尾部事件后再报 TransportClosed 并 fused。
        {
            let (io, mut peer) = duplex(1 << 16);
            let (client, mut events) = connect_stdio(
                io,
                11,
                Arc::new(RwLock::new(HashSet::new())),
                Arc::new(AtomicBool::new(false)),
            );
            peer_write_frame(
                &mut peer,
                &json!({
                    "method": "turn/started",
                    "params": {"threadId": "t-eof", "turn": {"id": "u-eof", "items": [], "status": "inProgress"}}
                }),
            )
            .await;
            peer_write_frame(
                &mut peer,
                &json!({
                    "method": "item/agentMessage/delta",
                    "params": {"threadId": "t-eof", "turnId": "u-eof", "itemId": "i-eof", "delta": "tail-delta"}
                }),
            )
            .await;
            peer_write_frame(
                &mut peer,
                &json!({
                    "method": "turn/completed",
                    "params": {"threadId": "t-eof", "turn": {"id": "u-eof", "items": [], "status": "completed"}}
                }),
            )
            .await;
            drop(peer);

            // 等待 connection_task 确实读到 EOF 并置 closed == true。
            for _ in 0..2000 {
                if client.inner.lock().closed {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            assert!(
                client.inner.lock().closed,
                "connection_task must have observed EOF before events.next() starts"
            );

            assert_eq!(
                tokio::time::timeout(Duration::from_secs(2), events.next())
                    .await
                    .expect("turn/started timeout")
                    .expect("turn/started ok"),
                CodexRpcEvent::TurnStarted {
                    thread_id: "t-eof".to_string(),
                    turn_id: "u-eof".to_string(),
                }
            );
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(2), events.next())
                    .await
                    .expect("delta timeout")
                    .expect("delta ok"),
                CodexRpcEvent::AgentMessageDelta {
                    thread_id: "t-eof".to_string(),
                    turn_id: "u-eof".to_string(),
                    item_id: "i-eof".to_string(),
                    delta: EventText("tail-delta".to_string()),
                }
            );
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(2), events.next())
                    .await
                    .expect("turn/completed timeout")
                    .expect("turn/completed ok"),
                CodexRpcEvent::TurnCompleted {
                    thread_id: "t-eof".to_string(),
                    turn_id: "u-eof".to_string(),
                    status: "completed",
                    error_code: None,
                }
            );
            assert_eq!(events.event_bytes.load(Ordering::Acquire), 0);

            assert_eq!(
                tokio::time::timeout(Duration::from_secs(2), events.next())
                    .await
                    .expect("eof error timeout"),
                Err(RuntimeError::TransportClosed)
            );
            assert!(
                tokio::time::timeout(Duration::from_millis(80), events.next())
                    .await
                    .is_err(),
                "events.next() must stay fused pending after terminal EOF error"
            );
        }

        // 场景 B：多线程并发下连续 100 轮同时写入尾部事件 + 立即关闭对端，零丢帧。
        for round in 0..100 {
            let (io, mut peer) = duplex(1 << 14);
            let (_client, mut events) = connect_stdio(
                io,
                12,
                Arc::new(RwLock::new(HashSet::new())),
                Arc::new(AtomicBool::new(false)),
            );
            let producer = tokio::spawn(async move {
                peer_write_frame(
                    &mut peer,
                    &json!({
                        "method": "item/agentMessage/delta",
                        "params": {"threadId": "t-r", "turnId": "u-r", "itemId": "i-r", "delta": "ok"}
                    }),
                )
                .await;
                peer_write_frame(
                    &mut peer,
                    &json!({
                        "method": "turn/completed",
                        "params": {"threadId": "t-r", "turn": {"id": "u-r", "items": [], "status": "completed"}}
                    }),
                )
                .await;
                drop(peer);
            });

            let first = tokio::time::timeout(Duration::from_secs(2), events.next())
                .await
                .expect("round first timeout")
                .unwrap_or_else(|e| {
                    panic!("round {round} lost AgentMessageDelta before EOF: {e:?}")
                });
            assert!(matches!(first, CodexRpcEvent::AgentMessageDelta { .. }));
            let second = tokio::time::timeout(Duration::from_secs(2), events.next())
                .await
                .expect("round second timeout")
                .unwrap_or_else(|e| panic!("round {round} lost TurnCompleted before EOF: {e:?}"));
            assert!(matches!(
                second,
                CodexRpcEvent::TurnCompleted {
                    status: "completed",
                    ..
                }
            ));
            let third = tokio::time::timeout(Duration::from_secs(2), events.next())
                .await
                .expect("round eof timeout");
            assert_eq!(third, Err(RuntimeError::TransportClosed));
            producer.await.expect("producer join");
        }
    }

    #[tokio::test]
    async fn transport_cancelled_requests_release_pending_slots_and_reject_id_reuse() {
        let (io, mut peer) = duplex(1 << 18);
        let (client, _events) = connect_stdio(
            io,
            7,
            Arc::new(RwLock::new(HashSet::new())),
            Arc::new(AtomicBool::new(false)),
        );

        let (seen_tx, mut seen_rx) = mpsc::channel::<i64>(64);
        let (late_tx, late_rx) = oneshot::channel::<()>();
        let peer_task = tokio::spawn(async move {
            let mut late_tx = Some(late_tx);
            loop {
                let mut line = Vec::new();
                let mut byte = [0u8; 1];
                loop {
                    match peer.read_exact(&mut byte).await {
                        Ok(_) => {
                            if byte[0] == b'\n' {
                                break;
                            }
                            line.push(byte[0]);
                        }
                        Err(_) => return,
                    }
                }
                let frame: Value = serde_json::from_slice(&line).expect("parse client frame");
                let id = frame["id"].as_i64().expect("int request id");
                let _ = seen_tx.send(id).await;
                if id == 101 {
                    peer_write_frame(&mut peer, &json!({"id": 101, "result": {"echo": 101}})).await;
                } else if id == 200 {
                    if let Some(tx) = late_tx.take() {
                        let _ = tx.send(());
                    }
                } else if id == 201 {
                    peer_write_frame(&mut peer, &json!({"id": 200, "result": {"late": 200}})).await;
                    peer_write_frame(&mut peer, &json!({"id": 201, "result": {"fresh": 201}}))
                        .await;
                }
            }
        });

        // 连续取消 40 个（超过 PENDING_MAX = 32）已发出但未收到应答的请求，不得泄漏 pending 槽或触发断连。
        for i in 1..=40_i64 {
            {
                let req_fut = client.request(RpcRequest::config_read(7, RequestId::Int(i)));
                tokio::pin!(req_fut);
                tokio::select! {
                    res = &mut req_fut => panic!("cancelled request {i} unexpectedly completed: {res:?}"),
                    seen = seen_rx.recv() => {
                        assert_eq!(seen, Some(i));
                    }
                }
            }
            assert!(
                client.inner.lock().pending.is_empty(),
                "cancelled request {i} must immediately release its pending slot"
            );
        }

        // 取消后复用同名 RequestId（100）必须被拒；全新 RequestId（101）正常完成。
        {
            let first_100 = client.request(RpcRequest::config_read(7, RequestId::Int(100)));
            tokio::pin!(first_100);
            tokio::select! {
                res = &mut first_100 => panic!("first id=100 should stay pending: {res:?}"),
                seen = seen_rx.recv() => assert_eq!(seen, Some(100)),
            }
        }
        assert!(client.inner.lock().pending.is_empty());
        assert_eq!(
            client
                .request(RpcRequest::config_read(7, RequestId::Int(100)))
                .await,
            Err(RuntimeError::ProtocolError)
        );
        let res_101 = client
            .request(RpcRequest::config_read(7, RequestId::Int(101)))
            .await
            .expect("fresh request 101 after >32 cancellations must succeed");
        assert_eq!(res_101, json!({"echo": 101}));
        assert_eq!(seen_rx.recv().await, Some(101));

        // 取消 200 后迟到响应不得干扰新请求 201。
        {
            let req_200 = client.request(RpcRequest::config_read(7, RequestId::Int(200)));
            tokio::pin!(req_200);
            tokio::select! {
                res = &mut req_200 => panic!("first id=200 should stay pending: {res:?}"),
                _ = late_rx => {}
            }
        }
        assert_eq!(seen_rx.recv().await, Some(200));
        let req_201 = tokio::spawn({
            let client = client.clone();
            async move {
                client
                    .request(RpcRequest::config_read(7, RequestId::Int(201)))
                    .await
            }
        });
        assert_eq!(seen_rx.recv().await, Some(201));
        let res_201 = req_201
            .await
            .expect("join 201")
            .expect("fresh request 201 must succeed unaffected by late 200");
        assert_eq!(res_201, json!({"fresh": 201}));

        client.shutdown().await.expect("clean shutdown");
        let _ = peer_task.await;
    }

    #[tokio::test]
    async fn transport_request_id_tombstone_cap_fails_closed() {
        let (io, mut peer) = duplex(1 << 16);
        let (client, mut events) = connect_stdio(
            io,
            13,
            Arc::new(RwLock::new(HashSet::new())),
            Arc::new(AtomicBool::new(false)),
        );
        {
            let mut guard = client.inner.lock();
            for i in 1..=REQUEST_ID_TOMBSTONE_MAX as i64 {
                guard.record_request_id(&RequestId::Int(i * 2));
            }
        }
        let res = client
            .request(RpcRequest::config_read(
                13,
                RequestId::Int((REQUEST_ID_TOMBSTONE_MAX as i64 + 1) * 2),
            ))
            .await;
        assert_eq!(res, Err(RuntimeError::ProtocolError));
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), events.next())
                .await
                .expect("terminal error timeout"),
            Err(RuntimeError::ProtocolError)
        );
        let mut buf = Vec::new();
        peer.read_to_end(&mut buf).await.expect("peer eof");
        assert!(
            buf.is_empty(),
            "tombstone exhaustion must fail closed with zero wire bytes"
        );
        drop(peer);
    }

    #[tokio::test]
    async fn transport_rejects_turn_completed_with_in_progress_status() {
        let (io, mut peer) = duplex(1 << 16);
        let (_client, mut events) = connect_stdio(
            io,
            15,
            Arc::new(RwLock::new(HashSet::new())),
            Arc::new(AtomicBool::new(false)),
        );
        peer_write_frame(
            &mut peer,
            &json!({
                "method": "turn/started",
                "params": {"threadId": "thr-ip", "turn": {"id": "turn-ip", "items": [], "status": "inProgress"}}
            }),
        )
        .await;
        let started = tokio::time::timeout(Duration::from_secs(2), events.next())
            .await
            .expect("turn/started timeout")
            .expect("turn/started must succeed");
        assert_eq!(
            started,
            CodexRpcEvent::TurnStarted {
                thread_id: "thr-ip".to_string(),
                turn_id: "turn-ip".to_string(),
            }
        );

        peer_write_frame(
            &mut peer,
            &json!({
                "method": "turn/completed",
                "params": {"threadId": "thr-ip", "turn": {"id": "turn-ip", "items": [], "status": "inProgress"}}
            }),
        )
        .await;
        let err = tokio::time::timeout(Duration::from_secs(2), events.next())
            .await
            .expect("turn/completed(inProgress) timeout");
        assert_eq!(err, Err(RuntimeError::ProtocolError));
        drop(peer);
    }

    #[tokio::test]
    async fn transport_allows_5000_monotonic_int_ids_while_rejecting_duplicates() {
        let (io, peer) = duplex(1 << 16);
        let (client, _events) = connect_stdio(
            io,
            17,
            Arc::new(RwLock::new(HashSet::new())),
            Arc::new(AtomicBool::new(false)),
        );

        let responder = tokio::spawn(async move {
            use tokio::io::{AsyncBufReadExt, BufReader};
            let (read_half, mut write_half) = tokio::io::split(peer);
            let mut reader = BufReader::new(read_half);
            let mut line = String::new();
            loop {
                line.clear();
                let n = reader.read_line(&mut line).await.expect("peer read line");
                if n == 0 {
                    break;
                }
                let frame: Value = serde_json::from_str(line.trim_end()).expect("parse peer frame");
                let Some(id) = frame.get("id").cloned() else {
                    continue;
                };
                let mut resp = serde_json::to_vec(&json!({"id": id, "result": {"ok": true}}))
                    .expect("serialize response");
                resp.push(b'\n');
                write_half.write_all(&resp).await.expect("peer write resp");
                write_half.flush().await.expect("peer flush resp");
            }
        });

        for i in 1..=5000_i64 {
            let res = client
                .request(RpcRequest::config_read(17, RequestId::Int(i)))
                .await;
            assert!(
                res.is_ok(),
                "monotonic request id {i} must succeed without hitting tombstone cap: {res:?}"
            );
        }

        // 已推过水位线的旧 ID（1）仍必须被拒绝。
        let dup_one = client
            .request(RpcRequest::config_read(17, RequestId::Int(1)))
            .await;
        assert_eq!(dup_one, Err(RuntimeError::ProtocolError));

        // 乱序高 ID（5002）入集合后重复发送应被拒绝；随后补齐 5001 推进水位线，5001/5002 仍均被拒绝。
        let ok_5002 = client
            .request(RpcRequest::config_read(17, RequestId::Int(5002)))
            .await;
        assert!(ok_5002.is_ok());
        assert_eq!(
            client
                .request(RpcRequest::config_read(17, RequestId::Int(5002)))
                .await,
            Err(RuntimeError::ProtocolError)
        );

        let ok_5001 = client
            .request(RpcRequest::config_read(17, RequestId::Int(5001)))
            .await;
        assert!(ok_5001.is_ok());
        assert_eq!(
            client
                .request(RpcRequest::config_read(17, RequestId::Int(5001)))
                .await,
            Err(RuntimeError::ProtocolError)
        );
        assert_eq!(
            client
                .request(RpcRequest::config_read(17, RequestId::Int(5002)))
                .await,
            Err(RuntimeError::ProtocolError)
        );
        {
            let guard = client.inner.lock();
            assert_eq!(guard.contiguous_int_floor, 5002);
            assert!(guard.above_floor_int_ids.is_empty());
        }

        client.shutdown().await.expect("clean shutdown");
        responder.await.unwrap();
    }
}
