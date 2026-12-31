//! Ctrl+C / SIGTERM handler.
//!
//! First Ctrl+C signals the in-flight turn to abort (via
//! `watch::Sender<bool>`). Second Ctrl+C exits the REPL — the
//! REPL loop in `repl.rs` handles the second-press semantics
//! (it sees the second `ReadlineError::Interrupted` and breaks).
//! SIGTERM and SIGHUP signal the abort and then exit the process
//! directly (no graceful async shutdown — these are daemon-style
//! external kills, not user-initiated). Exit codes follow the
//! Unix convention `128 + signal_number` so a CI script checking
//! `$?` after `kill -TERM <pid>` reads SIGTERM as 143, not 130
//! (which is the SIGINT code, see review task #20).
//!
//! SIGTERM/SIGHUP 监听是 unix-only(Windows 移植 Phase 0, 2026-08-24):
//! Windows 无 POSIX 信号,非 unix 只保留 Ctrl-C 路径(两平台共有)。

#[cfg(unix)]
use anyhow::Context;
use tokio::sync::watch;

pub struct CtrlCHandler {
    _task: tokio::task::JoinHandle<()>,
}

impl CtrlCHandler {
    pub fn install(abort_tx: watch::Sender<bool>) -> anyhow::Result<Self> {
        #[cfg(unix)]
        let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .context("install SIGTERM handler")?;
        #[cfg(unix)]
        let mut sighup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())
            .context("install SIGHUP handler")?;

        let task = tokio::spawn(async move {
            #[cfg(unix)]
            tokio::select! {
                r = tokio::signal::ctrl_c() => {
                    if r.is_ok() {
                        let _ = abort_tx.send(true);
                    }
                }
                _ = sigterm.recv() => {
                    let _ = abort_tx.send(true);
                    // 128 + SIGTERM(15) = 143
                    std::process::exit(143);
                }
                _ = sighup.recv() => {
                    let _ = abort_tx.send(true);
                    // 128 + SIGHUP(1) = 129
                    std::process::exit(129);
                }
            }
            // 非 unix:无 SIGTERM/SIGHUP,Ctrl-C 是唯一中止信号。
            #[cfg(not(unix))]
            {
                if tokio::signal::ctrl_c().await.is_ok() {
                    let _ = abort_tx.send(true);
                }
            }
        });
        Ok(Self { _task: task })
    }
}
