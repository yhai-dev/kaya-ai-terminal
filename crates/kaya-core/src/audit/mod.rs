//! Audit trail I/O — per-session JSONL events under
//! `~/.kaya/audit/<sessionId>/events-*.jsonl`.
//!
//! All IO helpers take a `base_dir: PathBuf` so callers (the Tauri
//! command wrappers in `src-tauri/src/audit_tauri.rs`, the kaya-cli
//! binary, tests) inject the directory they want to read from. This
//! keeps the core crate **Tauri-free** — `tauri::State` is never
//! touched here.
//!
//! Originally lived in `src-tauri/src/audit.rs` — moved here in
//! Task 3 of the kaya-cli refactor so the CLI can re-use the same
//! audit trail format without depending on Tauri.

pub mod io;
