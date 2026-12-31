//! `PtySession` — a Tauri-free wrapper around a single `portable-pty`
//! session.
//!
//! The session owns the master side (kept for `resize_shell`), a
//! writer side (used by `write_to_shell`), and a shared
//! `Arc<AtomicBool>` liveness flag (flipped false by the dispatcher on
//! EOF; consulted by `write_to_shell` / `resize_shell` to reject
//! calls after the session is dead).
//!
//! The session does NOT know about Tauri. The Tauri-side state
//! container in `src-tauri/src/pty_tauri.rs::PtyState` stores a
//! `Vec<PtySession>` keyed implicitly by `PtySession::id`, and the
//! Tauri command handlers (`write_to_shell`, `resize_shell`) call
//! into the `Writer` / `MasterPty` accessors.
//!
//! Originally lived in `src-tauri/src/pty.rs` (and was a
//! `struct PtySession` with `id` / `master` / `writer` / `alive`
//! fields). Made `pub` in this crate because the future kaya-cli
//! TUI pane will want to instantiate one too — the data shape is
//! identical.

use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// Shared, lockable handle to the PTY stdin writer.
///
/// The `Arc` lets `write_to_shell` clone the handle out from under the
/// global sessions lock and then drop that lock BEFORE the blocking
/// `write_all` syscall — a child that stops reading stdin (Ctrl-S /
/// XOFF, stopped foreground job) would otherwise hold the global lock
/// for the duration of the block, stalling every other tab's
/// write/resize/close. The per-session `parking_lot::Mutex` keeps
/// concurrent writes to the SAME session from interleaving mid-write.
pub type SharedWriter = Arc<parking_lot::Mutex<Box<dyn Write + Send>>>;

/// A live PTY session: master side kept for `resize_shell`, writer
/// side used by `write_to_shell`, and a shared liveness flag flipped
/// false by the dispatcher on EOF.
///
/// `MasterPty + Send` is the trait object `portable_pty::native_pty_system()`
/// returns; `Write + Send` is the boxed writer from
/// `master.take_writer()` (shared via [`SharedWriter`] — see its doc).
/// Both trait objects are owned and dropped alongside the session.
pub struct PtySession {
    pub id: String,
    pub master: Box<dyn portable_pty::MasterPty + Send>,
    pub writer: SharedWriter,
    /// 会话是否还活着 —— dispatcher EOF 时翻 false,前端 write_to_shell / resize_shell 先查这个
    pub alive: Arc<AtomicBool>,
}

/// Liveness guard used by `write_to_shell` / `resize_shell` before
/// they touch the master / writer. Returns `Err("session_disconnected")`
/// when the dispatcher has already flipped `alive` to false; the
/// Tauri command surfaces this verbatim and the frontend's
/// `isSessionDisconnectedError` matches on the exact string.
///
/// Takes `&Arc<AtomicBool>` (not `&PtySession`) so the helper doesn't
/// depend on `PtySession` being fully constructed — keeps the unit
/// tests below trivial.
pub fn ensure_alive(alive: &Arc<AtomicBool>) -> Result<(), String> {
    if alive.load(Ordering::SeqCst) {
        Ok(())
    } else {
        Err("session_disconnected".to_string())
    }
}

// ─── Tests ────────────────────────────────────────────────────────────────
//
// Originally in `src-tauri/src/pty.rs::tests::ensure_alive_*` alongside
// the rest of the pty.rs test suite. Moved here with the function it
// covers in Task 4 of the kaya-cli refactor.

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ensure_alive_ok_when_alive() {
        let alive = Arc::new(AtomicBool::new(true));
        assert!(ensure_alive(&alive).is_ok());
    }

    #[test]
    fn ensure_alive_errors_when_dead() {
        let alive = Arc::new(AtomicBool::new(false));
        let r = ensure_alive(&alive);
        assert_eq!(r.unwrap_err(), "session_disconnected");
    }
}
