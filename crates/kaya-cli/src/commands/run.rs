//! `kaya run "<prompt>"` — fire a single prompt, stream the response,
//! exit with a code that mirrors `ChatFinished.finish_reason`.
//!
//! Exit-code contract (locked by `tests/one_shot.rs`):
//!   0   stop             — the LLM produced a final answer
//!   1   error            — provider/network/model error (see stderr banner)
//!   2   tool_limit       — final no-tools synthesis failed: the bounded
//!                          empty retry after the final-mode request
//!                          also returned empty. Distinct from
//!                          `idle_timeout` (mid-stream stall) and
//!                          `handshake_timeout` (initial-connect stall).
//!   130 aborted          — the user pressed Ctrl+C / sent SIGTERM
//!
//! The exit codes are deliberately Unix-friendly so a CI script can
//! `kaya run "deploy" || exit $?` and distinguish a "the model
//! burned through its tool budget" from a plain error.
//!
//! NOTE: this function runs **inside** the multi-thread tokio runtime
//! `main.rs` already created (via `Handle::current()`). It does NOT
//! spin up a nested runtime — that would panic with
//! "Cannot start a runtime from within a runtime".

use std::process::ExitCode;
use std::sync::Arc;

use kaya_core::llm::agent_events::LlmEventSink;

use crate::chat_driver::{run_one_turn, CapturingSink};
use crate::config::Config;
use crate::input_guard;
use crate::llm_setup;
use crate::render::StdoutSink;
use crate::Cli;

/// Translate a `ChatFinished.finish_reason` string into a Unix exit
/// code. Pure function — exercised by `tests/one_shot.rs` so any
/// rename of the wire strings tripwires loudly.
pub fn exit_code_for(reason: &str) -> i32 {
    match reason {
        "stop" => 0,
        "aborted" => 130,
        "tool_limit" | "idle_timeout" => 2,
        _ => 1,
    }
}

/// Clamp a Unix exit code into `u8` (the `std::process::ExitCode`
/// range). `0` is a legitimate `stop` value and must pass through;
/// only negative values (a programming error — `exit_code_for` never
/// returns them) are clamped to 1.
pub fn clamp_exit_code(code: i32) -> u8 {
    if code < 0 {
        1
    } else {
        code as u8
    }
}

/// Drive `kaya run "<prompt>"`. Returns the exit code via `ExitCode`
/// so the same mapping is testable in process.
///
/// `run` MUST be called from inside an existing tokio runtime
/// (specifically: `main.rs::run()` already runs on a multi-thread
/// runtime, so this function uses `Handle::current()`). Calling it
/// from a synchronous context outside a runtime will panic.
pub async fn run(config: Config, cli: &Cli, prompt: String) -> anyhow::Result<ExitCode> {
    run_with_writer(config, cli, prompt, std::io::stdout()).await
}

/// 与 [`run`] 相同，stdout 由调用方提供。
pub async fn run_with_writer<W: std::io::Write + Send + 'static>(
    config: Config,
    cli: &Cli,
    prompt: String,
    stdout: W,
) -> anyhow::Result<ExitCode> {
    // Scrub + truncate the user input (mirror the desktop app).
    let guarded = input_guard::guard(&prompt);
    if guarded.truncated {
        eprintln!(
            "[kaya] input truncated to {} bytes (原 {} bytes)",
            input_guard::USER_INPUT_MAX_BYTES,
            guarded.original_bytes,
        );
    }
    if !guarded.redactions.is_empty() {
        eprintln!(
            "[kaya] scrubbed {} secret span(s) from input",
            guarded.redaction_count(),
        );
    }

    let state = match llm_setup::build_state(&config).await {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error: {e}");
            return Ok(ExitCode::from(1));
        }
    };

    // Compose the sink: capturing wrapper around the ANSI stdout
    // sink. The wrapper records the final ChatFinished event so we
    // can map finish_reason → exit code below; the inner sink
    // renders text deltas / tool cards / error banners for the user.
    let inner: Arc<dyn LlmEventSink> = Arc::new(StdoutSink::new(
        stdout,
        cli.no_color || std::env::var_os("NO_COLOR").is_some(),
        cli.show_reasoning,
    ));
    let capture = Arc::new(CapturingSink::new(inner));

    // Abort channel: shared between `CtrlCHandler` and the chat loop.
    // CRITICAL: the SAME `Arc<watch::Sender<bool>>` is given to both
    // the signal handler and `run_one_turn` — otherwise SIGINT has no
    // effect on the in-flight turn (the previous design created two
    // unrelated channels; SIGINT fired one, the chat loop watched the
    // other, and `kaya run` could never reach exit code 130).
    let (tx, _rx) = tokio::sync::watch::channel(false);
    let abort_tx: Arc<tokio::sync::watch::Sender<bool>> = Arc::new(tx);
    let _ctrl_c = crate::shutdown::CtrlCHandler::install((*abort_tx).clone())?;

    let outcome = run_one_turn(state, &config, "", &guarded.text, capture, abort_tx)
        .await?
        .outcome;

    // Print a trailing newline so the shell prompt lands on its own
    // line after a `stop` turn (text_delta doesn't add one).
    println!();
    let code = exit_code_for(outcome.as_str());
    let as_u8 = clamp_exit_code(code);
    Ok(ExitCode::from(as_u8))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Exit-code 表锁定测试 —— `tests/one_shot.rs` 外部也有 e2e 覆盖,
    /// 这里每个分支都单测一遍确保 future rename 不会静默改语义。
    #[test]
    fn exit_code_stop_is_zero() {
        assert_eq!(exit_code_for("stop"), 0);
    }

    #[test]
    fn exit_code_aborted_is_130() {
        assert_eq!(exit_code_for("aborted"), 130);
    }

    #[test]
    fn exit_code_tool_limit_is_2() {
        assert_eq!(exit_code_for("tool_limit"), 2);
    }

    #[test]
    fn exit_code_idle_timeout_is_2() {
        assert_eq!(exit_code_for("idle_timeout"), 2);
    }

    #[test]
    fn exit_code_unknown_falls_through_to_1() {
        assert_eq!(exit_code_for("error"), 1);
        assert_eq!(exit_code_for(""), 1);
        assert_eq!(exit_code_for("something_else"), 1);
    }

    struct EnvVarGuard {
        saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
    }

    impl EnvVarGuard {
        fn capture(keys: &[&'static str]) -> Self {
            let saved = keys.iter().map(|&k| (k, std::env::var_os(k))).collect();
            Self { saved }
        }
    }

    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            for (k, prev) in self.saved.drain(..) {
                match prev {
                    Some(v) => unsafe { std::env::set_var(k, v) },
                    None => unsafe { std::env::remove_var(k) },
                }
            }
        }
    }

    /// `run` 的 build_state 失败分支:不碰网络,直接映射成 ExitCode 1。
    /// HOME 与 USERPROFILE 都未设(Windows 移植 Phase 1a:HOME 缺失会
    /// fallback USERPROFILE)→ build_state 报错 → run() 打印 error 并返回 1。
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn run_maps_state_build_failure_to_exit_1() {
        let _guard = crate::ENV_LOCK.lock();
        let _env = EnvVarGuard::capture(&["HOME", "USERPROFILE"]);
        unsafe { std::env::remove_var("HOME") };
        unsafe { std::env::remove_var("USERPROFILE") };

        let config = Config {
            path: std::path::PathBuf::from("/tmp/nonexistent-config.toml"),
            llm: crate::config::LlmConfig {
                api_key: Some("sk-test".into()),
                ..Default::default()
            },
            run_shell: Default::default(),
        };
        let cli = Cli {
            command: None,
            config: None,
            no_color: true,
            show_reasoning: false,
        };
        let result = run(config, &cli, "hi".into()).await;

        drop(_env);
        drop(_guard);

        let code = result.expect("run must not panic");
        assert_eq!(code, ExitCode::from(1));
    }

    /// 退出码钳制(复审回归锁):0 是 `stop` 的合法退出码,必须原样通过。
    /// 旧的 `code <= 0 { 1 }` 把每次成功运行都变成 exit 1 —— CI
    /// `kaya run "..." || exit $?` 会把成功当失败。
    #[test]
    fn clamp_keeps_stop_zero() {
        assert_eq!(clamp_exit_code(0), 0, "stop → 0 必须保留");
        assert_eq!(clamp_exit_code(1), 1);
        assert_eq!(clamp_exit_code(2), 2);
        assert_eq!(clamp_exit_code(130), 130);
        assert_eq!(clamp_exit_code(-1), 1, "负数(编程错误)钳成 1");
        assert_eq!(clamp_exit_code(-255), 1);
    }
}
