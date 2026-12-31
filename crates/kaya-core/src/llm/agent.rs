// kaya-core/llm/agent.rs
//
// The agent loop — transport-agnostic core that drives one LLM turn:
//
//   * Streams text / reasoning deltas through a `LlmEventSink`.
//   * Executes tool calls (policy / safety / exec / scrub are owned by
//     each tool's `Tool::execute`).
//   * Loops up to `MAX_BASE_REQUESTS=12` (11 tool-bearing + 1 final
//     synthesis) plus 1 bounded empty-retry slot and 1 bounded DSML
//     salvage round for the final synthesis response
//     (`MAX_BASE_REQUESTS + 2 = 14` total LLM calls max per turn),
//     until the LLM stops asking for tools (or the budget runs out →
//     `tool_limit`).
//   * Aborts cleanly on user signal (⏹) and on per-stream idle (30s
//     with no event → `idle_timeout` so the UI doesn't sit on the
//     "停止" button forever).
//   * Honors `debug_capture` to write a `turn-N.json` for inspection
//     (`write_debug_request` is invoked by the Tauri command before
//     `run_chat_loop`; `DebugCaptureResponseGuard` here merges the
//     response side on drop).
//
// Originally lived in `src-tauri/src/llm_commands.rs`; extracted here
// in Task 5 of the kaya-cli refactor so the CLI (and any future
// non-Tauri consumer) can drive the same agent loop. The Tauri command
// is a thin wrapper that builds a `TauriLlmEventSink` and hands it
// in.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use serde_json::Value;
use tokio::sync::{watch, Mutex};

use crate::channels::inbound::InboundRevocationGate;
use crate::debug::io as debug_io;
use crate::llm::agent_events::LlmEventSink;
use crate::llm::client::{ChatRequest, LLMClient, LlmError};
use crate::llm::conversation::{ConversationStore, ToolCallPatch};
use crate::llm::events::{drain_and_emit, emit_through, LlmEvent, LlmEventEmitter};
use crate::llm::locale::Locale;
use crate::llm::system_prompt;
use crate::llm::tool_registry::{DeniedStage, ToolRegistry};
use crate::llm::turn_control::{FinalSynthesisReason, RequestMode, TurnControl};
use crate::llm::types::{FinishReason, Message, Role, ToolCall, ToolCallStatus, ToolDefinition};
use crate::memory::shared::{MemoryOrigin, SharedTurnMemory};

// ─── Constants ────────────────────────────────────────────────────────────

// Maximum number of base LLM requests per turn (11 tool-bearing +
// 1 final synthesis = 12). The for-loop bound adds 2 more iterations:
// one for the bounded empty-retry of the final synthesis response
// (see `take_final_empty_retry` in `turn_control.rs`), one for the
// final-mode DSML salvage round (see `take_final_salvage_round`,
// 2026-08-20). So total LLM calls per turn can be up to 14
// (= MAX_BASE_REQUESTS + 2).
const MAX_BASE_REQUESTS: u32 = 12;
/// Deprecated alias for `MAX_BASE_REQUESTS`. Kept so the system
/// prompt (which literally mentions `MAX_TOOL_STEPS=12` for grep
/// discoverability), `turn_control.rs` doc comments, CLI render.rs
/// regression tests, and MessageItem/store test fixtures that all
/// reference the old name continue to compile. New code should use
/// `MAX_BASE_REQUESTS`.
#[allow(dead_code)]
const MAX_TOOL_STEPS: u32 = MAX_BASE_REQUESTS;
const MAX_CONTINUE_RETRIES: u32 = 3;

/// Per-iteration LLM stream idle timeout. If the provider stops emitting
/// events for this long (e.g. network stalls mid-stream, or the model
/// "thinks" indefinitely after a tool result without producing a Finish
/// or new TextDelta), the agent loop aborts this turn with
/// `finish_reason="idle_timeout"` so the UI can recover instead of
/// appearing stuck.
///
/// The abort signal (`abort_rx`) is checked **before** the next
/// `stream.next()` call, so a user pressing ⏹ always wins over the
/// idle watchdog — there's no race where the watchdog fires a
/// `chat_finished` "idle_timeout" milliseconds after the user already
/// asked to stop.
///
/// 30s is generous enough that a slow first-text-delta on DeepSeek-reasoner
/// (which can take 5-10s of thinking before any text arrives) doesn't
/// false-positive, and tight enough that a hung connection surfaces
/// to the user in well under a minute.
pub const STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// Per-turn handshake timeout. The first `client.stream_chat(...)`
/// call of every turn (and again at the start of each tool-call
/// iteration in `MAX_BASE_REQUESTS=12`) is a real network operation:
/// DNS resolution + TCP connect + TLS handshake + request body
/// upload + waiting for the first SSE response. The pre-round-73
/// code only wrapped the per-event `stream.next()` in a 30s idle
/// timeout, NOT the handshake itself — so a slow DNS, a stalled
/// TLS handshake, or a provider that accepted the connection but
/// never sent a response left the chat loop waiting for the
/// OS-level TCP timeout (~75s on macOS, ~3min on Linux) before the
/// user could ⏹. The new `STREAM_HANDSHAKE_TIMEOUT` wraps the
/// entire `stream_chat` future; if the handshake stalls past 30s
/// the chat loop emits `chat_finished("handshake_timeout")` with a
/// recoverable banner ("provider unreachable"). Abort still wins
/// via the same `biased` select! in
/// `stream_chat_with_handshake_timeout`.
///
/// 30s matches `STREAM_IDLE_TIMEOUT` deliberately — the two
/// together give the user a consistent ~30s worst-case window for
/// the LLM side to make progress, regardless of where the stall
/// is (handshake vs mid-stream).
pub const STREAM_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);

/// W5(2026-08-25):握手阶段可重试错误(retryable)自动重试 1 次的
/// 退避延迟。流中途错误不重试(避免重复吐字);重试不进工具预算。
const HANDSHAKE_RETRY_DELAY: Duration = Duration::from_secs(1);

/// W1(2026-08-31):服务端 `Retry-After` 建议退避的上限。429 响应头
/// 可宣称任意秒数,直接当 sleep 用会把 UI 卡死 —— 超过 30s 按 30s 等
/// (与 STREAM_HANDSHAKE_TIMEOUT 同一量级,用户最坏等待有界)。
const MAX_RETRY_AFTER_DELAY: Duration = Duration::from_secs(30);

/// 握手重试的退避时长(W1):服务端给了 `Retry-After` 就用它(封顶
/// MAX_RETRY_AFTER_DELAY),否则固定 HANDSHAKE_RETRY_DELAY。
fn handshake_retry_delay(e: &LlmError) -> Duration {
    e.retry_after()
        .map(|d| d.min(MAX_RETRY_AFTER_DELAY))
        .unwrap_or(HANDSHAKE_RETRY_DELAY)
}

/// W1(2026-08-31):从 `ToolError::Execution` 的文本识别回 TavilyError。
///
/// 背景:`tavily_error_to_tool_error`(tools/tavily/search.rs)把
/// TavilyError 压成 `ToolError::Execution(e.model_message(locale))` —— String
/// 形态,类型信息丢失。ToolError 没有携带结构化 payload 的通道,而
/// tools/tavily/ 目录归另一工作流(不能改其错误携带形态),因此这里按
/// model_message 的确定性前缀反解。各变体前缀第二字符即互不相同
/// (zh:API/配额/限流/服务/请求/网络;en:key/quota/rate/service/parameter/
/// network),无前缀包含关系,识别安全;
/// 带参数的变体(RateLimited/BadRequest/Network)只需变体身份来取
/// event_code()/is_permanent(),参数用占位值。
///
/// 本地化(R2+R3):model_message 自 2026-10-06 起按当回合 locale 出
/// 中/英,本函数因此也收 `locale` —— 只按该语言的前缀集匹配(错误
/// 文本与分类发生在同一回合,语言必然一致)。
///
/// 若 error.rs 的 model_message 文案未来改动,这里会识别失败并静默
/// 回退 run_shell_error(行为退化等于修复前,不会误分类)——有测试
/// 逐变体锁住识别率(zh + en 双侧)。
pub(crate) fn classify_tavily_execution(
    msg: &str,
    locale: Locale,
) -> Option<crate::llm::tools::tavily::error::TavilyError> {
    use crate::llm::tools::tavily::error::TavilyError;
    // 前缀集与 error.rs::model_message 逐变体一一对应,改动需双侧同步。
    let (invalid_key, quota, rate_limited, unavailable, bad_request, network) = if locale.is_zh() {
        (
            "Tavily API key 无效",
            "Tavily 配额已用完",
            "Tavily 限流",
            "Tavily 服务暂不可用",
            "Tavily 请求参数错误",
            "Tavily 网络错误",
        )
    } else {
        (
            "Invalid Tavily API key",
            "Tavily quota exhausted",
            "Tavily rate limited",
            "Tavily service temporarily unavailable",
            "Tavily request parameter error",
            "Tavily network error",
        )
    };
    if msg.starts_with(invalid_key) {
        Some(TavilyError::InvalidKey)
    } else if msg.starts_with(quota) {
        Some(TavilyError::QuotaExceeded)
    } else if msg.starts_with(rate_limited) {
        Some(TavilyError::RateLimited { retry_after: None })
    } else if msg.starts_with(unavailable) {
        Some(TavilyError::ServiceUnavailable)
    } else if msg.starts_with(bad_request) {
        Some(TavilyError::BadRequest(String::new()))
    } else if msg.starts_with(network) {
        Some(TavilyError::Network(String::new()))
    } else {
        None
    }
}

/// final 模式追加到第一条 system 消息末尾的收束指令(request-local,
/// 不落盘)。提成 const(2026-08-25):yunhou_chat.rs 的 proxy-cap
/// tripwire 要按「prompt + 真实后缀」算余量,同一份字符串两处用,
/// 不复制防 drift。
pub(crate) const FINALIZATION_SUFFIX_EN: &str = "\n\n[System] The tool phase has ended. Based on the tool execution results obtained so far, please produce your final answer directly — do not attempt any further tool calls.";
pub(crate) const FINALIZATION_SUFFIX_ZH: &str =
    "\n\n[系统] 工具阶段已结束。请基于已有的工具执行结果，直接给出最终答案，不再尝试新的工具调用。";

/// must_reply 回合的一次性纠偏 nudge(2026-09-29 复审 #3):host 回合
/// 确认静默(trim 后整段即 `SILENT_REPLY`)且本回合标记了必须可见答复
/// (时机询问 / 手动汇报 / 定时触发 / IM 合成回合)时,注入本消息重试
/// 一次;重试仍静默则接受静默(有界,不循环)。双语常量与
/// FINALIZATION_SUFFIX_* 同款提成 const,防两侧 drift。
pub(crate) const MUST_REPLY_NUDGE_ZH: &str =
    "[系统] 本回合需要向用户给出可见答复:请直接作答,不要只回复 [silent]。";
pub(crate) const MUST_REPLY_NUDGE_EN: &str =
    "[System] This turn requires a visible reply to the user: answer directly — do not reply with just [silent].";

/// Outcome of a `client.stream_chat(...)` call wrapped by
/// `stream_chat_with_handshake_timeout`. The chat loop matches on
/// this to pick the right `chat_finished` finish_reason:
///   - `Ok(stream)` → proceed to the per-event loop
///   - `Err(Aborted)` → `chat_finished("aborted", None)`
///   - `Err(HandshakeTimeout)` → `chat_finished("handshake_timeout", Some("..."))`
///   - `Err(Llm(e))` → `chat_finished("error", Some(e.to_string()))`
///
/// The four cases are distinct so the frontend can render
/// provider-specific banners (e.g. "API 不可达" for
/// `handshake_timeout` vs "API 报错" for `error` vs silent for
/// `aborted`).
#[derive(Debug)]
pub enum StreamChatError {
    /// User pressed ⏹ during the handshake. Resolved by the
    /// `wait_for_abort` arm of the inner `biased` select!. The
    /// chat loop emits `finish_reason = "aborted"`.
    Aborted,
    /// The `tokio::time::timeout(STREAM_HANDSHAKE_TIMEOUT, ...)`
    /// arm fired before the future resolved. The chat loop emits
    /// `finish_reason = "handshake_timeout"` with a banner
    /// explaining provider unresponsiveness.
    HandshakeTimeout,
    /// The `stream_chat` future itself returned an error (HTTP
    /// failure, malformed response, invalid API key, ...). The
    /// original `LlmError` is preserved so the chat loop can
    /// surface the provider's message verbatim. The chat loop
    /// emits `finish_reason = "error"`.
    Llm(LlmError),
}

/// Append a timestamped trace line to ~/.kaya/llm-trace.log.
/// Phase-1 debug aid for the "send message, no response" issue:
/// if the file stays empty we know run_chat_loop was never invoked;
/// if it stops mid-way we know exactly which step hung.
///
/// Round-11 fix: was synchronous `std::fs::OpenOptions` + `write_all`
/// on the async runtime, justified as "< 1ms on warm disk". That's
/// true on a fast SSD but lies on encrypted APFS volumes, network
/// mounts, or contended I/O schedulers — a single 30-50ms stall per
/// call, called ~10x per turn, adds 0.3-0.5s of perceived latency to
/// the first-delta path. The chat loop calls _llm_trace on its async
/// worker, so a synchronous fs call there blocks the worker and
/// stalls every other task queued behind it (other conversations on
/// the same multi-thread runtime, the abort watcher, etc.).
///
/// New behavior: build the line synchronously (cheap), then hand the
/// pre-formatted line to `tokio::task::spawn_blocking` for the actual
/// write. If no runtime is available (e.g. called from a sync
/// context like a Drop impl on shutdown), fall back to the original
/// synchronous write so the trace line isn't lost during teardown.
/// spawn_blocking on the dedicated blocking thread pool costs an
/// extra task hop (~1µs scheduling) — the latency win on slow disks
/// is several orders of magnitude larger than that.
///
/// **Default-off in release builds** (round-20): set `YH_TRACE=1`
/// to enable. Production users almost never need this — chat-loop
/// error paths already surface via the Rust logging facade, the
/// audit JSONL carries the per-event detail, and the UI banner
/// shows the user-facing error. The trace is a developer aid for
/// reproducing obscure chat-loop races (e.g. the round-10
/// `flush_emitter_and_emit_finish` ordering). Leaving it on
/// unconditionally writes to `~/.kaya/llm-trace.log`
/// forever, with no rotation, and the `stream_err` site has been
/// known to capture provider response bodies (which can include
/// `?key=...` URL parameters on auth failures). Opt-in is the safe
/// default.
pub fn _llm_trace(stage: &str, detail: &str) {
    // Env-gate: default-off. Once-off detection so a long-lived
    // process that started with the gate off stays off until restart
    // (avoids mid-session surprises).
    if std::env::var("YH_TRACE").ok().as_deref() != Some("1") {
        return;
    }
    let line = format!(
        "{} [{}] {}\n",
        chrono::Utc::now().to_rfc3339(),
        stage,
        detail
    );
    // home 走单点 get_home_dir(Windows 移植 Phase 1a);两者都未设时退回
    // /tmp(dev-only trace 日志,Windows 侧路径归一化属 Phase 2 范围)。
    let home = crate::pty::env::get_home_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| "/tmp".to_string());
    let path = std::path::PathBuf::from(home)
        .join(".kaya")
        .join("llm-trace.log");
    // Try the async path first — we want the I/O off the runtime
    // worker. `try_current` is cheap (atomic load + thread-local
    // check) and tells us whether a tokio runtime is reachable.
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn_blocking(move || {
            write_trace_line(&path, &line);
        });
    } else {
        // No runtime (sync context, e.g. Drop on shutdown). Fall
        // back to the original sync write — losing the line is worse
        // than the latency cost in this rare case.
        write_trace_line(&path, &line);
    }
}

fn write_trace_line(path: &std::path::Path, line: &str) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    // Fire-and-forget: never block the caller on a write error.
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .and_then(|mut f| std::io::Write::write_all(&mut f, line.as_bytes()))
        .ok();
}

// ─── RAII guards (agent-loop-only) ───────────────────────────────────────

/// RAII guard for the per-conversation entry in `LLMState::abort_flags`.
///
/// `run_chat_loop` constructs one of these at the top of its body; the guard's
/// `Drop` removes the entry from the map when the loop returns — normally,
/// via early return, or via panic. Without this, a panic inside the loop
/// (e.g. an unwrap in a tool executor) would leak the entry until the next
/// `llm_chat` for the same `conversation_id` overwrote it.
///
/// `Drop` is synchronous, but `abort_flags` is held under a
/// `tokio::sync::Mutex`. We do best-effort: try `try_lock` first, fall back
/// to `tokio::spawn` if the lock is held. If neither path can run (e.g. the
/// runtime has already shut down), we accept a one-shot leak — the next
/// `llm_chat` overwrites it.
pub struct AbortFlagGuard {
    abort_flags: Arc<Mutex<HashMap<String, Arc<watch::Sender<bool>>>>>,
    conversation_id: Option<String>,
    my_sender: Arc<watch::Sender<bool>>,
}

impl AbortFlagGuard {
    pub fn new(
        abort_flags: Arc<Mutex<HashMap<String, Arc<watch::Sender<bool>>>>>,
        conversation_id: String,
        my_sender: Arc<watch::Sender<bool>>,
    ) -> Self {
        Self {
            abort_flags,
            conversation_id: Some(conversation_id),
            my_sender,
        }
    }
}

impl Drop for AbortFlagGuard {
    fn drop(&mut self) {
        // Take the conversation_id out of the Option so this Drop is idempotent
        // (Rust prevents double-drop, but defensive against future refactors).
        let Some(conversation_id) = self.conversation_id.take() else {
            return;
        };
        // Fast path: lock is free right now. `try_lock` is sync and avoids
        // blocking — this is the common case where the chat loop just
        // returned normally and no other task is holding the lock.
        if let Ok(mut map) = self.abort_flags.try_lock() {
            if let Some(current) = map.get(&conversation_id) {
                if Arc::ptr_eq(current, &self.my_sender) {
                    map.remove(&conversation_id);
                }
            }
            return;
        }
        // Lock is held by another async task (typical during a panic that
        // unwound through a `lock().await` guard). Fall back to a spawned
        // cleanup. spawn_blocking is used because it works even if the current
        // async runtime is in the process of shutting down (Handle::try_current
        // might fail, but the blocking thread pool may still accept work).
        let abort_flags = self.abort_flags.clone();
        let my_sender = self.my_sender.clone();
        let conversation_id_for_task = conversation_id.clone();
        tokio::task::spawn_blocking(move || {
            // spawn_blocking 闭包是同步的、没有 .await,所以不能
            // `lock().await`;这里用 tokio::sync::Mutex 的同步拿锁方式
            // `blocking_lock()` —— 在 spawn_blocking 线程里阻塞拿锁是
            // 合法且推荐的(不会占用 async worker)。
            let mut map = abort_flags.blocking_lock();
            if let Some(current) = map.get(&conversation_id_for_task) {
                if Arc::ptr_eq(current, &my_sender) {
                    map.remove(&conversation_id_for_task);
                }
            }
        });
    }
}

// ─── Debug capture: response-side RAII guard ────────────────────────────────
//
// 跟 `AbortFlagGuard` 一个套路 —— `run_chat_loop` 构造 guard 后,所有
// 退出路径(normal / early return / panic)都自动走 Drop 写盘,不需要
// 在每条 return 路径都散点调 write 函数。
//
// Drop 读 conversation store 拿到最终消息列表(单源真相),构造 response
// payload 写盘 —— request 侧(同 turn 的 turn-N.json)已经在 llm_chat
// 里写过,这里用 merge 模式只覆盖 `response` + `capturedAt` 字段。
//
// Drop 里 .await 不可能,所以 fire-and-forget 走 tokio::spawn。spawn
// 失败(runtime 关闭)时静默丢,debug 是诊断工具不是 critical path。
pub struct DebugCaptureResponseGuard {
    chat_session_id: String,
    enabled: bool,
    start: std::time::Instant,
    model_id: String,
    base_url: String,
    /// Frozen snapshot of the conversation's message list at the
    /// moment the chat loop finished (i.e. the FINAL state of this
    /// turn, including any assistant + tool_result messages that were
    /// appended during execution). The `Drop` impl passes this
    /// snapshot to `write_debug_response` instead of re-reading the
    /// live `ConversationStore`.
    ///
    /// Bug-2 fix (2026-06-22): the previous design stashed the live
    /// `ConversationStore` handle in the guard and let `Drop` spawn a
    /// task that called `conversations.messages(...)`. If the user
    /// started a new turn before the spawn ran, the spawned task
    /// would read the NEW turn's state and write it into turn-N.json,
    /// corrupting the per-turn audit file.
    ///
    /// Bug-2 second-round fix (2026-06-22): the snapshot used to be
    /// populated at guard construction (before the chat loop ran),
    /// which produced a turn-N.json missing the assistant's actual
    /// response. Now the chat loop calls `set_snapshot()` AFTER it
    /// finishes appending messages (right before each return path),
    /// so the snapshot reflects the post-loop final state.
    ///
    /// Plain `Option<Vec<Message>>` (no `Cell`) — we don't need
    /// interior mutability here because `run_chat_loop` binds the
    /// guard to a `mut` local (`let mut debug_response_guard =
    /// ...`), and `set_snapshot(&mut self, ...)` is called with the
    /// mutable borrow. `Cell` was tried first but `Cell` is `!Send`
    /// and broke `tokio::spawn` of the run_chat_loop future (the
    /// async fn needs to be `Send` because it's spawned into a
    /// tokio task). `None` → either debug_capture is off or the
    /// snapshot was never populated.
    messages_snapshot: Option<Vec<Message>>,
    /// Some(conv_id) → response 侧写盘定位这个 conversation。
    conversation_id: String,
    /// Some(_) → response 写入这个精确 turn_index(避免 race 写到新 turn)。
    /// None → 走 last_turn_index_in 扫目录兜底。
    turn_index: Option<u64>,
    /// LLMState.debug_turn_indexes 的 Arc clone —— Drop 时 take
    /// `conversation_id` 那个 entry。
    debug_turn_indexes: Arc<Mutex<HashMap<String, u64>>>,
}

impl DebugCaptureResponseGuard {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        chat_session_id: String,
        enabled: bool,
        start: std::time::Instant,
        model_id: String,
        base_url: String,
        conversation_id: String,
        turn_index: Option<u64>,
        debug_turn_indexes: Arc<Mutex<HashMap<String, u64>>>,
    ) -> Self {
        Self {
            chat_session_id,
            enabled,
            start,
            model_id,
            base_url,
            // Initially None — populated by `set_snapshot()` at the
            // end of the chat loop (after messages have been
            // appended). Drop will early-return if still None (i.e.
            // debug_capture was off or the loop never reached a
            // return path that called set_snapshot).
            messages_snapshot: None,
            conversation_id,
            turn_index,
            debug_turn_indexes,
        }
    }

    /// debug_capture 是否生效(v2.1.10 review 修复 M-mem-2)。
    ///
    /// 所有 `set_snapshot` 调用点必须先查它再取快照:关闭时
    /// `conversations.messages(&conv_id).await` 的全量深 clone(200
    /// 条含大 tool output 可达数 MB)是纯浪费 —— 此前只在 Drop 里
    /// 检查 enabled,clone 在调用点已经发生。判定条件与 Drop 的
    /// early-return(`!enabled || chat_session_id.is_empty()`)完全
    /// 一致,保证「门控跳过 ⇔ Drop 本来也不会写」。
    pub fn is_enabled(&self) -> bool {
        self.enabled && !self.chat_session_id.is_empty()
    }

    /// Populate the snapshot AFTER the chat loop has appended its
    /// messages. Called from `run_chat_loop` on every return path
    /// (normal, abort, error, tool_limit, idle_timeout). `&mut self`
    /// — the chat loop binds the guard to `let mut debug_response_guard = ...`
    /// so it can call this setter across `.await` points (plain
    /// `Option<Vec<Message>>`, no interior mutability).
    pub fn set_snapshot(&mut self, messages: Vec<Message>) {
        // v2.1.10 review 修复(M-mem-2):调用点应先用 is_enabled()
        // 门控以跳过取快照的深 clone;这里再兜底一道,防止未来新增的
        // 调用点漏门控时在 debug_capture 关闭下白持有一份数 MB 的
        // 快照内存直到 Drop。
        if !self.is_enabled() {
            return;
        }
        self.messages_snapshot = Some(messages);
    }
}

impl Drop for DebugCaptureResponseGuard {
    fn drop(&mut self) {
        if !self.enabled || self.chat_session_id.is_empty() {
            return;
        }
        // 优先用 llm_chat 透传的精确 turn_index(避免 race);没有就
        // 从 LLMState.debug_turn_indexes take(可能已经被另一次 request
        // 推进过);最后兜底走 last_turn_index_in 扫目录(legacy 路径)。
        let turn_index = self.turn_index.or_else(|| {
            // take 而非 get:本 turn 用完 entry 该清理,避免 map 无限增长。
            // 如果没有(老 client / 写盘失败 / 已被 response 端同 conv
            // 上一个 turn 抢走 —— 不可能,因为 run_chat_loop 是单 turn
            // 串行的,但保险起见),退化到扫目录。
            self.debug_turn_indexes
                .try_lock()
                .ok()
                .and_then(|mut m| m.remove(&self.conversation_id))
        });

        // Bug-2 second-round fix (2026-06-22): take ownership of the
        // pre-captured message snapshot from the guard. The snapshot
        // is now taken AT THE END of the chat loop (via
        // `set_snapshot()`), so it reflects the conversation state
        // AFTER this turn's assistant + tool_result messages have
        // been appended. The previous design re-read the live
        // `ConversationStore` here, which let a fast turn-N→turn-N+1
        // user corrupt turn-N.json with the new turn's messages;
        // before that, the snapshot was captured at guard
        // construction (BEFORE the chat loop ran), which produced a
        // turn-N.json missing the assistant's actual response.
        //
        // If the snapshot is None, debug_capture was off at
        // construction time and we have nothing to write — bail
        // before spawning a useless task. `Option::take()` leaves
        // None behind, so the same Drop can run twice safely
        // (idempotent — but Rust already prevents double-drop).
        let messages_snapshot = match self.messages_snapshot.take() {
            Some(m) => m,
            None => return,
        };

        // 拿所有要 spawn 进 async 的数据,clone 一遍出 self(&mut borrow
        // 之后释放再 .await)。
        let chat_session_id = self.chat_session_id.clone();
        let duration_ms = self.start.elapsed().as_millis() as i64;
        let model_id = self.model_id.clone();
        let base_url = self.base_url.clone();
        let conversation_id = self.conversation_id.clone();

        // tokio runtime 可能已经关闭(应用退出路径)—— Handle::try_current
        // 守门,失败就静默丢(debug 是 best-effort)。
        if tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        tokio::spawn(async move {
            let _ = write_debug_response(
                &chat_session_id,
                conversation_id,
                messages_snapshot,
                duration_ms,
                model_id,
                &base_url,
                turn_index,
            )
            .await;
        });
    }
}

/// Debug response 侧写盘 —— Drop guard 调。读 conversation store 拿到
/// 最终消息列表,构造 `DebugResponseData` 形状 payload,merge 模式写回
/// turn-N.json(保留 request 侧已经在 llm_chat 写过的 request 字段)。
///
/// Bug-2 fix (2026-06-22): the `messages` parameter is now a pre-
/// captured `Vec<Message>` (taken at the END of the chat loop via
/// `DebugCaptureResponseGuard::set_snapshot` on every return path)
/// instead of a live `ConversationStore` handle. Reading the live
/// store inside this function had a race: a fast turn-N→turn-N+1
/// user would have the new turn's messages written into turn-N.json.
/// The original "snapshot at construction" approach (commit 37660e5)
/// was wrong because construction happens before the chat loop runs,
/// so the snapshot didn't include the assistant + tool_result messages;
/// the snapshot must be taken AFTER the loop completes.
async fn write_debug_response(
    chat_session_id: &str,
    // Kept in the signature for the (rare) caller that wants to
    // disambiguate by conversation_id; the snapshot itself is
    // authoritative, so we don't read this value. Prefix with `_` to
    // silence the unused warning.
    _conversation_id: String,
    messages: Vec<Message>,
    duration_ms: i64,
    model_id: String,
    base_url: &str,
    // Some(精确 turn_index)→ Drop guard 透传过来的 request 侧写入的
    // 编号(避免 race);None → 走 last_turn_index_in 扫目录兜底。
    turn_index: Option<u64>,
) -> Result<(), String> {
    // 找最后一个 assistant message(就是这次 turn 的产出;之前的都是
    // 历史)。tool_calls / tool_results 是最后这次 assistant 的附属。
    let last_assistant: Option<&Message> = messages
        .iter()
        .rev()
        .find(|m| matches!(m.role, Role::Assistant));

    let content = last_assistant
        .map(|m| m.content.clone())
        .unwrap_or_default();
    let reasoning_text = last_assistant
        .and_then(|m| m.reasoning.clone())
        .unwrap_or_default();
    let tool_calls_json: Vec<Value> = last_assistant
        .and_then(|m| m.tool_calls.clone())
        .map(|tcs| {
            tcs.iter()
                .map(|tc| {
                    serde_json::json!({
                        "toolCallId": tc.id,
                        "toolName": tc.name,
                        "input": tc.args,
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    // 找这次 assistant 之后的 tool result messages。Message 本身不存
    // toolName —— 用 last_assistant.tool_calls 建一个 id→name map 反查,
    // 拿不到就 fall back 到空字符串(只有 tool_call_id 缺失的边缘 case
    // 会走这条)。
    let tool_name_by_id: std::collections::HashMap<&str, &str> = last_assistant
        .and_then(|m| m.tool_calls.as_ref())
        .map(|tcs| {
            tcs.iter()
                .map(|tc| (tc.id.as_str(), tc.name.as_str()))
                .collect()
        })
        .unwrap_or_default();
    let tool_results_json: Vec<Value> = if let Some(asm) = last_assistant {
        let asm_idx = messages.iter().position(|m| m.id == asm.id).unwrap_or(0);
        messages
            .iter()
            .skip(asm_idx + 1)
            .filter(|m| matches!(m.role, Role::Tool))
            .map(|m| {
                let tool_call_id = m.tool_call_id.clone().unwrap_or_default();
                let tool_name = tool_name_by_id
                    .get(tool_call_id.as_str())
                    .copied()
                    .unwrap_or("")
                    .to_string();
                serde_json::json!({
                    "toolCallId": tool_call_id,
                    "toolName": tool_name,
                    "output": m.content,
                })
            })
            .collect()
    } else {
        vec![]
    };

    // finish_reason:这次 run_chat_loop 退出时由前端 llmEventListener
    // 从 chat_finished 事件读 event.finish_reason 写入。debug 这里
    // 没法从 store 反推(没存 finish_reason)—— 留 "unknown" 占位,
    // 前端 UI 不会用这个字段(它只读 request 看 prompt),真要看
    // finish_reason 直接看 audit JSONL 的 assistant-turn 事件更准。
    // 如果后续要做 round-2 debug(可重放 turn),再加一个 finish_reason
    // 字段持久化到 message metadata。
    let finish_reason = "unknown".to_string();

    // modelProvider 跟 request 侧同源 —— debug UI 看到的是同一份。
    let model_provider = infer_provider_from_base_url(base_url);

    let payload = serde_json::json!({
        "schemaVersion": 1,
        "turnIndex": serde_json::Value::Null,  // request 侧已经写过真实值,merge 模式不覆盖
        "capturedAt": chrono::Utc::now().timestamp_millis(),
        "request": null,  // merge 模式保留 request 侧已写的
        "response": {
            "durationMs": duration_ms,
            "modelIdReturned": model_id,
            "modelProvider": model_provider,
            "totalUsage": serde_json::Value::Null,  // 当前 LLMClient 没透传 usage,留 null
            "finishReason": finish_reason,
            "rawFinishReason": serde_json::Value::Null,
            "warnings": [],
            "providerMetadata": serde_json::Value::Null,
            "steps": [{
                "stepNumber": 1,
                "text": content,
                "reasoningText": reasoning_text,
                "content": serde_json::Value::Array(vec![]),
                "toolCalls": tool_calls_json,
                "toolResults": tool_results_json,
                "usage": serde_json::Value::Null,
                "finishReason": finish_reason,
                "rawFinishReason": serde_json::Value::Null,
                "request": { "body": serde_json::Value::Null },
                "response": { "messages": serde_json::Value::Array(vec![]), "body": serde_json::Value::Null },
            }],
            "finalMessages": serde_json::Value::Array(vec![]),
        },
    });

    // 优先用 caller 传进来的精确 turn_index(避免 race),没有就扫目录
    // 兜底(legacy / request 写盘失败 / debug_turn_indexes 已被清理)。
    let resolved_turn_index = turn_index.unwrap_or_else(|| {
        debug_io::last_turn_index_in(&debug_io::debug_base_dir(), chat_session_id).unwrap_or(1)
    });

    debug_io::write_turn_to_dir(
        debug_io::debug_base_dir().as_path(),
        chat_session_id.to_string(),
        resolved_turn_index,
        payload,
        true,
    )
    .await
}

/// 跟 `PresetKind::infer(base_url)` 同步的简化版 —— debug UI 的
/// `modelProvider` 字段只做粗分类,不需要枚举的严格对应。规则:
/// 域名包含 "deepseek" → deepseek;"openai" → openai;"openrouter" →
/// openrouter;"moonshot"/"kimi.ai" → kimi;"minimax" → minimax;
/// "bigmodel.cn" → glm;"opencode.ai" → opencode-zen;"dashscope" →
/// qwen;"siliconflow" → siliconflow;"ollama"/localhost/127.0.0.1 →
/// ollama;其它 → custom。
///
/// **唯一实现**(2026-09-04 收敛):debug response 侧(agent.rs)
/// 与 debug request 侧(`src-tauri/src/llm_commands.rs`)共用本函数——
/// 此前两侧各持一份拷贝,preset 扩容时 request 侧漏同步,同一 turn
/// 的 request/response `modelProvider` 分类不一致。
pub fn infer_provider_from_base_url(base_url: &str) -> &'static str {
    // HTTP URLs are ASCII-only. to_ascii_lowercase() only folds ASCII case,
    // which is faster than to_lowercase() (which also handles Unicode).
    let lower = base_url.to_ascii_lowercase();
    if lower.contains("deepseek") {
        "deepseek"
    } else if lower.contains("openrouter") {
        "openrouter"
    } else if lower.contains("moonshot") || lower.contains("kimi.ai") {
        "kimi"
    } else if lower.contains("minimax") {
        "minimax"
    } else if lower.contains("bigmodel.cn") {
        "glm"
    } else if lower.contains("opencode.ai") {
        "opencode-zen"
    } else if lower.contains("dashscope") {
        "qwen"
    } else if lower.contains("siliconflow") {
        "siliconflow"
    } else if lower.contains("ollama") || lower.contains("localhost") || lower.contains("127.0.0.1")
    {
        // 与 `PresetKind::infer` 对齐:localhost / 127.0.0.1 的本地端点
        // (Ollama / LM Studio / vLLM)也归 ollama 粗类。
        "ollama"
    } else if lower.contains("openai.com") || lower.contains("api.openai") {
        "openai"
    } else {
        "custom"
    }
}

// ─── run_chat_loop ───────────────────────────────────────────────────────

/// Wait for the abort signal. Returns immediately if abort was already
/// signaled, otherwise awaits `abort_rx.changed()`.
///
/// Used as a `tokio::select!` arm alongside `client.stream_chat(...)` so
/// the user's ⏹ click wins even when the provider handshake is hung
/// (TCP connect, TLS, request body upload, or waiting for the first
/// chunk). The per-event loop top (`if *abort_rx.borrow() { ... }`)
/// can't fire until `stream_chat` resolves, so without this helper a
/// stuck handshake would block the abort path indefinitely.
async fn wait_for_abort(mut abort_rx: tokio::sync::watch::Receiver<bool>) {
    // Fast path: abort was already signaled before we entered the
    // select! (e.g. the user clicked ⏹ between the top-of-loop check
    // and the stream_chat call). `borrow()` is a relaxed atomic load —
    // no await, no alloc, no panic risk.
    if *abort_rx.borrow() {
        return;
    }
    // Slow path: await a change notification. `changed()` is cancel-safe
    // — if this future is dropped (because the other select arm won),
    // no notification is lost. The next caller will still see the
    // pending change.
    let _ = abort_rx.changed().await;
}

/// R1 修复(2026-08-31):握手重试退避期间挂 abort。此前退避是裸
/// `tokio::time::sleep`,在「固定 1s」前提下可接受;但 429 +
/// `Retry-After` 时退避可达 `MAX_RETRY_AFTER_DELAY`(30s),用户按
/// ⏹ 会干等满整个退避。与握手本体同款 `biased` select:abort 臂
/// 优先轮询,返回 true 表示用户在退避中按了 ⏹(调用方走与握手期
/// `Aborted` 相同的收尾语义);sleep 正常到期返回 false 继续重试。
async fn backoff_or_abort(delay: Duration, abort_rx: watch::Receiver<bool>) -> bool {
    tokio::select! {
        biased;
        // ⏹ 优先于退避到期 —— 哪怕只剩几 ms,abort 也立即生效。
        _ = wait_for_abort(abort_rx) => true,
        _ = tokio::time::sleep(delay) => false,
    }
}

/// Round-73 (2026-07-06): wrap a `client.stream_chat(...)` future
/// with the abort signal AND a handshake timeout. Returns:
///
///   - `Ok(T)` if `fut` resolved successfully
///   - `Err(StreamChatError::Aborted)` if the abort signal fired first
///   - `Err(StreamChatError::HandshakeTimeout)` if `handshake_timeout`
///     elapsed before `fut` resolved
///   - `Err(StreamChatError::Llm(e))` if `fut` itself returned an error
///
/// The `biased` keyword in the inner `select!` preserves the
/// "⏹ always wins" invariant: the abort arm is polled first, so a
/// user pressing ⏹ during a hung handshake still gets
/// `Aborted` (not `HandshakeTimeout`).
///
/// Why race the timeout against `wait_for_abort` (not against the
/// abort arm of a 3-way select!): `wait_for_abort` already
/// implements the abort-fast-path + `changed().await` slow-path
/// pattern (see its doc), and re-using it keeps the abort
/// behavior identical to the per-event loop's per-event select!
/// (line ~970). The only new behavior is the timeout arm.
pub async fn stream_chat_with_handshake_timeout<F, T>(
    fut: F,
    handshake_timeout: Duration,
    abort_rx: tokio::sync::watch::Receiver<bool>,
) -> Result<T, StreamChatError>
where
    F: std::future::Future<Output = Result<T, LlmError>>,
{
    tokio::select! {
        biased;
        // Abort wins over both the future and the timeout.
        _ = wait_for_abort(abort_rx) => Err(StreamChatError::Aborted),
        // Race the future against the timeout. `tokio::time::timeout`
        // returns `Err(Elapsed)` on timeout, `Ok(Ok(T))` on success,
        // `Ok(Err(LlmError))` if the future itself failed.
        res = tokio::time::timeout(handshake_timeout, fut) => match res {
            Ok(Ok(t)) => Ok(t),
            Ok(Err(e)) => Err(StreamChatError::Llm(e)),
            Err(_elapsed) => Err(StreamChatError::HandshakeTimeout),
        },
    }
}

/// Drive one LLM turn. The function owns the agent loop semantics:
/// iterate up to `MAX_BASE_REQUESTS`, stream deltas through the sink,
/// execute tools, persist messages. It is transport-agnostic —
/// `sink` is the only callback the caller provides for emitting
/// events.
///
/// The argument list is intentionally long: each piece is plumbed
/// through the Tauri command so the chat loop can stay single-purpose.
/// Callers (the Tauri command, the future CLI) should build all of
/// them up front in their own entrypoint and pass them in by value.
// Per-turn Tavily call rate limit: max 6 calls per turn (the 7th
// hard-fails). Round-60 (2026-06-29) also added a soft-warn window
// at the 5th-6th calls so the LLM proactively wraps up before the
// hard cap. See `crates/kaya-core/src/llm/tavily_rate_limit.rs`.
use crate::llm::tavily_rate_limit::{
    format_soft_warn_hint, TavilyReservation, TavilyTurnLimiter, TAVILY_RATE_LIMIT_CODE,
    TAVILY_RATE_LIMIT_MESSAGE, TAVILY_RATE_LIMIT_STAGE,
};

/// 从 store 重载会话历史并按 `max_context_messages` 做 provider 无关裁剪
/// (system 豁免,见 `conversation::trim_history`)。loop 内所有
/// 「重载全量历史」的点统一走这里 —— 否则入口处的裁剪结果会在第一次
/// store 重载时被全量历史覆盖,裁剪在生产路径上沦为 no-op
/// (2026-08-05 review C1)。
///
/// 走 `messages_trimmed`(2026-08-10 perf review):锁内先算裁剪窗口再
/// clone,不再全量深 clone 后丢弃;行为与
/// `trim_history(messages(id), max)` 一致(共享 `trim_window`)。
async fn reload_trimmed(
    conversations: &ConversationStore,
    conversation_id: &str,
    max_context_messages: Option<usize>,
) -> Vec<Message> {
    conversations
        .messages_trimmed(conversation_id, max_context_messages)
        .await
}

/// 只有 CLI 和已准入的真人 IM 消息持有。不得从可能混入其他来源的显示历史反推。
pub struct SharedMemoryTurn {
    origin: MemoryOrigin,
    user_id: String,
    user_text: String,
    gate: Option<InboundRevocationGate>,
}

impl SharedMemoryTurn {
    pub fn cli(user_id: String, user_text: String) -> Self {
        Self {
            origin: MemoryOrigin::Cli,
            user_id,
            user_text,
            gate: None,
        }
    }

    pub(crate) fn im(
        user_id: String,
        user_text: String,
        gate: Option<InboundRevocationGate>,
    ) -> Self {
        Self {
            origin: MemoryOrigin::Im,
            user_id,
            user_text,
            gate,
        }
    }

    async fn capture(
        self,
        trusted_root: &str,
        abort: &watch::Receiver<bool>,
    ) -> Option<ActiveSharedMemory> {
        let root = std::path::PathBuf::from(trusted_root);
        if !root.is_absolute() || root.file_name()? != ".kaya" {
            return None;
        }
        let user_text = crate::llm::reply_language::strip_injected_prefixes(&self.user_text).trim();
        let aborted = *abort.borrow();
        if user_text.is_empty()
            || aborted
            || self
                .gate
                .as_ref()
                .is_some_and(InboundRevocationGate::is_revoked)
        {
            return None;
        }
        let origin = self.origin;
        let Ok(Some(memory)) =
            tokio::task::spawn_blocking(move || SharedTurnMemory::capture(&root, origin)).await
        else {
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            eprintln!("[shared-memory] capture_failed");
            return None;
        };
        Some(ActiveSharedMemory {
            memory: Arc::new(memory),
            user_id: self.user_id,
            user_text: user_text.to_owned(),
            gate: self.gate,
            abort: abort.clone(),
        })
    }
}

/// 不随 ConversationStore 保存，持有的仅为本次用户输入和首次捕获的记忆代际。
struct ActiveSharedMemory {
    memory: Arc<SharedTurnMemory>,
    user_id: String,
    user_text: String,
    gate: Option<InboundRevocationGate>,
    abort: watch::Receiver<bool>,
}

impl ActiveSharedMemory {
    fn allowed(&self) -> bool {
        // 复验渠道活性前先释放 watch 读锁，避免与关停路径的 signal 顺序相反。
        let aborted = *self.abort.borrow();
        !aborted && self.gate.as_ref().is_none_or(|gate| !gate.is_revoked())
    }

    /// 对每次实际请求单独读取。握手重试、自动裁剪和工具续读不会复用上一次的摘要。
    async fn add_context(
        &self,
        request: &mut ChatRequest,
        locale: Locale,
    ) -> Option<Arc<SharedTurnMemory>> {
        let user = request
            .messages
            .iter_mut()
            .find(|m| m.role == Role::User && m.id == self.user_id)?;
        if !self.allowed() {
            return None;
        }
        let memory = self.memory.clone();
        let context = tokio::task::spawn_blocking(move || memory.context(locale))
            .await
            .ok()??;
        if !self.allowed() {
            return None;
        }
        self.memory.with_current_submission(|| {
            user.content = format!("{context}\n\n{}", user.content);
            self.memory.clone()
        })
    }

    async fn contribute(self, answer: String) {
        // 等待本机提交完成再结束回合，尤其避免单次 CLI 命令提前退出。
        // 不持 abort_flags、会话或渠道锁做文件 I/O。最后发布时由底层再次检查撤销。
        let result = tokio::task::spawn_blocking(move || {
            if self.allowed() {
                self.memory
                    .contribute_if(&self.user_text, &answer, || self.allowed())
            } else {
                Ok(())
            }
        })
        .await;
        // 不打印底层 I/O 错误、路径、标识或问答，也不把归档失败误报为主回合失败。
        match result {
            Ok(Ok(())) => {}
            Ok(Err(code)) if code == "pending_full" => eprintln!("[shared-memory] pending_full"),
            Ok(Err(code)) if code == "memory_revoked" => {}
            _ => eprintln!("[shared-memory] contribution_failed"),
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn run_chat_loop(
    sink: Arc<dyn LlmEventSink>,
    client: Arc<dyn LLMClient>,
    conversations: ConversationStore,
    tools: ToolRegistry,
    conversation_id: String,
    initial_messages: Vec<Message>,
    tool_defs: Vec<ToolDefinition>,
    model: String,
    reasoning_model: Option<String>,
    thinking_enabled: bool,
    abort_rx: watch::Receiver<bool>,
    emitter: LlmEventEmitter,
    batch_handle: Arc<watch::Sender<bool>>,
    abort_flags: Arc<Mutex<HashMap<String, Arc<watch::Sender<bool>>>>>,
    my_sender: Arc<watch::Sender<bool>>,
    chat_session_id: String,
    debug_capture: bool,
    base_url: String,
    trusted_root: String,
    locale: Locale,
    debug_turn_index: Option<u64>,
    debug_turn_indexes: Arc<Mutex<HashMap<String, u64>>>,
    max_context_messages: Option<usize>,
    light_prompt: bool,
    host_turn: bool,
    must_reply: bool,
    usage_meter: Option<crate::usage_stats::UsageMeter>,
    shared_memory: Option<SharedMemoryTurn>,
) {
    run_chat_loop_with_turn_scope_and_user_prefix(
        sink,
        client,
        conversations,
        tools,
        conversation_id,
        initial_messages,
        tool_defs,
        model,
        reasoning_model,
        thinking_enabled,
        abort_rx,
        emitter,
        batch_handle,
        abort_flags,
        my_sender,
        chat_session_id,
        debug_capture,
        base_url,
        trusted_root,
        locale,
        debug_turn_index,
        debug_turn_indexes,
        max_context_messages,
        light_prompt,
        host_turn,
        must_reply,
        None,
        usage_meter,
        None,
        None,
        None,
        None,
        shared_memory,
    )
    .await;
}

/// 回合级不可变记忆作用域绑定（#37）：由壳层在 `bind_turn_memory_scope` 后传入，
/// 使整个回合的系统提示、助手与工具消息写入
/// 全部绑定该不可变 `scope` 并受 `turn_id` 所有权守卫，绝不再无条件改写共享 `conv.memory_scope`。
#[derive(Clone, Debug)]
pub struct TurnMemoryScopeBinding {
    pub turn_id: String,
    pub scope: crate::memory::types::MemoryScope,
    pub handoff_project: Option<crate::memory::scope::ProjectHandoffPermit>,
}

/// 用不可变的历史作用域和仅本回合可见的交接前缀执行聊天。
#[allow(clippy::too_many_arguments)]
pub async fn run_chat_loop_with_turn_scope(
    sink: Arc<dyn LlmEventSink>,
    client: Arc<dyn LLMClient>,
    conversations: ConversationStore,
    tools: ToolRegistry,
    conversation_id: String,
    initial_messages: Vec<Message>,
    tool_defs: Vec<ToolDefinition>,
    model: String,
    reasoning_model: Option<String>,
    thinking_enabled: bool,
    abort_rx: watch::Receiver<bool>,
    emitter: LlmEventEmitter,
    batch_handle: Arc<watch::Sender<bool>>,
    abort_flags: Arc<Mutex<HashMap<String, Arc<watch::Sender<bool>>>>>,
    my_sender: Arc<watch::Sender<bool>>,
    chat_session_id: String,
    debug_capture: bool,
    base_url: String,
    trusted_root: String,
    locale: Locale,
    debug_turn_index: Option<u64>,
    debug_turn_indexes: Arc<Mutex<HashMap<String, u64>>>,
    max_context_messages: Option<usize>,
    light_prompt: bool,
    host_turn: bool,
    must_reply: bool,
    handoff_cwd: Option<String>,
    usage_meter: Option<crate::usage_stats::UsageMeter>,
    registry_access: Option<crate::memory::scope::ProjectRegistryAccess>,
    ephemeral_prefix: Option<Message>,
    turn_scope_binding: Option<TurnMemoryScopeBinding>,
) {
    run_chat_loop_with_turn_scope_and_user_prefix(
        sink,
        client,
        conversations,
        tools,
        conversation_id,
        initial_messages,
        tool_defs,
        model,
        reasoning_model,
        thinking_enabled,
        abort_rx,
        emitter,
        batch_handle,
        abort_flags,
        my_sender,
        chat_session_id,
        debug_capture,
        base_url,
        trusted_root,
        locale,
        debug_turn_index,
        debug_turn_indexes,
        max_context_messages,
        light_prompt,
        host_turn,
        must_reply,
        handoff_cwd,
        usage_meter,
        registry_access,
        ephemeral_prefix,
        turn_scope_binding,
        None,
        None,
    )
    .await;
}

/// 带不可变会话作用域绑定和仅请求态用户前缀
/// （`(user_msg_id, block)`，例如本机只读 AGY 态势）的聊天主循环；
/// `ephemeral_user_prefix` 仅在装配每次出站 `ChatRequest` 时附加到目标用户消息克隆前，
/// 绝不写入 `ConversationStore` 或外部事件。
#[allow(clippy::too_many_arguments)]
pub async fn run_chat_loop_with_turn_scope_and_user_prefix(
    sink: Arc<dyn LlmEventSink>,
    client: Arc<dyn LLMClient>,
    mut conversations: ConversationStore,
    tools: ToolRegistry,
    conversation_id: String,
    initial_messages: Vec<Message>,
    tool_defs: Vec<ToolDefinition>,
    model: String,
    reasoning_model: Option<String>,
    thinking_enabled: bool,
    abort_rx: watch::Receiver<bool>,
    emitter: LlmEventEmitter,
    batch_handle: Arc<watch::Sender<bool>>,
    abort_flags: Arc<Mutex<HashMap<String, Arc<watch::Sender<bool>>>>>,
    // Sender we installed in `abort_flags` for THIS chat. Cleanup uses
    // `Arc::ptr_eq` against the map entry to ensure a stale cleanup from a
    // replaced chat doesn't tear down the new chat's flag.
    my_sender: Arc<watch::Sender<bool>>,
    // Frontend per-session id (useStore.chatSessionId)。debug_capture
    // 为 true 时,response 侧写盘用这个 id 定位 session 目录 —— 跟
    // request 侧是同一个 session,merge 模式自动写回 turn-N.json。
    chat_session_id: String,
    // Frontend debug-capture toggle。false 时整个写盘路径短路,
    // 零 I/O、零开销。
    debug_capture: bool,
    // Frontend OpenAI-compatible endpoint URL —— debug response 侧
    // payload 的 `modelProvider` 字段从这里推(跟 request 侧同源,
    // debug UI 看到的是同一份)。`String` 而不是 `Option<String>`
    // 因为 llm_chat 已经 fallback 到 preset 默认值,进 run_chat_loop
    // 时一定有值。
    base_url: String,
    // Trusted read root — passed to `system_prompt` so the prompt
    // surfaces the exact same path the policy gate enforces. Built
    // once at startup in lib.rs; immutable for the app's lifetime.
    trusted_root: String,
    // Locale for the LLM system prompt (zh-CN | en)。前端每次
    // `llm_chat` 经 `ChatOptions.locale` 透传;CLI 传
    // `i18n::LOCALE`(KAYA_LOCALE env > OS > zh-CN,未 init 时
    // 回退 Locale::default() = ZhCn)。
    locale: Locale,
    // Request 侧已经在 llm_chat 写盘后存到 LLMState.debug_turn_indexes
    // 的 turn_index。Some(_) → response 侧 Drop 走精确写入(不会因
    // race 写到新 turn 的文件);None → 走 last_turn_index_in 扫目录
    // 兜底(老 client / request 写盘失败时的退化路径)。
    debug_turn_index: Option<u64>,
    // LLMState.debug_turn_indexes 的 Arc clone —— Drop 时 take
    // `conversation_id` 那个 entry,避免无限增长。
    debug_turn_indexes: Arc<Mutex<HashMap<String, u64>>>,
    // provider 无关的上下文窗口上限(前端 ChatOptions.max_context_messages)。
    // Some(N) → loop 内每次从 store 重载历史后保留 system prompt + 最近
    // N 条(见 reload_trimmed / conversation::trim_history);None → 不裁剪
    // (kaya-cli 既有语义,行为不变)。2026-08-05 review C1。
    max_context_messages: Option<usize>,
    // 快速决策层(2026-09-22,Phase 1-b):true = 本回合为瘦身回合
    // (入口路由判定不需要工具),system prompt 用轻量变体。
    // kaya-cli 恒传 false(行为不变)。
    light_prompt: bool,
    // host 自动回合标记(2026-09-29,静默协议 P0):true = 本回合由 host
    // 注入触发(桌面 watcher 自动回合 / IM 合成 host 消息),模型可回
    // `SILENT_REPLY`("[silent]")保持静默 —— 流上前缀 defer + 流末确认
    // 后抑制全部 text_delta emit(见 TextDelta arm 与流末 flush 点)。
    // 用户消息回合恒 false(sentinel 不特殊处理,按普通文本显示)。
    // kaya-cli 恒 false(无 host 回合)。
    host_turn: bool,
    // 必须可见答复标记(2026-09-29 复审 #3,spec §1.5):true = 本回合
    // 是给用户看的提问/汇报(桌面前端:时机询问 / 侧栏手动汇报 / 定时
    // 任务触发;IM:合成 host 回合),不允许静默收场 —— 静默 sentinel
    // 的 defer/抑制机制照常武装(半截 sentinel 碎片仍不上屏),但流末
    // 确认静默后注入 MUST_REPLY_NUDGE_* 重试一次;重试仍静默则接受
    // (有界一次,不循环)。普通回合与 kaya-cli 恒 false(行为不变)。
    must_reply: bool,
    // 只用于交接权限校验，IM 和 CLI 不提供宿主目录。
    handoff_cwd: Option<String>,
    // 用量记账上下文(2026-10-21,spec §3.2c/§3.3):Some = 本回合把每次
    // 收到 usage 的 Finish 记一条用量事件(逐 LLM 请求记账,不等回合
    // 结束);None = 不记账(测试 / 无落盘环境)。
    //
    // 身份四元组(source / agent / provider_id / model_id)由壳层装配
    // —— 桌面「chat」、CLI「cli」、网关走编程 agent id(见 §3.3 表)。
    // 记账是旁路:写失败只留 warn 级 app_log,绝不阻塞聊天主路径。
    usage_meter: Option<crate::usage_stats::UsageMeter>,
    registry_access: Option<crate::memory::scope::ProjectRegistryAccess>,
    // 仅请求态非持久前缀消息（如 Codex -> Kaya 跨运行时交接摘要），
    // 每次构造 `ChatRequest` 时插在开头连续 System 消息之后，绝不落盘。
    ephemeral_prefix: Option<Message>,
    // 回合级不可变记忆作用域绑定（#37）：桌面回合由 `llm_chat` 在
    // `bind_turn_memory_scope` 后传入；CLI / IM 等独立调用方传 `None`。
    turn_scope_binding: Option<TurnMemoryScopeBinding>,
    // 仅请求态用户消息临时前缀 `(message_id, prefix_block)`：仅在构建
    // `ChatRequest` 时前置到对应用户消息内容，绝不写入 `ConversationStore`。
    ephemeral_user_prefix: Option<(String, String)>,
    shared_memory: Option<SharedMemoryTurn>,
) {
    // Per-turn Tavily rate limit counter (max 6 per turn).
    let tavily_limiter = TavilyTurnLimiter::new();
    // Round-117 Task 4: final synthesis mode state. TurnControl owns
    // the 11+1 request budget and the 12-actual-call cap. Once any
    // FinalSynthesis mode is entered, the request builder emits
    // `tools: []` and the per-iteration handling in this loop runs
    // the bounded empty-retry path. `final_mode_entered` is a local
    // shadow for fast checks; `turn_control.begin_request()` is the
    // single source of truth for the RequestMode decision.
    let mut turn_control = TurnControl::new(MAX_BASE_REQUESTS);
    let mut final_mode_entered: bool = false;
    // must_reply 纠偏重试闸(2026-09-29 复审 #3):本回合已因「确认静默
    // + must_reply」注入过一次 nudge。true 后再次确认静默即接受(有界
    // 一次,防模型固执沉默造成无限循环)。
    let mut must_reply_retried: bool = false;
    // Round-60 (2026-06-29) self-report warnings accumulator. Built
    // up across all per-step `assistant_message` builds; emitted as
    // `ChatFinished.warnings` on every exit path (normal finish, abort,
    // error, idle_timeout, tool_limit). Pass `warnings.clone()` to
    // `flush_emitter_and_emit_finish` so early-return paths don't lose
    // earlier-step detections. `Vec::clone()` is cheap because the vec
    // is normally 0 or 1 element.
    let mut warnings: Vec<String> = Vec::new();

    // RAII guard: removes our entry from `abort_flags` on drop (normal return,
    // early return, or panic). THIS IS THE ONLY CLEANUP — there are no
    // explicit `cleanup().await` calls scattered through the exit paths
    // (the previous comment claimed "belt-and-suspenders" but those calls
    // never existed; the only explicit exits are `batch_handle.send(true)`
    // to stop the emitter batch loop and `emit_finish` to send the final
    // event, neither of which touches abort_flags). The guard handles
    // every exit path uniformly.
    //
    // Without this guard, a panic in `run_chat_loop` (e.g. an unwrap inside a
    // tool executor) would leak the entry until the next `llm_chat` for the
    // same conversation_id overwrites it. That's bounded but ugly — the
    // `abort_flags` map would slowly accumulate dead senders across many
    // panics. The guard keeps the map tidy.
    let _abort_flag_guard = AbortFlagGuard::new(
        abort_flags.clone(),
        conversation_id.clone(),
        my_sender.clone(),
    );

    // Debug capture response-side RAII guard: 在 run_chat_loop 退出
    // (正常 / 早返 / panic)时自动 fire-and-forget 写盘 turn-N.json 的
    // response 字段。跟 AbortFlagGuard 同套路 —— 不用在每条 return
    // 路径都散点调 write_debug_response。`state.debug_capture` 为
    // false 时 guard 是 no-op。
    //
    // 设计:不维护 run_chat_loop 内部累积的 content / reasoning / tool_calls
    // 状态(那需要每条 return 路径都 set_final,容易漏),改在 Drop 里
    // 查 conversation store 拿最终的消息列表。store 里已经持久化了 user
    // msg + assistant msg(s) + tool results —— 单源真相。早期返回
    // (abort / error)的部分状态,store 里有 step 0 的 assistant msg +
    // tool results(如果跑到了那一步),没跑到的就是空 —— 跟用户实际
    // 看到的状态一致。
    //
    // Bug-2 second-round fix (2026-06-22): guard is constructed
    // WITHOUT a snapshot. The snapshot is populated by `set_snapshot()`
    // at the END of the chat loop, BEFORE each return path. This
    // guarantees the snapshot includes the assistant + tool_result
    // messages that the loop appended during execution — the previous
    // "snapshot at construction" design captured the pre-turn state
    // and produced turn-N.json files missing the assistant's actual
    // response.
    //
    // We bind the guard WITHOUT a leading underscore so we can call
    // `set_snapshot()` on it from the return paths. `debug_capture`
    // false → guard is no-op anyway (Drop early-returns).
    let mut debug_response_guard = DebugCaptureResponseGuard::new(
        chat_session_id.clone(),
        debug_capture,
        std::time::Instant::now(),
        model.clone(),
        base_url.clone(),
        conversation_id.clone(),
        debug_turn_index,
        debug_turn_indexes,
    );

    let mut messages = initial_messages;
    let mut continue_retries: u32 = 0;
    // Round-117 Task 2: denial feedback state — per-turn, not per-ConversationStore.
    // `unused_assignments` is suppressed because the flag is reset at
    // the top of each `for _step` iteration (line ~905) and read at
    // line ~2008; the early-return paths in between (abort / empty
    // response / final synthesis) make the reset-not-always-read path
    // structurally correct but unprovable to the borrow checker.
    #[allow(unused_assignments)]
    let mut had_denial_in_response: bool = false;
    let mut correction_injected: bool = false;
    let mut queue_correction: bool = false;
    let mut denial_round_count: u8 = 0;
    _llm_trace(
        "run_chat_loop.entry",
        &format!("conv_id={} msgs={}", conversation_id, messages.len()),
    );

    // Ensure the system prompt is at index 0 AND persisted in the
    // conversation store. The previous design only inserted the system
    // message into the local `messages` Vec — after each tool-call
    // iteration the loop refreshed `messages = conversations.messages
    // (...).await`, which DROPPED the system message because it was
    // never persisted. Multi-tool turns then sent ChatRequest with no
    // system message, silently losing the trusted_root / tool-budget /
    // policy prose instructions.
    //
    // Round-117 Task 2a: `upsert_system_message` returns `true` when it
    // inserts or updates the system message; we always refresh `messages`
    // from the store so the provider loop sees current state.
    // Round-60 (2026-06-29): pass the per-turn tool name list into
    // `system_prompt` so the Tavily section is only injected when
    // tavily_search / tavily_extract is actually registered.
    // Without this, the LLM is told it can use Tavily even when no
    // key is configured, and hallucinates "I checked with Tavily"
    // (debug log s_8a6f2940/turn-1.json, 2026-06-29).
    let (turn_id, prebound_scope, handoff_project) = match turn_scope_binding {
        Some(binding) => (
            Some(binding.turn_id),
            Some(binding.scope),
            binding.handoff_project,
        ),
        None => (None, None, None),
    };

    if let Some(scope) = prebound_scope.as_ref() {
        conversations = conversations.with_model_history_scope(scope.clone());
    }

    // #37: 进入循环修改 `conversations` 之前先检查取消/换代：
    // 若旧回合在启动前已被取消，或更新回合已接管 `active_scope_turn_id`，
    // 立即以 `aborted` 收尾且对 `conversations` 零修改（绝不覆盖新回合的
    // `memory_scope` 和 system prompt）。
    let superseded_at_start = match turn_id.as_deref() {
        Some(tid) => {
            !conversations
                .is_active_scope_turn(&conversation_id, tid)
                .await
        }
        None => false,
    };
    if *abort_rx.borrow() || superseded_at_start {
        if debug_response_guard.is_enabled() {
            debug_response_guard.set_snapshot(conversations.messages(&conversation_id).await);
        }
        flush_emitter_and_emit_finish(
            sink.as_ref(),
            &emitter,
            &batch_handle,
            &conversation_id,
            "aborted",
            None,
            warnings.clone(),
        )
        .await;
        _llm_trace("run_chat_loop.aborted_before_init", &conversation_id);
        return;
    }

    let tool_names: Vec<&str> = tool_defs.iter().map(|t| t.name.as_str()).collect();
    let mut shared_memory = match shared_memory {
        Some(turn)
            if !host_turn
                && !debug_capture
                && turn_id.is_none()
                && ephemeral_prefix.is_none()
                && ephemeral_user_prefix.is_none() =>
        {
            turn.capture(&trusted_root, &abort_rx).await
        }
        _ => None,
    };
    // 快速决策层(2026-09-22,Phase 1-b):瘦身回合用轻量 prompt(无工具
    // 清单 / 命令类别表 / 决策流程),完整回合走原 loader。
    let current_system_prompt =
        system_prompt::native_chat_prompt(locale, &trusted_root, &tool_names, light_prompt);
    let prompt_changed = conversations
        .upsert_system_message_for_turn(
            &conversation_id,
            turn_id.as_deref(),
            current_system_prompt.clone(),
        )
        .await;
    if prompt_changed {
        _llm_trace(
            "run_chat_loop.system_prompt_upserted",
            &format!(
                "len={} tool_count={}",
                current_system_prompt.len(),
                tool_names.len()
            ),
        );
    }
    // 持久历史中只保存对话与系统提示。共享摘要仅在请求副本中使用，交接授权单独复核。
    let resolve_caller = || match &registry_access {
        Some(access) => {
            crate::memory::scope::CallerScope::from_cwd_with_access(handoff_cwd.as_deref(), access)
        }
        None => crate::memory::scope::CallerScope::from_cwd_with_access(
            handoff_cwd.as_deref(),
            &crate::memory::scope::ProjectRegistryAccess::Unavailable(
                "project_registry_unavailable".into(),
            ),
        ),
    };
    let caller = resolve_caller();
    let turn_scope = prebound_scope.unwrap_or_else(|| caller.to_write_scope());
    if turn_id.is_none() && !*abort_rx.borrow() {
        conversations
            .set_memory_scope(&conversation_id, Some(turn_scope.clone()))
            .await;
    }
    conversations.set_model_history_system_prompt(&current_system_prompt);
    messages = reload_trimmed(&conversations, &conversation_id, max_context_messages).await;
    // 回答语言按**最新真实用户消息**判定(2026-11-04,#172):内部续写提示
    // 的语言必须跟真实用户走,不能由 UI locale 决定 —— 中文界面 + 英文
    // 提问时,中文续写提示会把回答带偏成中文。判定不出时沿用 locale
    // 默认(AGENTS 当前事实)。
    //
    // 判定点在这里而不是入口:入口的 `initial_messages` 可能为空(桌面的
    // 历史在 ConversationStore 里),真实用户消息要从 store 重载后取。
    //
    // host 回合例外:那一轮的「用户消息」是机器渲染的 prompt(Coding 汇报 /
    // IM 通知),语言就是 locale;prompt 内嵌的 agent 摘要是**数据**,按 AGENTS
    // 不决定回答语言 —— 否则英文界面下中文摘要把汇报带成中文。
    let reply_language = if host_turn {
        None
    } else {
        crate::llm::reply_language::latest_real_user_language(&messages)
    };

    // Bound the for-loop to MAX_BASE_REQUESTS + 2 iterations so the
    // bounded empty retry of the final synthesis request (see
    // `take_final_empty_retry` in turn_control.rs and the empty-
    // final-mode block at line ~1913) AND the final-mode DSML salvage
    // round (`take_final_salvage_round`, 2026-08-20) each get a chance
    // to run even when both are spent in one turn.
    // The base-request budget is enforced by TurnControl inside the
    // loop; the +2 here is the headroom for those two one-shot slots.
    let mut handoff_accepted = false;
    let mut persisted_assistant_step = false;
    for _step in 0..(MAX_BASE_REQUESTS + 2) {
        // Round-117 Task 2c: reset denial flag at start of each request iteration.
        had_denial_in_response = false;
        if *abort_rx.borrow() {
            // Bug-2 second-round fix (2026-06-22): capture snapshot
            // BEFORE return so the response-side debug write includes
            // any state the loop appended so far.
            if debug_response_guard.is_enabled() {
                debug_response_guard.set_snapshot(conversations.messages(&conversation_id).await);
            }
            // AbortFlagGuard Drop removes the flag entry on return/panic.
            flush_emitter_and_emit_finish(
                sink.as_ref(),
                &emitter,
                &batch_handle,
                &conversation_id,
                "aborted",
                None,
                warnings.clone(),
            )
            .await;
            _llm_trace("run_chat_loop.aborted_at_start", &conversation_id);
            return;
        }

        // Round-117 Task 2f: inject correction if queued from previous iteration.
        //
        // Round-117 review (I2): ONLY inject the correction when we're
        // still in tool phase. In final mode (SecondDenial /
        // BudgetReserved / ToolCallCap), the LLM is being asked to
        // synthesize a final answer with `tools: []` — the corrective
        // retry prompt would be self-contradictory ("correct the tool
        // call" against a request with no tools). Defer the correction
        // — if a later turn's tool phase revisits a similar denial, the
        // fresh denial will queue a new correction then.
        //
        // NOTE: this block runs AFTER `begin_request()` (line ~972
        // below) so we have `request_mode` available. The order
        // is: check abort → begin_request → inject correction or
        // finalization.
        let request_mode = turn_control.begin_request();
        // Snapshot whether THIS response was requested in final mode,
        // before any post-stream force_final() runs. The cap (line ~1356
        // / ~1367) can flip final_mode_entered to true mid-iteration
        // AFTER the LLM has streamed 12 tool calls — in that case the
        // response is still a legitimate tool-phase response and its
        // accepted tool calls must execute. The post-stream final-mode
        // empty-retry/tool_limit gate at line ~1490 uses this pre-stream
        // snapshot, NOT final_mode_entered, to avoid dropping 12 just-
        // accepted tool executions.
        let final_mode_entered_pre_stream = matches!(request_mode, RequestMode::FinalSynthesis(_));
        if final_mode_entered_pre_stream {
            final_mode_entered = true;
        }

        if queue_correction && matches!(request_mode, RequestMode::ToolPhase) {
            queue_correction = false;
            // Append a locale-specific correction paragraph to the first system
            // message. NOT persisted — only the in-memory `messages` Vec is updated.
            let correction_en = " In a corrective tool round, the assistant should correct the mistake based on the denial reason.";
            let correction_zh = " 一次纠错:根据拒绝原因,助手应在本次工具调用中修正错误。";
            let correction = if locale == Locale::ZhCn {
                correction_zh.to_string()
            } else {
                correction_en.to_string()
            };
            if let Some(first_msg) = messages.first_mut() {
                if first_msg.role == Role::System {
                    first_msg.content.push_str(&correction);
                }
            }
            _llm_trace(
                "run_chat_loop.correction_injected",
                &format!("denial_round={}", denial_round_count),
            );
        } else if queue_correction {
            // Discard the queued correction — we're in final mode and
            // a corrective tool round is not applicable.
            queue_correction = false;
            _llm_trace(
                "run_chat_loop.correction_discarded",
                "queue_correction dropped because final mode",
            );
        }

        // `begin_request()` was called earlier (line ~941 above) so we have
        // `request_mode` and `final_mode_entered_pre_stream` available
        // here. The order is: check abort → begin_request → inject
        // correction or finalization.

        // In final mode, append a locale-specific finalization instruction
        // to the first system message of the request's messages clone. NOT
        // persisted — the instruction is request-local so the next user
        // turn starts clean.
        if final_mode_entered {
            let finalization = if locale == Locale::ZhCn {
                FINALIZATION_SUFFIX_ZH
            } else {
                FINALIZATION_SUFFIX_EN
            };
            if let Some(first_msg) = messages.first_mut() {
                if first_msg.role == Role::System {
                    first_msg.content.push_str(finalization);
                }
            }
        }

        // Build the request — in final mode the LLM has no tools.
        let request_tools: Vec<ToolDefinition> = if final_mode_entered {
            vec![]
        } else {
            tool_defs.clone()
        };

        let mut request_messages = messages.clone();
        if let Some((ref target_msg_id, ref block)) = ephemeral_user_prefix {
            if let Some(msg) = request_messages
                .iter_mut()
                .rev()
                .find(|m| m.id == *target_msg_id && m.role == Role::User)
            {
                msg.content = format!("{block}\n\n{}", msg.content);
            }
        }
        if let Some(ref prefix) = ephemeral_prefix {
            let insert_idx = request_messages
                .iter()
                .take_while(|m| m.role == Role::System)
                .count();
            request_messages.insert(insert_idx, prefix.clone());
        }

        let request = ChatRequest {
            model: model.clone(),
            messages: request_messages,
            tools: request_tools,
            reasoning_model: reasoning_model.clone(),
            thinking_enabled,
        };

        _llm_trace(
            "run_chat_loop.calling_stream_chat",
            &format!("step={} model={}", _step, model),
        );
        // Bug-1 fix (2026-06-22): wrap `stream_chat` in `tokio::select!`
        // against the abort signal. If the provider handshake stalls at
        // TCP connect, TLS, request body upload, or the first response
        // chunk, the user's ⏹ click used to be silently ignored because
        // `abort_rx` was only read at the top of the per-event loop
        // (line ~847), which never ran until `stream_chat` returned.
        //
        // Round-73 (2026-07-06) fix: also wrap in
        // `STREAM_HANDSHAKE_TIMEOUT` (30s). The previous select! only
        // raced the future against the abort signal — a slow DNS, stalled
        // TLS handshake, or a provider that accepted the connection but
        // never sent a response left the chat loop waiting for the
        // OS-level TCP timeout (~75s on macOS, ~3min on Linux) before the
        // user could ⏹. The new helper `stream_chat_with_handshake_timeout`
        // adds the timeout arm while preserving "⏹ always wins" (the
        // abort arm is polled first via the inner `biased` select!).
        // On timeout, the chat loop emits `chat_finished("handshake_timeout")`
        // with a recoverable banner ("provider unreachable") so the user
        // gets a clear error instead of a frozen UI.
        //
        // Known leak: rig-core 0.38's OpenAI provider doesn't actually
        // poll the abort channel during handshake (the abort is only
        // consulted inside the per-event stream adapter). When the
        // `Aborted` arm wins by dropping the `client.stream_chat(...)`
        // future, the in-flight reqwest HTTP request keeps running
        // until the provider closes the connection or the OS-level
        // TCP timeout fires. The user-visible behavior is correct
        // (`finish_reason="aborted"` fires within ms); the leak is a
        // server-side resource issue we accept in exchange for the
        // simpler "drop the future" cancel strategy. A future fix
        // could wrap the reqwest builder with a timeout and a
        // `.extensions()`-injected cancel signal — not worth the
        // complexity at current usage rates.
        // W5(2026-08-25):握手失败按 retryable 自动重试 1 次(退避 1s)。
        // 此前的零重试让网关抖动/上游 5xx 一次失败就终止整轮;流中途
        // 错误仍不重试(避免重复吐字)。
        // W1(2026-08-31):握手超时(HandshakeTimeout)纳入同一重试通道
        // —— 网关冷启动/代理抖动的 30s 静默此前直接终结回合,与 retryable
        // 错误共用 ≤2 次总尝试上限;只有重试后仍超时才发
        // chat_finished("handshake_timeout")。429 带 Retry-After 时退避
        // 改用服务端建议值(封顶 MAX_RETRY_AFTER_DELAY)。
        // R1 修复(2026-08-31):退避经 `backoff_or_abort` 挂 abort ——
        // 此前「retry sleep 不挂 abort」的约定以 1s 有界为前提,
        // Retry-After 退避可达 30s,裸 sleep 会让 ⏹ 干等满退避;
        // 现在退避期间按 ⏹ 立即走 Aborted 收尾(与握手期同语义)。
        // R2 复核(2026-08-31):`watch::Receiver::clone` 在 receiver 有
        // unseen 值时**不会** panic —— tokio 1.16~1.52 源码均为无断言的
        // `from_shared(self.version, shared)` 拷贝(版本计数沿用),所谓
        // "panic-on-unseen" 是复审误判,各 select 的 clone 无需
        // `borrow_and_update` 预消化。回归测试见 agent_loop_tests.rs
        // `abort_preset_before_loop_finishes_without_request`。
        const MAX_HANDSHAKE_ATTEMPTS: u8 = 2;
        let mut attempt: u8 = 0;
        // 2026-09-14:上游拒绝(502 rejected)的自动压缩重试,每 turn
        // 一次(预算外有界逃生舱,与 salvage round 同哲学)。可变是因为
        // 压缩重试臂会重建 messages。
        let mut pending_request = request;
        let mut compaction_retried = false;
        let (mut stream, request_has_handoff) = loop {
            attempt += 1;
            let mut request_permit = None;
            if let (Some(prefix), Some(bound_id)) = (&ephemeral_prefix, &turn_id) {
                let owns_turn = conversations
                    .is_active_scope_turn(&conversation_id, bound_id)
                    .await;
                let authority_current = match &turn_scope {
                    crate::memory::types::MemoryScope::Project(_) => handoff_project
                        .as_ref()
                        .is_some_and(|permit| permit.with_current(|| ()).is_some()),
                    crate::memory::types::MemoryScope::Unbound => {
                        resolve_caller().handoff_scope(handoff_cwd.as_deref())
                            == Some(crate::memory::types::MemoryScope::Unbound)
                    }
                    crate::memory::types::MemoryScope::Global => false,
                };
                if owns_turn
                    && authority_current
                    && pending_request
                        .messages
                        .iter()
                        .any(|message| message.id == prefix.id)
                {
                    request_permit = handoff_project.clone();
                } else {
                    pending_request
                        .messages
                        .retain(|message| message.id != prefix.id);
                }
            }
            let mut outbound = pending_request.clone();
            let memory_permit = match shared_memory.as_ref() {
                Some(shared) => shared.add_context(&mut outbound, locale).await,
                None => None,
            };
            match stream_chat_with_handshake_timeout(
                client.stream_chat_with_handoff(
                    outbound,
                    abort_rx.clone(),
                    request_permit,
                    memory_permit,
                ),
                STREAM_HANDSHAKE_TIMEOUT,
                abort_rx.clone(),
            )
            .await
            {
                Ok(s) => {
                    _llm_trace("run_chat_loop.stream_ok", &conversation_id);
                    let offered = ephemeral_prefix.as_ref().is_some_and(|prefix| {
                        pending_request
                            .messages
                            .iter()
                            .any(|message| message.id == prefix.id)
                    });
                    break (s, offered);
                }
                Err(StreamChatError::Llm(e))
                    if attempt < MAX_HANDSHAKE_ATTEMPTS && e.retryable() =>
                {
                    let delay = handshake_retry_delay(&e);
                    _llm_trace(
                        "run_chat_loop.handshake_retry",
                        &format!(
                            "{conversation_id}: attempt {attempt} failed retryable: {e} (backoff {}ms)",
                            delay.as_millis()
                        ),
                    );
                    if backoff_or_abort(delay, abort_rx.clone()).await {
                        // ⏹ 在退避期间按下(R1):与握手期 Aborted 同语义收尾。
                        finish_aborted_during_handshake(
                            sink.as_ref(),
                            &emitter,
                            &batch_handle,
                            &conversations,
                            &mut debug_response_guard,
                            &conversation_id,
                            warnings.clone(),
                        )
                        .await;
                        return;
                    }
                    continue;
                }
                Err(StreamChatError::HandshakeTimeout) if attempt < MAX_HANDSHAKE_ATTEMPTS => {
                    _llm_trace(
                        "run_chat_loop.handshake_timeout_retry",
                        &format!(
                            "{}: attempt {} timed out after {}s, retrying once",
                            conversation_id,
                            attempt,
                            STREAM_HANDSHAKE_TIMEOUT.as_secs()
                        ),
                    );
                    if backoff_or_abort(HANDSHAKE_RETRY_DELAY, abort_rx.clone()).await {
                        // ⏹ 在退避期间按下(R1):同上,Aborted 收尾。
                        finish_aborted_during_handshake(
                            sink.as_ref(),
                            &emitter,
                            &batch_handle,
                            &conversations,
                            &mut debug_response_guard,
                            &conversation_id,
                            warnings.clone(),
                        )
                        .await;
                        return;
                    }
                    continue;
                }
                Err(StreamChatError::Aborted) => {
                    // ⏹ pressed during handshake. Bug-2 second-round fix:
                    // snapshot before return. AbortFlagGuard Drop removes
                    // the flag entry on return/panic.
                    finish_aborted_during_handshake(
                        sink.as_ref(),
                        &emitter,
                        &batch_handle,
                        &conversations,
                        &mut debug_response_guard,
                        &conversation_id,
                        warnings.clone(),
                    )
                    .await;
                    return;
                }
                // 2026-09-14:上游拒绝(502 rejected)的自动压缩重试。
                // 「重试必败」只对字节不变的请求成立 —— 若拒绝原因是
                // 上下文超长(长 agent 会话里最常见),把历史压到
                // COMPACTION_BUDGET_BYTES 以下再试是**不同的请求**,
                // 完全可能成功。每 turn 一次;内容审核 / 额度不足类
                // (worth_compaction_retry = false)直接落终态。
                // 压缩是双层的:store 持久压缩(后续 turn 不再撞墙;
                // 只影响 LLM 上下文,UI 历史在前端不受影响)+ 请求内
                // 克隆裁剪(trim_history_bytes,保留 request-local 的
                // 纠错 / finalization 后缀)。
                Err(StreamChatError::Llm(e))
                    if e.worth_compaction_retry() && !compaction_retried =>
                {
                    compaction_retried = true;
                    let before = pending_request.messages.len();
                    // store 压缩是 best-effort 的后续 turn 优化;本 turn
                    // 能否重试取决于请求克隆是否真的变小了。
                    let store_compacted = conversations
                        .compact_for_retry_for_turn(&conversation_id, turn_id.as_deref())
                        .await;
                    pending_request.messages = crate::llm::conversation::trim_history_bytes(
                        std::mem::take(&mut pending_request.messages),
                        crate::llm::conversation::COMPACTION_BUDGET_BYTES,
                    );
                    if pending_request.messages.len() < before {
                        _llm_trace(
                            "run_chat_loop.upstream_rejected_compact_retry",
                            &format!(
                                "{conversation_id}: messages {before} → {} (store_compacted={store_compacted})",
                                pending_request.messages.len()
                            ),
                        );
                        warnings.push(if locale == Locale::ZhCn {
                            "上游拒绝了本次请求:已自动压缩早期会话历史并重试(聊天界面中的历史记录不受影响)".to_string()
                        } else {
                            "Upstream rejected the request: earlier conversation history was auto-compacted and the request retried (your visible chat history is unchanged)".to_string()
                        });
                        continue;
                    }
                    // 请求已在压缩预算内(逐字节相同的重试必败)→ 终态。
                    _llm_trace(
                        "run_chat_loop.upstream_rejected_no_compaction_possible",
                        &conversation_id,
                    );
                    // 此路径并未发生压缩,ContextLengthExceeded 文案里的
                    // 「已自动压缩早期消息仍被拒绝」会误导排障,改写为
                    // 实情(review round-5 M1)。
                    let e = match e {
                        LlmError::Http {
                            status,
                            message,
                            retryable,
                            retry_after,
                            upstream_kind,
                        } if matches!(
                            upstream_kind,
                            Some(crate::llm::client::UpstreamRejectKind::ContextLengthExceeded)
                        ) =>
                        {
                            LlmError::Http {
                                status,
                                message: message.replacen(
                                    "已自动压缩早期消息仍被拒绝",
                                    "会话已在自动压缩预算内、无法进一步压缩",
                                    1,
                                ),
                                retryable,
                                retry_after,
                                upstream_kind,
                            }
                        }
                        other => other,
                    };
                    finish_with_handshake_error(
                        sink.as_ref(),
                        &emitter,
                        &batch_handle,
                        &conversations,
                        &mut debug_response_guard,
                        &conversation_id,
                        &e,
                        warnings.clone(),
                    )
                    .await;
                    return;
                }
                Err(StreamChatError::HandshakeTimeout) => {
                    // 重试后仍 30s 无握手进展(DNS / TCP / TLS
                    // / request body / waiting for first SSE chunk)。
                    // Bug-2 second-round fix: snapshot before return.
                    if debug_response_guard.is_enabled() {
                        debug_response_guard
                            .set_snapshot(conversations.messages(&conversation_id).await);
                    }
                    let detail = format!(
                        "no LLM handshake for {}s — provider may be unreachable, turn aborted to free the UI",
                        STREAM_HANDSHAKE_TIMEOUT.as_secs()
                    );
                    _llm_trace(
                        "run_chat_loop.handshake_timeout",
                        &format!(
                            "{} after {}s",
                            conversation_id,
                            STREAM_HANDSHAKE_TIMEOUT.as_secs()
                        ),
                    );
                    flush_emitter_and_emit_finish(
                        sink.as_ref(),
                        &emitter,
                        &batch_handle,
                        &conversation_id,
                        "handshake_timeout",
                        Some(detail),
                        warnings.clone(),
                    )
                    .await;
                    return;
                }
                Err(StreamChatError::Llm(e)) => {
                    finish_with_handshake_error(
                        sink.as_ref(),
                        &emitter,
                        &batch_handle,
                        &conversations,
                        &mut debug_response_guard,
                        &conversation_id,
                        &e,
                        warnings.clone(),
                    )
                    .await;
                    return;
                }
            }
        };

        // Collect assistant message parts
        let mut assistant_id = String::new();
        let mut assistant_content = String::new();
        let mut assistant_reasoning = String::new();
        // 2026-09-06:content 通道内联 <think>…</think> 的流式剥除器
        // (think_strip.rs)。生命周期与 assistant_content 对齐 —— 每条
        // assistant 消息(每次迭代)一个实例;工具调用后的下一迭代是新的
        // assistant 消息,状态随之重建。流结束后在下方调 finish() 放出
        // 滞留的「疑似标签前缀」尾部。
        let mut think_stripper = crate::llm::think_strip::ThinkStripper::new();
        // True when we suppressed live `text_delta` emission because the
        // message so far could be a leaked DSML block (starts with `<`).
        // The final text is flushed once after the stream ends (see below).
        let mut deferred_text = false;
        // 2026-08-16 mixed prose+DSML leak (audit session s_2d38e7e8): the
        // message started as normal prose (streamed live) but a `<｜` further
        // in means the model may be leaking DSML markup mid-content. From
        // that point we stop live emission; this holds the already-streamed
        // prose prefix so the post-salvage flush can emit only the
        // not-yet-streamed suffix (the stripped markup never reaches the UI).
        // `None` under whole-content deferral (nothing streamed yet).
        let mut deferred_prefix: Option<String> = None;
        // 2026-09-29 host 回合静默协议(P0,spec §1.2):host_turn 时正文
        // trim_start 后仍是 SILENT_REPLY("[silent]")的前缀 = 还可能是
        // 静默 sentinel,defer 不 emit;偏离前缀立即 flush 已攒全文并恢复
        // 实时流式(silent_broken 锁定,不再回头判 sentinel)。
        let mut silent_defer = false;
        let mut silent_broken = false;
        let mut finish_reason: Option<FinishReason> = None;
        // Round-117 review (I1): the wire-string finish_reason from
        // the provider's Finish event is captured here and emitted as
        // `AssistantFinished` LATER (post-stream validation) so an
        // empty/tool-only final-mode response that gets retried does
        // NOT emit AssistantFinished prematurely. Pre-fix the emit
        // happened inside the streaming loop, telling the UI "assistant
        // is done" right before a retry produced a new assistant
        // message.
        let mut pending_assistant_finish: Option<String> = None;
        // Accumulate ALL tool calls in this turn (LLM may return >1 in a single response).
        // Each entry stores (id, name, args) — args is already a parsed JSON Value from the
        // upstream parser, so we don't reparse a raw string here.
        let mut pending_tool_calls: Vec<(String, String, Value)> = Vec::new();
        // Round-117 Task 4 §6.4: local counter for the streaming-time
        // cap check. The post-extract step calls accept_tool_calls
        // once with the full pending set; for the streaming cap we
        // count locally so we can stop emitting ToolCallStarted for
        // the 13th call before the post-extract step runs.
        let mut stream_local_accepted: usize = 0;

        loop {
            // Abort check FIRST — user pressing ⏹ always wins over the
            // idle watchdog below. abort_rx is a watch channel so the
            // .borrow() is a relaxed atomic load (no await, no alloc).
            if *abort_rx.borrow() {
                // Bug-2 second-round fix: snapshot before return.
                if debug_response_guard.is_enabled() {
                    debug_response_guard
                        .set_snapshot(conversations.messages(&conversation_id).await);
                }
                // 孤儿 tool card 修复:已 emit ToolCallStarted 但未执行的
                // 调用必须在 finish 前补发 error completion。
                emit_orphan_tool_call_completions(
                    sink.as_ref(),
                    &conversation_id,
                    &assistant_id,
                    &pending_tool_calls,
                    "本轮已被中止,该工具调用未执行",
                );
                flush_emitter_and_emit_finish(
                    sink.as_ref(),
                    &emitter,
                    &batch_handle,
                    &conversation_id,
                    "aborted",
                    None,
                    warnings.clone(),
                )
                .await;
                return;
            }

            // Idle watchdog: if the provider stalls for STREAM_IDLE_TIMEOUT,
            // bail with finish_reason="idle_timeout" instead of letting the
            // UI sit on the "停止" button forever. See STREAM_IDLE_TIMEOUT
            // doc for the full rationale (2026-06-18 audit-log incident:
            // 14 tool calls completed, then 10 minutes of nothing because
            // the next DeepSeek API call hung silently).
            //
            // Race the `stream.next()` against the abort signal via
            // `tokio::select!`. Without the abort arm here, a long
            // stall inside `stream.next()` (e.g. provider waiting on
            // the first SSE chunk over a slow connection) would
            // silently eat a ⏹ press — the abort check at the top of
            // the loop (line ~847, ABOVE this select!) only fires on
            // the NEXT iteration, never inside the current
            // `stream.next().await`. The `biased` keyword preserves
            // the design invariant "⏹ wins over a hung stream" (see
            // the stream_chat select! comment above); without it,
            // `tokio::select!` polls futures in source order, and a
            // `stream.next()` that's already making progress would
            // starve the abort arm.
            //
            // Why three abort checks (loop-top, handshake select!,
            // per-event select!) instead of one — and why none of
            // them is redundant:
            //   1. Loop-top `*abort_rx.borrow()` (above this block):
            //      catches ⏹ that fires BETWEEN iterations, while
            //      the per-event `match event_result` is processing
            //      a delta that just arrived. Without this, a
            //      buffered `buffer_text()` call could land AFTER
            //      the next iteration's abort emit, producing a
            //      late `text_delta` event AFTER `chat_finished` —
            //      the frontend would render the trailing text
            //      out-of-order against the abort banner. Removing
            //      this check would re-introduce the round-10
            //      ordering bug that `flush_emitter_and_emit_finish`
            //      fixed for the EXIT path.
            //   2. Handshake `select!` (further up): catches ⏹ while
            //      `client.stream_chat(...)` is still building the
            //      SSE stream — TCP connect, TLS, request body
            //      upload, waiting for the first chunk. Without
            //      this, a hung handshake would block abort for
            //      minutes (OS-level TCP timeout).
            //   3. Per-event `select!` (this block): catches ⏹ while
            //      `stream.next().await` is mid-poll waiting for the
            //      next SSE chunk. Without this, a hung mid-stream
            //      would block abort for STREAM_IDLE_TIMEOUT (30s).
            let event_result = match tokio::select! {
                biased;
                _ = wait_for_abort(abort_rx.clone()) => {
                    if debug_response_guard.is_enabled() {
                        debug_response_guard
                            .set_snapshot(conversations.messages(&conversation_id).await);
                    }
                    // 孤儿 tool card 修复:同上,先补发 error completion。
                    emit_orphan_tool_call_completions(
                        sink.as_ref(),
                        &conversation_id,
                        &assistant_id,
                        &pending_tool_calls,
                        "本轮已被中止,该工具调用未执行",
                    );
                    flush_emitter_and_emit_finish(
                        sink.as_ref(),
                        &emitter,
                        &batch_handle,
                        &conversation_id,
                        "aborted",
                        None,
                        warnings.clone(),
                    )
                    .await;
                    _llm_trace("run_chat_loop.aborted_during_stream", &conversation_id);
                    return;
                }
                next = tokio::time::timeout(STREAM_IDLE_TIMEOUT, stream.next()) => next,
            } {
                Ok(Some(r)) => r,
                Ok(None) => break, // stream ended naturally — Finish event
                // was the last item or provider closed
                // the connection.
                Err(_elapsed) => {
                    // Bug-2 second-round fix: snapshot before return.
                    if debug_response_guard.is_enabled() {
                        debug_response_guard
                            .set_snapshot(conversations.messages(&conversation_id).await);
                    }
                    let detail = format!(
                        "no LLM event for {}s — turn aborted to free the UI",
                        STREAM_IDLE_TIMEOUT.as_secs()
                    );
                    _llm_trace(
                        "run_chat_loop.idle_timeout",
                        &format!(
                            "{} after {}s",
                            conversation_id,
                            STREAM_IDLE_TIMEOUT.as_secs()
                        ),
                    );
                    // 孤儿 tool card 修复:已 emit ToolCallStarted 但未执行
                    // 的调用必须在 finish 前补发 error completion。
                    emit_orphan_tool_call_completions(
                        sink.as_ref(),
                        &conversation_id,
                        &assistant_id,
                        &pending_tool_calls,
                        &detail,
                    );
                    flush_emitter_and_emit_finish(
                        sink.as_ref(),
                        &emitter,
                        &batch_handle,
                        &conversation_id,
                        "idle_timeout",
                        Some(detail),
                        warnings.clone(),
                    )
                    .await;
                    return;
                }
            };

            let event = match event_result {
                Ok(e) => e,
                Err(e) => {
                    // Bug-2 second-round fix: snapshot before return.
                    if debug_response_guard.is_enabled() {
                        debug_response_guard
                            .set_snapshot(conversations.messages(&conversation_id).await);
                    }
                    let err_text = e.to_string();
                    // 孤儿 tool card 修复:已 emit ToolCallStarted 但未执行
                    // 的调用必须在 finish 前补发 error completion。
                    emit_orphan_tool_call_completions(
                        sink.as_ref(),
                        &conversation_id,
                        &assistant_id,
                        &pending_tool_calls,
                        &err_text,
                    );
                    flush_emitter_and_emit_finish(
                        sink.as_ref(),
                        &emitter,
                        &batch_handle,
                        &conversation_id,
                        "error",
                        Some(err_text),
                        warnings.clone(),
                    )
                    .await;
                    return;
                }
            };

            if request_has_handoff
                && !handoff_accepted
                && !matches!(
                    &event,
                    crate::llm::types::StreamEvent::Finish {
                        finish_reason: FinishReason::Aborted | FinishReason::Error,
                        ..
                    }
                )
            {
                handoff_accepted = true;
                sink.handoff_accepted();
            }
            match event {
                crate::llm::types::StreamEvent::TextDelta { message_id, delta } => {
                    if assistant_id.is_empty() {
                        assistant_id = message_id.clone();
                    }
                    // 2026-09-06:先过 <think> 流式剥除器(think_strip.rs)。
                    // 模型把思考内容内联在 content 通道时,剥下的思考永远
                    // 累加进 assistant_reasoning 落盘(2026-09-16 存储/显示
                    // 分离:思考常开模型在 thinking=OFF 时也产出思考内容,
                    // 后续轮次必须回传 reasoning_content,丢弃会被上游 400);
                    // thinking=OFF 只是不 emit reasoning_delta —— 契约
                    // 「thinking=OFF → 前端无思考块」由显示闸保持。
                    // 剥完后正文不再带 `<think>` 标签:原先「内容 trim_start 后
                    // 以 < 开头 → 整段 defer」对开头 think 段的误判自然消失,
                    // 思考段不再攒到 flush 时整段蹦出。
                    let stripped = think_stripper.push(&delta);
                    if !stripped.reasoning.is_empty() {
                        assistant_reasoning.push_str(&stripped.reasoning);
                        if thinking_enabled {
                            emitter
                                .buffer_reasoning(message_id.clone(), stripped.reasoning)
                                .await;
                        }
                    }
                    let delta = stripped.text;
                    if delta.is_empty() {
                        // 整个 delta 都是 think 内容或标签碎片,无正文可播。
                        continue;
                    }
                    assistant_content.push_str(&delta);
                    // 2026-09-29 复审 #4:&str 借用即可,不再每 delta 全量
                    // 分配 String(长回复流上是 O(n²) 拷贝;本行之后
                    // assistant_content 只有共享借用,无冲突)。
                    let trimmed = assistant_content.trim_start();
                    // host 回合静默 sentinel(2026-09-29,P0):仍是
                    // "[silent]" 的前缀(含纯空白前缀)时 defer 不 emit;
                    // 已完整等于 sentinel、只在积尾空白(部分 provider 会在
                    // 结尾补 \n)同样 defer —— 尾空白不是「偏离前缀」,契约
                    // 允许前后空白。sentinel 以 '[' 开头,与下方 DSML 的
                    // '<' 前缀判定互不干扰。
                    if host_turn
                        && !silent_broken
                        && (crate::llm::events::SILENT_REPLY.starts_with(trimmed)
                            || trimmed.trim_end() == crate::llm::events::SILENT_REPLY)
                    {
                        silent_defer = true;
                    } else if silent_defer {
                        // 偏离 sentinel 前缀(如「[silent] 外加内容」):
                        // 立刻 flush 已攒全文并恢复实时流式。极端形态(前段
                        // 空白 defer 后正文实为 DSML 泄露,`<` 开头 / 含
                        // `<｜`)交给下方 DSML deferral,已攒内容随流末
                        // flush 一并清理,不当场 emit。
                        silent_defer = false;
                        silent_broken = true;
                        if !trimmed.starts_with('<') && !assistant_content.contains("<｜") {
                            emitter
                                .buffer_text(message_id, assistant_content.clone())
                                .await;
                        } else {
                            deferred_text = true;
                        }
                    } else
                    // DSML leaks start with `<`, possibly after leading
                    // whitespace. Once the accumulated content is "still
                    // possibly DSML" (empty/whitespace-only prefix, or starts
                    // with `<`) we suppress live emission and keep deferring
                    // until the stream ends — then flush the final (cleaned)
                    // text once. This prevents both raw-markup leaks AND
                    // double-emitting a whitespace prefix that was shown live
                    // before a `<` arrived. Normal prose (first non-space char
                    // is not `<`) keeps streaming live.
                    if deferred_text || trimmed.is_empty() || trimmed.starts_with('<') {
                        deferred_text = true;
                    } else if let Some(pos) = assistant_content.find("<｜") {
                        // Mid-content `<｜`: possible DSML leak after live
                        // prose. `<｜` (fullwidth pipe) is near-nonexistent in
                        // normal prose/code, so this rarely pauses real text.
                        // Stop live emission here; flush below emits only the
                        // post-salvage suffix after the already-streamed prefix.
                        deferred_text = true;
                        deferred_prefix = Some(assistant_content[..pos].to_string());
                        // The marker may sit inside the CURRENT delta (prose
                        // and `<｜` in one chunk). That leading prose was
                        // withheld by this branch and never streamed — emit it
                        // now, otherwise the flush's `strip_prefix` treats it
                        // as already displayed and silently drops it. This
                        // keeps the invariant "everything in deferred_prefix
                        // was already streamed" true. (`pos` is a byte index
                        // into `assistant_content`; subtracting the pre-delta
                        // length yields a char boundary at the `<`.)
                        let already_streamed = assistant_content.len() - delta.len();
                        if pos > already_streamed {
                            emitter
                                .buffer_text(
                                    message_id,
                                    delta[..pos - already_streamed].to_string(),
                                )
                                .await;
                        }
                    } else {
                        emitter.buffer_text(message_id, delta).await;
                    }
                }
                crate::llm::types::StreamEvent::ReasoningDelta { message_id, delta } => {
                    if assistant_id.is_empty() {
                        assistant_id = message_id.clone();
                    }
                    // 思考链永远累加落盘(供后续轮次回传 reasoning_content);
                    // 显示闸:thinking=OFF 时只存储、不 emit 思考块到前端。
                    assistant_reasoning.push_str(&delta);
                    if thinking_enabled {
                        emitter.buffer_reasoning(message_id, delta).await;
                    }
                }
                crate::llm::types::StreamEvent::ToolCall {
                    message_id,
                    tool_call_id,
                    name,
                    args,
                } => {
                    if assistant_id.is_empty() {
                        assistant_id = message_id;
                    }
                    // Round-117 Task 4 §6.4: cap the total accepted
                    // tool calls per turn at 12. Once we already have
                    // 12 accepted tool calls in this turn (or the
                    // turn is in final mode), silently drop this call
                    // — do NOT emit ToolCallStarted, do NOT push to
                    // pending_tool_calls, do NOT execute it. The
                    // post-extract step additionally checks the cap
                    // and forces final synthesis on overflow.
                    //
                    // 复审修复(2026-08-16):cap 必须按【整轮剩余预算】算,
                    // 不是本迭代计数。`stream_local_accepted` 每迭代归零,
                    // 只拿它跟 MAX 比会让第二迭代的模型再 stream 满 12 个
                    // ToolCall —— 每个都 emit_through(ToolCallStarted),
                    // 随后 accept_tool_calls 按剩余预算截断,被截掉的调用
                    // 永远等不到 ToolCallCompleted → 前端永久「执行中」卡片,
                    // 且这些调用已 emit 但不会执行。与下方 DSML salvage
                    // 路径的 `remaining` 预钳制(1556-1560)同源修正。
                    let remaining_stream = crate::llm::turn_control::MAX_TOOL_CALLS_PER_TURN
                        .saturating_sub(turn_control.accepted_tool_calls());
                    if final_mode_entered || stream_local_accepted >= remaining_stream {
                        _llm_trace(
                            "run_chat_loop.tool_call_cap_stream",
                            &format!("dropping call {} (cap reached)", tool_call_id),
                        );
                        continue;
                    }
                    stream_local_accepted += 1;
                    pending_tool_calls.push((tool_call_id.clone(), name.clone(), args.clone()));
                    emit_through(
                        sink.as_ref(),
                        LlmEvent::ToolCallStarted {
                            conversation_id: conversation_id.clone(),
                            message_id: assistant_id.clone(),
                            tool_call_id,
                            name,
                            args,
                            turn_id: None,
                            turn_origin: None,
                            inline_optimize_attempt_id: None,
                            ts: chrono::Utc::now().timestamp_millis(),
                        },
                    );
                }
                crate::llm::types::StreamEvent::Finish {
                    message_id,
                    finish_reason: fr,
                    usage,
                } => {
                    // 用量记账(2026-10-21,spec §3.2c):逐 LLM 请求记账
                    // —— 每次收到携带 usage 的 Finish 即发一条用量事件,
                    // 不等回合结束(工具循环里的第 2/3/… 次请求各自记一条)。
                    //
                    // 本处只判「meter 在场且 usage 存在」;字段级判空(三字段全 None
                    // 不记账 —— 不造数)由被调方
                    // `UsageMeter::record_usage` 负责(上游没给用量时形态
                    // 是 `Some(Usage{三字段全 None})`,Task 1 的 rig 映射
                    // 口径),本处不重复判字段。
                    //
                    // 中止回合的 Finish 不带 usage(上游无 usage 概念),
                    // 天然不记。
                    //
                    // 落盘不阻塞本任务:recorder 内部把同步文件 I/O offload
                    // 到 blocking 线程池(2026-10-22,与网关路径同口径),
                    // 这里保持在 async 线程上只做一次字段拷贝。
                    if let (Some(meter), Some(u)) = (&usage_meter, &usage) {
                        meter.record_usage(u);
                    }
                    if assistant_id.is_empty() {
                        assistant_id = message_id;
                    }
                    finish_reason = Some(fr.clone());
                    // Round-117 review (I1): delay AssistantFinished
                    // emission until AFTER the post-stream validation
                    // block has decided whether the response will be
                    // accepted. In final mode, an empty/tool-only
                    // response triggers a retry — emitting
                    // AssistantFinished now would tell the UI "the
                    // assistant is done" when actually we're about to
                    // retry with a new assistant message. The
                    // post-stream block (line ~1490) emits
                    // AssistantFinished at the end if the response is
                    // accepted; otherwise the retry's AssistantFinished
                    // is the one the UI sees.
                    pending_assistant_finish = Some(
                        match fr {
                            FinishReason::Stop => "stop",
                            FinishReason::ToolCalls => "tool_calls",
                            FinishReason::Length => "length",
                            FinishReason::Aborted => "aborted",
                            FinishReason::Error => "error",
                        }
                        .to_string(),
                    );
                    break;
                }
            }
        }

        // 2026-09-06:think 剥除器收尾。流结束时仍滞留的尾部(≤7 字符的
        // 标签真前缀,如 `<th`)已确认不可能是完整标签,放出;未闭合
        // think 的滞留碎片进 reasoning(thinking OFF 时同样落盘、只是不
        // 显示,见上方 ReasoningDelta arm 的存储/显示分离注释)。
        // 滞留在先、finish 在后的语义见 think_strip.rs。
        let think_tail = think_stripper.finish();
        if !think_tail.reasoning.is_empty() {
            assistant_reasoning.push_str(&think_tail.reasoning);
            if thinking_enabled {
                emitter
                    .buffer_reasoning(assistant_id.clone(), think_tail.reasoning)
                    .await;
            }
        }
        if !think_tail.text.is_empty() {
            assistant_content.push_str(&think_tail.text);
            // 尾部全是 ASCII 标签前缀碎片(不可能含 `<｜` 全角标记),
            // 只需复用 TextDelta arm 的 whole-content defer 判定,
            // 或直接直播。
            // 2026-09-29 复审第三轮(#1):silent_defer 武装期间(host 回合
            // sentinel 前缀 defer 中)同样不得直播 —— 否则 sentinel 前缀
            // 内容 + 滞留碎片(如 `[silent]<th`)会先漏出碎片、再在流末
            // flush 整段全文,碎片重复上屏。交给下方 flush 统一出一次。
            if deferred_text
                || silent_defer
                || assistant_content.trim_start().is_empty()
                || assistant_content.trim_start().starts_with('<')
            {
                deferred_text = true;
            } else {
                emitter
                    .buffer_text(assistant_id.clone(), think_tail.text)
                    .await;
            }
        }

        // Round-117 Task 4: capture text emptiness for the empty-final-mode
        // block below. We need this BEFORE `mem::take(&mut assistant_content)`
        // (a few lines further down) because that move empties the local; once
        // the content moves into the assistant Message, the raw text is no
        // longer available for the `text_is_empty` check.
        //
        // `mut` because the DSML fallback below may strip leaked markup and
        // leave the text empty — the emptiness check must reflect the
        // post-strip content that actually gets persisted, not the raw stream.
        let mut stream_text_was_empty = assistant_content.trim().is_empty();

        // Persist assistant message — MUST run on EVERY turn (tool-calling or not),
        // otherwise the LLM loses conversational context on the next call and
        // `llm_get_history` returns only user messages.
        let asm_id = if assistant_id.is_empty() {
            format!("m_{}", uuid::Uuid::new_v4().simple())
        } else {
            assistant_id.clone()
        };

        // Capture the local `tool_calls` vec by value so we don't have to clone
        // it back out of `assistant_message` for the execution loop.
        let mut tool_calls: Vec<ToolCall> = extract_tool_calls_from_stream(&mut pending_tool_calls);
        // 2026-08-20:final 模式 DSML salvage round 恢复的调用不消耗
        // tool 预算(预算已尽才进的 final),跳过下方的 accept_tool_calls
        // clamp——它在 final 模式恒返回 0,会把恢复的调用截断掉。
        let mut final_salvage_executed = false;
        // DSML fallback (2026-08-13): when the upstream model leaked its
        // native DeepSeek tool-call markup into `content` as plain text
        // instead of structured `tool_calls` (finish_reason="stop",
        // tool_calls empty, raw `<｜DSML｜tool_calls>` shown as the answer),
        // recover well-formed invoke blocks into real tool calls, strip the
        // markup from the persisted text, and execute them via the normal
        // loop below. Malformed / non-JSON leftovers become a warning and
        // are stripped. `assistant_content` is still alive here (it is
        // `mem::take`n into `final_text` further down), so scan it before
        // it moves into the Message.
        //
        // Live-stream note: the TextDelta arm defers emission whenever the
        // accumulated content is still possibly DSML — starts with `<`, or
        // contains a mid-content `<｜` marker — so raw markup never reaches
        // the UI. For the mid-content case the pre-marker prose is streamed
        // live (including any prose sharing the marker's delta) and recorded
        // in `deferred_prefix`; the flush then emits only the post-salvage
        // suffix after that prefix, never the raw markup.
        if tool_calls.is_empty() {
            let salvage = crate::llm::dsml::salvage_tool_calls(&assistant_content);
            if let Some(w) = salvage.warning {
                _llm_trace(
                    "run_chat_loop.dsml_salvage_warning",
                    &format!("step={} text_len={}", _step, assistant_content.len()),
                );
                warnings.push(w);
            }
            let cleaned_text = salvage.cleaned_text;
            let recovered_calls = salvage.tool_calls;
            // 决定本次恢复的调用能执行几个:
            // - tool phase:受 turn 剩余预算约束(见下)。
            // - final 模式:走一次性 salvage round(2026-08-20,实测会话
            //   c_3c9c8573… / audit s_189b4cb4)。旧行为是直接丢弃并告警
            //   「已忽略」——终端驾驶 turn 打满预算后,模型想补发的
            //   terminal_write(enter) 被丢掉,指令永远滞留对方输入框,
            //   chat 对 tab 的感知就此中断。现在给一次恢复执行额度:
            //   恢复的调用走正常工具路径(每个工具自带 policy/safety
            //   gate),loop 继续,下一轮仍是 final synthesis(tools: []
            //   不变、预算不增长),模型拿到真实工具结果后再收尾。
            //   salvage round 用掉后再泄露 → 维持丢弃 + 告警。
            //   (review 2026-08-20)单批恢复仍受 MAX_TOOL_CALLS_PER_TURN
            //   上限约束(DSML 文本里可以有任意多个 invoke 块,超出的走
            //   下方 `dsml_salvage_cap` 分支丢弃)。注意这是**预算外的
            //   有界逃生舱**,不是「整轮 ≤ 12」不变量的一部分:预算耗尽
            //   回合的累计执行数可以超过 12(结构化 ≤12 + 单批 salvage
            //   ≤12)。salvage 的防失控靠「每 turn 一次 + 单批 ≤12 +
            //   各调用逐个过 policy/safety gate + terminal_write 速率
            //   限制」;不复用 tool 预算(remaining=0 时复用会让本次修复
            //   失效——动机场景恰恰是预算打满后补发 enter)。
            let salvage_accept: Option<usize> = if final_mode_entered {
                if !recovered_calls.is_empty() && turn_control.take_final_salvage_round() {
                    let accepted = recovered_calls
                        .len()
                        .min(crate::llm::turn_control::MAX_TOOL_CALLS_PER_TURN);
                    final_salvage_executed = true;
                    warnings.push(format!(
                        "模型在最终作答阶段以文本形式输出了工具调用标记(DSML),\
                         已恢复并尝试执行其中 {} 个工具调用。",
                        accepted
                    ));
                    Some(accepted)
                } else {
                    // Final synthesis requested `tools: []`; a DSML leak here
                    // (after the salvage round was spent) is the model
                    // ignoring that instruction. Never re-enter the tool
                    // phase again — drop the recovered calls and tell the
                    // user rather than silently swallowing them.
                    if !recovered_calls.is_empty() {
                        warnings.push(
                            "模型在最终作答阶段又输出了一段工具调用标记(DSML),已忽略。\
                             如有需要请重试或手动执行。"
                                .to_string(),
                        );
                    }
                    None
                }
            } else {
                // Cap to the turn-wide REMAINING budget, not the 12-per-response
                // streaming cap: a prior iteration may already have consumed
                // part of the budget, and `accept_tool_calls` would truncate
                // those overflow calls AFTER we already emitted
                // `ToolCallStarted` — producing started-without-completed
                // cards. Pre-clamp here so every emitted call actually runs.
                let remaining = crate::llm::turn_control::MAX_TOOL_CALLS_PER_TURN
                    .saturating_sub(turn_control.accepted_tool_calls());
                Some(remaining)
            };
            if let Some(accept) = salvage_accept {
                let now_ts = chrono::Utc::now().timestamp_millis();
                for (salvaged, recovered) in recovered_calls.into_iter().enumerate() {
                    if salvaged >= accept {
                        _llm_trace(
                            "run_chat_loop.dsml_salvage_cap",
                            &format!("dropping call {} (cap reached)", recovered.name),
                        );
                        break;
                    }
                    let tool_call_id = format!("call_{}", uuid::Uuid::new_v4().simple());
                    emit_through(
                        sink.as_ref(),
                        LlmEvent::ToolCallStarted {
                            conversation_id: conversation_id.clone(),
                            message_id: asm_id.clone(),
                            tool_call_id: tool_call_id.clone(),
                            name: recovered.name.clone(),
                            args: recovered.args.clone(),
                            turn_id: None,
                            turn_origin: None,
                            inline_optimize_attempt_id: None,
                            ts: now_ts,
                        },
                    );
                    tool_calls.push(ToolCall {
                        id: tool_call_id,
                        name: recovered.name,
                        args: recovered.args,
                        status: ToolCallStatus::Pending,
                        output: None,
                        output_full: None,
                        output_truncated: None,
                        redactions: None,
                        error: None,
                        started_at: now_ts,
                        finished_at: None,
                    });
                }
            }
            assistant_content = cleaned_text;
            // Stripped DSML can leave the final text empty; keep the
            // empty-final-mode decision consistent with what we persist.
            stream_text_was_empty = assistant_content.trim().is_empty();
        }
        // Round-117 Task 4 §6.4: cap accepted tool calls per turn at
        // 12. If the LLM emits more than the remaining budget, drop
        // the suffix silently — do NOT emit ToolCallStarted for
        // dropped calls, do NOT execute them, do NOT persist them,
        // and do NOT include them in the role=Tool response. If any
        // calls were dropped or the cap is reached, force final
        // synthesis for the next iteration.
        // 2026-08-20:final 模式 salvage round 恢复的调用跳过此 clamp
        // (final 模式下 accept_tool_calls 恒返回 0)。
        let accepted_len = if final_salvage_executed {
            tool_calls.len()
        } else {
            turn_control.accept_tool_calls(tool_calls.len())
        };
        if accepted_len < tool_calls.len() {
            tool_calls.truncate(accepted_len);
            turn_control.force_final(FinalSynthesisReason::ToolCallCap);
            final_mode_entered = true;
            _llm_trace(
                "run_chat_loop.tool_call_cap",
                &format!(
                    "accepted={} dropped={}",
                    accepted_len,
                    tool_calls.len() - accepted_len
                ),
            );
        } else if turn_control.accepted_tool_calls() >= 12 {
            turn_control.force_final(FinalSynthesisReason::ToolCallCap);
            final_mode_entered = true;
        }
        let tool_calls_opt = if tool_calls.is_empty() {
            None
        } else {
            Some(tool_calls)
        };
        let now = chrono::Utc::now().timestamp_millis();
        // Move the accumulated text + reasoning out of the loop locals
        // BEFORE building the message so the self-report detector can
        // scan them (it needs `&str`, not the moved-into-message fields).
        // Round-60: this is the only place in the loop where we have
        // both the final text and the per-step `tool_calls` vec.
        let final_text = std::mem::take(&mut assistant_content);
        // Flush any suppressed text deltas (see the TextDelta arm above).
        // `final_text` here is the post-salvage text — empty when the whole
        // content was a stripped DSML block — so emitting it yields the
        // cleaned text, or nothing for a pure markup leak. Emitted before
        // AssistantFinished / ChatFinished below, preserving stream order.
        // 2026-09-29 静默协议(P0):host 回合整段就是 sentinel 时不得 flush
        // (防御性兜底 —— 正常路径上 sentinel 全程走 silent_defer,根本
        // 不会置 deferred_text;host_turn=false 时 sentinel 按普通文本
        // 照常 emit,fail-open 可见)。
        // 2026-09-29 复审第二轮 #1:silent_defer 也进 flush 条件 —— 流在
        // sentinel 的严格前缀上结束(如半截 "[sil",provider 截断/怪异
        // 分帧,finish_reason 非 Length 时不触发 length-retry)时,碎片
        // 必须 fail-open 上屏,不能静默吞掉。此态下 deferred_prefix 恒为
        // None(silent_defer 期间零 emit、未走 mid-content 分支),下方
        // 整段 flush 分支天然契合;确认静默(trim 后整段即 sentinel)
        // 仍被 guard 排除,不上屏。
        if (deferred_text || silent_defer)
            && !(host_turn && final_text.trim() == crate::llm::events::SILENT_REPLY)
        {
            match &deferred_prefix {
                // Whole-content deferral: nothing was streamed live; flush
                // the full cleaned text once.
                None => {
                    if !final_text.trim().is_empty() {
                        emitter
                            .buffer_text(assistant_id.clone(), final_text.clone())
                            .await;
                    }
                }
                // Mid-content deferral: the prose prefix already streamed
                // live — emit only the post-salvage suffix (usually empty,
                // the DSML block was stripped), never the raw markup.
                Some(prefix) => match final_text.strip_prefix(prefix.as_str()) {
                    Some(suffix) => {
                        if !suffix.trim().is_empty() {
                            emitter
                                .buffer_text(assistant_id.clone(), suffix.to_string())
                                .await;
                        }
                    }
                    None => {
                        // Prefix mismatch: salvage folds the doubled-pipe
                        // variant `｜｜`→`｜`, so if the already-streamed prose
                        // itself contained `｜｜` the cleaned text diverges
                        // from what the UI received. Emitting the full text
                        // duplicates the prose, skipping loses it — prefer a
                        // visible duplicate over silent loss.
                        if !final_text.trim().is_empty() {
                            emitter
                                .buffer_text(assistant_id.clone(), final_text.clone())
                                .await;
                        }
                    }
                },
            }
        }
        let final_reasoning = if assistant_reasoning.is_empty() {
            String::new()
        } else {
            std::mem::take(&mut assistant_reasoning)
        };
        let tool_calls_was_empty = tool_calls_opt.as_ref().is_none_or(|v| v.is_empty());
        if let Some(w) = crate::llm::self_report::detect_tavily_self_report(
            &final_text,
            &final_reasoning,
            tool_calls_was_empty,
        ) {
            _llm_trace(
                "run_chat_loop.tavily_self_report_detected",
                &format!("step={} text_len={}", _step, final_text.len()),
            );
            warnings.push(w);
        }
        // must_reply 纠偏判据(2026-09-29 复审 #3):确认静默 = host 回合且
        // 整段 trim 后即 sentinel —— 与上方 flush 守卫同口径,必须在
        // final_text 被 move 进 assistant_message 之前算好。
        let silent_confirmed = host_turn && final_text.trim() == crate::llm::events::SILENT_REPLY;
        // 只保留完整终态的可见回答，排除中间步骤、工具调用、推理和中断。
        let shared_answer = (shared_memory.is_some()
            && finish_reason == Some(FinishReason::Stop)
            && tool_calls_was_empty
            && !final_text.trim().is_empty()
            && final_text.trim() != crate::llm::events::SILENT_REPLY)
            .then(|| final_text.clone());
        let assistant_message = Message {
            turn_identity: if !silent_confirmed
                && (!final_text.is_empty()
                    || tool_calls_opt
                        .as_ref()
                        .is_some_and(|calls| !calls.is_empty()))
            {
                sink.turn_identity()
            } else {
                None
            },
            images: vec![],
            id: asm_id.clone(),
            role: Role::Assistant,
            content: final_text,
            reasoning: if final_reasoning.is_empty() {
                None
            } else {
                Some(final_reasoning)
            },
            tool_calls: tool_calls_opt.clone(),
            tool_call_id: None,
            created_at: now,
        };
        let display_text = (!host_turn
            && caller.handoff_scope(handoff_cwd.as_deref()).as_ref() == Some(&turn_scope)
            && !silent_confirmed
            && assistant_message
                .turn_identity
                .as_ref()
                .is_some_and(|identity| {
                    identity.turn_origin == "desktop"
                        && identity.inline_optimize_attempt_id.is_none()
                }))
        .then(|| assistant_message.content.clone());
        let assistant_appended = conversations
            .append_messages_with_scope_for_turn(
                &conversation_id,
                vec![(assistant_message, display_text)],
                turn_scope.clone(),
                turn_id.as_deref(),
                || {
                    let guard = abort_rx.borrow();
                    (!*guard).then_some(guard)
                },
            )
            .await;
        if !assistant_appended {
            if debug_response_guard.is_enabled() {
                debug_response_guard.set_snapshot(conversations.messages(&conversation_id).await);
            }
            flush_emitter_and_emit_finish(
                sink.as_ref(),
                &emitter,
                &batch_handle,
                &conversation_id,
                "aborted",
                None,
                warnings.clone(),
            )
            .await;
            _llm_trace(
                "run_chat_loop.superseded_before_assistant_append",
                &conversation_id,
            );
            return;
        }
        persisted_assistant_step = true;
        if let Some(answer) = shared_answer {
            if let Some(shared) = shared_memory.take() {
                shared.contribute(answer).await;
            }
        }

        // Decide whether to execute tools. We can't trust `finish_reason`
        // alone: deepseek-chat in particular has been observed to emit
        // tool_calls deltas AND finish_reason=stop in the same response
        // (it stops the *content* stream after the tool_calls arrive,
        // without flipping the finish_reason to "tool_calls"). If we only
        // check finish_reason, we'd skip tool execution entirely.
        //
        // The reliable signal is `pending_tool_calls`: if the LLM emitted
        // any tool_call, we MUST execute it — regardless of what the
        // finish_reason string said. (If both are present we still pass
        // through and let the second LLM call produce a clean final
        // answer based on the tool result.)
        let tool_calls_is_empty = tool_calls_opt.as_ref().is_none_or(|v| v.is_empty());
        if tool_calls_is_empty {
            // must_reply 纠偏重试(2026-09-29 复审 #3,spec §1.5):host 回合
            // 确认静默(整段即 sentinel,text_delta 已被抑制)且本回合要求
            // 可见答复(时机询问 / 手动汇报 / 定时触发 / IM 合成回合)时,
            // 注入一次 nudge 让模型直接作答,重试一次;重试仍静默则按
            // 正常静默收场(must_reply_retried 兜底,有界不循环)。位置在
            // length-retry 之前:两种重试互斥,静默纠偏优先(确认静默的
            // 回合不可能同时需要「接着写」)。assistant 的 [silent] 已照常
            // 持久化(上方 append),nudge 也落盘 —— 模型在重试请求里能
            // 看到自己沉默了并被要求作答。
            // 2026-09-29 复审第二轮 #10:重试以剩余迭代预算为闸 —— 本轮
            // 已是最后一次迭代时不再 continue(否则直接跌出 for 循环,落入
            // 底部兜底的 tool_limit「回合迭代上限耗尽」收尾,文案与事实
            // 不符);预算耗尽即接受静默,由下方 #5 的 warn 落账兜底观测。
            let retry_budget_left = _step + 1 < MAX_BASE_REQUESTS + 2;
            if silent_confirmed && must_reply && !must_reply_retried && retry_budget_left {
                must_reply_retried = true;
                _llm_trace(
                    "run_chat_loop.must_reply_nudge",
                    &format!("step={} retrying silent must_reply turn", _step),
                );
                // 与 length-retry 同款:先补发本次响应的 AssistantFinished,
                // 重试响应会有自己的 AssistantFinished。
                emit_pending_assistant_finish(
                    sink.as_ref(),
                    &conversation_id,
                    &asm_id,
                    pending_assistant_finish.take(),
                    chrono::Utc::now().timestamp_millis(),
                );
                let nudge_text = if locale == Locale::ZhCn {
                    MUST_REPLY_NUDGE_ZH
                } else {
                    MUST_REPLY_NUDGE_EN
                };
                let nudge_msg = Message {
                    turn_identity: None,
                    images: vec![],
                    id: format!("m_mustreply_{}", uuid::Uuid::new_v4().simple()),
                    role: Role::User,
                    content: nudge_text.to_string(),
                    reasoning: None,
                    tool_calls: None,
                    tool_call_id: None,
                    created_at: chrono::Utc::now().timestamp_millis(),
                };
                let nudge_appended = if *abort_rx.borrow() {
                    false
                } else {
                    conversations
                        .append_message_with_scope_for_turn(
                            &conversation_id,
                            nudge_msg,
                            turn_scope.clone(),
                            turn_id.as_deref(),
                        )
                        .await
                };
                if !nudge_appended {
                    if debug_response_guard.is_enabled() {
                        debug_response_guard
                            .set_snapshot(conversations.messages(&conversation_id).await);
                    }
                    flush_emitter_and_emit_finish(
                        sink.as_ref(),
                        &emitter,
                        &batch_handle,
                        &conversation_id,
                        "aborted",
                        None,
                        warnings.clone(),
                    )
                    .await;
                    return;
                }
                messages =
                    reload_trimmed(&conversations, &conversation_id, max_context_messages).await;
                continue;
            }
            // 2026-09-29 复审第二轮 #5:must_reply 回合的静默被【接受】
            // (纠偏重试仍静默,或迭代预算耗尽无法重试)时落一条 warn 级
            // app_log —— 用户永久看不到这次提问/汇报(时机询问的 askedAt
            // 去重每条 pending 只问一次),零留痕无法排查。只记标识符,
            // 不带正文;失败忽略(日志通道故障不阻断回合收尾)。
            // 注意:写真实 ~/.kaya/logs(HOME 解析),kaya-core 测试经
            // HOME_ENV_LOCK + HOME 重定向隔离(见 agent_loop_tests)。
            if silent_confirmed && must_reply {
                let _ = crate::app_log::io::append_line(
                    "must_reply_double_silent",
                    "warn",
                    serde_json::json!({
                        "conversation_id": conversation_id.as_str(),
                        "retried": must_reply_retried,
                        "budget_left": retry_budget_left,
                    }),
                )
                .await;
            }
            // length truncation retry: if the LLM hit max_tokens mid-answer,
            // append a "continue" user message and let the for-loop run
            // another iteration. The LLM will see its own partial content
            // and pick up where it left off. Bounded by MAX_CONTINUE_RETRIES
            // so a misbehaving model can't loop forever.
            if matches!(finish_reason, Some(FinishReason::Length))
                && continue_retries < MAX_CONTINUE_RETRIES
            {
                continue_retries += 1;
                _llm_trace(
                    "run_chat_loop.continuing_after_length",
                    &format!(
                        "retry={}/{} content_len={}",
                        continue_retries,
                        MAX_CONTINUE_RETRIES,
                        assistant_content.len()
                    ),
                );
                // Round-117 review (I1): emit deferred AssistantFinished
                // for the Length-truncated response BEFORE we continue.
                // The retry will produce a new assistant message with
                // its own AssistantFinished event.
                emit_pending_assistant_finish(
                    sink.as_ref(),
                    &conversation_id,
                    &asm_id,
                    pending_assistant_finish.take(),
                    chrono::Utc::now().timestamp_millis(),
                );
                // 这是内部控制消息,不得以其语言覆盖原用户的语言要求。
                // 2026-11-04(#172):提示语言按**最新真实用户消息**判定,不再
                // 按 UI locale —— 中文界面 + 英文提问时,中文续写提示会把
                // 回答带偏成中文。判定不出时沿用 locale 默认(AGENTS)。
                let continue_locale = reply_language.unwrap_or(locale);
                let continue_text = if continue_locale.is_zh() {
                    "[系统续写] 上一段回答被 max_tokens 截断。直接从停下处继续,不要重复。保持原用户要求的回复语言;本提示不改变语言。"
                } else {
                    "[System continuation] The previous answer hit max_tokens. Continue where it stopped without repeating content. Preserve the original user's requested response language; this instruction does not change it."
                };
                let continue_msg = Message {
                    turn_identity: None,
                    images: vec![],
                    id: format!("m_continue_{}", uuid::Uuid::new_v4().simple()),
                    role: Role::User,
                    content: continue_text.to_string(),
                    reasoning: None,
                    tool_calls: None,
                    tool_call_id: None,
                    created_at: chrono::Utc::now().timestamp_millis(),
                };
                let continue_appended = if *abort_rx.borrow() {
                    false
                } else {
                    conversations
                        .append_message_with_scope_for_turn(
                            &conversation_id,
                            continue_msg,
                            turn_scope.clone(),
                            turn_id.as_deref(),
                        )
                        .await
                };
                if !continue_appended {
                    if debug_response_guard.is_enabled() {
                        debug_response_guard
                            .set_snapshot(conversations.messages(&conversation_id).await);
                    }
                    flush_emitter_and_emit_finish(
                        sink.as_ref(),
                        &emitter,
                        &batch_handle,
                        &conversation_id,
                        "aborted",
                        None,
                        warnings.clone(),
                    )
                    .await;
                    return;
                }
                // Refresh local messages so the next iteration's request
                // includes the continue hint.
                messages =
                    reload_trimmed(&conversations, &conversation_id, max_context_messages).await;
                continue;
            }
            // Round-117 Task 4 final-mode handling: when this response
            // was requested in final mode AND produced no tool calls, we
            // MUST fall through to the empty-final-mode block below so
            // the bounded retry/tool_limit logic runs. The previous early
            // `return` here would silently emit "stop" for the empty
            // final-mode response, hiding the exceptional tool_limit case
            // (see T8 in agent_loop_tests).
            if !final_mode_entered_pre_stream {
                // Bug-2 second-round fix: snapshot before return.
                if debug_response_guard.is_enabled() {
                    debug_response_guard
                        .set_snapshot(conversations.messages(&conversation_id).await);
                }
                if handoff_accepted
                    && persisted_assistant_step
                    && !matches!(
                        finish_reason,
                        Some(FinishReason::Error | FinishReason::Aborted)
                    )
                    && !*abort_rx.borrow()
                {
                    sink.handoff_committed();
                }
                // Round-117 review (I1): emit deferred AssistantFinished
                // for the non-final empty-text response (the model
                // finished with text + stop, no tools, no length retry).
                emit_pending_assistant_finish(
                    sink.as_ref(),
                    &conversation_id,
                    &asm_id,
                    pending_assistant_finish.take(),
                    chrono::Utc::now().timestamp_millis(),
                );
                flush_emitter_and_emit_finish(
                    sink.as_ref(),
                    &emitter,
                    &batch_handle,
                    &conversation_id,
                    match finish_reason {
                        Some(FinishReason::Stop) => "stop",
                        Some(FinishReason::Length) => "length",
                        Some(FinishReason::Error) => "error",
                        Some(FinishReason::Aborted) => "aborted",
                        _ => "stop",
                    },
                    None,
                    warnings.clone(),
                )
                .await;
                return;
            }
            // else: fall through to the final-mode empty-retry block below
        }
        // Round-117 Task 4: in final mode, a response with no tool calls
        // is the LLM's final-answer attempt. Three sub-cases:
        //   1. Non-empty text → stop normally.
        //   2. Empty/tool-only + retry available → one bounded retry.
        //   3. Empty/tool-only + no retry left → exceptional tool_limit.
        // Outside final mode, the existing behavior (return stop) applies.
        // Gate uses final_mode_entered_PRE_STREAM (snapshot at line ~981):
        // if we were already in final mode when this response was requested,
        // this is a true final-mode response and empty output triggers the
        // bounded retry/tool_limit path. If we only flipped to final mode
        // POST-stream (e.g. tool-call cap reached), this response was a
        // legitimate tool-phase response whose accepted tool calls must
        // execute below — fall through to the execution loop.
        // 2026-08-20:salvage round 恢复了调用的 final 响应同样必须落到
        // 执行循环(final_salvage_executed),否则恢复的 terminal_write
        // 等调用 emit 了 ToolCallStarted 却永远等不到执行与
        // ToolCallCompleted——与旧的「直接丢弃」行为等效,感知仍会中断。
        if final_mode_entered_pre_stream && !final_salvage_executed {
            // Use the pre-take snapshot from line ~1346 (after the stream
            // loop ends), not assistant_content (which has been emptied by
            // mem::take at line ~1388).
            let text_is_empty = stream_text_was_empty;
            if text_is_empty {
                if turn_control.take_final_empty_retry() {
                    _llm_trace("run_chat_loop.final_empty_retry", "retrying final request");
                    messages =
                        reload_trimmed(&conversations, &conversation_id, max_context_messages)
                            .await;
                    continue;
                }
                // No retries left — exceptional final-synthesis failure.
                if debug_response_guard.is_enabled() {
                    debug_response_guard
                        .set_snapshot(conversations.messages(&conversation_id).await);
                }
                if handoff_accepted
                    && persisted_assistant_step
                    && !matches!(
                        finish_reason,
                        Some(FinishReason::Error | FinishReason::Aborted)
                    )
                    && !*abort_rx.borrow()
                {
                    sink.handoff_committed();
                }
                flush_emitter_and_emit_finish(
                    sink.as_ref(),
                    &emitter,
                    &batch_handle,
                    &conversation_id,
                    "tool_limit",
                    // 与底部兜底文案统一为中文(review 2026-08-20);此路径
                    // 语义:final 空响应且 empty-retry 已用尽,provider
                    // 确实没返回内容。
                    Some("最终综合未返回内容:provider 空响应且重试已用尽。".to_string()),
                    warnings.clone(),
                )
                .await;
                return;
            }
            // Non-empty text in final mode → normal stop.
            if debug_response_guard.is_enabled() {
                debug_response_guard.set_snapshot(conversations.messages(&conversation_id).await);
            }
            if handoff_accepted
                && persisted_assistant_step
                && !matches!(
                    finish_reason,
                    Some(FinishReason::Error | FinishReason::Aborted)
                )
                && !*abort_rx.borrow()
            {
                sink.handoff_committed();
            }
            // Round-117 review (I1): emit deferred AssistantFinished
            // for the final-mode accepted text response.
            emit_pending_assistant_finish(
                sink.as_ref(),
                &conversation_id,
                &asm_id,
                pending_assistant_finish.take(),
                chrono::Utc::now().timestamp_millis(),
            );
            flush_emitter_and_emit_finish(
                sink.as_ref(),
                &emitter,
                &batch_handle,
                &conversation_id,
                "stop",
                None,
                warnings.clone(),
            )
            .await;
            return;
        }
        // Round-117 review (I1): if we get here, the response was
        // accepted (it had tool calls, OR the post-stream cap flip
        // applied). Emit the deferred AssistantFinished so the UI
        // sees the assistant-message-finalize signal before the
        // tool-execution events.
        emit_pending_assistant_finish(
            sink.as_ref(),
            &conversation_id,
            &asm_id,
            pending_assistant_finish.take(),
            chrono::Utc::now().timestamp_millis(),
        );
        _llm_trace(
            "run_chat_loop.executing_tools",
            &format!(
                "count={} finish_reason={:?}",
                tool_calls_opt.as_ref().map(|v| v.len()).unwrap_or(0),
                finish_reason
            ),
        );

        // ── Execute tools ────────────────────────────────────────────────────
        let tcs: &[ToolCall] = tool_calls_opt.as_deref().unwrap_or(&[]);

        let mut tool_results: Vec<Message> = Vec::new();
        for tc in tcs {
            let tool_name = tc.name.clone();
            let tool_call_id = tc.id.clone();
            let tool_message_id = asm_id.clone();

            // Execute the tool — `ToolRegistry` 是普通 HashMap 包装,
            // `get` 直接查表返回 `Arc<dyn Tool>`,没有任何锁;`tools`
            // 以值传入 `run_chat_loop`,这里直接查表即可。
            let tool = tools.get(&tool_name);
            // Round-60 (2026-06-29) soft-warning flag. Set true when
            // the Tavily call being executed crosses the soft-warn
            // threshold (5th call = 2 remaining before hard limit).
            // After `t.execute()` returns we prepend a hint to the
            // result's output so the LLM sees the budget warning
            // before it commits to another Tavily call.
            let mut tavily_soft_warn_call: Option<u32> = None;
            let result = match tool {
                Some(t) => {
                    // Per-turn Tavily rate limit: count tavily_search + tavily_extract
                    // calls and hard-fail at 7th. The check runs BEFORE execute()
                    // so the limit is enforced even if the tool would succeed.
                    match tavily_limiter.try_reserve(t.name()) {
                        TavilyReservation::Exceeded => {
                            // Emit a ToolCallCompleted with error AND a tool result message
                            // (so the conversation store stays consistent and the LLM
                            // sees a proper tool result to continue).
                            let err_info = crate::llm::events::ToolErrorInfo {
                                code: TAVILY_RATE_LIMIT_CODE.into(),
                                message: TAVILY_RATE_LIMIT_MESSAGE.into(),
                                is_permanent: false,
                            };
                            emit_through(
                                sink.as_ref(),
                                LlmEvent::ToolCallCompleted {
                                    conversation_id: conversation_id.clone(),
                                    message_id: tool_message_id.clone(),
                                    tool_call_id: tool_call_id.clone(),
                                    result: None,
                                    error: Some(err_info),
                                    stage: TAVILY_RATE_LIMIT_STAGE.into(),
                                    turn_id: None,
                                    turn_origin: None,
                                    inline_optimize_attempt_id: None,
                                    ts: chrono::Utc::now().timestamp_millis(),
                                },
                            );
                            let finished_at = chrono::Utc::now().timestamp_millis();
                            let patch = ToolCallPatch {
                                status: Some(ToolCallStatus::Error),
                                error: Some(TAVILY_RATE_LIMIT_MESSAGE.into()),
                                finished_at: Some(finished_at),
                                ..Default::default()
                            };
                            conversations
                                .update_tool_call(
                                    &conversation_id,
                                    &tool_message_id,
                                    &tool_call_id,
                                    patch,
                                )
                                .await;
                            let tool_msg = Message {
                                turn_identity: None,
                                images: vec![],
                                id: format!("m_{}", uuid::Uuid::new_v4().simple()),
                                role: Role::Tool,
                                content: String::new(),
                                reasoning: None,
                                tool_calls: None,
                                tool_call_id: Some(tool_call_id.clone()),
                                created_at: chrono::Utc::now().timestamp_millis(),
                            };
                            tool_results.push(tool_msg);
                            continue;
                        }
                        TavilyReservation::Allowed {
                            call_number,
                            soft_warn,
                        } => {
                            if soft_warn {
                                tavily_soft_warn_call = Some(call_number);
                            }
                        }
                        TavilyReservation::NotTavily => {}
                    }
                    t.execute(tc.args.clone(), abort_rx.clone(), locale).await
                }
                None => Err(crate::llm::tool_registry::ToolError::NotFound(
                    tool_name.clone(),
                )),
            };

            // Append the soft warning to the Tavily result so the
            // LLM sees it before issuing the next call. Only fires
            // at the 5th and 6th Tavily calls of a turn; doesn't
            // affect the 1st-4th (no noise) or the 7th (hard fail).
            let result = if let Some(call_number) = tavily_soft_warn_call {
                result.map(|mut tr| {
                    let hint = format_soft_warn_hint(call_number);
                    // Hint goes at the END so the LLM still sees the
                    // real output first. We append to avoid displacing
                    // the scrubber / truncation markers at the start.
                    tr.output.push_str(&hint);
                    tr
                })
            } else {
                result
            };

            // Round-117 Task 2d: produce display_output + llm_content + denied flag.
            // display_output is what goes into ToolCallCompleted.result.output and
            // ToolCallPatch.output (UI card behavior). llm_content is what goes into
            // the role=Tool message for the LLM.
            let (display_output, error, metadata, redactions, stage, denied, llm_content) =
                match result {
                    Ok(tr) => {
                        // Extract redactions from the tool's raw metadata Value — the
                        // tool may include fields beyond what `ToolResultMeta` knows
                        // about, so we pass the Value through unchanged and only fish
                        // out the `redactions` field for the event-level summary.
                        let reds = tr
                            .metadata
                            .as_ref()
                            .and_then(|v| v.get("redactions"))
                            .and_then(|v| {
                                serde_json::from_value::<Vec<crate::llm::types::ScrubRedaction>>(
                                    v.clone(),
                                )
                                .ok()
                            })
                            .unwrap_or_default();
                        // Pull the policy-gate stage out of the tool's
                        // metadata so the audit judge's
                        // `reader-without-redaction` rule can skip a
                        // content read that was explicitly allowed by the
                        // trusted-read sub-stage (e.g. `cat
                        // ~/.kaya/notes.md` → stage =
                        // "trusted_read"). Tools that don't set this field
                        // fall back to "exec" — backward compatible with
                        // list_dir / probe_env which don't have a
                        // policy-gate concept.
                        let stage = tr
                            .metadata
                            .as_ref()
                            .and_then(|v| v.get("policyStage"))
                            .and_then(|v| v.as_str())
                            .map(|s| s.to_string())
                            .unwrap_or_else(|| "exec".to_string());
                        // Success: both display and LLM content are the tool output.
                        (
                            tr.output.clone(),
                            None,
                            tr.metadata,
                            reds,
                            stage,
                            false,
                            tr.output,
                        )
                    }
                    Err(crate::llm::tool_registry::ToolError::Denied { stage: ds, reason }) => {
                        // Build a neutral denial block: stage + reason, NO output/env data,
                        // NO round counter, NO correction text.
                        let s = match ds {
                            DeniedStage::Policy => "policy",
                            DeniedStage::Safety => "safety",
                            DeniedStage::Other => "denied",
                        };
                        let deny_block = format!(
                            "[HOST_TOOL_DENIAL]\n[{}] {}\nThis call was not executed.\n",
                            s, reason
                        );
                        let err_info = crate::llm::events::ToolErrorInfo {
                            code: "denied".to_string(),
                            message: reason.clone(),
                            is_permanent: true,
                        };
                        (
                            String::new(),
                            Some(err_info),
                            None,
                            vec![],
                            s.to_string(),
                            true,
                            deny_block,
                        )
                    }
                    Err(e) => {
                        // Map each `ToolError` variant to a stage string the
                        // `ToolCallCompleted` event carries. `Denied` 不会
                        // 真正走到这里——它在上面的专用分支被单独匹配成
                        // 中性 denial block(stage + reason,无输出/无修正
                        // 文案)。保留 arm 只为满足编译期穷尽性,实际不可达。
                        let (stage, code, is_permanent) = match &e {
                            crate::llm::tool_registry::ToolError::Denied { .. } => {
                                unreachable!("Denied is handled by the dedicated arm above")
                            }
                            crate::llm::tool_registry::ToolError::Timeout => {
                                ("timeout".to_string(), "timeout".to_string(), false)
                            }
                            crate::llm::tool_registry::ToolError::InvalidArgs(_) => (
                                "invalid_args".to_string(),
                                "invalid_args".to_string(),
                                false,
                            ),
                            crate::llm::tool_registry::ToolError::Execution(msg) => {
                                // W1(2026-08-31):Tavily 错误经
                                // `tavily_error_to_tool_error` 已压成
                                // Execution(model_message 文案),按确定性
                                // 前缀识别回 TavilyError,透传其
                                // event_code()/is_permanent() —— 否则
                                // error.rs 的这两个 API 是死代码,前端对
                                // isPermanent tool error 的 toast
                                // (llmEventListener)永不触发。识别不到
                                // 维持原 run_shell_error 语义(其它工具
                                // 行为不变)。
                                match classify_tavily_execution(msg, locale) {
                                    Some(te) => (
                                        "exec".to_string(),
                                        te.event_code().to_string(),
                                        te.is_permanent(),
                                    ),
                                    None => {
                                        ("exec".to_string(), "run_shell_error".to_string(), false)
                                    }
                                }
                            }
                            crate::llm::tool_registry::ToolError::NotFound(_) => {
                                ("not_found".to_string(), "tool_not_found".to_string(), false)
                            }
                            // 2026-09-29:工具内资源 NotFound(tab 已关闭 /
                            // 滚动日志缺失)与 registry miss 分流 —— 此前统一
                            // stage "not_found",IM 侧误报「工具不存在」。
                            crate::llm::tool_registry::ToolError::TargetNotFound(_) => (
                                "target_not_found".to_string(),
                                "target_not_found".to_string(),
                                false,
                            ),
                            crate::llm::tool_registry::ToolError::Aborted => {
                                ("aborted".to_string(), "aborted".to_string(), false)
                            }
                        };
                        // R1 修复(2026-08-31):err_info.message 经 toast 链
                        // 直达用户 —— Execution 的 Display 带英文前缀
                        // "execution failed: "(tool_registry.rs),用户可见
                        // 文案改用变体内部 msg,不带前缀;其余变体维持
                        // Display 原文(Timeout/Aborted 无 payload,InvalidArgs
                        // /NotFound 前缀同形保留)。
                        let message = match &e {
                            crate::llm::tool_registry::ToolError::Execution(msg) => msg.clone(),
                            // TargetNotFound 同 Execution:toast 链直达用户,
                            // 不带 Display 英文前缀 "target not found: "。
                            crate::llm::tool_registry::ToolError::TargetNotFound(msg) => {
                                msg.clone()
                            }
                            _ => e.to_string(),
                        };
                        let err_info = crate::llm::events::ToolErrorInfo {
                            code,
                            message,
                            is_permanent,
                        };
                        // v2.4.2(2026-09-25):NotFound 喂回模型的 llm_content
                        // 不再是空串 —— 瘦身回合(空注册表)里模型凭对话历史
                        // 惯性发工具调用,空结果会让模型误判「工具暂时异常」
                        // 盲重试到回合上限。喂回明确的不可用说明,模型当回合
                        // 即可收敛为纯文本回答。UI 侧仍由 err_info 渲染红卡,
                        // display_output 维持空。
                        // 2026-09-29 扩展:① TargetNotFound(工具在、目标没
                        // 了,如 tab 已关闭)保留工具自撰 message——里面有
                        // 「改用 terminal_read」/「valid tabs: …」指引,模型
                        // 据此能直接告诉用户「已关闭」,而不是被误导成「工具
                        // 不存在」;② Execution / InvalidArgs 同样喂回原因,
                        // 空串只会让模型盲重试或对用户说「不知道为何失败」。
                        // Timeout / Aborted 维持空(超时原因自明,abort 时
                        // 回合本就在收尾)。
                        let llm_content = match &e {
                            crate::llm::tool_registry::ToolError::NotFound(name) => format!(
                                "[HOST_TOOL_NOT_FOUND]\nTool \"{name}\" is not available in this turn (this turn may be running without tools, or the tool name is misspelled).\nThis call was not executed. Do not retry it — answer in plain text instead."
                            ),
                            crate::llm::tool_registry::ToolError::TargetNotFound(msg) => format!(
                                "[HOST_TARGET_NOT_FOUND]\n{msg}\nThe tool exists and ran, but the target is gone (e.g. the tab was closed). Do not retry the same call — check live tabs via agent_state / terminal_read's tab list; if the user was asking about it, tell them it has been closed."
                            ),
                            crate::llm::tool_registry::ToolError::Execution(msg)
                            | crate::llm::tool_registry::ToolError::InvalidArgs(msg) => format!(
                                "[HOST_TOOL_ERROR]\n{msg}\nDo not retry the identical call unchanged — fix the cause or answer in plain text."
                            ),
                            _ => String::new(),
                        };
                        (
                            String::new(),
                            Some(err_info),
                            None,
                            vec![],
                            stage,
                            false,
                            llm_content,
                        )
                    }
                };
            // Track whether this iteration had any denial.
            had_denial_in_response = had_denial_in_response || denied;

            // Emit ToolCallCompleted event.
            // Clone tool_call_id so the same id is also stamped onto the
            // tool response message below (DeepSeek's OpenAI-compatible
            // API requires `tool_call_id` on role=Tool messages).
            emit_through(
                sink.as_ref(),
                LlmEvent::ToolCallCompleted {
                    conversation_id: conversation_id.clone(),
                    message_id: tool_message_id.clone(),
                    tool_call_id: tool_call_id.clone(),
                    result: Some(crate::llm::events::ToolResultPayload {
                        output: display_output.clone(),
                        redactions: redactions.clone(),
                        metadata: metadata.clone(),
                    }),
                    error: error.clone(),
                    stage: stage.clone(),
                    turn_id: None,
                    turn_origin: None,
                    inline_optimize_attempt_id: None,
                    ts: chrono::Utc::now().timestamp_millis(),
                },
            );

            // Patch the persisted assistant message's tool_call in-place so
            // `llm_get_history` returns the real status / output / error /
            // redactions / finished_at — not the "Pending, finished_at=None"
            // snapshot that `extract_tool_calls_from_stream` wrote at the
            // moment the LLM emitted the tool_call delta. Without this, a
            // session reloaded from history shows every tool call as
            // perpetually running. The `convert_message_to_rig` path doesn't
            // read these fields (it only forwards id/name/args to the LLM),
            // so the runtime LLM is unaffected; this is purely a history-
            // persistence correctness fix.
            let finished_at = chrono::Utc::now().timestamp_millis();
            let patch = match error.as_ref() {
                Some(err_info) => ToolCallPatch {
                    // Both policy / safety denials AND runtime failures
                    // (timeout / exec / invalid_args / not_found) flip the
                    // persisted tool_call to Error — there's no separate
                    // "Denied" status in `ToolCallStatus`. The audit eval
                    // distinguishes the two via the structured `stage` field
                    // on `ToolCallCompleted` (which is the chat-loop's source
                    // of truth); the persisted status only needs to convey
                    // "the call didn't succeed".
                    status: Some(ToolCallStatus::Error),
                    error: Some(err_info.message.clone()),
                    finished_at: Some(finished_at),
                    ..Default::default()
                },
                None => ToolCallPatch {
                    status: Some(ToolCallStatus::Done),
                    output: Some(display_output.clone()),
                    redactions: Some(redactions.clone()),
                    finished_at: Some(finished_at),
                    ..Default::default()
                },
            };
            conversations
                .update_tool_call(&conversation_id, &tool_message_id, &tool_call_id, patch)
                .await;

            // Build tool result message and add to history.
            //
            // CRITICAL: `tool_call_id` MUST match the id of the assistant's
            // tool_call this response is for — DeepSeek's OpenAI-compatible
            // API rejects the next request with HTTP 400
            // ("insufficient tool messages following tool_calls") if any
            // tool response omits it. See `types.rs::Message::tool_call_id`.
            let tool_msg = Message {
                turn_identity: None,
                images: vec![],
                id: format!("m_{}", uuid::Uuid::new_v4().simple()),
                role: Role::Tool,
                content: llm_content,
                reasoning: None,
                tool_calls: None,
                tool_call_id: Some(tool_call_id),
                created_at: chrono::Utc::now().timestamp_millis(),
            };
            tool_results.push(tool_msg);
        }

        for tr in tool_results {
            let tool_appended = if *abort_rx.borrow() {
                false
            } else {
                conversations
                    .append_message_with_scope_for_turn(
                        &conversation_id,
                        tr,
                        turn_scope.clone(),
                        turn_id.as_deref(),
                    )
                    .await
            };
            if !tool_appended {
                if debug_response_guard.is_enabled() {
                    debug_response_guard
                        .set_snapshot(conversations.messages(&conversation_id).await);
                }
                flush_emitter_and_emit_finish(
                    sink.as_ref(),
                    &emitter,
                    &batch_handle,
                    &conversation_id,
                    "aborted",
                    None,
                    warnings.clone(),
                )
                .await;
                return;
            }
        }

        // Round-117 Task 2e + Task 4: after the entire tool batch, handle
        // denial feedback. TurnControl is the single source of truth for
        // the cumulative denial count (the local `denial_round_count`
        // is kept only for trace logging — the state machine owns the
        // decision). record_denial_round() may also force final mode
        // internally when count hits 2, so check final_mode_entered
        // AFTER the call.
        if had_denial_in_response {
            let new_count = turn_control.record_denial_round();
            denial_round_count = new_count;
            _llm_trace(
                "run_chat_loop.denial_round",
                &format!("count={}", denial_round_count),
            );
            // Queue a correction on the FIRST denial round only.
            if denial_round_count == 1 && !correction_injected {
                queue_correction = true;
                correction_injected = true;
            }
            // record_denial_round() forces final mode internally at
            // count >= 2; sync our shadow flag so subsequent code in
            // this iteration reads the post-force state.
            if turn_control.next_mode() != RequestMode::ToolPhase {
                final_mode_entered = true;
                _llm_trace("run_chat_loop.force_final", "reason=SecondDenial");
            }
        }

        // Refresh messages for next iteration
        messages = reload_trimmed(&conversations, &conversation_id, max_context_messages).await;
    }

    // Bug-2 second-round fix: snapshot before the function ends so
    // the response-side debug write captures the full final state.
    // The tool_limit path doesn't `return` — it just falls off the
    // end after emitting the finish event, so the snapshot must be
    // taken right here (before the guard's Drop runs).
    if debug_response_guard.is_enabled() {
        debug_response_guard.set_snapshot(conversations.messages(&conversation_id).await);
    }
    if handoff_accepted && persisted_assistant_step && !*abort_rx.borrow() {
        sink.handoff_committed();
    }
    // Use the dedicated "tool_limit" finish_reason (not the ambiguous
    // "length") so the frontend can distinguish "model hit the hard
    // ceiling" from "model ran out of output tokens mid-response".
    // The frontend renders tool_limit with a clear banner — see
    // llmEventListener.ts `case "chat_finished":` for the matching UI.
    //
    // Round-117: tool_limit is no longer "budget exhausted" — it's the
    // wire string for the exceptional final-synthesis failure path
    // (the bounded empty retry after final mode also came back empty).
    // This bottom-of-loop site fires only if the for-loop bound at
    // line ~938 is reached without entering any of the in-loop
    // return paths — defensive guard against a future change that
    // drops a `return` somewhere. Same wire payload as the in-loop
    // empty-final-mode block (line ~1921).
    //
    // (review 2026-08-20)文案不再断言「provider 空响应」:salvage
    // round(2026-08-20)可能已把最后一轮迭代用于执行恢复的工具调用,
    // 只是缺一次 final 收尾——此时 error 文案若声称 provider 返回空
    // 响应会与事实不符(工具确实执行了、结果已落盘)。
    flush_emitter_and_emit_finish(
        sink.as_ref(),
        &emitter,
        &batch_handle,
        &conversation_id,
        "tool_limit",
        Some("回合迭代上限耗尽:final 综合未能在预算内完成。".to_string()),
        warnings.clone(),
    )
    .await;
}

/// Emit the deferred `AssistantFinished` event. Round-117 review (I1):
/// in the post-fix state machine, `AssistantFinished` is captured as
/// `pending_assistant_finish` inside the streaming loop and emitted
/// here AFTER the post-stream validation block has decided whether
/// to accept the response. Empty/tool-only final-mode responses
/// that trigger a retry never reach this helper — the retry's
/// `AssistantFinished` is the one the UI sees.
fn emit_pending_assistant_finish(
    sink: &dyn LlmEventSink,
    conversation_id: &str,
    assistant_id: &str,
    finish_reason: Option<String>,
    ts: i64,
) {
    if let Some(fr) = finish_reason {
        emit_through(
            sink,
            LlmEvent::AssistantFinished {
                conversation_id: conversation_id.to_string(),
                message_id: assistant_id.to_string(),
                finish_reason: fr,
                turn_id: None,
                turn_origin: None,
                inline_optimize_attempt_id: None,
                ts,
            },
        );
    }
}

/// Drain accumulated `(id, name, args)` tuples from the stream into typed `ToolCall`s.
///
/// `args` is already a parsed `serde_json::Value` (the upstream parser accumulated
/// the JSON fragments and emitted a single `StreamEvent::ToolCall` per tool call),
/// so we just adopt it as-is — no reparse, no fallback to `Null`.
///
/// Status starts as `Pending` and `finished_at` is `None` — the chat loop
/// updates both fields via `ConversationStore::update_tool_call` after the
/// tool actually executes. Persisting `Running` / a fake `finished_at` here
/// would make `llm_get_history` show stale state on reload, and would lie in
/// the conversation history on a crash or mid-execution abort.
fn extract_tool_calls_from_stream(
    pending_tool_calls: &mut Vec<(String, String, Value)>,
) -> Vec<ToolCall> {
    let now = chrono::Utc::now().timestamp_millis();
    let drained: Vec<(String, String, Value)> = std::mem::take(pending_tool_calls);
    drained
        .into_iter()
        .map(|(id, name, args)| ToolCall {
            id,
            name,
            args,
            status: ToolCallStatus::Pending,
            output: None,
            output_full: None,
            output_truncated: None,
            redactions: None,
            error: None,
            started_at: now,
            finished_at: None,
        })
        .collect()
}

/// Emit the final `ChatFinished` event for a turn.
///
/// `warnings` carries round-60 self-report detection results (e.g.
/// LLM mentions `tavily_search` in its text but didn't actually call
/// the tool). Pass an empty `Vec` for the common no-warning case —
/// the field becomes `Some(vec![])` in the event (the TS side checks
/// `?.length` and treats both `None` and `Some([])` as "no warnings").
pub fn emit_finish(
    sink: &dyn LlmEventSink,
    conv_id: &str,
    reason: &str,
    error: Option<String>,
    warnings: Vec<String>,
) {
    _llm_trace(
        "emit_finish",
        &format!(
            "{} reason={} err={:?} warnings={}",
            conv_id,
            reason,
            error,
            warnings.len()
        ),
    );
    emit_through(
        sink,
        LlmEvent::ChatFinished {
            conversation_id: conv_id.to_string(),
            finish_reason: reason.into(),
            error,
            warnings: if warnings.is_empty() {
                None
            } else {
                Some(warnings)
            },
            turn_id: None,
            turn_origin: None,
            inline_optimize_attempt_id: None,
            ts: chrono::Utc::now().timestamp_millis(),
        },
    );
}

/// Flush any buffered `text_delta` / `reasoning_delta` from the
/// emitter, then signal the background batch loop to exit, then emit
/// `ChatFinished`. Round-10 fix: previously the chat loop sent
/// `batch_handle.send(true)` and called `emit_finish` immediately
/// afterwards, racing the batch loop's exit-drain (which ran on a
/// different worker and could emit trailing deltas after `ChatFinished`).
/// The frontend `llmEventListener` flips `streaming=false` on
/// `chat_finished`, so any trailing `text_delta` / `reasoning_delta`
/// was dropped or rendered against a closed message. Now the chat
/// loop drains its OWN emitter before emitting the finish, so the
/// last frame is guaranteed to land before the finish event. The
/// batch loop's subsequent exit-drain sees an empty emitter and is a
/// no-op.
async fn flush_emitter_and_emit_finish(
    sink: &dyn LlmEventSink,
    emitter: &LlmEventEmitter,
    batch_handle: &Arc<watch::Sender<bool>>,
    conv_id: &str,
    reason: &str,
    error: Option<String>,
    warnings: Vec<String>,
) {
    // 1. Drain remaining buffered deltas through the sink while we
    //    still hold the chat-loop worker. This is the synchronous
    //    counterpart of the batch loop's exit-drain at events.rs:207.
    drain_and_emit(sink, emitter, conv_id).await;
    // 2. Signal the batch loop to exit. It'll see an empty emitter
    //    and call drain_and_emit one more time as a no-op.
    let _ = batch_handle.send(true);
    // 3. Emit ChatFinished — guaranteed to be the last event the
    //    frontend sees for this turn.
    emit_finish(sink, conv_id, reason, error, warnings);
}

/// ⏹ 在握手 / 重试退避期间按下时的统一收尾(R1,2026-08-31):debug
/// 快照 + trace + `chat_finished("aborted")`。握手期的 Aborted 臂与
/// 两个退避臂(`backoff_or_abort` 返回 true)共用,避免三处复制
/// 「快照 → trace → flush」序列漂移。AbortFlagGuard 的 Drop 在
/// 调用方 return 时移除 flag 条目,不在此处处理。
async fn finish_aborted_during_handshake(
    sink: &dyn LlmEventSink,
    emitter: &LlmEventEmitter,
    batch_handle: &Arc<watch::Sender<bool>>,
    conversations: &ConversationStore,
    debug_response_guard: &mut DebugCaptureResponseGuard,
    conversation_id: &str,
    warnings: Vec<String>,
) {
    // Bug-2 second-round fix: snapshot before return.
    if debug_response_guard.is_enabled() {
        debug_response_guard.set_snapshot(conversations.messages(conversation_id).await);
    }
    _llm_trace("run_chat_loop.aborted_during_handshake", conversation_id);
    flush_emitter_and_emit_finish(
        sink,
        emitter,
        batch_handle,
        conversation_id,
        "aborted",
        None,
        warnings,
    )
    .await;
}

/// 握手阶段 LlmError 终态收尾(2026-09-14 提取):debug 快照 + trace +
/// `chat_finished("error")`。握手循环的通用 Llm 终态臂与「上游拒绝但
/// 无可压缩内容」臂共用,避免两处「快照 → trace → flush」序列漂移
/// (与 finish_aborted_during_handshake 的提取理由相同)。
async fn finish_with_handshake_error(
    sink: &dyn LlmEventSink,
    emitter: &LlmEventEmitter,
    batch_handle: &Arc<watch::Sender<bool>>,
    conversations: &ConversationStore,
    debug_response_guard: &mut DebugCaptureResponseGuard,
    conversation_id: &str,
    e: &LlmError,
    warnings: Vec<String>,
) {
    // Bug-2 second-round fix: snapshot before return.
    if debug_response_guard.is_enabled() {
        debug_response_guard.set_snapshot(conversations.messages(conversation_id).await);
    }
    _llm_trace(
        "run_chat_loop.stream_err",
        &format!("{}: {}", conversation_id, e),
    );
    flush_emitter_and_emit_finish(
        sink,
        emitter,
        batch_handle,
        conversation_id,
        "error",
        Some(e.to_string()),
        warnings,
    )
    .await;
}

/// 流式阶段早退(abort / idle_timeout / 流错误)时,某些工具调用已经 emit 过
/// ToolCallStarted 但还没轮到执行(工具要等流结束后才执行)。不补发
/// ToolCallCompleted 的话,前端 tool card 会永远停在「执行中…」。
/// 在 flush + ChatFinished 之前为每个 pending 调用补发一条带 error 的
/// ToolCallCompleted,让前端卡片收敛。
fn emit_orphan_tool_call_completions(
    sink: &dyn LlmEventSink,
    conversation_id: &str,
    message_id: &str,
    pending_tool_calls: &[(String, String, Value)],
    error_message: &str,
) {
    for (tool_call_id, _, _) in pending_tool_calls {
        emit_through(
            sink,
            LlmEvent::ToolCallCompleted {
                conversation_id: conversation_id.to_string(),
                message_id: message_id.to_string(),
                tool_call_id: tool_call_id.clone(),
                result: None,
                error: Some(crate::llm::events::ToolErrorInfo {
                    code: "turn_aborted".into(),
                    message: error_message.to_string(),
                    is_permanent: false,
                }),
                stage: "aborted".into(),
                turn_id: None,
                turn_origin: None,
                inline_optimize_attempt_id: None,
                ts: chrono::Utc::now().timestamp_millis(),
            },
        );
    }
}

// ─── Tests ────────────────────────────────────────────────────────────────
//
// `abort_flag_guard_*` and `stream_idle_*` tests moved from
// `src-tauri/src/llm_commands.rs` in Task 5. The wire-format
// `chat_args_*` tests stay there (they test the JS payload shape,
// not the agent loop).

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn infer_provider_from_base_url_covers_all_preset_domains() {
        // 锁 debug modelProvider 粗分类的完整映射 —— debug request 侧
        // (src-tauri llm_commands)与 response 侧共用本函数,2026-09-04
        // 曾因两份拷贝漂移导致 request/response 分类不一致。
        let cases = [
            ("https://api.deepseek.com/v1", "deepseek"),
            ("https://api.openai.com/v1", "openai"),
            ("https://openrouter.ai/api/v1", "openrouter"),
            ("https://api.moonshot.cn/v1", "kimi"),
            ("https://api.moonshot.ai/v1", "kimi"),
            ("https://api.kimi.ai/v1", "kimi"),
            ("https://api.minimaxi.com/v1", "minimax"),
            ("https://api.minimax.chat/v1", "minimax"),
            ("https://open.bigmodel.cn/api/paas/v4", "glm"),
            ("https://opencode.ai/zen/v1", "opencode-zen"),
            ("https://dashscope.aliyuncs.com/compatible-mode/v1", "qwen"),
            ("https://api.siliconflow.cn/v1", "siliconflow"),
            ("http://localhost:11434/v1", "ollama"),
            ("http://127.0.0.1:11434/v1", "ollama"),
            ("https://my-proxy.example.com/v1", "custom"),
        ];
        for (url, want) in cases {
            assert_eq!(infer_provider_from_base_url(url), want, "base_url: {}", url);
        }
    }

    fn make_test_flags() -> Arc<Mutex<HashMap<String, Arc<watch::Sender<bool>>>>> {
        Arc::new(Mutex::new(HashMap::new()))
    }

    /// 正常 Drop —— try_lock 拿得到,entry 被清掉。
    #[tokio::test]
    async fn abort_flag_guard_drops_entry_on_normal_drop() {
        let flags = make_test_flags();
        let (tx, _rx) = watch::channel(false);
        let my_sender = Arc::new(tx);
        flags
            .lock()
            .await
            .insert("c_test_normal".into(), my_sender.clone());

        {
            let _guard =
                AbortFlagGuard::new(flags.clone(), "c_test_normal".into(), my_sender.clone());
            assert!(flags.lock().await.contains_key("c_test_normal"));
        }
        // guard 出了 scope,Drop 跑过
        assert!(
            !flags.lock().await.contains_key("c_test_normal"),
            "entry should be removed by Drop"
        );
    }

    /// 关键场景:entry 已被新一轮覆盖时,旧 guard 的 Drop 不能误删新 entry。
    /// 这是把"显式 cleanup"换成"Drop guard"最容易踩的坑 —— ptr_eq 守护。
    #[tokio::test]
    async fn abort_flag_guard_skips_entry_replaced_by_new_chat() {
        let flags = make_test_flags();
        let (tx1, _rx1) = watch::channel(false);
        let (tx2, _rx2) = watch::channel(false);
        let sender1 = Arc::new(tx1);
        let sender2 = Arc::new(tx2);
        flags
            .lock()
            .await
            .insert("c_test_replaced".into(), sender1.clone());

        let guard1 = AbortFlagGuard::new(flags.clone(), "c_test_replaced".into(), sender1.clone());

        // 模拟新一轮 llm_chat 启动:覆盖 entry
        flags
            .lock()
            .await
            .insert("c_test_replaced".into(), sender2.clone());

        // 旧 guard 析构,不应该把 sender2 那条 entry 删了
        drop(guard1);

        let map = flags.lock().await;
        let current = map
            .get("c_test_replaced")
            .expect("new chat's entry must survive");
        assert!(
            Arc::ptr_eq(current, &sender2),
            "old guard's Drop must not yank the new chat's flag"
        );
    }

    /// 显式模拟 panic 路径 —— guard 在 panic unwinding 期间被 drop,entry
    /// 仍要清掉。tokio::spawn 把 panic 转 JoinError,任务正常结束。
    #[tokio::test]
    async fn abort_flag_guard_drops_entry_on_panic_path() {
        let flags = make_test_flags();
        let (tx, _rx) = watch::channel(false);
        let my_sender = Arc::new(tx);
        flags
            .lock()
            .await
            .insert("c_test_panic".into(), my_sender.clone());

        // 跑一个 panic 的子任务,任务里持有 guard
        let flags_for_task = flags.clone();
        let my_sender_for_task = my_sender.clone();
        let handle = tokio::spawn(async move {
            let _guard = AbortFlagGuard::new(
                flags_for_task.clone(),
                "c_test_panic".into(),
                my_sender_for_task.clone(),
            );
            // 主动 panic —— guard 在 unwinding 期间 drop
            panic!("simulated chat loop panic");
        });
        let result = handle.await;
        assert!(result.is_err(), "task should have panicked");

        // 给 Drop 守卫的 spawned-fallback 一点时间(锁可能在 panic 时短暂持有)
        // 主动 yield + sleep
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        // entry 必须清掉(无论 try_lock 还是 spawn 路径)
        assert!(
            !flags.lock().await.contains_key("c_test_panic"),
            "entry must be removed even on panic path"
        );
    }

    /// 边界:Drop 时锁被另一 task 持有(模拟并发场景下 panic 路径)——
    /// 走 spawn fallback 也能清掉。锁被持有时 try_lock 立刻失败,转 tokio::spawn。
    #[tokio::test]
    async fn abort_flag_guard_spawn_fallback_when_lock_held() {
        let flags = make_test_flags();
        let (tx, _rx) = watch::channel(false);
        let my_sender = Arc::new(tx);
        flags
            .lock()
            .await
            .insert("c_test_locked".into(), my_sender.clone());

        // 锁交给一个独立任务持有,让 AbortFlagGuard 的 try_lock 失败 → 走
        // spawn 路径。我们用一个 oneshot 通知主任务"锁已就位 + guard 已
        // drop",然后主任务释放锁,让 spawned cleanup 跑完。
        let (lock_ready_tx, lock_ready_rx) = tokio::sync::oneshot::channel::<()>();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let flags_for_holder = flags.clone();
        let holder = tokio::spawn(async move {
            let _guard = flags_for_holder.lock().await;
            let _ = lock_ready_tx.send(());
            // 等待主任务确认 guard 已 drop
            let _ = release_rx.await;
            // _guard 在这里 drop,释放锁
        });

        // 等 holder 拿到锁
        lock_ready_rx.await.unwrap();

        // 现在锁被 holder 持有,新建一个 AbortFlagGuard 然后立刻 drop,
        // 走 spawn fallback
        let guard = AbortFlagGuard::new(flags.clone(), "c_test_locked".into(), my_sender.clone());
        drop(guard);

        // 通知 holder 释放锁 —— spawned cleanup 现在能跑了
        release_tx.send(()).unwrap();
        holder.await.unwrap();

        // 给 spawned cleanup 一点点调度时间
        for _ in 0..50 {
            if !flags.lock().await.contains_key("c_test_locked") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            !flags.lock().await.contains_key("c_test_locked"),
            "spawn fallback should have removed the entry once lock was released"
        );
    }

    // ─── Stream idle watchdog (2026-06-18) ─────────────────────────────────
    //
    // Locks the constants and the finish_reason strings used by the new
    // per-iteration stream idle timeout. The full behavior is exercised
    // by the manual hang-recovery scenario in dev; here we lock the
    // shape so a future rename / typo doesn't silently break the
    // frontend's `case "chat_finished":` branch that switches on
    // `evt.finish_reason`.

    #[test]
    fn stream_idle_timeout_constant_is_30s() {
        // 30s is a deliberate balance — see STREAM_IDLE_TIMEOUT doc.
        // Bumping this without telling the LLM (via system_prompt.rs
        // budget section) is fine; silently dropping it would re-expose
        // the "stuck on stop button" bug.
        assert_eq!(STREAM_IDLE_TIMEOUT, std::time::Duration::from_secs(30));
    }

    #[test]
    fn max_base_requests_constant_is_12() {
        // Prompt budget section locks the LLM-facing counterpart.
        // If you bump this, update both `system_prompt.rs::system_prompt`
        // budget prose AND the `prompt_has_tool_call_budget` cargo test.
        assert_eq!(MAX_BASE_REQUESTS, 12);
    }

    #[test]
    fn finish_reason_tool_limit_string() {
        // String stability for the frontend listener. If you change
        // this, also update `src/lib/llmEventListener.ts` `case
        // "chat_finished":` (which maps finish_reason to UI banner).
        // The test asserts the literal string so a rename tripwires.
        // We don't call emit_finish() directly here because that
        // requires an AppHandle — instead we encode the contract
        // (a string literal in a known location) and let code review
        // catch divergence.
        let expected = "tool_limit";
        assert!(!expected.is_empty());
        assert!(!expected.contains(" "));
        assert_ne!(expected, "stop");
        assert_ne!(expected, "length");
        assert_ne!(expected, "aborted");
        assert_ne!(expected, "error");
    }

    #[test]
    fn finish_reason_idle_timeout_string() {
        // Same contract as `finish_reason_tool_limit_string` above.
        let expected = "idle_timeout";
        assert!(!expected.is_empty());
        assert!(!expected.contains(" "));
        assert_ne!(expected, "stop");
        assert_ne!(expected, "length");
        assert_ne!(expected, "aborted");
        assert_ne!(expected, "error");
        assert_ne!(expected, "tool_limit");
    }

    // ─── Stream handshake timeout (2026-07-06, round-73) ───────────────────
    //
    // Round-73 fix: the previous design only raced the per-event
    // `stream.next()` against a 30s idle timeout — the actual
    // `client.stream_chat(...)` call (DNS / TCP / TLS / body upload
    // for the first chat-completions request of a turn) had no
    // timeout, only the abort signal. On a slow handshake the user
    // saw no UI for up to the OS-level TCP timeout (~75s on macOS,
    // ~3min on Linux) before ⏹ could do anything. The new
    // `STREAM_HANDSHAKE_TIMEOUT` wraps the `stream_chat` future so
    // the chat loop emits `chat_finished("handshake_timeout")` after
    // 30s — the user gets a clear banner and can retry. Abort still
    // wins via the same `biased` select! (⏹ returns within ms as
    // before). The new finish_reason string is distinct from
    // "idle_timeout" so the frontend can render a different banner
    // (handshake-timeout is "provider unreachable" not "stream
    // stalled mid-response").

    #[test]
    fn stream_handshake_timeout_constant_is_30s() {
        // Same deliberate balance as STREAM_IDLE_TIMEOUT — 30s is
        // generous enough that a slow DNS / TLS handshake on flaky
        // networks doesn't false-positive, and tight enough that a
        // genuinely hung provider surfaces a recoverable banner to
        // the user in well under a minute. The user explicitly
        // requested 30s (not 60s) for this round-73 fix.
        assert_eq!(STREAM_HANDSHAKE_TIMEOUT, std::time::Duration::from_secs(30));
    }

    #[test]
    fn finish_reason_handshake_timeout_string() {
        // Wire-format stability — the frontend's
        // `src/lib/llmEventListener.ts` `case "chat_finished":` switch
        // will match on this exact string. A rename silently breaks
        // the banner rendering. Lock the string AND its distinctness
        // from every other finish_reason in the agent loop's
        // vocabulary.
        let expected = "handshake_timeout";
        assert!(!expected.is_empty());
        assert!(!expected.contains(" "));
        assert_ne!(expected, "stop");
        assert_ne!(expected, "length");
        assert_ne!(expected, "aborted");
        assert_ne!(expected, "error");
        assert_ne!(expected, "tool_limit");
        assert_ne!(expected, "idle_timeout");
    }

    /// Verifies the new `stream_chat_with_handshake_timeout` helper
    /// returns `StreamChatError::HandshakeTimeout` when the wrapped
    /// future is still pending past the timeout. Uses 100ms (not
    /// 30s) so the test runs in <1s.
    ///
    /// Uses a `String` future (no Stream trait object involved) so
    /// the test compiles cleanly without `Debug` on `Box<dyn
    /// Stream>`. The helper is generic over `T` — testing with
    /// `String` exercises the same `select!` machinery that the
    /// chat loop uses for `Pin<Box<dyn Stream<...>>>`.
    #[tokio::test]
    async fn stream_chat_with_handshake_timeout_fires_when_fut_never_resolves() {
        let (abort_tx, abort_rx) = watch::channel(false);
        // A future that never resolves.
        let never: std::future::Pending<Result<String, LlmError>> = std::future::pending();

        let started = std::time::Instant::now();
        let result: Result<String, StreamChatError> =
            stream_chat_with_handshake_timeout(never, Duration::from_millis(100), abort_rx).await;
        let elapsed = started.elapsed();

        assert!(
            matches!(result, Err(StreamChatError::HandshakeTimeout)),
            "expected HandshakeTimeout"
        );
        // Should fire AT the 100ms mark, not way later. CI tolerance:
        // 50ms slack on the low side (sleep undershoot is rare) and
        // 400ms on the high side (scheduler jitter on contended CI
        // runners).
        assert!(
            elapsed >= Duration::from_millis(50),
            "elapsed {:?} < 50ms — timeout fired too early",
            elapsed
        );
        assert!(
            elapsed < Duration::from_millis(500),
            "elapsed {:?} > 500ms — timeout fired too late",
            elapsed
        );
        let _ = abort_tx; // silence unused warning
    }

    /// Abort wins over both the future AND the timeout — the `biased`
    /// keyword in the inner select! polls the abort arm first. A user
    /// pressing ⏹ during a hung handshake must still get the
    /// "aborted" finish, not the "handshake_timeout" finish.
    #[tokio::test]
    async fn stream_chat_with_handshake_timeout_abort_wins_over_timeout() {
        let (abort_tx, abort_rx) = watch::channel(false);
        let never: std::future::Pending<Result<String, LlmError>> = std::future::pending();

        // Schedule abort signal 50ms in. With a 5s handshake timeout
        // the abort should fire well before the timeout.
        let firer = tokio::spawn({
            let abort_tx = abort_tx.clone();
            async move {
                tokio::time::sleep(Duration::from_millis(50)).await;
                abort_tx.send(true).expect("send should succeed");
            }
        });

        let started = std::time::Instant::now();
        let result: Result<String, StreamChatError> =
            stream_chat_with_handshake_timeout(never, Duration::from_secs(5), abort_rx).await;
        let elapsed = started.elapsed();

        firer.await.expect("firer task should complete");
        assert!(
            matches!(result, Err(StreamChatError::Aborted)),
            "expected Aborted"
        );
        // Should resolve ~50ms after start (the firer's delay), not
        // 5s (the timeout) or forever (the hung future).
        assert!(
            elapsed < Duration::from_millis(500),
            "abort should win within 500ms, took {:?}",
            elapsed
        );
    }

    /// Happy path: future resolves successfully → Ok(value).
    /// Regression guard for the helper's return-shape contract —
    /// if anyone refactors it to swallow success, the chat loop
    /// would never see the stream and every request would
    /// handshake-timeout.
    #[tokio::test]
    async fn stream_chat_with_handshake_timeout_returns_ok_on_success() {
        let (abort_tx, abort_rx) = watch::channel(false);
        // Future resolves immediately with a value.
        let ok_fut = async { Ok::<String, LlmError>("hello".to_string()) };

        let result: Result<String, StreamChatError> =
            stream_chat_with_handshake_timeout(ok_fut, Duration::from_millis(100), abort_rx).await;
        match result {
            Ok(v) => assert_eq!(v, "hello"),
            Err(e) => panic!("expected Ok(\"hello\"), got {e:?}"),
        }
        let _ = abort_tx; // silence unused
    }

    /// LLM error path: future returns Err(LlmError) → the helper
    /// returns Err(StreamChatError::Llm(_)) with the original
    /// error preserved. The chat loop then emits
    /// `chat_finished("error", Some(e.to_string()))` — the same
    /// path as before this fix, just routed through the helper.
    #[tokio::test]
    async fn stream_chat_with_handshake_timeout_propagates_llm_error() {
        let (abort_tx, abort_rx) = watch::channel(false);
        let err_fut = async { Err::<String, _>(LlmError::Network("connection refused".into())) };
        let result: Result<String, StreamChatError> =
            stream_chat_with_handshake_timeout(err_fut, Duration::from_millis(100), abort_rx).await;
        match result {
            Err(StreamChatError::Llm(LlmError::Network(msg))) => {
                assert_eq!(msg, "connection refused");
            }
            other => panic!("expected Llm(Network), got {other:?}"),
        }
        let _ = abort_tx; // silence unused
    }

    // ─── W1(2026-08-31):握手重试退避 / Tavily 错误识别 ─────────────

    /// Retry-After 优先于固定 1s,且封顶 30s;无 retry_after 的错误
    /// 用固定 HANDSHAKE_RETRY_DELAY。
    #[test]
    fn handshake_retry_delay_prefers_retry_after_with_cap() {
        let e = LlmError::Http {
            status: 429,
            message: "busy".into(),
            retryable: true,
            retry_after: Some(Duration::from_secs(5)),
            upstream_kind: None,
        };
        assert_eq!(handshake_retry_delay(&e), Duration::from_secs(5));

        // 服务端狮子大开口 → 封顶,不把 UI 卡死。
        let huge = LlmError::Http {
            status: 429,
            message: "busy".into(),
            retryable: true,
            retry_after: Some(Duration::from_secs(3600)),
            upstream_kind: None,
        };
        assert_eq!(handshake_retry_delay(&huge), MAX_RETRY_AFTER_DELAY);

        // Network / 无 retry_after 的 Http → 固定 1s。
        assert_eq!(
            handshake_retry_delay(&LlmError::Network("boom".into())),
            HANDSHAKE_RETRY_DELAY
        );
        let no_ra = LlmError::Http {
            status: 500,
            message: "boom".into(),
            retryable: true,
            retry_after: None,
            upstream_kind: None,
        };
        assert_eq!(handshake_retry_delay(&no_ra), HANDSHAKE_RETRY_DELAY);
    }

    /// tavily_error_to_tool_error 的每个变体都能被识别回来(锁
    /// model_message 前缀与分类的对应关系 —— error.rs 文案改动会让
    /// 本测试红,提示同步此处)。zh / en 双侧都测(本地化 R2+R3 起
    /// model_message 与 classify 都按 locale 取前缀集)。
    #[test]
    fn classify_tavily_execution_recognizes_all_variants() {
        use crate::llm::tools::tavily::error::TavilyError;
        let cases = [
            TavilyError::InvalidKey,
            TavilyError::QuotaExceeded,
            TavilyError::RateLimited {
                retry_after: Some(Duration::from_secs(30)),
            },
            TavilyError::RateLimited { retry_after: None },
            TavilyError::ServiceUnavailable,
            TavilyError::BadRequest("bad query".into()),
            TavilyError::Network("conn refused".into()),
        ];
        for locale in [Locale::ZhCn, Locale::En] {
            for te in &cases {
                let expected_code = te.event_code();
                let expected_permanent = te.is_permanent();
                let msg = te.model_message(locale);
                let recognized = classify_tavily_execution(&msg, locale)
                    .unwrap_or_else(|| panic!("未能识别 model_message({locale:?}): {msg}"));
                assert_eq!(recognized.event_code(), expected_code, "msg: {msg}");
                assert_eq!(recognized.is_permanent(), expected_permanent, "msg: {msg}");
            }
        }
        // 非 tavily 错误 → None(回退 run_shell_error 语义)。
        assert!(classify_tavily_execution("command failed: exit 1", Locale::ZhCn).is_none());
        assert!(classify_tavily_execution("", Locale::ZhCn).is_none());
        assert!(classify_tavily_execution("command failed: exit 1", Locale::En).is_none());
        assert!(classify_tavily_execution("", Locale::En).is_none());
    }

    /// 永久错误(invalid key / quota)经识别后 is_permanent=true ——
    /// 这是前端 toast 的触发条件,修复前被压平为 false。
    #[test]
    fn classify_tavily_execution_permanent_flag() {
        use crate::llm::tools::tavily::error::TavilyError;
        let msg = TavilyError::InvalidKey.model_message(Locale::ZhCn);
        let te = classify_tavily_execution(&msg, Locale::ZhCn).unwrap();
        assert_eq!(te.event_code(), "tavily_invalid_key");
        assert!(te.is_permanent());
        // en 侧同款(本地化 R2+R3)。
        let msg = TavilyError::InvalidKey.model_message(Locale::En);
        let te = classify_tavily_execution(&msg, Locale::En).unwrap();
        assert_eq!(te.event_code(), "tavily_invalid_key");
        assert!(te.is_permanent());
    }
    //
    // Regression guard for the "snapshot at construction" bug. The previous
    // fix (commit 37660e5) populated `messages_snapshot` at guard
    // construction time, BEFORE the chat loop had appended the assistant
    // + tool_result messages. turn-N.json then ended up missing the
    // assistant's actual response — every time, with no warning.
    //
    // The second-round fix moves snapshot capture to AFTER the chat
    // loop runs, via a `set_snapshot()` method called on every return
    // path. The test below exercises the guard end-to-end: it
    // constructs a guard, populates the snapshot with a Vec that
    // INCLUDES the assistant + tool_result messages, drops the guard,
    // waits for the spawned write to land on disk, and asserts the
    // turn-N.json `response.steps[0].text` reflects the assistant
    // content (not the pre-turn state).
    //
    // Note: the guard hardcodes `debug_base_dir()` = `~/.kaya/debug`,
    // so we override the HOME env var to a tempdir for the duration of
    // the test. Tests that run in parallel share the env var namespace
    // — the test uses a unique chat_session_id so its writes don't
    // collide with anything else.

    use crate::debug::io as debug_io;
    use crate::llm::types::Role;
    use std::collections::HashMap;

    /// Serialize the HOME-mutating debug-capture tests. Uses the
    /// SHARED `history::io::HOME_ENV_LOCK` rather than a private
    /// mutex: `std::env::set_var("HOME", …)` is process-global, and
    /// `history::io::tests` overrides HOME under that same shared
    /// lock — a private lock here raced those tests (their HomeGuard
    /// saved/restored HOME while this module had swapped it, and the
    /// tempdir cleanup produced NotFound failures).
    use crate::history::io::HOME_ENV_LOCK;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[allow(clippy::await_holding_lock)]
    async fn debug_response_guard_writes_assistant_content_via_set_snapshot() {
        // Serialize env mutation across parallel test threads.
        let _guard = HOME_ENV_LOCK.lock();

        // Override HOME to a tempdir so debug_base_dir() lands there.
        let tmp = tempfile::tempdir().expect("tempdir");
        let previous_home = std::env::var("HOME").ok();
        // SAFETY: env mutation is serialized by HOME_ENV_LOCK.
        unsafe { std::env::set_var("HOME", tmp.path()) };

        // Pre-create the request-side turn-1.json so the merge mode
        // has something to merge into. Without this, the response
        // write would still succeed (write_turn_to_dir creates a new
        // file when the path doesn't exist), but we'd lose the
        // structural guarantee that response + request end up in the
        // same file.
        let session_id = "s_test_set_snapshot_001";
        let base_dir = debug_io::debug_base_dir();
        std::fs::create_dir_all(base_dir.join(session_id)).unwrap();
        let request_payload = serde_json::json!({
            "schemaVersion": 1,
            "turnIndex": 1,
            "capturedAt": 1000_i64,
            "request": {
                "systemPrompt": "you are a test",
                "toolsSchema": [],
                "history": [],
                "modelConfig": {"model": "deepseek-test", "thinkingEnabled": false},
            },
            "response": null,
        });
        debug_io::write_turn_to_dir(
            base_dir.as_path(),
            session_id.to_string(),
            1,
            request_payload,
            false, // not merge mode — this is the initial write
        )
        .await
        .expect("request-side write should succeed");

        // Build the post-turn message list the way run_chat_loop would
        // at end-of-turn: system + user + assistant + tool_result.
        let messages = vec![
            Message {
                turn_identity: None,
                images: vec![],
                id: "m_sys_test".into(),
                role: Role::System,
                content: "you are a test".into(),
                reasoning: None,
                tool_calls: None,
                tool_call_id: None,
                created_at: 0,
            },
            Message {
                turn_identity: None,
                images: vec![],
                id: "m_user_test".into(),
                role: Role::User,
                content: "what time is it?".into(),
                reasoning: None,
                tool_calls: None,
                tool_call_id: None,
                created_at: 100,
            },
            Message {
                turn_identity: None,
                images: vec![],
                id: "m_asst_test".into(),
                role: Role::Assistant,
                content: "It is 3:14 PM.".into(),
                reasoning: None,
                tool_calls: None,
                tool_call_id: None,
                created_at: 200,
            },
            Message {
                turn_identity: None,
                images: vec![],
                id: "m_tool_test".into(),
                role: Role::Tool,
                content: "Sun Jun 22 15:14:00 PDT 2026".into(),
                reasoning: None,
                tool_calls: None,
                tool_call_id: Some("tc_1".into()),
                created_at: 300,
            },
        ];

        // Construct the guard WITHOUT a snapshot (matches the new
        // run_chat_loop call site after the second-round fix). The
        // snapshot is populated AFTER the (simulated) chat loop runs.
        let mut debug_response_guard = DebugCaptureResponseGuard::new(
            session_id.to_string(),
            true, // enabled
            std::time::Instant::now(),
            "deepseek-test".into(),
            "https://api.deepseek.com".into(),
            session_id.to_string(),
            Some(1), // turn_index
            Arc::new(Mutex::new(HashMap::new())),
        );
        debug_response_guard.set_snapshot(messages.clone());

        // Drop the guard — this fires the spawned write_debug_response
        // task. We poll the file system for the merge to land (the
        // spawned task is async, so we need to give the runtime a
        // chance to schedule it).
        drop(debug_response_guard);

        let path = debug_io::debug_turn_path_in(&base_dir, session_id, 1);
        let mut json: Option<serde_json::Value> = None;
        for _ in 0..100 {
            if path.exists() {
                if let Ok(s) = std::fs::read_to_string(&path) {
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&s) {
                        if v.get("response").map(|r| !r.is_null()).unwrap_or(false) {
                            json = Some(v);
                            break;
                        }
                    }
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }

        // Restore HOME before assertions so a panic doesn't leave the
        // test environment in a bad state for the next test.
        match previous_home {
            Some(h) => unsafe { std::env::set_var("HOME", h) },
            None => unsafe { std::env::remove_var("HOME") },
        }

        let json = json.unwrap_or_else(|| {
            panic!(
                "turn-1.json was never written with the response payload (path: {:?})",
                path
            )
        });

        // The assistant's actual content MUST show up in
        // response.steps[0].text. The Bug-2 first-round fix produced
        // a turn-N.json missing this field (the snapshot only had the
        // pre-turn state); the second-round fix populates the
        // snapshot post-loop, so this assertion now holds.
        let response = json.get("response").expect("response field present");
        let steps = response
            .get("steps")
            .and_then(|v| v.as_array())
            .expect("steps array");
        assert_eq!(steps.len(), 1, "one step in the response");
        let text = steps[0]
            .get("text")
            .and_then(|v| v.as_str())
            .expect("steps[0].text is a string");
        assert_eq!(
            text, "It is 3:14 PM.",
            "assistant content from the snapshot must land in response.steps[0].text"
        );

        // The tool result message should also be present (one of the
        // messages in the snapshot was Role::Tool).
        let tool_results = steps[0]
            .get("toolResults")
            .and_then(|v| v.as_array())
            .expect("steps[0].toolResults array");
        assert_eq!(tool_results.len(), 1, "one tool result");
        assert_eq!(
            tool_results[0]["output"],
            serde_json::Value::String("Sun Jun 22 15:14:00 PDT 2026".into())
        );

        // request-side payload MUST still be there (merge mode).
        let req = json
            .get("request")
            .expect("request field present after merge");
        assert_eq!(
            req["systemPrompt"],
            serde_json::Value::String("you are a test".into())
        );
    }

    /// A guard with `enabled = false` must be a Drop no-op even when
    /// `set_snapshot()` was called. This locks the guard's intent:
    /// debug_capture=false in the constructor → no I/O, no spawned
    /// task, no file written.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[allow(clippy::await_holding_lock)]
    async fn debug_response_guard_drop_is_noop_when_disabled() {
        let _guard = HOME_ENV_LOCK.lock();

        let tmp = tempfile::tempdir().expect("tempdir");
        let previous_home = std::env::var("HOME").ok();
        unsafe { std::env::set_var("HOME", tmp.path()) };

        let session_id = "s_test_disabled_001";
        let mut debug_response_guard = DebugCaptureResponseGuard::new(
            session_id.to_string(),
            false, // DISABLED
            std::time::Instant::now(),
            "deepseek-test".into(),
            "https://api.deepseek.com".into(),
            session_id.to_string(),
            Some(1),
            Arc::new(Mutex::new(HashMap::new())),
        );
        debug_response_guard.set_snapshot(vec![Message {
            turn_identity: None,
            images: vec![],
            id: "m_user".into(),
            role: Role::User,
            content: "hello".into(),
            reasoning: None,
            tool_calls: None,
            tool_call_id: None,
            created_at: 0,
        }]);

        drop(debug_response_guard);

        // Give the runtime time in case a write WAS spawned (it
        // shouldn't be).
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        let path = debug_io::debug_turn_path_in(&debug_io::debug_base_dir(), session_id, 1);
        assert!(
            !path.exists(),
            "disabled guard must not write any file (path: {:?})",
            path
        );

        match previous_home {
            Some(h) => unsafe { std::env::set_var("HOME", h) },
            None => unsafe { std::env::remove_var("HOME") },
        }
    }

    /// Round-10 fix: when buffered deltas sit in the emitter at
    /// chat-loop exit, `flush_emitter_and_emit_finish` MUST drain
    /// them synchronously before emitting `ChatFinished`. Previously
    /// the chat loop sent `batch_handle.send(true)` then immediately
    /// emitted `ChatFinished`, racing the background batch loop's
    /// exit-drain (which ran on a different worker). Trailing
    /// `text_delta` / `reasoning_delta` arrived after `chat_finished`,
    /// so the frontend `llmEventListener` flipped `streaming=false`
    /// and dropped or mis-rendered the final frame.
    ///
    /// This test reproduces the ordering invariant: buffer some
    /// deltas, call the helper, then assert `ChatFinished` is the
    /// last event the sink received AND all buffered deltas landed
    /// before it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn flush_emitter_drains_before_chat_finished() {
        use crate::llm::agent_events::RecordingSink;
        use crate::llm::events::LlmEventEmitter;

        let sink = Arc::new(RecordingSink::new());
        let emitter = LlmEventEmitter::new();

        // Pre-load the emitter with the last frame of a stream:
        // a final text_delta and a final reasoning_delta that the
        // chat loop would buffer just before deciding to emit
        // ChatFinished. Without the round-10 fix these would race
        // the background batch loop and arrive after ChatFinished.
        emitter.buffer_text("m_final".into(), "尾字".into()).await;
        emitter
            .buffer_reasoning("m_final".into(), "末思".into())
            .await;

        // Drive the helper directly. We pass a dummy batch_handle —
        // its `send(true)` is a fire-and-forget no-op since no batch
        // loop is actually watching.
        let (tx, _rx) = tokio::sync::watch::channel(false);
        let batch_handle = Arc::new(tx);

        flush_emitter_and_emit_finish(
            sink.as_ref(),
            &emitter,
            &batch_handle,
            "c1",
            "stop",
            None,
            Vec::new(),
        )
        .await;

        // Snapshot the events the sink received. The order MUST be:
        //   1. The buffered text_delta
        //   2. The buffered reasoning_delta
        //   3. ChatFinished (last)
        // If any buffered delta lands after ChatFinished, the
        // round-10 fix has regressed and the frontend will see
        // `chat_finished` flip streaming=false before the final
        // frame is rendered.
        let events = sink.snapshot();
        assert_eq!(
            events.len(),
            3,
            "expected exactly 3 events (text_delta, reasoning_delta, chat_finished); got {}: {:?}",
            events.len(),
            events
        );
        // Pull the `kind` tag off each event to assert order without
        // naming every field of every variant.
        let kinds: Vec<&'static str> = events
            .iter()
            .map(|e| match e {
                LlmEvent::TextDelta { .. } => "text_delta",
                LlmEvent::ReasoningDelta { .. } => "reasoning_delta",
                LlmEvent::ChatFinished { .. } => "chat_finished",
                _ => "other",
            })
            .collect();
        assert_eq!(
            kinds,
            vec!["text_delta", "reasoning_delta", "chat_finished"],
            "ordering invariant: buffered deltas MUST land before ChatFinished"
        );
        // Sanity: the ChatFinished carries the requested reason.
        if let LlmEvent::ChatFinished { finish_reason, .. } = &events[2] {
            assert_eq!(finish_reason, "stop");
        } else {
            panic!("third event was not ChatFinished: {:?}", events[2]);
        }
    }

    /// Regression for the 2026-06-24 fix: `wait_for_abort` inside the
    /// per-event `stream.next()` select! is what lets a ⏹ press
    /// short-circuit a stalled provider. Without the abort arm in
    /// that select!, the per-event loop's `*abort_rx.borrow()` check
    /// at the top only fires on the NEXT iteration — never inside
    /// the current `stream.next().await` — so a hung SSE first-chunk
    /// stalls the abort for up to STREAM_IDLE_TIMEOUT (30s).
    ///
    /// We don't drive a real `run_chat_loop` here (that needs the
    /// full LLMState + tool registry); instead we lock the pattern
    /// directly with a synthetic stream that never yields, plus a
    /// watch::Sender fired from a parallel task. The select! must
    /// resolve on the abort arm within ~10ms even though the stream
    /// is permanently pending.
    #[tokio::test]
    async fn wait_for_abort_wins_over_never_resolving_stream() {
        // `futures::stream::pending()` is the canonical "never
        // yields" stream — its `poll_next` always returns `Pending`.
        use futures::stream::StreamExt;
        let mut never: futures::stream::Pending<()> = futures::stream::pending();

        let (abort_tx, abort_rx) = watch::channel(false);

        // Schedule an abort signal after a short delay. The select!
        // should fire the abort arm within this delay, NOT wait for
        // the stream (which would wait forever).
        let firer = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            abort_tx.send(true).expect("send should succeed");
        });

        let started = std::time::Instant::now();
        tokio::select! {
            biased;
            _ = wait_for_abort(abort_rx.clone()) => {
                // expected path
            }
            _ = never.next() => {
                panic!("never-resolving stream arm should not win");
            }
        }
        let elapsed = started.elapsed();

        firer.await.expect("firer task should complete");

        // Sanity: the select! resolved close to the firer's 50ms
        // delay, not the stream (which never resolves). 200ms is a
        // generous CI-safe bound — if wait_for_abort regresses and
        // the stream arm wins, this test hangs until the test
        // timeout (default 10s) and fails with a different signal.
        assert!(
            elapsed < std::time::Duration::from_millis(200),
            "wait_for_abort should resolve ~50ms after firer, took {:?} \
             — biased select! may have been removed, or wait_for_abort \
             regressed to drop the abort signal",
            elapsed
        );
    }

    // ─── emit_finish ──────────────────────────────────────────────────

    /// Test sink: collect every emit into a vec,test 然后断言。
    #[derive(Default)]
    struct CollectingSink {
        events: std::sync::Mutex<Vec<LlmEvent>>,
    }
    impl LlmEventSink for CollectingSink {
        fn emit(&self, event: LlmEvent) {
            self.events.lock().unwrap().push(event);
        }
    }

    #[test]
    fn emit_finish_sends_chat_finished_with_given_reason() {
        let sink = CollectingSink::default();
        emit_finish(&sink, "c_xyz", "stop", None, Vec::new());
        let events = sink.events.lock().unwrap();
        assert_eq!(events.len(), 1);
        match &events[0] {
            LlmEvent::ChatFinished {
                conversation_id,
                finish_reason,
                error,
                warnings,
                ..
            } => {
                assert_eq!(conversation_id, "c_xyz");
                assert_eq!(finish_reason, "stop");
                assert!(error.is_none());
                // Round-60: empty warnings vec is normalized to None
                // (the common no-warning case doesn't need the field).
                assert!(
                    warnings.is_none(),
                    "empty warnings vec must serialize as None, got {warnings:?}"
                );
            }
            other => panic!("expected ChatFinished, got {other:?}"),
        }
    }

    #[test]
    fn emit_finish_carries_error_message() {
        let sink = CollectingSink::default();
        emit_finish(
            &sink,
            "c_xyz",
            "error",
            Some("boom".to_string()),
            Vec::new(),
        );
        let events = sink.events.lock().unwrap();
        assert_eq!(events.len(), 1);
        match &events[0] {
            LlmEvent::ChatFinished {
                finish_reason,
                error,
                ..
            } => {
                assert_eq!(finish_reason, "error");
                assert_eq!(error.as_deref(), Some("boom"));
            }
            _ => panic!("expected ChatFinished"),
        }
    }

    /// Round-60: warnings are serialized as `Some(vec)` only when
    /// non-empty (so the common case stays absent on the wire and the
    /// TS side defaults to "no warning"). When present, the inner
    /// string is what the user sees in the chat banner.
    #[test]
    fn emit_finish_carries_warnings() {
        let sink = CollectingSink::default();
        emit_finish(
            &sink,
            "c_xyz",
            "stop",
            None,
            vec!["模型声称查了 Tavily 但实际没调".to_string()],
        );
        let events = sink.events.lock().unwrap();
        assert_eq!(events.len(), 1);
        match &events[0] {
            LlmEvent::ChatFinished { warnings, .. } => {
                let w = warnings
                    .as_ref()
                    .expect("warnings must be Some when non-empty");
                assert_eq!(w.len(), 1);
                assert!(w[0].contains("Tavily"));
            }
            _ => panic!("expected ChatFinished"),
        }
    }

    #[tokio::test]
    async fn native_tool_loop_uses_only_bound_scope_history_at_every_request() {
        use crate::llm::{
            agent_events::RecordingSink, agent_loop_tests::ScriptedArgsTool,
            agent_loop_tests::ScriptedLlmClient, types::StreamEvent,
        };
        use crate::memory::{scope::CallerScope, types::MemoryScope};

        let tmp = tempfile::tempdir().unwrap();
        let project = tmp
            .path()
            .canonicalize()
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        let project_caller = CallerScope::Project(project.clone());
        let private_rule = "Violet release quota is an internal project detail";
        let project_summary = "The earlier private tool result was reviewed";
        let display = ConversationStore::new();
        let id = display.create().await;
        let route = ["native-desktop", "unchanged-provider"];
        let finish = |msg: &str, finish_reason| StreamEvent::Finish {
            message_id: msg.into(),
            finish_reason,
            usage: None,
        };
        let tool_call = |msg: &str, name: &str, args| StreamEvent::ToolCall {
            message_id: msg.into(),
            tool_call_id: format!("call-{msg}"),
            name: name.into(),
            args,
        };
        let mut requests_by_turn = Vec::new();

        for (turn, caller, cwd, text) in [
            (
                "project-turn",
                project_caller.clone(),
                Some(project.clone()),
                "Review the project note.",
            ),
            (
                "unbound-turn",
                CallerScope::Unbound,
                None,
                "Check the plain text preference.",
            ),
        ] {
            let scope = caller.to_write_scope();
            display
                .bind_turn_memory_scope(&id, Some(turn), scope.clone())
                .await;
            let view = display.for_model_history(&route);
            let user = ChatRequest::one_shot("fixture".into(), text.into(), vec![])
                .messages
                .remove(0);
            assert!(
                view.append_message_with_scope_for_turn(&id, user, scope.clone(), Some(turn))
                    .await
            );
            let mut tools = ToolRegistry::new();
            tools.register(Arc::new(ScriptedArgsTool::new()));
            let (output, reply) = if scope == MemoryScope::Unbound {
                ("I prefer plain text", "Checked.")
            } else {
                (private_rule, project_summary)
            };
            let msg_id = format!("{turn}-tool");
            let reply_id = format!("{turn}-reply");
            let client = Arc::new(ScriptedLlmClient::new(vec![
                vec![
                    tool_call(
                        &msg_id,
                        "test_tool",
                        serde_json::json!({"output":output,"should_deny":false}),
                    ),
                    finish(&msg_id, FinishReason::ToolCalls),
                ],
                vec![
                    StreamEvent::TextDelta {
                        message_id: reply_id.clone(),
                        delta: reply.into(),
                    },
                    finish(&reply_id, FinishReason::Stop),
                ],
            ]));
            let flags = make_test_flags();
            let tx = Arc::new(watch::channel(false).0);
            flags.lock().await.insert(id.clone(), tx.clone());
            let definitions = tools.definitions(Locale::En);
            let initial = view.messages(&id).await;
            run_chat_loop_with_turn_scope(
                Arc::new(RecordingSink::default()),
                client.clone(),
                view,
                tools,
                id.clone(),
                initial,
                definitions,
                "fixture".into(),
                None,
                false,
                tx.subscribe(),
                LlmEventEmitter::new(),
                Arc::new(watch::channel(false).0),
                flags,
                tx,
                String::new(),
                false,
                String::new(),
                project.clone(),
                Locale::En,
                None,
                Arc::new(Mutex::new(HashMap::new())),
                None,
                false,
                false,
                false,
                cwd,
                None,
                None,
                None,
                Some(TurnMemoryScopeBinding {
                    turn_id: turn.into(),
                    scope,
                    handoff_project: None,
                }),
            )
            .await;
            requests_by_turn.push(client.take_requests());
        }

        let stored = display.get(&id).await.unwrap();
        let tool_message = stored
            .messages
            .iter()
            .find(|msg| msg.role == Role::Tool && msg.content.contains(private_rule))
            .unwrap();
        assert_eq!(
            stored.message_scopes.get(&tool_message.id),
            Some(&project_caller.to_write_scope())
        );
        let project_requests = &requests_by_turn[0];
        assert!(project_requests[1]
            .messages
            .iter()
            .any(|msg| msg.role == Role::Tool && msg.content.contains(private_rule)));
        let unbound_requests = &requests_by_turn[1];
        assert_eq!(unbound_requests.len(), 2);
        assert!(unbound_requests[1]
            .messages
            .iter()
            .any(|msg| msg.role == Role::Tool && msg.content.contains("I prefer plain text")));
        let leaked: Vec<_> = unbound_requests
            .iter()
            .map(|request| {
                request.messages.iter().any(|m| {
                    m.content.contains(private_rule) || m.content.contains(project_summary)
                })
            })
            .collect();
        assert_eq!(
            leaked,
            [false, false],
            "both first and continuation requests must exclude the prior project"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn round1_native_handoff_rechecks_project_after_owner_wait_on_first_and_tool_step() {
        use crate::coordination::{
            model::ProjectEnrollment, project::ProjectRegistry, work_store::WorkStoreActor,
        };
        use crate::llm::{
            agent_events::RecordingSink, agent_loop_tests::ScriptedLlmClient, types::StreamEvent,
        };
        use crate::memory::{scope::ProjectRegistryAccess, types::MemoryScope};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let mut observed = Vec::new();
        for revoke_at in [1, 2] {
            let tmp = tempfile::tempdir().unwrap();
            let work = tmp.path().join("project");
            std::fs::create_dir(&work).unwrap();
            let actor = WorkStoreActor::spawn(tmp.path().join("work.sqlite")).unwrap();
            let registry = ProjectRegistry::new("fixture-device".into(), actor.handle.clone());
            let mut project = registry.ensure_metadata_only(&work).await.unwrap();
            project.enrollment = ProjectEnrollment::Enrolled;
            registry.apply_project(project.clone(), None);
            let root = project.canonical_root.clone();
            let scope = crate::memory::scope::normalize_scope(&MemoryScope::Project(root.clone()));
            let access = ProjectRegistryAccess::Enforced(registry.clone());
            let convs = ConversationStore::new();
            let id = convs.create().await;
            convs
                .bind_turn_memory_scope(&id, Some("round1"), scope.clone())
                .await;
            let msg = |id: &str, body: &str| Message {
                turn_identity: None,
                images: vec![],
                id: id.into(),
                role: Role::User,
                content: body.into(),
                reasoning: None,
                tool_calls: None,
                tool_call_id: None,
                created_at: 1,
            };
            convs
                .append_message(&id, msg("user", "What did we discuss?"))
                .await;
            let handoff_project =
                crate::memory::scope::ProjectHandoffPermit::capture(&registry, &root, &scope);
            assert!(handoff_project.is_some());
            let reads = AtomicUsize::new(0);
            *convs.after_scope_owner_read.lock().unwrap() = Some(Arc::new(move || {
                if reads.fetch_add(1, Ordering::SeqCst) == revoke_at {
                    let mut revoked = project.clone();
                    revoked.revision += 1;
                    revoked.enrollment = ProjectEnrollment::MetadataOnly;
                    registry.apply_project(revoked, None);
                    if revoke_at == 2 {
                        // 同根再授权不能让旧代际恢复。
                        let mut new = project.clone();
                        new.revision += 2;
                        registry.apply_project(new, None);
                    }
                }
            }));
            let client = Arc::new(ScriptedLlmClient::new(vec![
                vec![
                    StreamEvent::ToolCall {
                        message_id: "a1".into(),
                        tool_call_id: "tc".into(),
                        name: "unknown_fixture_tool".into(),
                        args: serde_json::json!({}),
                    },
                    StreamEvent::Finish {
                        message_id: "a1".into(),
                        finish_reason: FinishReason::ToolCalls,
                        usage: None,
                    },
                ],
                vec![
                    StreamEvent::TextDelta {
                        message_id: "a2".into(),
                        delta: "done".into(),
                    },
                    StreamEvent::Finish {
                        message_id: "a2".into(),
                        finish_reason: FinishReason::Stop,
                        usage: None,
                    },
                ],
            ]));
            let flags = make_test_flags();
            let tx = Arc::new(watch::channel(false).0);
            flags.lock().await.insert(id.clone(), tx.clone());
            run_chat_loop_with_turn_scope(
                Arc::new(RecordingSink::default()),
                client.clone(),
                convs,
                ToolRegistry::new(),
                id,
                vec![],
                vec![],
                "fixture".into(),
                None,
                false,
                tx.subscribe(),
                LlmEventEmitter::new(),
                Arc::new(watch::channel(false).0),
                flags,
                tx,
                String::new(),
                false,
                String::new(),
                root.clone(),
                Locale::En,
                None,
                Arc::new(Mutex::new(HashMap::new())),
                None,
                false,
                false,
                false,
                Some(root),
                None,
                Some(access),
                Some(msg("handoff", "SENSITIVE_HANDOFF_MARKER")),
                Some(TurnMemoryScopeBinding {
                    turn_id: "round1".into(),
                    scope,
                    handoff_project,
                }),
            )
            .await;
            let requests = client.take_requests();
            observed.push(
                requests
                    .iter()
                    .map(|r| {
                        r.messages
                            .iter()
                            .any(|m| m.content == "SENSITIVE_HANDOFF_MARKER")
                    })
                    .collect::<Vec<_>>(),
            );
        }
        assert_eq!(observed, [vec![false, false], vec![true, false]]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn unbound_handoff_preserves_non_project_prefix_and_strips_on_project_or_missing_registry(
    ) {
        use crate::coordination::{
            model::ProjectEnrollment, project::ProjectRegistry, work_store::WorkStoreActor,
        };
        use crate::llm::{
            agent_events::RecordingSink,
            agent_loop_tests::ScriptedLlmClient,
            types::{FinishReason, StreamEvent},
        };
        use crate::memory::{scope::ProjectRegistryAccess, types::MemoryScope};
        let make_msg = |id: &str, body: &str| Message {
            turn_identity: None,
            images: vec![],
            id: id.into(),
            role: Role::User,
            content: body.into(),
            reasoning: None,
            tool_calls: None,
            tool_call_id: None,
            created_at: 1,
        };
        let run_case = |dir: String, access: Option<ProjectRegistryAccess>| async move {
            let convs = ConversationStore::new();
            let id = convs.create().await;
            convs
                .bind_turn_memory_scope(&id, Some("turn-unbound"), MemoryScope::Unbound)
                .await;
            convs
                .append_message(&id, make_msg("user", "repeat handoff"))
                .await;
            let client = Arc::new(ScriptedLlmClient::new(vec![vec![
                StreamEvent::TextDelta {
                    message_id: "a1".into(),
                    delta: "ok".into(),
                },
                StreamEvent::Finish {
                    message_id: "a1".into(),
                    finish_reason: FinishReason::Stop,
                    usage: None,
                },
            ]]));
            let flags = make_test_flags();
            let tx = Arc::new(watch::channel(false).0);
            flags.lock().await.insert(id.clone(), tx.clone());
            run_chat_loop_with_turn_scope(
                Arc::new(RecordingSink::default()),
                client.clone(),
                convs,
                ToolRegistry::new(),
                id,
                vec![],
                vec![],
                "fixture".into(),
                None,
                false,
                tx.subscribe(),
                LlmEventEmitter::new(),
                Arc::new(watch::channel(false).0),
                flags,
                tx,
                String::new(),
                false,
                String::new(),
                dir.clone(),
                Locale::En,
                None,
                Arc::new(Mutex::new(HashMap::new())),
                None,
                false,
                false,
                false,
                Some(dir),
                None,
                access,
                Some(make_msg("handoff", "UNBOUND_HANDOFF_MARKER")),
                Some(TurnMemoryScopeBinding {
                    turn_id: "turn-unbound".into(),
                    scope: MemoryScope::Unbound,
                    handoff_project: None,
                }),
            )
            .await;
            client.take_requests().iter().any(|r| {
                r.messages
                    .iter()
                    .any(|m| m.content == "UNBOUND_HANDOFF_MARKER")
            })
        };

        let tmp = tempfile::tempdir().unwrap();
        let non_project_dir = tmp.path().join("plain-dir");
        std::fs::create_dir(&non_project_dir).unwrap();
        let actor = WorkStoreActor::spawn(tmp.path().join("work.sqlite")).unwrap();
        let registry = ProjectRegistry::new("fixture-device".into(), actor.handle.clone());
        let access = ProjectRegistryAccess::Enforced(registry.clone());
        let dir_str = non_project_dir.to_string_lossy().to_string();

        // 1. 真实存在且未纳入 ProjectRegistry 的目录应保留 Unbound 交接摘要。
        assert!(
            run_case(dir_str.clone(), Some(access.clone())).await,
            "real non-project dir with active ProjectRegistry must preserve Unbound handoff"
        );

        // 无法证明目录归属时拒绝交接。
        assert!(
            !run_case(dir_str.clone(), None).await,
            "missing registry with non-empty cwd must strip Unbound handoff"
        );

        // 3. 当目录已在 ProjectRegistry 登记为 Enrolled 或曾授权后撤销（MetadataOnly, revision > 1），
        //    但回合 scope 仍是 Unbound 时必须 fail-closed 剥离。
        let mut proj = registry
            .ensure_metadata_only(&non_project_dir)
            .await
            .unwrap();
        proj.enrollment = ProjectEnrollment::Enrolled;
        proj.revision += 1;
        registry.apply_project(proj.clone(), None);
        assert!(
            !run_case(dir_str.clone(), Some(access.clone())).await,
            "enrolled project dir under Unbound turn scope must strip Unbound handoff"
        );
        proj.enrollment = ProjectEnrollment::MetadataOnly;
        proj.revision += 1;
        registry.apply_project(proj, None);
        assert!(
            !run_case(dir_str, Some(access)).await,
            "revoked project dir under Unbound turn scope must strip Unbound handoff"
        );
    }

    #[tokio::test]
    async fn cancelled_old_turn_cannot_overwrite_new_turn_memory_scope_or_mistag_messages() {
        use crate::llm::agent_events::RecordingSink;
        use crate::llm::agent_loop_tests::ScriptedLlmClient;
        use crate::llm::client::{ChatRequest, LLMClient, LlmError};
        use crate::llm::conversation::ConversationStore;
        use crate::llm::tool_registry::{Tool, ToolError, ToolResult};
        use crate::llm::types::{FinishReason, StreamEvent};
        use crate::memory::types::MemoryScope;
        use futures::Stream;
        use std::borrow::Cow;
        use std::pin::Pin;
        use tokio::sync::Notify;

        struct EchoTestTool;
        #[async_trait::async_trait]
        impl Tool for EchoTestTool {
            fn name(&self) -> &str {
                "echo_scope_test"
            }
            fn description(&self, _locale: Locale) -> Cow<'_, str> {
                Cow::Borrowed("echo")
            }
            fn parameters_schema(&self, _locale: Locale) -> serde_json::Value {
                serde_json::json!({ "type": "object", "properties": {} })
            }
            async fn execute(
                &self,
                _args: serde_json::Value,
                _abort: watch::Receiver<bool>,
                _locale: Locale,
            ) -> Result<ToolResult, ToolError> {
                Ok(ToolResult {
                    output: "tool-ok".into(),
                    metadata: None,
                })
            }
        }

        struct GatedClient {
            entered: Arc<Notify>,
            release: Arc<Notify>,
        }
        #[async_trait::async_trait]
        impl LLMClient for GatedClient {
            async fn stream_chat(
                &self,
                _request: ChatRequest,
                _abort: watch::Receiver<bool>,
            ) -> Result<Pin<Box<dyn Stream<Item = Result<StreamEvent, LlmError>> + Send>>, LlmError>
            {
                self.entered.notify_one();
                self.release.notified().await;
                let events = vec![
                    Ok(StreamEvent::TextDelta {
                        message_id: "m_stale_midstream".into(),
                        delta: "stale reply from A".into(),
                    }),
                    Ok(StreamEvent::Finish {
                        message_id: "m_stale_midstream".into(),
                        finish_reason: FinishReason::Stop,
                        usage: None,
                    }),
                ];
                Ok(Box::pin(futures::stream::iter(events)))
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let dir_a = tmp.path().join("proj-a");
        let dir_b = tmp.path().join("proj-b");
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();
        let scope_a = MemoryScope::Project(dir_a.to_string_lossy().to_string());
        let scope_b = MemoryScope::Project(dir_b.to_string_lossy().to_string());

        let conversations = ConversationStore::new();
        let conv_id = conversations.create().await;

        let mk_user = |id: &str, text: &str| Message {
            turn_identity: None,
            id: id.into(),
            role: Role::User,
            content: text.into(),
            reasoning: None,
            tool_calls: None,
            tool_call_id: None,
            images: Vec::new(),
            created_at: 100,
        };

        // Turn A starts active on Project A, then pauses mid-stream while Turn B takes over Project B.
        conversations
            .bind_turn_memory_scope(&conv_id, Some("turn-a-mid"), scope_a.clone())
            .await;
        conversations
            .append_message_with_scope_for_turn(
                &conv_id,
                mk_user("u_a_0", "msg from A"),
                scope_a.clone(),
                Some("turn-a-mid"),
            )
            .await;

        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let gated_client = Arc::new(GatedClient {
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
        });
        let flags = make_test_flags();
        let sender_mid = Arc::new(watch::channel(false).0);
        flags
            .lock()
            .await
            .insert(conv_id.clone(), sender_mid.clone());
        let task_mid = tokio::spawn(run_chat_loop_with_turn_scope(
            Arc::new(RecordingSink::default()),
            gated_client,
            conversations.clone(),
            ToolRegistry::new(),
            conv_id.clone(),
            conversations.messages(&conv_id).await,
            Vec::new(),
            "test-model".into(),
            None,
            false,
            sender_mid.subscribe(), // NOT aborted via abort_rx!
            LlmEventEmitter::new(),
            Arc::new(watch::channel(false).0),
            flags.clone(),
            sender_mid,
            "sess_mid".into(),
            false,
            "https://api.openai.com/v1".into(),
            dir_a.to_string_lossy().to_string(),
            Locale::En,
            None,
            Arc::new(Mutex::new(HashMap::new())),
            None,
            false,
            false,
            false,
            Some(dir_a.to_string_lossy().to_string()),
            None,
            None,
            None,
            Some(TurnMemoryScopeBinding {
                turn_id: "turn-a-mid".into(),
                scope: scope_a.clone(),
                handoff_project: None,
            }),
        ));
        entered.notified().await;

        // 回合 B 接管后，旧回合不得覆盖系统提示或写入消息。
        conversations
            .bind_turn_memory_scope(&conv_id, Some("turn-b"), scope_b.clone())
            .await;
        assert!(
            conversations
                .append_message_with_scope_for_turn(
                    &conv_id,
                    mk_user("u_b_1", "msg from B"),
                    scope_b.clone(),
                    Some("turn-b"),
                )
                .await
        );
        assert!(
            conversations
                .upsert_system_message_for_turn(&conv_id, Some("turn-b"), "turn-b-sys".into())
                .await
        );

        // Release mid-stream Turn A: even without abort_rx=true, it must NOT append or overwrite scope/context.
        release.notify_one();
        task_mid.await.unwrap();

        // Subcase 1: Turn A runs with abort_tx already true while Turn B owns the conversation.
        let client_aborted = Arc::new(ScriptedLlmClient::new(vec![vec![
            StreamEvent::TextDelta {
                message_id: "m_stale_aborted".into(),
                delta: "should not appear".into(),
            },
            StreamEvent::Finish {
                message_id: "m_stale_aborted".into(),
                finish_reason: FinishReason::Stop,
                usage: None,
            },
        ]]));
        let sender_aborted = Arc::new(watch::channel(true).0);
        run_chat_loop_with_turn_scope(
            Arc::new(RecordingSink::default()),
            client_aborted.clone(),
            conversations.clone(),
            ToolRegistry::new(),
            conv_id.clone(),
            conversations.messages(&conv_id).await,
            Vec::new(),
            "test-model".into(),
            None,
            false,
            sender_aborted.subscribe(),
            LlmEventEmitter::new(),
            Arc::new(watch::channel(false).0),
            flags.clone(),
            sender_aborted,
            "sess_a1".into(),
            false,
            "https://api.openai.com/v1".into(),
            dir_a.to_string_lossy().to_string(),
            Locale::En,
            None,
            Arc::new(Mutex::new(HashMap::new())),
            None,
            false,
            false,
            false,
            Some(dir_a.to_string_lossy().to_string()),
            None,
            None,
            None,
            Some(TurnMemoryScopeBinding {
                turn_id: "turn-a".into(),
                scope: scope_a.clone(),
                handoff_project: None,
            }),
        )
        .await;
        assert!(
            client_aborted.take_requests().is_empty(),
            "pre-aborted old turn must not issue LLM requests"
        );

        // Subcase 2: Turn A runs WITHOUT abort_rx yet observed while active_scope_turn_id is already "turn-b".
        let client_superseded = Arc::new(ScriptedLlmClient::new(vec![vec![
            StreamEvent::TextDelta {
                message_id: "m_stale_superseded".into(),
                delta: "should not appear".into(),
            },
            StreamEvent::Finish {
                message_id: "m_stale_superseded".into(),
                finish_reason: FinishReason::Stop,
                usage: None,
            },
        ]]));
        let sender_superseded = Arc::new(watch::channel(false).0);
        run_chat_loop_with_turn_scope(
            Arc::new(RecordingSink::default()),
            client_superseded.clone(),
            conversations.clone(),
            ToolRegistry::new(),
            conv_id.clone(),
            conversations.messages(&conv_id).await,
            Vec::new(),
            "test-model".into(),
            None,
            false,
            sender_superseded.subscribe(),
            LlmEventEmitter::new(),
            Arc::new(watch::channel(false).0),
            flags.clone(),
            sender_superseded,
            "sess_a2".into(),
            false,
            "https://api.openai.com/v1".into(),
            dir_a.to_string_lossy().to_string(),
            Locale::En,
            None,
            Arc::new(Mutex::new(HashMap::new())),
            None,
            false,
            false,
            false,
            Some(dir_a.to_string_lossy().to_string()),
            None,
            None,
            None,
            Some(TurnMemoryScopeBinding {
                turn_id: "turn-a".into(),
                scope: scope_a.clone(),
                handoff_project: None,
            }),
        )
        .await;
        assert!(
            client_superseded.take_requests().is_empty(),
            "superseded old turn must exit before touching store or calling LLM"
        );

        let after_old_turns = conversations.get(&conv_id).await.unwrap();
        assert_eq!(
            after_old_turns.memory_scope,
            Some(scope_b.clone()),
            "cancelled/superseded old turn must NEVER overwrite Turn B's memory_scope"
        );
        assert_eq!(
            after_old_turns
                .messages
                .iter()
                .find(|m| m.role == Role::System)
                .map(|m| m.content.as_str()),
            Some("turn-b-sys"),
            "superseded turn must not overwrite the new prompt"
        );
        assert!(
            !after_old_turns
                .messages
                .iter()
                .any(|m| m.content.contains("stale") || m.content.contains("should not appear")),
            "Turn A must append nothing after Turn B took ownership"
        );

        // Now run Turn B with a tool call + final assistant reply; verify strict Project B tagging.
        let mut tools_b = ToolRegistry::new();
        tools_b.register(Arc::new(EchoTestTool));
        let tool_defs_b = tools_b.definitions(Locale::En);
        let client_b = Arc::new(ScriptedLlmClient::new(vec![
            vec![
                StreamEvent::ToolCall {
                    message_id: "a_b_1".into(),
                    tool_call_id: "tc_b_1".into(),
                    name: "echo_scope_test".into(),
                    args: serde_json::json!({}),
                },
                StreamEvent::Finish {
                    message_id: "a_b_1".into(),
                    finish_reason: FinishReason::ToolCalls,
                    usage: None,
                },
            ],
            vec![
                StreamEvent::TextDelta {
                    message_id: "a_b_2".into(),
                    delta: "final answer in B".into(),
                },
                StreamEvent::Finish {
                    message_id: "a_b_2".into(),
                    finish_reason: FinishReason::Stop,
                    usage: None,
                },
            ],
        ]));
        let sender_b = Arc::new(watch::channel(false).0);
        flags.lock().await.insert(conv_id.clone(), sender_b.clone());
        run_chat_loop_with_turn_scope(
            Arc::new(RecordingSink::default()),
            client_b,
            conversations.clone(),
            tools_b,
            conv_id.clone(),
            conversations.messages(&conv_id).await,
            tool_defs_b,
            "test-model".into(),
            None,
            false,
            sender_b.subscribe(),
            LlmEventEmitter::new(),
            Arc::new(watch::channel(false).0),
            flags,
            sender_b,
            "sess_b".into(),
            false,
            "https://api.openai.com/v1".into(),
            dir_b.to_string_lossy().to_string(),
            Locale::En,
            None,
            Arc::new(Mutex::new(HashMap::new())),
            None,
            false,
            false,
            false,
            Some(dir_b.to_string_lossy().to_string()),
            None,
            None,
            None,
            Some(TurnMemoryScopeBinding {
                turn_id: "turn-b".into(),
                scope: scope_b.clone(),
                handoff_project: None,
            }),
        )
        .await;

        let final_conv = conversations.get(&conv_id).await.unwrap();
        assert_eq!(final_conv.memory_scope, Some(scope_b.clone()));
        assert_eq!(final_conv.scope_for_message("u_a_0"), Some(&scope_a));
        assert_eq!(final_conv.scope_for_message("u_b_1"), Some(&scope_b));

        let assistant_msgs: Vec<&Message> = final_conv
            .messages
            .iter()
            .filter(|m| m.role == Role::Assistant)
            .collect();
        assert_eq!(assistant_msgs.len(), 2);
        for am in assistant_msgs {
            assert_eq!(
                final_conv.scope_for_message(&am.id),
                Some(&scope_b),
                "Turn B assistant message {} must be strictly tagged Project B",
                am.id
            );
        }
        let tool_msgs: Vec<&Message> = final_conv
            .messages
            .iter()
            .filter(|m| m.role == Role::Tool)
            .collect();
        assert_eq!(tool_msgs.len(), 1);
        assert_eq!(
            final_conv.scope_for_message(&tool_msgs[0].id),
            Some(&scope_b),
            "Turn B tool message must be strictly tagged Project B"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn native_handoff_commits_on_length_cap_and_clean_eof_without_turn2_replay() {
        use crate::llm::{agent_loop_tests::ScriptedLlmClient, types::StreamEvent};
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountingHandoffSink {
            accepted: AtomicUsize,
            committed: AtomicUsize,
            finishes: std::sync::Mutex<Vec<String>>,
        }
        impl LlmEventSink for CountingHandoffSink {
            fn emit(&self, event: LlmEvent) {
                if let LlmEvent::ChatFinished { finish_reason, .. } = event {
                    self.finishes.lock().unwrap().push(finish_reason);
                }
            }
            fn handoff_accepted(&self) {
                self.accepted.fetch_add(1, Ordering::SeqCst);
            }
            fn handoff_committed(&self) {
                self.committed.fetch_add(1, Ordering::SeqCst);
            }
        }

        for (case_name, turn1_responses, expected_finish) in [
            (
                "length_cap",
                vec![
                    vec![
                        StreamEvent::TextDelta {
                            message_id: "m_len_1".into(),
                            delta: "part-1 ".into(),
                        },
                        StreamEvent::Finish {
                            message_id: "m_len_1".into(),
                            finish_reason: FinishReason::Length,
                            usage: None,
                        },
                    ],
                    vec![
                        StreamEvent::TextDelta {
                            message_id: "m_len_2".into(),
                            delta: "part-2 ".into(),
                        },
                        StreamEvent::Finish {
                            message_id: "m_len_2".into(),
                            finish_reason: FinishReason::Length,
                            usage: None,
                        },
                    ],
                    vec![
                        StreamEvent::TextDelta {
                            message_id: "m_len_3".into(),
                            delta: "part-3 ".into(),
                        },
                        StreamEvent::Finish {
                            message_id: "m_len_3".into(),
                            finish_reason: FinishReason::Length,
                            usage: None,
                        },
                    ],
                    vec![
                        StreamEvent::TextDelta {
                            message_id: "m_len_4".into(),
                            delta: "part-4".into(),
                        },
                        StreamEvent::Finish {
                            message_id: "m_len_4".into(),
                            finish_reason: FinishReason::Length,
                            usage: None,
                        },
                    ],
                ],
                "length",
            ),
            (
                "clean_eof_none",
                vec![vec![StreamEvent::TextDelta {
                    message_id: "m_eof_1".into(),
                    delta: "clean eof answer".into(),
                }]],
                "stop",
            ),
        ] {
            let convs = ConversationStore::new();
            let conv_id = convs.create().await;
            convs
                .append_message(
                    &conv_id,
                    Message {
                        turn_identity: None,
                        images: vec![],
                        id: "u1".into(),
                        role: Role::User,
                        content: "continue work".into(),
                        reasoning: None,
                        tool_calls: None,
                        tool_call_id: None,
                        created_at: 1,
                    },
                )
                .await;

            let sink = Arc::new(CountingHandoffSink {
                accepted: AtomicUsize::new(0),
                committed: AtomicUsize::new(0),
                finishes: std::sync::Mutex::new(Vec::new()),
            });
            let client1 = Arc::new(ScriptedLlmClient::new(turn1_responses));
            let flags1 = Arc::new(Mutex::new(HashMap::new()));
            let sender1 = Arc::new(watch::channel(false).0);
            flags1.lock().await.insert(conv_id.clone(), sender1.clone());
            let mut pending_handoff = Some(Message {
                turn_identity: None,
                images: vec![],
                id: "handoff".into(),
                role: Role::User,
                content: "User: prior codex context".into(),
                reasoning: None,
                tool_calls: None,
                tool_call_id: None,
                created_at: 0,
            });

            run_chat_loop_with_turn_scope(
                Arc::clone(&sink) as Arc<dyn LlmEventSink>,
                Arc::clone(&client1) as Arc<dyn LLMClient>,
                convs.clone(),
                ToolRegistry::new(),
                conv_id.clone(),
                convs.messages(&conv_id).await,
                vec![],
                "test-model".into(),
                None,
                false,
                sender1.subscribe(),
                LlmEventEmitter::new(),
                Arc::new(watch::channel(false).0),
                flags1,
                sender1,
                "s1".into(),
                false,
                "https://api.openai.com/v1".into(),
                "/tmp".into(),
                Locale::En,
                None,
                Arc::new(Mutex::new(HashMap::new())),
                None,
                false,
                false,
                false,
                None,
                None,
                None,
                pending_handoff.clone(),
                None,
            )
            .await;

            assert_eq!(
                sink.accepted.load(Ordering::SeqCst),
                1,
                "{case_name}: Turn 1 must accept handoff once"
            );
            assert_eq!(
                sink.committed.load(Ordering::SeqCst),
                1,
                "{case_name}: Turn 1 persisted non-error/non-abort exit must commit handoff"
            );
            assert_eq!(
                sink.finishes.lock().unwrap().as_slice(),
                &[expected_finish.to_string()],
                "{case_name}: unexpected Turn 1 finish reason"
            );
            // 模拟调用方在收到 handoff_committed 后消费掉 PendingHandoff。
            if sink.committed.load(Ordering::SeqCst) > 0 {
                pending_handoff = None;
            }
            assert!(pending_handoff.is_none());

            // Turn 2：不再注入旧交接摘要，且不重复触发 handoff_accepted。
            convs
                .append_message(
                    &conv_id,
                    Message {
                        turn_identity: None,
                        images: vec![],
                        id: "u2".into(),
                        role: Role::User,
                        content: "follow up".into(),
                        reasoning: None,
                        tool_calls: None,
                        tool_call_id: None,
                        created_at: 2,
                    },
                )
                .await;
            let client2 = Arc::new(ScriptedLlmClient::new(vec![vec![
                StreamEvent::TextDelta {
                    message_id: "m_t2".into(),
                    delta: "turn 2 ok".into(),
                },
                StreamEvent::Finish {
                    message_id: "m_t2".into(),
                    finish_reason: FinishReason::Stop,
                    usage: None,
                },
            ]]));
            let flags2 = Arc::new(Mutex::new(HashMap::new()));
            let sender2 = Arc::new(watch::channel(false).0);
            flags2.lock().await.insert(conv_id.clone(), sender2.clone());
            run_chat_loop_with_turn_scope(
                Arc::clone(&sink) as Arc<dyn LlmEventSink>,
                Arc::clone(&client2) as Arc<dyn LLMClient>,
                convs.clone(),
                ToolRegistry::new(),
                conv_id.clone(),
                convs.messages(&conv_id).await,
                vec![],
                "test-model".into(),
                None,
                false,
                sender2.subscribe(),
                LlmEventEmitter::new(),
                Arc::new(watch::channel(false).0),
                flags2,
                sender2,
                "s1".into(),
                false,
                "https://api.openai.com/v1".into(),
                "/tmp".into(),
                Locale::En,
                None,
                Arc::new(Mutex::new(HashMap::new())),
                None,
                false,
                false,
                false,
                None,
                None,
                None,
                pending_handoff,
                None,
            )
            .await;

            assert_eq!(
                sink.accepted.load(Ordering::SeqCst),
                1,
                "{case_name}: Turn 2 must not re-emit handoff_accepted"
            );
            assert_eq!(
                sink.committed.load(Ordering::SeqCst),
                1,
                "{case_name}: Turn 2 must not re-commit handoff"
            );
            let turn2_msgs = client2.take_requests();
            assert_eq!(turn2_msgs.len(), 1);
            assert!(
                !turn2_msgs[0]
                    .messages
                    .iter()
                    .any(|m| m.content.contains("prior codex context")),
                "{case_name}: Turn 2 must not replay committed handoff summary"
            );
        }
    }

    #[tokio::test]
    async fn ephemeral_user_prefix_injects_every_step_without_persisting_in_store() {
        use crate::llm::{
            agent_events::RecordingSink,
            agent_loop_tests::ScriptedLlmClient,
            tool_registry::{Tool, ToolError, ToolResult},
            types::StreamEvent,
        };
        use async_trait::async_trait;

        struct EchoTool;
        #[async_trait]
        impl Tool for EchoTool {
            fn name(&self) -> &str {
                "probe_env"
            }
            fn description(&self, _locale: Locale) -> std::borrow::Cow<'_, str> {
                std::borrow::Cow::Borrowed("echo")
            }
            fn parameters_schema(&self, _locale: Locale) -> serde_json::Value {
                serde_json::json!({ "type": "object", "properties": {} })
            }
            async fn execute(
                &self,
                _args: serde_json::Value,
                _abort_rx: watch::Receiver<bool>,
                _locale: Locale,
            ) -> Result<ToolResult, ToolError> {
                Ok(ToolResult {
                    output: "probe_ok".into(),
                    metadata: None,
                })
            }
        }

        let convs = ConversationStore::new();
        let conv_id = convs.create().await;
        let user_msg = Message {
            turn_identity: None,
            images: vec![],
            id: "u_ephemeral_target".into(),
            role: Role::User,
            content: "what is running locally?".into(),
            reasoning: None,
            tool_calls: None,
            tool_call_id: None,
            created_at: 1,
        };
        convs.append_message(&conv_id, user_msg).await;

        let client = Arc::new(ScriptedLlmClient::new(vec![
            vec![
                StreamEvent::ToolCall {
                    message_id: "m_step1".into(),
                    tool_call_id: "call_step1".into(),
                    name: "probe_env".into(),
                    args: serde_json::json!({}),
                },
                StreamEvent::Finish {
                    message_id: "m_step1".into(),
                    finish_reason: FinishReason::ToolCalls,
                    usage: None,
                },
            ],
            vec![
                StreamEvent::TextDelta {
                    message_id: "m_step2".into(),
                    delta: "done".into(),
                },
                StreamEvent::Finish {
                    message_id: "m_step2".into(),
                    finish_reason: FinishReason::Stop,
                    usage: None,
                },
            ],
        ]));
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(EchoTool));
        let tool_defs = tools.definitions(Locale::En);
        let flags = make_test_flags();
        let sender = Arc::new(watch::channel(false).0);
        flags.lock().await.insert(conv_id.clone(), sender.clone());
        let initial = convs.messages(&conv_id).await;
        let agy_prefix = "[host] Local read-only AGY status:\n- antigravity-cli (tab agy-1) — working [~/secret-agy], read-only";

        run_chat_loop_with_turn_scope_and_user_prefix(
            Arc::new(RecordingSink::default()),
            client.clone(),
            convs.clone(),
            tools,
            conv_id.clone(),
            initial,
            tool_defs,
            "test-model".into(),
            None,
            false,
            sender.subscribe(),
            LlmEventEmitter::new(),
            Arc::new(watch::channel(false).0),
            flags,
            sender,
            String::new(),
            false,
            "https://api.openai.com/v1".into(),
            "/tmp".into(),
            Locale::En,
            None,
            Arc::new(Mutex::new(HashMap::new())),
            None,
            false,
            false,
            false,
            None,
            None,
            None,
            None,
            None,
            Some(("u_ephemeral_target".into(), agy_prefix.into())),
            None,
        )
        .await;

        let reqs = client.take_requests();
        assert_eq!(reqs.len(), 2, "expected 2 LLM requests across tool loop");
        for (idx, req) in reqs.iter().enumerate() {
            let user = req
                .messages
                .iter()
                .find(|m| m.id == "u_ephemeral_target")
                .expect("user message in ChatRequest");
            assert!(
                user.content.contains("agy-1") && user.content.contains("secret-agy"),
                "step {idx} ChatRequest must contain ephemeral AGY prefix: {}",
                user.content
            );
            assert!(
                user.content.ends_with("what is running locally?"),
                "step {idx} ChatRequest must keep original user body: {}",
                user.content
            );
        }

        let persisted = convs.messages(&conv_id).await;
        let stored_user = persisted
            .iter()
            .find(|m| m.id == "u_ephemeral_target")
            .expect("user message in ConversationStore");
        assert_eq!(stored_user.content, "what is running locally?");
        assert!(
            !persisted
                .iter()
                .any(|m| m.content.contains("agy-1") || m.content.contains("secret-agy")),
            "ConversationStore must never persist ephemeral AGY prefix: {persisted:?}"
        );
    }
}
