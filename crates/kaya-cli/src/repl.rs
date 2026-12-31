use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context;
use kaya_core::llm::agent_events::LlmEventSink;
use rustyline::error::ReadlineError;
use rustyline::DefaultEditor;
use tokio::sync::watch;

use crate::chat_driver::{run_one_turn, CapturingSink};
use crate::commands::config_cmd;
use crate::commands::init::mask_secret;
use crate::config::{Config, FileConfig};
use crate::llm_setup;
use crate::render::StdoutSink;
use crate::shutdown::CtrlCHandler;
use crate::Cli;

#[derive(Debug, PartialEq)]
pub enum SlashCommand {
    Help,
    New,
    Quit,
    ConfigShow,
    ConfigGet(String),
    History,
}

pub fn parse_slash_command(line: &str) -> Option<SlashCommand> {
    let line = line.trim();
    let mut parts = line.splitn(2, char::is_whitespace);
    let head = parts.next()?;
    if !head.starts_with('/') {
        return None;
    }
    let tail = parts.next().unwrap_or("").trim();
    match (head, tail) {
        ("/quit", _) | ("/exit", _) => Some(SlashCommand::Quit),
        ("/help", _) | ("/?", _) => Some(SlashCommand::Help),
        ("/new", _) => Some(SlashCommand::New),
        ("/history", _) => Some(SlashCommand::History),
        ("/config", "show") => Some(SlashCommand::ConfigShow),
        ("/config", t) if t.starts_with("get ") => {
            Some(SlashCommand::ConfigGet(t[4..].trim().to_string()))
        }
        _ => None,
    }
}

/// Handle readline ^C with two-press semantics.
///
/// Shares the same `watch` abort channel as `CtrlCHandler`:
/// - First ^C (flag not yet set) → set the flag, return `false` (keep
///   reading).
/// - Second ^C (flag already set) → return `true` (exit the REPL).
///
/// Extracted from the readline loop (2026-08-20) so the two-press
/// logic is unit-testable without an interactive editor.
fn handle_interrupt(abort_tx: &watch::Sender<bool>) -> bool {
    let already_signalled = *abort_tx.borrow();
    let _ = abort_tx.send(true);
    if already_signalled {
        eprintln!("^C — exiting REPL");
        true
    } else {
        eprintln!("^C — turn aborted (Ctrl+C again to exit)");
        false
    }
}

/// Reset the abort flag to `false` after a turn ends (normally, via
/// ^C abort, or via error).
///
/// review 修复(I3):turn 结束后不复位的话,abort_tx 会一直保持 `true`
/// 直到下一条输入——用户 abort 后紧接的 ^C 会被 `handle_interrupt`
/// 误判成"第二次 ^C"直接退出 REPL。turn 一结束就复位,让下一次 ^C
/// 重新从"第一次"开始计。
fn reset_abort_flag(abort_tx: &watch::Sender<bool>) {
    let _ = abort_tx.send(false);
}

pub async fn run(config: Config, cli: &Cli) -> anyhow::Result<()> {
    let mut rl = DefaultEditor::new().context("create rustyline editor")?;
    let history_path = history_path()?;
    if history_path.exists() {
        let _ = rl.load_history(&history_path);
    }

    // Build the LLMState once before the loop. Mirrors the desktop
    // app's `app.manage(LLMState)` call in `lib.rs::setup`. The state
    // is shared (Arc) so the chat-driver task + the Ctrl+C handler +
    // any future per-turn helpers can all reference it cheaply.
    //
    // Round-9 fix: this used to call `Handle::current().block_on(...)`
    // from inside `repl::run` — but `repl::run` is invoked from the
    // async `main::run()` which itself runs on the multi-thread runtime
    // (`rt.block_on(run())`), so `Handle::block_on` panicked with
    // "Cannot start a runtime from within a runtime" on the very
    // first turn of the default REPL flow. Now `repl::run` is async
    // and `build_state` is awaited directly.
    let state = build_state_or_bail(&config).await?;

    // The capturing sink records the final `ChatFinished.finish_reason`
    // for the in-flight turn so we can render an exit banner on
    // abort / error / tool_limit — but `chat_finished` for `stop` is
    // silent in `StdoutSink`, and the REPL doesn't exit on turn end,
    // so we don't actually use the captured reason here. Kept for
    // symmetry with `commands::run::run`.
    let inner: Arc<dyn LlmEventSink> = Arc::new(StdoutSink::new(
        std::io::stdout(),
        cli.no_color || std::env::var_os("NO_COLOR").is_some(),
        cli.show_reasoning,
    ));
    let capture = Arc::new(CapturingSink::new(inner));

    // Abort channel: shared between the signal handler, the REPL's
    // `^C` branch, and the chat loop. CRITICAL: the SAME
    // `Arc<watch::Sender<bool>>` is given to `CtrlCHandler` and to
    // `run_one_turn` — otherwise an in-flight `^C` has no effect on
    // the chat loop (the previous design created two unrelated
    // channels).
    let (tx, _rx) = watch::channel(false);
    let abort_tx: Arc<watch::Sender<bool>> = Arc::new(tx);
    let _ctrl_c = CtrlCHandler::install((*abort_tx).clone())?;

    // `current_conv` is the conversation id we keep across turns.
    // Empty string → first turn allocates a fresh id (inside
    // `run_one_turn`). `/new` clears it.
    let mut current_conv = String::new();
    loop {
        let prompt = match rl.readline("> ") {
            Ok(line) => line,
            Err(ReadlineError::Interrupted) => {
                // Two-press semantics:
                //   - First Ctrl+C: signal abort to the chat loop (if a
                //     turn is in flight) OR — when no turn is in flight —
                //     just print the hint and keep reading.
                //   - Second Ctrl+C (when nothing was in flight): exit
                //     the REPL.
                // The previous implementation always sent `true` and
                // always printed the hint, so pressing Ctrl+C twice when
                // idle printed the hint twice and never exited — the user
                // had to fall back to Ctrl+D (EOF). The spec at
                // docs/superpowers/specs/2026-06-21-kaya-cli-design.md
                // §"Second Ctrl+C: quit." is explicit about this.
                if handle_interrupt(&abort_tx) {
                    break;
                }
                continue;
            }
            Err(ReadlineError::Eof) => break,
            Err(e) => return Err(e.into()),
        };

        match parse_slash_command(&prompt) {
            Some(cmd) => {
                // 2026-08-16: slash 分发抽成纯函数便于单测(不依赖
                // 编辑器/stdin/网络)。返回 true = 退出 REPL。
                if handle_slash_command(cmd, &config, &mut rl, &mut current_conv)? {
                    break;
                }
                continue;
            }
            None => {}
        }

        if prompt.trim().is_empty() {
            continue;
        }
        // Scrub + truncate BEFORE persisting to history. Round-17
        // fix: previously the raw `prompt` was written to
        // `~/.kaya/history` here, leaving an unscrubbed
        // secret recoverable with `cat`. Now we scrub first, write
        // the scrubbed text to history, and pass the scrubbed
        // text down to the driver. The original `prompt` is
        // dropped from REPL scope after this block.
        // v3.0.7:guard 已换全量 registry Strict 档
        // (input_guard.rs 薄壳委托 apply_user_input_guard),ghp_ /
        // AWS key / 未闭合 PEM 等形态落 history 前即脱敏。
        let guarded = crate::input_guard::guard(&prompt);
        let prompt = guarded.text.clone();
        let _ = rl.add_history_entry(&prompt);
        if guarded.truncated {
            eprintln!(
                "[kaya] input truncated to {} bytes (原 {} bytes)",
                crate::input_guard::USER_INPUT_MAX_BYTES,
                guarded.original_bytes,
            );
        }
        if !guarded.redactions.is_empty() {
            eprintln!(
                "[kaya] scrubbed {} secret span(s) from input",
                guarded.redaction_count(),
            );
        }

        // Reset abort flag for the new turn. 这是兜底 —— 正常路径里
        // turn 结束时(见下方 `run_one_turn` 后的 `reset_abort_flag`)
        // 已经复位;这里再 send 一次 false 保证任何遗留路径都不会带着
        // 旧 flag 进入新 turn(与 review I3 的复位逻辑同一条通道)。
        reset_abort_flag(&abort_tx);

        // Drive the LLM call inside the existing multi-thread
        // runtime. `repl::run` is now async (round-9 fix) so we can
        // `await` directly instead of `Handle::current().block_on(...)`
        // (which panicked when called from inside a runtime context).
        let st = state.clone();
        let cfg = config.clone();
        let cap = capture.clone();
        let conv = current_conv.clone();
        let abort = abort_tx.clone();
        let turn_result = run_one_turn(st, &cfg, &conv, &guarded.text, cap, abort).await;

        // review 修复(I3):turn 结束(正常 / ^C abort / 报错)立即复位
        // abort 标志 —— 否则 abort 后 abort_tx 保持 true,用户紧接的
        // ^C 会被 `handle_interrupt` 误判成"第二次 ^C"直接退出 REPL。
        reset_abort_flag(&abort_tx);

        match turn_result {
            Ok(result) => {
                // Pin the conversation id so subsequent turns
                // continue the same conversation. The driver
                // allocates a fresh id when we pass an empty
                // string; thereafter we reuse it for the lifetime
                // of this REPL session (until the user runs
                // `/new`).
                current_conv = result.conv_id;
            }
            Err(e) => {
                eprintln!("[kaya] turn failed: {e}");
            }
        }
        // Trailing newline so the next shell prompt lands cleanly.
        println!();
    }

    let _ = rl.save_history(&history_path);
    Ok(())
}

/// Handle a parsed slash command inside the REPL loop.
///
/// Split out of the loop (2026-08-16) so the dispatch logic is
/// unit-testable without an interactive editor / stdin / network:
/// `run()` drives readline + the LLM turn, this fn handles the
/// non-network commands. Returns `Ok(true)` when the REPL should
/// exit (Quit), `Ok(false)` otherwise.
fn handle_slash_command(
    cmd: SlashCommand,
    config: &Config,
    rl: &mut DefaultEditor,
    current_conv: &mut String,
) -> anyhow::Result<bool> {
    match cmd {
        SlashCommand::Quit => Ok(true),
        SlashCommand::Help => {
            print_help();
            Ok(false)
        }
        SlashCommand::New => {
            current_conv.clear();
            println!("新对话已开始");
            Ok(false)
        }
        SlashCommand::ConfigShow => {
            // review 修复(2026-08-20):与 `kaya config show` 一致,
            // api_key 掩码输出(明文 key 落终端 scrollback 与
            // Privacy-First 冲突)。
            let mut file = FileConfig {
                llm: config.llm.clone(),
                run_shell: config.run_shell.clone(),
            };
            file.llm.api_key = file.llm.api_key.as_deref().map(mask_secret);
            print!("{}", toml::to_string(&file)?);
            Ok(false)
        }
        SlashCommand::ConfigGet(key) => {
            if let Some(v) = config_cmd::lookup(config, &key) {
                // 与 `kaya config get llm.api_key` 一致掩码
                let v = if key == "llm.api_key" {
                    mask_secret(&v)
                } else {
                    v
                };
                println!("{}", v);
            } else {
                eprintln!("unknown key: {}", key);
            }
            Ok(false)
        }
        SlashCommand::History => {
            for entry in rl.history() {
                println!("{}", entry);
            }
            Ok(false)
        }
    }
}

/// Build the LLMState once, surfacing a clear stderr message on
/// failure (most commonly: missing `llm.api_key`). Bails with an
/// error so the REPL exits cleanly — the user can set the key with
/// `kaya config set llm.api_key …` and restart.
async fn build_state_or_bail(
    config: &Config,
) -> anyhow::Result<Arc<kaya_core::llm::state::LLMState>> {
    match llm_setup::build_state(config).await {
        Ok(state) => Ok(state),
        Err(e) => {
            eprintln!("[kaya] failed to initialize LLM: {e}");
            Err(e)
        }
    }
}

/// Resolve the rustyline history file path.
///
/// Unified with everything else under `$HOME/.kaya/` (see
/// `crates/kaya-cli/src/config.rs::default_config_path` for the
/// rationale — one tree for config / data / audit / debug / history
/// on both Linux and macOS, no XDG/macOS-conventional split). The
/// file lives at `~/.kaya/history`; the parent dir is
/// created on demand so a fresh install gets a usable history file
/// from the first session without any setup.
fn history_path() -> anyhow::Result<PathBuf> {
    // home 走单点 `kaya_core::pty::env::get_home_dir`(Windows 移植
    // Phase 1a:$HOME → %USERPROFILE%);两者都未设才报错。
    let home = kaya_core::pty::env::get_home_dir().ok_or_else(|| {
        anyhow::anyhow!("HOME is not set (nor %USERPROFILE%); cannot resolve ~/.kaya/history")
    })?;
    let dir = home.join(".kaya");
    std::fs::create_dir_all(&dir)?;
    Ok(dir.join("history"))
}

fn print_help() {
    println!("kaya REPL commands:");
    println!("  /help, /?       show this help");
    println!("  /new            start a new conversation");
    println!("  /history        show line history");
    println!("  /config show    show the effective config");
    println!("  /config get <k> print a single config value");
    println!("  /quit, /exit    leave the REPL");
    println!();
    println!("Anything else is sent to the LLM agent.");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{LlmConfig, RunShellConfig};

    fn temp_config() -> (tempfile::TempDir, Config) {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = Config {
            path: tmp.path().join("config.toml"),
            llm: LlmConfig::default(),
            run_shell: RunShellConfig::default(),
        };
        (tmp, cfg)
    }

    // ─── handle_slash_command (2026-08-16) ──────────────────────────────────
    // Slash 分发不依赖编辑器/stdin/网络,可直接单测。DefaultEditor 的
    // 历史操作在非 TTY 下可用。

    #[test]
    fn slash_quit_asks_to_exit() {
        let (_tmp, config) = temp_config();
        let mut rl = DefaultEditor::new().expect("editor");
        let mut conv = "abc".to_string();
        assert!(handle_slash_command(SlashCommand::Quit, &config, &mut rl, &mut conv).unwrap());
        // Quit 不动 conversation id
        assert_eq!(conv, "abc");
    }

    #[test]
    fn slash_new_clears_conversation() {
        let (_tmp, config) = temp_config();
        let mut rl = DefaultEditor::new().expect("editor");
        let mut conv = "conv-123".to_string();
        let exit = handle_slash_command(SlashCommand::New, &config, &mut rl, &mut conv).unwrap();
        assert!(!exit);
        assert!(conv.is_empty(), "`/new` 必须清空 conversation id");
    }

    #[test]
    fn slash_config_get_known_and_unknown() {
        let (_tmp, mut config) = temp_config();
        config.llm.model = Some("deepseek-v4-flash".into());
        let mut rl = DefaultEditor::new().expect("editor");
        let mut conv = String::new();
        let exit = handle_slash_command(
            SlashCommand::ConfigGet("llm.model".into()),
            &config,
            &mut rl,
            &mut conv,
        )
        .unwrap();
        assert!(!exit);
        let exit = handle_slash_command(
            SlashCommand::ConfigGet("llm.not_a_key".into()),
            &config,
            &mut rl,
            &mut conv,
        )
        .unwrap();
        assert!(!exit);
    }

    #[test]
    fn slash_help_show_and_history_do_not_exit() {
        let (_tmp, config) = temp_config();
        let mut rl = DefaultEditor::new().expect("editor");
        let mut conv = String::new();
        for cmd in [
            SlashCommand::Help,
            SlashCommand::ConfigShow,
            SlashCommand::History,
        ] {
            let exit = handle_slash_command(cmd, &config, &mut rl, &mut conv).unwrap();
            assert!(!exit, "non-quit commands must not exit the REPL");
        }
    }

    /// Serialize HOME-mutating history_path tests. Uses the crate-level
    /// `kaya_cli::ENV_LOCK` (shared with every other HOME/NO_COLOR-swapping
    /// test module — the bin compiles this file twice, so a per-module
    /// lock can't coordinate the other copy).
    ///
    /// Locks `history_path()` to `$HOME/.kaya/history` so a
    /// future "let's go back to XDG/macOS cache dir" PR fails loudly
    /// instead of silently splitting the user's data across two trees
    /// again. Mirrors the regression test in
    /// `tests/config.rs::default_load_resolves_to_home_kaya_config`.
    #[test]
    fn history_path_lives_under_home_kaya() {
        let _guard = crate::ENV_LOCK.lock();
        let prev_home = std::env::var_os("HOME");
        let tmp = tempfile::tempdir().unwrap();
        unsafe { std::env::set_var("HOME", tmp.path()) };

        let result = history_path();

        match prev_home.clone() {
            Some(v) => unsafe { std::env::set_var("HOME", v) },
            None => unsafe { std::env::remove_var("HOME") },
        }
        drop(_guard);

        let resolved = result.expect("history_path must succeed when HOME is set");
        let expected_suffix = std::path::Path::new(".kaya").join("history");

        assert!(
            resolved.ends_with(&expected_suffix),
            "history must live at $HOME/.kaya/history (got {})",
            resolved.display()
        );
        // Stronger: filename must be exactly `history` (no `.txt` /
        // platform suffix), parent dir name must be exactly
        // `.kaya`.
        assert_eq!(
            resolved.file_name(),
            Some(std::ffi::OsStr::new("history")),
            "history file must be named exactly `history` (got {})",
            resolved.display()
        );
        assert_eq!(
            resolved.parent().and_then(|p| p.file_name()),
            Some(std::ffi::OsStr::new(".kaya")),
            "history's parent dir must be `.kaya` (got {})",
            resolved.display()
        );
    }

    #[test]
    fn history_path_errors_clearly_when_home_unset() {
        // Windows 移植 Phase 1a:HOME 缺失会 fallback %USERPROFILE%,
        // 两个都 unset 才是报错路径。
        let _guard = crate::ENV_LOCK.lock();
        let prev_home = std::env::var_os("HOME");
        let prev_userprofile = std::env::var_os("USERPROFILE");
        unsafe { std::env::remove_var("HOME") };
        unsafe { std::env::remove_var("USERPROFILE") };

        let result = history_path();

        match prev_home.clone() {
            Some(v) => unsafe { std::env::set_var("HOME", v) },
            None => unsafe { std::env::remove_var("HOME") },
        }
        if let Some(v) = prev_userprofile {
            unsafe { std::env::set_var("USERPROFILE", v) };
        }
        drop(_guard);

        let err = result.expect_err("history_path must fail when HOME is unset");
        let msg = format!("{err}");
        assert!(
            msg.contains("HOME"),
            "error message should explain the HOME requirement (got: {msg})"
        );
    }

    // ─── parse_slash_command 分支补缺 ────────────────────────────────────

    #[test]
    fn parse_slash_quit_and_exit() {
        assert_eq!(parse_slash_command("/quit"), Some(SlashCommand::Quit));
        assert_eq!(parse_slash_command("/exit"), Some(SlashCommand::Quit));
        assert_eq!(parse_slash_command("  /quit  "), Some(SlashCommand::Quit));
    }

    #[test]
    fn parse_slash_help_and_question_mark() {
        assert_eq!(parse_slash_command("/help"), Some(SlashCommand::Help));
        assert_eq!(parse_slash_command("/?"), Some(SlashCommand::Help));
    }

    #[test]
    fn parse_slash_new() {
        assert_eq!(parse_slash_command("/new"), Some(SlashCommand::New));
    }

    #[test]
    fn parse_slash_history() {
        assert_eq!(parse_slash_command("/history"), Some(SlashCommand::History));
    }

    #[test]
    fn parse_slash_config_show() {
        assert_eq!(
            parse_slash_command("/config show"),
            Some(SlashCommand::ConfigShow)
        );
    }

    #[test]
    fn parse_slash_config_get() {
        assert_eq!(
            parse_slash_command("/config get llm.api_key"),
            Some(SlashCommand::ConfigGet("llm.api_key".to_string()))
        );
    }

    #[test]
    fn parse_slash_config_get_with_extra_spaces() {
        assert_eq!(
            parse_slash_command("/config    get   llm.model  "),
            Some(SlashCommand::ConfigGet("llm.model".to_string()))
        );
    }

    #[test]
    fn parse_non_slash_returns_none() {
        assert_eq!(parse_slash_command("hello world"), None);
        assert_eq!(parse_slash_command(""), None);
        assert_eq!(parse_slash_command("/unknown"), None);
        assert_eq!(parse_slash_command("/config"), None);
        assert_eq!(parse_slash_command("/config invalid"), None);
    }

    // ─── handle_interrupt / reset_abort_flag (review I3) ──────────────

    /// 第一次 ^C:置位 abort 并继续读;第二次(flag 未复位):退出 REPL。
    #[test]
    fn interrupt_two_press_semantics() {
        let (tx, rx) = watch::channel(false);
        assert!(
            !handle_interrupt(&tx),
            "first ^C must keep the REPL reading"
        );
        assert!(*rx.borrow(), "first ^C must signal abort");
        assert!(
            handle_interrupt(&tx),
            "second ^C while the flag is still set must exit the REPL"
        );
    }

    /// review 回归(I3):turn 被 ^C abort 后,abort flag 必须立即复位 —
    /// 否则用户 abort 后紧接的 ^C 会被误判成"第二次 ^C"直接退出 REPL。
    #[test]
    fn interrupt_after_reset_is_treated_as_first_press_again() {
        let (tx, rx) = watch::channel(false);
        // turn 被 abort(flag = true)...
        handle_interrupt(&tx);
        assert!(*rx.borrow());
        // ...turn 结束,复位
        reset_abort_flag(&tx);
        assert!(!*rx.borrow(), "reset must clear the abort flag");
        // 紧接的 ^C 应重新按"第一次"处理,不能退出 REPL
        assert!(
            !handle_interrupt(&tx),
            "after turn-end reset, next ^C must not exit the REPL"
        );
    }
}
