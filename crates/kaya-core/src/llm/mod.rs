// crates/kaya-core/src/llm/mod.rs
//
// Top-level LLM backend module.
//
// Module layout:
//   types.rs   — shared domain types (Message, ToolCall, StreamEvent, etc.)
//   client.rs  — LLMClient trait + ChatRequest + LlmError
//   tool_registry.rs — Tool trait + ToolRegistry
//   policy.rs  — capability allowlist / blacklist
//   safety.rs  — dangerous / REPL / operation regex patterns
//   scrub.rs   — secret / PII redaction
//   tools/     — tool implementations (run_shell, probe_env, list_dir)
//   conversation.rs — ConversationStore
//   openai_compatible.rs — OpenAiCompatibleProvider (DeepSeek / OpenAI /
//                          OpenRouter / Ollama / 自定义 共用实现)
//   events.rs  — Tauri event emitter with 50ms batching
//   state.rs  — LLMState (Tauri managed state)
//   agent.rs — transport-agnostic agent loop (run_chat_loop + helpers
//              + abort-flag / debug-capture RAII guards). Originally in
//              src-tauri/src/llm_commands.rs; moved here in Task 5 so
//              the future kaya-cli can drive the same loop.
//   agent_events.rs — LlmEventSink trait + RecordingSink test double.
//   think_strip.rs — content 通道内联 <think>…</think> 的流式剥除
//              状态机(2026-09-05;agent.rs TextDelta 入口单点接入,
//              conversation.rs 加载时用 strip_think_blocks 清洗存量)。
//
// `#![allow(dead_code)]` is intentional: the public API surface (LlmError
// variants, SafetyOptions fields, ToolRegistry::names, etc.) is shaped
// for upcoming features (Anthropic native SDK, optional CWD-escape check,
// tool listing in Settings UI). Removing the items now would force a
// re-introduction later. Cargo's dead-code lint is over-eager for a
// public trait / enum / registry where downstream consumers may grow.
// If you add a new consumer that DOES use one of these, drop the
// allow for that item specifically rather than blanket-allowing.
//
// (2026-06-17 audit: the blanket-allow was masking real dead code
// post the DeepSeek → OpenAI-compatible refactor. Removed during
// the audit — see PR description. Specific `#[allow(dead_code)]`
// items are enumerated inline below where they're truly deferred.)

pub mod agent;
pub mod agent_binding;
pub mod agent_events;
#[cfg(test)]
pub mod agent_loop_tests;
pub mod agent_situation;
pub mod client;
pub mod compact;
pub mod config_edit_grants;
pub mod config_optimize;
pub mod control_grants;
pub mod conversation;
pub mod decide;
pub mod driving_roster;
pub mod dsml;
pub mod events;
pub mod fanout_sink;
pub mod locale;
pub mod methodology;
pub mod openai_compatible;
pub mod policy;
pub mod policy_prompt;
pub mod provider;
pub mod reply_language;
pub mod safety;
pub mod scrub;
pub mod search_config;
pub mod self_report;
pub mod state;
pub mod system_prompt;
pub mod system_prompt_en;
pub mod tavily_rate_limit;
pub mod think_strip;
pub mod tool_registry;
pub mod tools;
pub mod turn_control;
pub mod types;
pub mod user_input_guard;
pub mod yunhou_chat;
pub mod yunhou_models;

pub use tool_registry::ToolRegistry;

pub mod turn_lifecycle;
