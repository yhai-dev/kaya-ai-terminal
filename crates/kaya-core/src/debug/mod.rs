//! Debug-capture I/O — per-session turn-N.json under
//! `~/.kaya/debug/<sessionId>/`.
//!
//! All IO helpers take a `base_dir: &PathBuf` (or `PathBuf`) so
//! callers (the Tauri command wrappers in
//! `src-tauri/src/debug_tauri.rs`, the kaya-cli binary, tests)
//! inject the directory they want to read from. This keeps the
//! core crate **Tauri-free** — `tauri::State` is never touched
//! here.
//!
//! Originally lived in `src-tauri/src/debug.rs` — moved here in
//! Task 3 of the kaya-cli refactor so the CLI can re-use the
//! same debug-capture format without depending on Tauri.

pub mod io;
