//! `kaya-core::pty` — Tauri-free PTY runtime primitives.
//!
//! Module layout (post-Task 4 of the kaya-cli refactor):
//!
//! - `env` — pure helpers: `get_home_dir`, `probe_env`,
//!   `resolve_shell`, `resolve_yh_cwd`. Moved here in Task 2
//!   (Option A expansion) so the LLM `probe_env` tool could call
//!   `kaya_core::pty::env::probe_env` directly; `resolve_shell`
//!   joined the public re-exports in round-7 so consumers like
//!   `src-tauri/src/lib.rs::setup` can call it without a fully
//!   qualified `pty::env::resolve_shell` path.
//! - `dispatcher` — the `run_dispatcher` async loop, a pure function
//!   over `(mpsc::Receiver<Chunk>, Arc<AtomicBool>, FnMut)`. The Tauri
//!   shell closure passes `app.emit("shell:output", …)`; the future
//!   kaya-cli TUI pane can pass a `StdoutSink::write` for the same
//!   shape. Moved here in Task 4.
//! - `session` — `PtySession` (a `portable-pty` wrapper, no Tauri
//!   binding) + `SharedWriter` (the Arc-shared, per-session-lockable
//!   stdin writer handle) + `ensure_alive` liveness guard. Moved here
//!   in Task 4.
//! - `configure` — `configure_pty_command` (mutates a
//!   `portable_pty::CommandBuilder` to inject `TERM` / `LC_ALL` /
//!   `LANG` / `LC_CTYPE` / `YUNHOU_TERMINAL` / `YH_CWD`) +
//!   `configure_pty_no_echo` (round-80: tcsetattr `ECHO | ECHOE |
//!   ECHOK | ECHONL` off on the master fd so post-spawn init writes
//!   from `terminalTabs.ts` don't echo as visible noise). Moved here
//!   in Task 4.
//! - `history` — per-tab cleaned terminal history ring buffer for the LLM terminal_read tool（Task 1, 2026-08-09）
//! - `screen` — alt-screen live grid (vt100-backed) for TUI snapshots
//!   consumed by terminal_read（P0, 2026-08-16）
//! - `writer_store` — tab_id → PTY 写入句柄 + 前台探测 fd,供 terminal_write（P1, 2026-08-16）
//! - `pane_writer` — per-pane 写入域(2026-10-30):所有写向同一 pane 的路径
//!   (用户终端输入 / chat 转发 / 运行时配置 / LLM terminal_write)在此串行
//! - `interaction_watch` — 交互等待 / busy→idle 主动感知状态机（B 工作流, 2026-08-16）
//! - `status_sink` — watcher 事件出口抽象 `AgentStatusSink` + `TuiInteractionPayload`
//!   线缆形状（远程访问 Phase 0 任务 0-D, 2026-09-15）
//!
//! Tauri-flavored wrappers (`PtyState` + 7 Tauri commands) live in
//! `src-tauri/src/pty_tauri.rs` and re-use the public types from
//! this crate.

pub mod agy_status;
pub mod configure;
pub mod dispatcher;
pub mod env;
pub mod history;
pub mod interaction_watch;
pub mod pane_writer;
pub mod parser_credit;
pub mod pending_input;
pub mod replay;
pub mod screen;
pub mod screen_frame;
pub mod scrollback;
pub mod session;
pub mod status_sink;
pub mod writer_store;

pub use configure::{configure_pty_command, configure_pty_no_echo};
pub use dispatcher::{run_dispatcher, run_dispatcher_gated, CreditGate, DispatchEnd, FrameCredit};
pub use env::{
    capture_user_env, capture_user_env_bytes, get_home_dir, is_bash_name, is_powershell_name,
    is_win32_absolute_path, parse_env_bytes, probe_env, resolve_session_shell, resolve_shell,
    resolve_yh_cwd, shell_exec_args,
};
pub use history::{
    get_history_entry, new_terminal_history_store, TerminalHistoryEntry, TerminalHistoryStore,
    HISTORY_CAP_BYTES,
};
pub use pane_writer::{PaneWriteDomain, PaneWriteGuard, WriteError};
pub use screen::{
    ScreenBackground, ScreenGrid, ScreenPanic, ScreenSnapshot, ScreenStyleSpan, StyledRuntimeScreen,
};
pub use screen_frame::{ScreenCursor, ScreenFrame, ScreenRegion, ScreenRegions};
pub use session::{ensure_alive, PtySession, SharedWriter};
pub use status_sink::{AgentStatusSink, FanoutAgentStatusSink, TuiInteractionPayload};
#[cfg(unix)]
pub use writer_store::{dup_master_fd, dup_master_fd_for_shell};
pub use writer_store::{CurrentWriterState, FgDetectFd, TerminalWriterStore, WriterEntry};

/// Round-132 (v1.1.11): crate-level mutex shared by every test that
/// spawns a real shell subprocess through `portable_pty` (PTY-spawn
/// path) or `std::process::Command` (env::probe_env / capture_user_env).
///
/// macOS's `posix_openpt` + `forkpty` + `setsid` + `sigprocmask`
/// critical section is not safe under heavy `cargo test
/// -- --test-threads=N` contention — 8 threads spawning zsh
/// concurrently produces intermittent
///   "spawn zsh: No such file or directory (os error 2)"
/// panics on Apple Silicon runners (round-115/119/wip130 master
/// worktrees all reproduced it). Locking around every
/// `spawn_command` / `Command::new(shell).spawn()` in test code
/// serializes the critical section so each shell lands cleanly.
///
/// Lock-time cost is one `parking_lot::Mutex` acquire ~50ns — far
/// less than the 100+ms PTY-spawn cost it's wrapping. Only test
/// code takes this lock; production paths are unaffected.
#[cfg(test)]
pub(crate) static SHELL_SPAWN_LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());
