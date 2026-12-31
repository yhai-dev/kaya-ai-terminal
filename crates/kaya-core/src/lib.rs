//! kaya-core — Tauri-free LLM, PTY, audit, debug, and app-log primitives.
//!
//! See `docs/superpowers/specs/2026-06-21-kaya-cli-design.md` for the
//! architecture overview. This crate has **zero** Tauri dependency.

pub mod agents;
pub mod app_log;
pub mod attachments;
pub mod audit;
pub mod catalog;
pub mod channels;
pub mod chat_runtime;
#[cfg(any(test, feature = "qualification"))]
pub mod codex_qualification;
pub mod coordination;
pub mod data_root;
pub mod debug;
#[cfg(any(test, feature = "isolated-test"))]
pub mod g2_safety_audit;
pub mod gateway;
pub mod git_project;
pub mod history;
pub mod llm;
pub mod memory;
pub mod net;
pub mod oauth;
pub mod osc7;
pub mod process;
pub mod product_doc;
pub mod pty;
pub mod remote;
pub mod repo_digest;
pub mod supervision;
pub mod usage_probe;
pub mod usage_stats;
pub mod usage_upload;
