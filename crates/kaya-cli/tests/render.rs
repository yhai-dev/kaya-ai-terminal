use kaya_cli::render::StdoutSink;
use kaya_core::llm::agent_events::LlmEventSink;
use kaya_core::llm::events::{LlmEvent, ToolErrorInfo, ToolResultPayload};
use std::io::Write;
use std::sync::{Arc, Mutex};

/// Serialize NO_COLOR-mutating tests in this binary. Module-scope
/// `static` so all tests share ONE mutex (a function-local `static`
/// would be a separate item per function and not actually serialize
/// — see the analysis in `crates/kaya-cli/tests/config.rs::ENV_LOCK`).
///
/// NOTE: this mutex is per-binary (this is an integration test binary,
/// so `src/render.rs::tests::ENV_LOCK` is a SEPARATE mutex). Cargo
/// runs each test binary in its own process, so cross-binary env
/// races aren't reachable here — but within this binary the two
/// NO_COLOR tests below would otherwise race against each other.
static ENV_LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

#[derive(Clone, Default)]
pub struct SharedBuffer(Arc<Mutex<Vec<u8>>>);
impl Write for SharedBuffer {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn text_delta(conv: &str, msg: &str, delta: &str) -> LlmEvent {
    LlmEvent::TextDelta {
        conversation_id: conv.into(),
        message_id: msg.into(),
        delta: delta.into(),
        turn_id: None,
        turn_origin: None,
        inline_optimize_attempt_id: None,
        ts: 0,
    }
}

#[test]
fn text_delta_is_written_verbatim() {
    let buf = SharedBuffer::default();
    let sink = StdoutSink::new(
        buf.clone(),
        /* no_color */ true,
        /* show_reasoning */ false,
    );
    sink.emit(text_delta("c1", "m1", "hello "));
    sink.emit(text_delta("c1", "m1", "world"));
    let out = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
    assert_eq!(out, "hello world");
}

#[test]
fn color_codes_stripped_under_no_color() {
    let buf = SharedBuffer::default();
    let sink = StdoutSink::new(buf.clone(), true, false);
    sink.emit(LlmEvent::ChatFinished {
        conversation_id: "c1".into(),
        finish_reason: "error".into(),
        error: Some("boom".into()),
        warnings: None,
        turn_id: None,
        turn_origin: None,
        inline_optimize_attempt_id: None,
        ts: 0,
    });
    let out = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
    assert!(
        !out.contains("\x1b["),
        "no_color must strip ANSI codes: {out:?}"
    );
}

#[test]
fn color_codes_present_under_default_color() {
    // Ensure NO_COLOR is unset for this test (spec: NO_COLOR is a strict
    // override; the constructor ORs the flag with the env, so the env
    // would otherwise strip ANSI and make this test fail under
    // NO_COLOR=1). Hold `ENV_LOCK` and restore the previous value so
    // a developer who set NO_COLOR=1 in their shell still sees it
    // after the test runs (the previous version removed NO_COLOR and
    // never restored it — a test leak).
    let _guard = ENV_LOCK.lock();
    let prev = std::env::var_os("NO_COLOR");
    // SAFETY: env mutation is serialized by `ENV_LOCK` above.
    unsafe { std::env::remove_var("NO_COLOR") };
    let buf = SharedBuffer::default();
    let sink = StdoutSink::new(buf.clone(), /* no_color */ false, false);
    sink.emit(LlmEvent::ToolCallStarted {
        conversation_id: "c1".into(),
        message_id: "m1".into(),
        tool_call_id: "t1".into(),
        name: "run_shell".into(),
        args: serde_json::Value::String("ls".into()),
        turn_id: None,
        turn_origin: None,
        inline_optimize_attempt_id: None,
        ts: 0,
    });
    let out = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
    assert!(
        out.contains("\x1b["),
        "default color mode should emit ANSI codes: {out:?}"
    );
    assert!(
        out.contains("run_shell: ls"),
        "should use colon separator per spec: {out:?}"
    );
    // Restore
    match prev {
        Some(v) => unsafe { std::env::set_var("NO_COLOR", v) },
        None => unsafe { std::env::remove_var("NO_COLOR") },
    }
}

#[test]
fn reasoning_hidden_by_default() {
    let buf = SharedBuffer::default();
    let sink = StdoutSink::new(buf.clone(), true, false);
    sink.emit(LlmEvent::ReasoningDelta {
        conversation_id: "c1".into(),
        message_id: "m1".into(),
        delta: "thinking...".into(),
        turn_id: None,
        turn_origin: None,
        inline_optimize_attempt_id: None,
        ts: 0,
    });
    let out = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
    assert!(
        out.is_empty(),
        "reasoning must be hidden by default, got {out:?}"
    );
}

#[test]
fn reasoning_shown_when_flag_set() {
    let buf = SharedBuffer::default();
    let sink = StdoutSink::new(
        buf.clone(),
        /* no_color */ true,
        /* show_reasoning */ true,
    );
    sink.emit(LlmEvent::ReasoningDelta {
        conversation_id: "c1".into(),
        message_id: "m1".into(),
        delta: "thinking...".into(),
        turn_id: None,
        turn_origin: None,
        inline_optimize_attempt_id: None,
        ts: 0,
    });
    let out = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
    assert!(
        out.contains("thinking..."),
        "expected reasoning text, got {out:?}"
    );
}

#[test]
fn tool_call_completed_shows_ok_with_duration_and_lines() {
    let buf = SharedBuffer::default();
    let sink = StdoutSink::new(buf.clone(), true, false);
    sink.emit(LlmEvent::ToolCallCompleted {
        conversation_id: "c1".into(),
        message_id: "m1".into(),
        tool_call_id: "t1".into(),
        result: Some(ToolResultPayload {
            output: "line1\nline2\nline3".into(),
            redactions: vec![],
            metadata: None,
        }),
        error: None,
        stage: "exec".into(),
        turn_id: None,
        turn_origin: None,
        inline_optimize_attempt_id: None,
        ts: 0,
    });
    let out = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
    assert!(out.contains("ok"), "expected ok marker, got {out:?}");
    // duration_ms + lines count live in the metadata; we don't currently
    // read them, so just verify the marker is present and no error label.
    assert!(!out.contains("ERR"));
}

#[test]
fn tool_call_completed_shows_err_on_error() {
    let buf = SharedBuffer::default();
    let sink = StdoutSink::new(buf.clone(), true, false);
    sink.emit(LlmEvent::ToolCallCompleted {
        conversation_id: "c1".into(),
        message_id: "m1".into(),
        tool_call_id: "t1".into(),
        result: None,
        error: Some(ToolErrorInfo {
            code: "denied".into(),
            message: "denied by policy".into(),
            is_permanent: true,
        }),
        stage: "policy".into(),
        turn_id: None,
        turn_origin: None,
        inline_optimize_attempt_id: None,
        ts: 0,
    });
    let out = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
    assert!(
        out.contains("ERR") || out.contains("error"),
        "expected ERR marker, got {out:?}"
    );
}

#[test]
fn chat_finished_stop_silent() {
    let buf = SharedBuffer::default();
    let sink = StdoutSink::new(buf.clone(), true, false);
    sink.emit(LlmEvent::ChatFinished {
        conversation_id: "c1".into(),
        finish_reason: "stop".into(),
        error: None,
        warnings: None,
        turn_id: None,
        turn_origin: None,
        inline_optimize_attempt_id: None,
        ts: 0,
    });
    let out = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
    assert!(
        out.is_empty(),
        "stop finish_reason must be silent, got {out:?}"
    );
}
