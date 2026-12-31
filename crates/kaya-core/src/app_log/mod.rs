//! Cross-session app diagnostic log.
//!
//! Round-126 (2026-07-18): release `.dmg` users have no way to
//! capture dev-only `console.log` from the WebView. This module
//! writes to `~/.kaya/logs/app-YYYY-MM-DD.jsonl` (one file per day,
//! append-only, owner-only mode 0o600, 7-day rotation).
//!
//! Distinct from `audit/` (per-session LLM event trail). Cursor
//! diagnostics, future boot-race events, and other cross-cutting
//! app-level signals live here.
//!
//! All IO helpers take a `dir: &Path` parameter where applicable so
//! tests can inject tempdirs without touching `HOME`.

pub mod context;
pub mod io;
