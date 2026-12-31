//! LlmEventSink — transport-agnostic surface for LLM agent events.
//!
//! The agent loop emits structured `LlmEvent` payloads to any
//! `LlmEventSink`. The Tauri command provides a Tauri-flavored
//! sink (in `src-tauri/src/llm_commands.rs`); future consumers
//! (CLI, TUI, tests) provide their own.
//!
//! Adding a new sink:
//!   1. Implement `LlmEventSink` for your adapter struct.
//!   2. Wrap it in `Arc<dyn LlmEventSink>` and hand it to
//!      `run_chat_loop` (or the future `run_turn` API).
//!
//! The `RecordingSink` here is the canonical test double — keeps
//! every emitted event in a `Vec` for assertions, no Tauri dependency.

use crate::llm::events::LlmEvent;
use std::sync::Mutex;

/// Transport-agnostic sink for `LlmEvent` payloads produced by the
/// agent loop.
///
/// Implementations MUST be `Send + Sync + 'static` — the agent loop
/// holds the sink across `.await` points and may move the reference
/// into a spawned task (e.g. the 50ms batched emitter). The blanket
/// `Send + Sync` bound lets the sink be wrapped in `Arc<dyn
/// LlmEventSink>` for shared ownership across the chat loop, the
/// batch emitter, and any auxiliary consumers (audit logger, etc.).
pub trait LlmEventSink: Send + Sync + 'static {
    /// Emit one `LlmEvent` to the underlying transport. Called by the
    /// agent loop and the 50ms batched emitter. Implementations
    /// should not block — Tauri-flavored sinks are non-blocking
    /// (`app.emit` queues into the IPC layer); the CLI/TUI sinks
    /// should buffer + drain on the writer thread.
    fn emit(&self, event: LlmEvent);
    fn turn_identity(&self) -> Option<super::turn_lifecycle::TurnIdentity> {
        None
    }
    /// 仅当本回合携带的桌面交接已获模型响应时调用。
    fn handoff_accepted(&self) {}
    /// 模型接纳之后，有效终局及可续聊消息均已提交。
    fn handoff_committed(&self) {}
    /// 本机UI的精确投影水位；其它出口默认只消费原事件，不扩张远程协议。
    fn emit_with_turn(&self, event: LlmEvent, _stamp: super::turn_lifecycle::TurnEventStamp) {
        self.emit(event);
    }
}

/// 空 sink:丢弃所有事件。用于「只需构建工具表 / agent loop 参数,
/// 不关心事件」的场景(测试、IM 工具表元构建),避免每个调用点各
/// 写一个一次性空实现。
pub struct NullSink;

impl LlmEventSink for NullSink {
    fn emit(&self, _: LlmEvent) {}
}

/// In-memory sink for tests. Stores every emitted event in a `Vec`
/// under a `Mutex` so tests can assert the exact sequence of events
/// the agent loop produced. NOT intended for production use — no
/// batching, no throttling, no transport.
///
/// `Default` is implemented so tests can write `RecordingSink::default()`
/// without ceremony.
#[derive(Default)]
pub struct RecordingSink {
    pub events: Mutex<Vec<LlmEvent>>,
}

impl RecordingSink {
    pub fn new() -> Self {
        Self::default()
    }

    /// Snapshot of every event emitted so far. Cloned so callers can
    /// hold the snapshot across additional `emit` calls without
    /// borrowing the lock.
    pub fn snapshot(&self) -> Vec<LlmEvent> {
        self.events.lock().unwrap().clone()
    }
}

impl LlmEventSink for RecordingSink {
    fn emit(&self, event: LlmEvent) {
        self.events.lock().unwrap().push(event);
    }
}
