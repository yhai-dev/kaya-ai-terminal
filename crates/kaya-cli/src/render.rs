//! StdoutSink — formats `LlmEvent` payloads and writes them to any `Write`.
//!
//! The sink serializes events into the terminal-presentation format
//! the spec describes:
//! - `text_delta`         → verbatim (no decoration, no newline)
//! - `reasoning_delta`    → dim gray (or hidden if `--no-show-reasoning`)
//! - `tool_call_started`  → cyan `→ {name}: {args}` line
//! - `tool_call_completed`→ `  ⎿ ok` (green) or `  ⎿ ERR` (red)
//! - `chat_finished`      → exit banner if non-`stop` finish_reason
//!
//! Two flags control the appearance:
//! - `no_color`         — when true (or `NO_COLOR` env is set), strip ANSI
//! - `show_reasoning`   — when true, emit reasoning deltas; else drop them
//!
//! The writer is held under a `Mutex` so the sink is `Send + Sync` and can
//! be shared with the agent loop's batched emitter task.

use std::io::Write;
use std::sync::Mutex;

use kaya_core::llm::agent_events::LlmEventSink;
use kaya_core::llm::events::LlmEvent;

pub struct StdoutSink<W: Write + Send + 'static> {
    writer: Mutex<W>,
    no_color: bool,
    show_reasoning: bool,
}

impl<W: Write + Send + 'static> StdoutSink<W> {
    /// Create a new `StdoutSink` writing to `writer`. When `no_color` is
    /// true (or `NO_COLOR` is set in the process environment), all ANSI
    /// escape codes are stripped. When `show_reasoning` is true, the
    /// sink emits `ReasoningDelta` chunks; otherwise they are dropped.
    pub fn new(writer: W, no_color: bool, show_reasoning: bool) -> Self {
        let no_color = no_color || std::env::var_os("NO_COLOR").is_some();
        Self {
            writer: Mutex::new(writer),
            no_color,
            show_reasoning,
        }
    }

    // ─── ANSI helpers ────────────────────────────────────────────────────

    fn reset(&self) -> &'static str {
        if self.no_color {
            ""
        } else {
            "\x1b[0m"
        }
    }

    fn color(&self, code: u8, s: &str) -> String {
        if self.no_color {
            s.to_string()
        } else {
            format!("\x1b[{code}m{s}{}", self.reset())
        }
    }

    fn cyan(&self, s: &str) -> String {
        self.color(36, s)
    }
    fn green(&self, s: &str) -> String {
        self.color(32, s)
    }
    fn red(&self, s: &str) -> String {
        self.color(31, s)
    }
    fn yellow(&self, s: &str) -> String {
        self.color(33, s)
    }
    fn dim(&self, s: &str) -> String {
        self.color(2, s)
    }
}

// ─── 控制字符剥离 ────────────────────────────────────────────────────────────

/// 剥离除 `\t` / `\n` 之外的 C0/C1 控制字符(含 ESC `\x1b` 与 `\r`)。
/// 模型文本 / 参数经 prompt injection 或工具输出转述可携带
/// `\x1b[...` 转义序列,原样写 stdout 会注入用户终端(光标劫持、
/// 伪造提示、终端漏洞利用 —— CWE-150/116)。`\r` 单独也能用来覆写
/// 当前行做视觉欺骗(`error: ok\r…`),R4 复核后一并剥离;保留可打印
/// ASCII、非 ASCII(Unicode 文本)和 `\t\n`。
fn strip_control_chars(s: &str) -> String {
    s.chars()
        .filter(|c| {
            let u = *c as u32;
            (u == 9 || u == 10) || (u >= 32 && u <= 126) || u >= 160
        })
        .collect()
}

impl<W: Write + Send + 'static> LlmEventSink for StdoutSink<W> {
    fn emit(&self, event: LlmEvent) {
        // The lock is held for the full emit — writes are short (a few
        // hundred bytes max) and we never want interleaving between
        // `text_delta` chunks. The batched emitter in `events.rs` is
        // the only thing that calls us, and it serializes calls.
        let mut w = match self.writer.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };

        match event {
            LlmEvent::TextDelta { delta, .. } => {
                // review 修复:剥离控制字符(ESC 注入面)。
                let _ = w.write_all(strip_control_chars(&delta).as_bytes());
                let _ = w.flush();
            }
            LlmEvent::ReasoningDelta { delta, .. } => {
                if self.show_reasoning {
                    let _ = w.write_all(self.dim(&strip_control_chars(&delta)).as_bytes());
                    let _ = w.flush();
                }
            }
            LlmEvent::ToolCallStarted { name, args, .. } => {
                // Render the JSON args back to a compact string. For
                // string args this is just the unquoted text; for
                // objects/arrays it's compact JSON.
                let args_str = match args {
                    serde_json::Value::String(s) => s,
                    other => other.to_string(),
                };
                // review 修复:name / args 来自模型输出(可被 prompt
                // injection 操纵)—— 剥离控制字符防终端注入。
                let name = strip_control_chars(&name);
                let args_str = strip_control_chars(&args_str);
                let line = format!(
                    "{} {}\n",
                    self.cyan("→"),
                    self.cyan(&format!("{name}: {args_str}")),
                );
                let _ = w.write_all(line.as_bytes());
                let _ = w.flush();
            }
            LlmEvent::ToolCallCompleted { result, error, .. } => {
                // No result + no error → still in-flight? Treat as unknown.
                let (label, color_fn): (&str, fn(&Self, &str) -> String) =
                    match (result, error.as_ref()) {
                        (Some(_), None) => ("⎿ ok", Self::green),
                        (_, Some(_)) => ("⎿ ERR", Self::red),
                        (None, None) => ("⎿ ?", |_slf, s| s.to_string()),
                    };
                let line = format!("  {}\n", color_fn(self, label));
                let _ = w.write_all(line.as_bytes());
                let _ = w.flush();
            }
            LlmEvent::ChatFinished {
                finish_reason,
                error,
                ..
            } => {
                // `stop` is the happy path — text_delta already wrote
                // the response, so we stay silent.
                if finish_reason == "stop" {
                    return;
                }
                let banner = match (finish_reason.as_str(), error.as_deref()) {
                    ("aborted", _) => format!("{}\n", self.yellow("(aborted)")),
                    ("tool_limit", Some(e)) => {
                        // Round-117 Task 6: tool_limit is now exceptional
                        // final-synthesis failure. Prefix the warning so
                        // the operator knows the model returned nothing
                        // useful from the no-tools final retry, NOT that
                        // the tool-call budget was exhausted (the wire
                        // value still says "tool_limit" for back-compat).
                        //
                        // R3: error 文本可能来自网络/模型,strip_control_chars
                        // 防 OSC/CSI 终端转义注入(R3-CLI-M2)。
                        let e = strip_control_chars(e);
                        format!(
                            "{}\n",
                            self.yellow(&format!("warning: final synthesis failed — {e}"))
                        )
                    }
                    ("idle_timeout", Some(e)) => {
                        let e = strip_control_chars(e);
                        format!("{}\n", self.yellow(&format!("warning: {e}")))
                    }
                    ("handshake_timeout", Some(e)) => {
                        let e = strip_control_chars(e);
                        format!("{}\n", self.yellow(&format!("warning: {e}")))
                    }
                    ("error", Some(e)) => {
                        let e = strip_control_chars(e);
                        format!("{}\n", self.red(&format!("error: {e}")))
                    }
                    ("error", None) => {
                        // 2026-09-07(review round-4 H-1):agent.rs 存在
                        // ChatFinished{finish_reason:"error", error:None}
                        // 发射点(provider SSE FinishReason::Error 空文本)
                        // —— 对齐桌面端 noDetail 语义,不再静默跳过。
                        // ⚠️ I-6 核实:该发射点当前全仓零生产者
                        // (vestigial)—— rig / yunhou_chat 的流错误都走
                        // Err(LlmError) 带文本;本臂是给未来 provider
                        // 留的保险,成本一行。
                        format!("{}\n", self.red("error: (no details)"))
                    }
                    _ => return,
                };
                let _ = w.write_all(banner.as_bytes());
                let _ = w.flush();
            }
            // Variants that don't have a terminal representation:
            // - UserMessageCommitted  → user typed it, the REPL echo
            //                            already showed it.
            // - AssistantFinished     → a per-message marker; redundant
            //                            with ChatFinished for our purposes.
            // - TuiControlGrantRequested → desktop-only 授权确认事件(P1);
            //                            CLI 无 tab/授权 dialog 概念,静默忽略。
            // - AgentConfigEditRequested → desktop-only 配置修改授权事件
            //                            (P2-F1);CLI 的 agent_config 以
            //                            headless 模式注册(edit 自动拒绝),
            //                            永不产生此事件,静默忽略。
            // - ScheduleChangeRequested → desktop-only 定时任务变更确认卡
            //                            (2026-09-02);CLI 的 schedule_manage
            //                            未注册/headless(mutation 自动拒绝),
            //                            永不产生此事件,静默忽略。
            // - QueueMutationRequested → desktop-only 任务队列变更事件
            //                            (2026-09-19);CLI 不注册 task_queue,
            //                            永不产生此事件,静默忽略。
            // - TaskMutationRequested → desktop-only 任务清单受控写事件
            //                            (2026-10-04);CLI 不注册 task_list
            //                            (任务清单是桌面前端切片),永不产生
            //                            此事件,静默忽略。
            // - AgentConfigOptimizeProposed → desktop-only 配置优化建议卡
            //                            (2026-10-21);CLI 不注册
            //                            agent_config_analyze
            //                            (建议卡要有用户勾选,CLI 无此概念),
            //                            永不产生此事件,静默忽略。
            // - AgentConfigOptimizeConfirmed → desktop-only 语义后验确认
            //                            (2026-10-21 Phase 2);同上,静默忽略。
            LlmEvent::UserMessageCommitted { .. }
            | LlmEvent::ToolCallOutputDelta { .. }
            | LlmEvent::AssistantFinished { .. }
            | LlmEvent::CodexTurnPhase { .. }
            | LlmEvent::TuiControlGrantRequested { .. }
            | LlmEvent::AgentConfigEditRequested { .. }
            | LlmEvent::AgentConfigOptimizeProposed { .. }
            | LlmEvent::AgentConfigOptimizeConfirmed { .. }
            | LlmEvent::ScheduleChangeRequested { .. }
            | LlmEvent::QueueMutationRequested { .. }
            | LlmEvent::TaskMutationRequested { .. } => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[test]
    fn strip_control_chars_removes_esc_and_c0() {
        // ESC 转义序列(终端注入面)必须被剥离;`[31m` 等残骸无 ESC 前缀
        // 不会被终端解析为控制序列,普通文本保留。
        assert_eq!(
            strip_control_chars("hello \x1b[31mred\x1b[0m world"),
            "hello [31mred[0m world"
        );
        assert!(!strip_control_chars("hello \x1b[31mred\x1b[0m world").contains('\x1b'));
        // C0 控制字符(除 \t\n)剥离;\r 一并剥(R4:单行 banner 可用
        // \r 覆写当前行做视觉欺骗)
        assert_eq!(strip_control_chars("a\x00b\x07c"), "abc");
        // \t / \n 保留,\r 剥除
        assert_eq!(strip_control_chars("a\tb\nc\rd"), "a\tb\ncd");
        // C1 区间(128-159)剥离;非 ASCII(中文)保留
        assert_eq!(strip_control_chars("中文\u{9b}hello"), "中文hello");
    }

    #[test]
    fn text_delta_strips_control_chars_from_model_output() {
        let (sink, buf) = make_sink(true, false);
        sink.emit(LlmEvent::TextDelta {
            conversation_id: "c1".into(),
            message_id: "m1".into(),
            delta: "answer \x1b]0;fake-title\x07 rest".into(),
            turn_id: None,
            turn_origin: None,
            inline_optimize_attempt_id: None,
            ts: 0,
        });
        let s = out(&buf);
        assert!(!s.contains('\x1b'), "ESC must not reach stdout: {s:?}");
        assert!(s.contains("answer") && s.contains("rest"));
    }

    #[test]
    fn tool_call_started_strips_control_chars_from_name_and_args() {
        // 工具名/参数可被 prompt injection 操纵 —— 转义序列不能到达终端。
        let (sink, buf) = make_sink(true, false);
        sink.emit(LlmEvent::ToolCallStarted {
            conversation_id: "c1".into(),
            message_id: "m1".into(),
            tool_call_id: "t1".into(),
            name: "run_shell\x1b[2J".into(),
            args: serde_json::Value::String("ls\x1b]0;hacked\x07".into()),
            turn_id: None,
            turn_origin: None,
            inline_optimize_attempt_id: None,
            ts: 0,
        });
        let s = out(&buf);
        assert!(!s.contains('\x1b'), "ESC must not reach stdout: {s:?}");
    }

    #[derive(Clone, Default)]
    struct Shared(Arc<Mutex<Vec<u8>>>);
    impl Write for Shared {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Serialize NO_COLOR-mutating tests. Uses the crate-level
    /// `kaya_cli::ENV_LOCK` (shared across all bin test modules — the
    /// bin compiles this file twice, so a per-module lock can't
    /// coordinate the other copy).
    #[test]
    fn no_color_env_strips_ansi() {
        // Save and restore NO_COLOR so we don't leak into other tests.
        // Hold `ENV_LOCK` (module scope) so concurrent env mutations in
        // sibling tests don't race against ours.
        let _guard = crate::ENV_LOCK.lock();
        let prev = std::env::var_os("NO_COLOR");
        // SAFETY: env mutation is serialized by `ENV_LOCK` above
        // (see `parking_lot::Mutex` rationale in
        // `crates/kaya-cli/tests/config.rs::ENV_LOCK`).
        unsafe { std::env::set_var("NO_COLOR", "1") };
        let buf = Shared::default();
        let sink = StdoutSink::new(buf.clone(), false, false);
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
        assert!(!out.contains("\x1b["));
        // Restore
        match prev {
            Some(v) => unsafe { std::env::set_var("NO_COLOR", v) },
            None => unsafe { std::env::remove_var("NO_COLOR") },
        }
    }

    #[test]
    fn no_color_env_overrides_flag() {
        // Even when the no_color flag is false, the NO_COLOR env must win
        // (https://no-color.org/ — the env is a strict override).
        let _guard = crate::ENV_LOCK.lock();
        let prev = std::env::var_os("NO_COLOR");
        // SAFETY: env mutation is serialized by `ENV_LOCK` above.
        unsafe { std::env::set_var("NO_COLOR", "1") };
        let buf = Shared::default();
        let sink = StdoutSink::new(buf.clone(), /* no_color flag */ false, false);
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
            !out.contains("\x1b["),
            "NO_COLOR env should override flag: {out:?}"
        );
        // Restore
        match prev {
            Some(v) => unsafe { std::env::set_var("NO_COLOR", v) },
            None => unsafe { std::env::remove_var("NO_COLOR") },
        }
    }

    // ─── LlmEvent 变体分支补缺 ─────────────────────────────────────

    fn make_sink(no_color: bool, show_reasoning: bool) -> (StdoutSink<Shared>, Shared) {
        let buf = Shared::default();
        let sink = StdoutSink::new(buf.clone(), no_color, show_reasoning);
        (sink, buf)
    }

    /// Construct a sink with `NO_COLOR` forcibly ABSENT from the
    /// process env (serialized via `ENV_LOCK`), then restore it.
    /// Needed by tests that assert ANSI codes are PRESENT with
    /// `no_color=false` — a developer shell that exports `NO_COLOR`
    /// (common on macOS dotfiles) would otherwise flip them red.
    /// The sink captures `no_color` as a bool at construction, so
    /// restoring the env right after `StdoutSink::new` is safe.
    fn make_sink_no_env(no_color: bool, show_reasoning: bool) -> (StdoutSink<Shared>, Shared) {
        let _guard = crate::ENV_LOCK.lock();
        let prev = std::env::var_os("NO_COLOR");
        // SAFETY: env mutation is serialized by `ENV_LOCK` above
        // (see `parking_lot::Mutex` rationale in
        // `crates/kaya-cli/tests/config.rs::ENV_LOCK`).
        unsafe { std::env::remove_var("NO_COLOR") };
        let buf = Shared::default();
        let sink = StdoutSink::new(buf.clone(), no_color, show_reasoning);
        if let Some(v) = prev {
            unsafe { std::env::set_var("NO_COLOR", v) };
        }
        (sink, buf)
    }

    fn out(buf: &Shared) -> String {
        String::from_utf8(buf.0.lock().unwrap().clone()).unwrap()
    }

    #[test]
    fn text_delta_writes_verbatim() {
        let (sink, buf) = make_sink(true, false);
        sink.emit(LlmEvent::TextDelta {
            conversation_id: "c1".into(),
            message_id: "m1".into(),
            delta: "hello".into(),
            turn_id: None,
            turn_origin: None,
            inline_optimize_attempt_id: None,
            ts: 0,
        });
        assert_eq!(out(&buf), "hello");
    }

    #[test]
    fn text_delta_keeps_color_codes_when_enabled() {
        let (sink, buf) = make_sink(false, false);
        sink.emit(LlmEvent::TextDelta {
            conversation_id: "c1".into(),
            message_id: "m1".into(),
            delta: "x".into(),
            turn_id: None,
            turn_origin: None,
            inline_optimize_attempt_id: None,
            ts: 0,
        });
        // text_delta 是 verbatim,不依赖 color 装饰
        assert_eq!(out(&buf), "x");
    }

    #[test]
    fn reasoning_delta_emitted_when_show_reasoning_true() {
        let (sink, buf) = make_sink(true, true);
        sink.emit(LlmEvent::ReasoningDelta {
            conversation_id: "c1".into(),
            message_id: "m1".into(),
            delta: "thinking...".into(),
            turn_id: None,
            turn_origin: None,
            inline_optimize_attempt_id: None,
            ts: 0,
        });
        assert_eq!(out(&buf), "thinking...");
    }

    #[test]
    fn reasoning_delta_dropped_when_show_reasoning_false() {
        let (sink, buf) = make_sink(true, false);
        sink.emit(LlmEvent::ReasoningDelta {
            conversation_id: "c1".into(),
            message_id: "m1".into(),
            delta: "thinking...".into(),
            turn_id: None,
            turn_origin: None,
            inline_optimize_attempt_id: None,
            ts: 0,
        });
        // show_reasoning=false → 整个 emit 不写
        assert_eq!(out(&buf), "");
    }

    #[test]
    fn tool_call_started_string_args_unquoted() {
        let (sink, buf) = make_sink(true, false);
        sink.emit(LlmEvent::ToolCallStarted {
            conversation_id: "c1".into(),
            message_id: "m1".into(),
            tool_call_id: "t1".into(),
            name: "run_shell".into(),
            args: serde_json::Value::String("ls -la".into()),
            turn_id: None,
            turn_origin: None,
            inline_optimize_attempt_id: None,
            ts: 0,
        });
        let s = out(&buf);
        assert!(s.contains("→"));
        assert!(s.contains("run_shell: ls -la"), "actual: {s}");
    }

    #[test]
    fn tool_call_started_object_args_compact_json() {
        let (sink, buf) = make_sink(true, false);
        sink.emit(LlmEvent::ToolCallStarted {
            conversation_id: "c1".into(),
            message_id: "m1".into(),
            tool_call_id: "t1".into(),
            name: "run_shell".into(),
            args: serde_json::json!({"command": "pwd"}),
            turn_id: None,
            turn_origin: None,
            inline_optimize_attempt_id: None,
            ts: 0,
        });
        let s = out(&buf);
        assert!(s.contains("\"command\""), "actual: {s}");
        assert!(s.contains("pwd"), "actual: {s}");
    }

    #[test]
    fn tool_call_completed_success_green_label() {
        let (sink, buf) = make_sink(true, false);
        sink.emit(LlmEvent::ToolCallCompleted {
            conversation_id: "c1".into(),
            message_id: "m1".into(),
            tool_call_id: "t1".into(),
            result: Some(kaya_core::llm::events::ToolResultPayload {
                output: "ok".into(),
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
        let s = out(&buf);
        assert!(s.contains("⎿ ok"), "actual: {s}");
    }

    #[test]
    fn tool_call_completed_error_red_label() {
        let (sink, buf) = make_sink(true, false);
        sink.emit(LlmEvent::ToolCallCompleted {
            conversation_id: "c1".into(),
            message_id: "m1".into(),
            tool_call_id: "t1".into(),
            result: None,
            error: Some(kaya_core::llm::events::ToolErrorInfo {
                code: "run_shell_error".into(),
                message: "boom".into(),
                is_permanent: false,
            }),
            stage: "exec".into(),
            turn_id: None,
            turn_origin: None,
            inline_optimize_attempt_id: None,
            ts: 0,
        });
        let s = out(&buf);
        assert!(s.contains("⎿ ERR"), "actual: {s}");
    }

    #[test]
    fn tool_call_completed_inflight_question_mark() {
        // 既没 result 又没 error → "in flight / unknown" 状态 → "⎿ ?"
        let (sink, buf) = make_sink(true, false);
        sink.emit(LlmEvent::ToolCallCompleted {
            conversation_id: "c1".into(),
            message_id: "m1".into(),
            tool_call_id: "t1".into(),
            result: None,
            error: None,
            stage: "exec".into(),
            turn_id: None,
            turn_origin: None,
            inline_optimize_attempt_id: None,
            ts: 0,
        });
        let s = out(&buf);
        assert!(s.contains("⎿ ?"), "actual: {s}");
    }

    #[test]
    fn chat_finished_stop_is_silent() {
        let (sink, buf) = make_sink(true, false);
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
        assert_eq!(out(&buf), "");
    }

    #[test]
    fn chat_finished_aborted_yellow_banner() {
        let (sink, buf) = make_sink(true, false);
        sink.emit(LlmEvent::ChatFinished {
            conversation_id: "c1".into(),
            finish_reason: "aborted".into(),
            error: None,
            warnings: None,
            turn_id: None,
            turn_origin: None,
            inline_optimize_attempt_id: None,
            ts: 0,
        });
        let s = out(&buf);
        assert!(s.contains("(aborted)"), "actual: {s}");
    }

    #[test]
    fn chat_finished_error_without_detail_renders_no_details_banner() {
        // 2026-09-07(review round-4 H-1):provider SSE 报 FinishReason::Error
        // 且无细节时,agent loop 发 ChatFinished{finish_reason:"error",
        // error:None}(kaya-core agent.rs)—— 此前落 `_ => return` 静默跳过,
        // 与桌面端 G-1 同款盲区(REPL 回合无声结束;run 子命令只有非零
        // 退出码)。对齐桌面 noDetail 语义:红字 banner + (no details)。
        let (sink, buf) = make_sink(true, false);
        sink.emit(LlmEvent::ChatFinished {
            conversation_id: "c1".into(),
            finish_reason: "error".into(),
            error: None,
            warnings: None,
            turn_id: None,
            turn_origin: None,
            inline_optimize_attempt_id: None,
            ts: 0,
        });
        let s = out(&buf);
        assert!(s.contains("error"), "actual: {s}");
        assert!(s.contains("no details"), "actual: {s}");
    }

    #[test]
    fn chat_finished_tool_limit_with_error_message() {
        // Round-117 Task 6: tool_limit banner copy is now "warning:
        // final synthesis failed — <err>" instead of "warning:
        // reached MAX_TOOL_STEPS=12". The wire string stays the same.
        let (sink, buf) = make_sink(true, false);
        sink.emit(LlmEvent::ChatFinished {
            conversation_id: "c1".into(),
            finish_reason: "tool_limit".into(),
            error: Some(
                "final no-tools synthesis failed — provider returned empty response".into(),
            ),
            warnings: None,
            turn_id: None,
            turn_origin: None,
            inline_optimize_attempt_id: None,
            ts: 0,
        });
        let s = out(&buf);
        assert!(
            s.contains("warning: final synthesis failed"),
            "tool_limit banner must use the new copy. actual: {s}"
        );
        assert!(
            !s.contains("reached MAX_TOOL_STEPS"),
            "tool_limit banner must NOT regress to the old MAX_TOOL_STEPS copy. actual: {s}"
        );
    }

    #[test]
    fn chat_finished_idle_timeout_with_error_message() {
        let (sink, buf) = make_sink(true, false);
        sink.emit(LlmEvent::ChatFinished {
            conversation_id: "c1".into(),
            finish_reason: "idle_timeout".into(),
            error: Some("no event for 30s".into()),
            warnings: None,
            turn_id: None,
            turn_origin: None,
            inline_optimize_attempt_id: None,
            ts: 0,
        });
        let s = out(&buf);
        assert!(s.contains("warning: no event for 30s"), "actual: {s}");
    }

    #[test]
    fn chat_finished_error_with_message_red() {
        let (sink, buf) = make_sink(true, false);
        sink.emit(LlmEvent::ChatFinished {
            conversation_id: "c1".into(),
            finish_reason: "error".into(),
            error: Some("backend exploded".into()),
            warnings: None,
            turn_id: None,
            turn_origin: None,
            inline_optimize_attempt_id: None,
            ts: 0,
        });
        let s = out(&buf);
        assert!(s.contains("error: backend exploded"), "actual: {s}");
    }

    #[test]
    fn chat_finished_error_strips_control_chars_from_provider_text() {
        // R3-CLI-M2:网络/模型来源的错误文本原样写 stdout 会构成终端
        // 转义注入;四个非 stop 分支必须过 strip_control_chars。
        let cases = [
            ("tool_limit", "\x1b]0;hacked\x07final failed"),
            ("idle_timeout", "\x1b[2Jno event"),
            ("handshake_timeout", "\x1b]8;;http://x\x07dns"),
            ("error", "\x1b[31mbackend\x1b[0m exploded"),
        ];
        for (reason, raw) in cases {
            let (sink, buf) = make_sink(true, false);
            sink.emit(LlmEvent::ChatFinished {
                conversation_id: "c1".into(),
                finish_reason: reason.into(),
                error: Some(raw.into()),
                warnings: None,
                turn_id: None,
                turn_origin: None,
                inline_optimize_attempt_id: None,
                ts: 0,
            });
            let s = out(&buf);
            assert!(
                !s.contains('\x1b'),
                "reason={reason}: ESC must not reach stdout: {s:?}"
            );
            assert!(
                s.contains("backend")
                    || s.contains("failed")
                    || s.contains("no event")
                    || s.contains("dns"),
                "reason={reason}: banner should keep printable text: {s:?}"
            );
        }
    }

    #[test]
    fn chat_finished_unknown_reason_is_silent() {
        // 既不是 stop/aborted/tool_limit/idle_timeout/error 也不带 error → banner match 失败 → return
        let (sink, buf) = make_sink(true, false);
        sink.emit(LlmEvent::ChatFinished {
            conversation_id: "c1".into(),
            finish_reason: "unknown_thing".into(),
            error: None,
            warnings: None,
            turn_id: None,
            turn_origin: None,
            inline_optimize_attempt_id: None,
            ts: 0,
        });
        assert_eq!(out(&buf), "");
    }

    #[test]
    fn chat_finished_tool_limit_without_error_is_silent() {
        // tool_limit reason 但 error=None → match ("tool_limit", Some(e)) 不命中 → 整个 banner 不写
        let (sink, buf) = make_sink(true, false);
        sink.emit(LlmEvent::ChatFinished {
            conversation_id: "c1".into(),
            finish_reason: "tool_limit".into(),
            error: None,
            warnings: None,
            turn_id: None,
            turn_origin: None,
            inline_optimize_attempt_id: None,
            ts: 0,
        });
        assert_eq!(out(&buf), "");
    }

    #[test]
    fn user_message_committed_is_silent() {
        let (sink, buf) = make_sink(true, false);
        sink.emit(LlmEvent::UserMessageCommitted {
            conversation_id: "c1".into(),
            message_id: "m1".into(),
            content: "user typed this".into(),
            display_content: None,
            turn_id: None,
            turn_origin: None,
            inline_optimize_attempt_id: None,
            ts: 0,
        });
        assert_eq!(out(&buf), "");
    }

    #[test]
    fn tool_call_output_delta_is_silent_and_subsequent_events_continue() {
        let (sink, buf) = make_sink(true, false);
        sink.emit(LlmEvent::ToolCallOutputDelta {
            conversation_id: "c1".into(),
            message_id: "m1".into(),
            tool_call_id: "t1".into(),
            delta: "streaming \x1b[31moutput\x1b[0m\n".into(),
            turn_id: Some("turn-1".into()),
            turn_origin: Some("desktop"),
            inline_optimize_attempt_id: None,
            ts: 0,
        });
        assert_eq!(out(&buf), "");
        sink.emit(LlmEvent::TextDelta {
            conversation_id: "c1".into(),
            message_id: "m1".into(),
            delta: "after-delta".into(),
            turn_id: Some("turn-1".into()),
            turn_origin: Some("desktop"),
            inline_optimize_attempt_id: None,
            ts: 1,
        });
        assert_eq!(out(&buf), "after-delta");
    }

    #[test]
    fn assistant_finished_is_silent() {
        let (sink, buf) = make_sink(true, false);
        sink.emit(LlmEvent::AssistantFinished {
            conversation_id: "c1".into(),
            message_id: "m1".into(),
            finish_reason: "stop".into(),
            turn_id: None,
            turn_origin: None,
            inline_optimize_attempt_id: None,
            ts: 0,
        });
        assert_eq!(out(&buf), "");
    }

    #[test]
    fn color_codes_present_when_enabled_no_color_false() {
        let (sink, buf) = make_sink_no_env(false, false);
        sink.emit(LlmEvent::ToolCallStarted {
            conversation_id: "c1".into(),
            message_id: "m1".into(),
            tool_call_id: "t1".into(),
            name: "fn".into(),
            args: serde_json::Value::String("a".into()),
            turn_id: None,
            turn_origin: None,
            inline_optimize_attempt_id: None,
            ts: 0,
        });
        let s = out(&buf);
        assert!(s.contains("\x1b["), "expected ANSI codes: {s:?}");
    }

    #[test]
    fn color_codes_absent_when_no_color_true() {
        let (sink, buf) = make_sink(true, false);
        sink.emit(LlmEvent::ToolCallStarted {
            conversation_id: "c1".into(),
            message_id: "m1".into(),
            tool_call_id: "t1".into(),
            name: "fn".into(),
            args: serde_json::Value::String("a".into()),
            turn_id: None,
            turn_origin: None,
            inline_optimize_attempt_id: None,
            ts: 0,
        });
        let s = out(&buf);
        assert!(
            !s.contains("\x1b["),
            "NO_COLOR=true should strip ANSI: {s:?}"
        );
    }

    #[test]
    fn reset_returns_empty_when_no_color() {
        let (sink, _) = make_sink(true, false);
        assert_eq!(sink.reset(), "");
    }

    #[test]
    fn reset_returns_ansi_when_color_enabled() {
        let (sink, _) = make_sink_no_env(false, false);
        assert_eq!(sink.reset(), "\x1b[0m");
    }
}
