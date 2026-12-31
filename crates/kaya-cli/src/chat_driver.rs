//! Per-turn chat driver — builds the LLM client, emits user_message,
//! appends to the conversation store, runs `run_chat_loop`, and
//! captures the final `ChatFinished` finish_reason via a sink wrapper.
//!
//! Both `commands::run::run` (one-shot) and `repl::run` (multi-turn
//! REPL) call this. The driver:
//!
//! 1. Resolves per-turn provider config (model / base_url / api_key /
//!    thinking toggle) from `Config` and constructs an
//!    `OpenAiCompatibleProvider` (the LLMClient implementation).
//! 2. Creates a fresh user message and appends it to the conversation
//!    store so `llm_get_history` / next-turn requests see it.
//! 3. Allocates the per-turn state: emitter, batch-loop handle,
//!    abort flag, tools registry snapshot.
//! 4. Builds a `ChatRequest` and calls `run_chat_loop`.
//! 5. Records the final `finish_reason` from the `ChatFinished` event
//!    (the chat loop emits it as the LAST event but does not return
//!    it; the sink is the only way to observe it).
//!
//! The driver is async — both callers run inside an existing tokio
//! runtime (`commands::run` spins one up in `run()`, `repl::run` is
//! driven by `Handle::current()` from `main.rs`).

use std::sync::{Arc, Mutex as StdMutex};

use tokio::sync::watch;
use uuid::Uuid;

use kaya_core::llm::agent::{run_chat_loop, SharedMemoryTurn};
use kaya_core::llm::agent_events::LlmEventSink;
use kaya_core::llm::client::{ChatRequest, LLMClient};
use kaya_core::llm::events::{emit_through, spawn_batch_loop, LlmEvent, LlmEventEmitter};
use kaya_core::llm::openai_compatible::{
    default_base_url_for, is_local_base_url, OpenAiCompatibleProvider,
};
use kaya_core::llm::state::LLMState;
use kaya_core::llm::types::{Message, Role};

use crate::config::Config;

/// Outcome of one chat turn. Mirrors the `ChatFinished.finish_reason`
/// string the agent loop emits, but as a typed enum so the CLI exit
/// code mapping is exhaustive (and `exit_code_for` is testable without
/// a live LLM).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnOutcome {
    /// Normal completion — the LLM produced a final answer and stopped.
    Stop,
    /// The user pressed Ctrl+C / SIGTERM mid-turn.
    Aborted,
    /// Round-117 Task 6: tool_limit is now EXCEPTIONAL final-synthesis
    /// failure, not normal budget exhaustion. The Rust agent loop reserves
    /// the 12th base request for a no-tools final synthesis (and caps
    /// accepted tool calls at 12 per turn), so under normal flow the loop
    /// exits with `Stop` after the model emits its final answer. `tool_limit`
    /// is now only emitted when the bounded empty/tool-only final retry
    /// is exhausted and the model still can't synthesize a final answer.
    /// The wire string stays `"tool_limit"` for backward compatibility.
    ToolLimit,
    /// The LLM stream stalled for 30s with no events.
    /// Wire string: `"idle_timeout"` (round-73 handshake_timeout is a
    /// separate variant). User-recoverable — usually transient.
    IdleTimeout,
    /// Round-73 handshake timeout: the initial `stream_chat(...)` call
    /// stalled past 30s before any SSE chunk arrived (DNS / TCP / TLS /
    /// request body upload). Distinct from `IdleTimeout` which fires
    /// mid-stream. Wire string: `"handshake_timeout"`.
    HandshakeTimeout,
    /// Provider returned an error mid-stream. Wire string: `"error"`.
    /// Captured message is the provider's error text.
    Error(String),
}

impl TurnOutcome {
    /// Wire-format string (`ChatFinished.finish_reason`).
    /// Used by `commands::run` to map to a Unix exit code via the
    /// string-based `exit_code_for` (the function the integration
    /// tests lock).
    #[allow(dead_code)] // Only `commands::run` reads it; `repl.rs` reads `TurnResult` directly
    pub fn as_str(&self) -> &'static str {
        match self {
            TurnOutcome::Stop => "stop",
            TurnOutcome::Aborted => "aborted",
            TurnOutcome::ToolLimit => "tool_limit",
            TurnOutcome::IdleTimeout => "idle_timeout",
            TurnOutcome::HandshakeTimeout => "handshake_timeout",
            TurnOutcome::Error(_) => "error",
        }
    }

    fn from_finish_reason(reason: &str, error: Option<&str>) -> Self {
        match reason {
            "stop" => TurnOutcome::Stop,
            "aborted" => TurnOutcome::Aborted,
            "tool_limit" => TurnOutcome::ToolLimit,
            "idle_timeout" => TurnOutcome::IdleTimeout,
            "handshake_timeout" => TurnOutcome::HandshakeTimeout,
            _ => TurnOutcome::Error(error.unwrap_or(reason).to_string()),
        }
    }
}

/// Sink wrapper that records the final `ChatFinished` finish_reason
/// (and any error string). Forwards every event to the inner sink so
/// the user sees the same text-delta / tool-call rendering they would
/// from a bare `StdoutSink`. Stored in a `StdMutex` (NOT `tokio`) so
/// `emit` stays sync — `LlmEventSink::emit` is sync, the batch loop
/// runs on a separate task.
pub struct CapturingSink {
    inner: Arc<dyn LlmEventSink>,
    finish_reason: StdMutex<Option<String>>,
    error: StdMutex<Option<String>>,
}

impl CapturingSink {
    pub fn new(inner: Arc<dyn LlmEventSink>) -> Self {
        Self {
            inner,
            finish_reason: StdMutex::new(None),
            error: StdMutex::new(None),
        }
    }

    pub fn finish_reason(&self) -> Option<String> {
        self.finish_reason.lock().unwrap().clone()
    }

    pub fn error(&self) -> Option<String> {
        self.error.lock().unwrap().clone()
    }
}

impl LlmEventSink for CapturingSink {
    fn emit(&self, event: LlmEvent) {
        // Capture the terminal event BEFORE forwarding — keeps the
        // lock window tiny. We can't drop the lock and forward after,
        // because `inner.emit` may also be observing its own state
        // (e.g. StdoutSink takes a writer Mutex). The two locks are
        // independent so the ordering doesn't matter as long as we
        // capture before delegating.
        if let LlmEvent::ChatFinished {
            finish_reason,
            error,
            ..
        } = &event
        {
            *self.finish_reason.lock().unwrap() = Some(finish_reason.clone());
            *self.error.lock().unwrap() = error.clone();
        }
        self.inner.emit(event);
    }
}

/// Result of one chat turn: the typed outcome plus the conversation
/// id actually used (so the REPL can pin the same id across turns).
pub struct TurnResult {
    #[allow(dead_code)] // Only read by the test suite + `commands::run::exit_code_for`
    pub outcome: TurnOutcome,
    pub conv_id: String,
}

/// CLI 用量身份(2026-10-21):CLI 无模型库概念 → provider 恒 "cli";
/// model 取本次实际模型名,空白按 "default" 记(与 builtin 口径一致)。
///
/// 抽成纯函数是为了让身份四元组(source / agent / provider / model)
/// 有一条可断言的来源 —— 桌面三条身份路径都有纯函数 + 单测,CLI 这条
/// 原先是内联字面量,写错也测不出来。
fn cli_usage_identity(model: &str) -> (String, String) {
    let m = model.trim();
    let model_id = if m.is_empty() {
        "default".to_string()
    } else {
        m.to_string()
    };
    ("cli".to_string(), model_id)
}

/// 按**已确定的**用量目录装配 meter(2026-10-22,可注入缝)。
///
/// 抽出来是为了让「目录 → meter」这一步可测:生产目录来自
/// `kaya_core::usage_stats::usage_dir`(`~/.kaya/usage`),测试经
/// `run_one_turn_with_usage_dir` 注入 tempdir —— 此前 CLI 的端到端用例
/// 只能把 SSE 固定成 `usage: null`,记账链路完全没有覆盖。
fn usage_meter_for(dir: std::path::PathBuf, model: &str) -> kaya_core::usage_stats::UsageMeter {
    let (provider_id, model_id) = cli_usage_identity(model);
    kaya_core::usage_stats::UsageMeter {
        deployment: kaya_core::usage_stats::UsageDeployment::Local,
        recorder: Arc::new(kaya_core::usage_stats::JsonlUsageRecorder::new(dir)),
        source: "chat".into(),
        agent: "cli".into(),
        provider_id,
        model_id,
    }
}

/// Drive one chat turn. Returns the final outcome (and any captured
/// error string) so the caller can map to an exit code or print a
/// banner.
///
/// `abort_tx` is the per-turn abort signal. The caller (REPL or
/// `kaya run`) creates the channel, registers it with
/// `CtrlCHandler::install(abort_tx.clone())` so SIGINT / SIGTERM /
/// REPL `^C` all push the SAME `Sender`. The matching `Receiver` is
/// plumbed into `run_chat_loop` so an external signal aborts the
/// in-flight turn. Critical invariant: the `Sender` registered with
/// the signal handler must be the **same** channel the chat loop
/// watches — otherwise the two are independent and the abort is lost.
///
/// `conv_id` is the conversation id to use. Empty string means
/// "allocate a fresh id" (the `kaya run "<prompt>"` path).
pub async fn run_one_turn(
    state: Arc<LLMState>,
    config: &Config,
    conv_id: &str,
    user_text: &str,
    capture: Arc<CapturingSink>,
    abort_tx: Arc<watch::Sender<bool>>,
) -> anyhow::Result<TurnResult> {
    run_one_turn_with_usage_dir(state, config, conv_id, user_text, capture, abort_tx, None).await
}

/// 同 [`run_one_turn`],但把用量事件目录当参数传(2026-10-22)。
///
/// `usage_dir_override = None` → 生产路径 `usage_stats::usage_dir()`
/// (`~/.kaya/usage`;HOME 缺失 → None → 不装配 meter,不留空路径写失败)。
/// `Some(dir)` 供集成测试注入 tempdir —— CLI 的记账端到端断言因此不再只能
/// 把 SSE 固定成 `usage: null`。
pub async fn run_one_turn_with_usage_dir(
    state: Arc<LLMState>,
    config: &Config,
    conv_id: &str,
    user_text: &str,
    capture: Arc<CapturingSink>,
    abort_tx: Arc<watch::Sender<bool>>,
    usage_dir_override: Option<std::path::PathBuf>,
) -> anyhow::Result<TurnResult> {
    // 1. Resolve per-turn config (model + base_url + api_key + thinking).
    let model = config
        .llm
        .model
        .clone()
        // Per-turn fallback only — `Config::load` already defaults this
        // to `deepseek-v4-flash` for the REPL path, so reaching this
        // branch means `config.llm.model` was explicitly set to `None`
        // by `Config::set` round-tripping (very rare; defensive).
        .unwrap_or_else(|| "deepseek-v4-flash".into());
    let base_url = match config.llm.base_url.as_deref().filter(|s| !s.is_empty()) {
        Some(u) => default_base_url_for(Some(u)),
        None => default_base_url_for(None),
    };
    // P7: local endpoints (Ollama / LM Studio / vLLM on localhost)
    // ignore the `Authorization` header — no key needed. Remote
    // endpoints still require one.
    let api_key = match config.llm.api_key.as_deref() {
        Some(k) if !k.is_empty() => k.to_string(),
        _ if is_local_base_url(&base_url) => String::new(),
        _ => return Err(anyhow::anyhow!("llm.api_key is not set")),
    };
    let thinking = config.llm.thinking.unwrap_or(false);
    let reasoning_model = config.llm.reasoning_model.clone();

    // 2. Allocate / reuse conversation id before provider construction —
    //    OpenCode 的 session 头按同一 conversation 跨回合稳定。
    let conv_id_owned = if conv_id.is_empty() {
        Uuid::new_v4().to_string()
    } else {
        conv_id.to_string()
    };

    // 3. Build the per-turn provider.
    let client: Arc<dyn LLMClient> = Arc::new(OpenAiCompatibleProvider::new_for_conversation(
        api_key,
        base_url.clone(),
        model.clone(),
        &conv_id_owned,
    ));
    // Round-14 backend defense-in-depth: the CLI never had a
    // `userInputGuard.ts` equivalent on the JS side (no frontend),
    // so `kaya run "..."` historically wrote the raw user_text
    // to the conversation JSON + LLM context. Apply the same
    // scrub+truncate pipeline here as the desktop `llm_chat`
    // command does. See `src-tauri/src/llm_commands.rs::llm_chat`
    // for the full rationale (defense against future IPC paths
    // and current CLI direct-call path).
    //
    // v3.0.7 安全审计:输入侧一律硬编码 Strict(对齐桌面 `llm_chat`,
    // 输入侧 threat model 与用户可选的输出 scrub 档位无关)。此前这里
    // 读 `config.llm.scrub_level`,用户把档位调成 Balanced/Aggressive
    // 会同时降级输入 guard —— 用户输入里的 secret 会弱脱敏后进会话
    // 存档与 LLM context。输出侧仍尊重配置(见 llm_setup 的共享
    // scrub_level)。
    let guarded = kaya_core::llm::user_input_guard::apply_user_input_guard(
        user_text,
        kaya_core::llm::scrub::ScrubLevel::Strict,
    );
    let safe_user_text = guarded.text.clone();
    let user_message = Message {
        turn_identity: None,
        images: vec![],
        id: format!("m_{}", Uuid::new_v4().simple()),
        role: Role::User,
        content: safe_user_text.clone(),
        reasoning: None,
        tool_calls: None,
        tool_call_id: None,
        created_at: chrono::Utc::now().timestamp_millis(),
    };
    // CLI 不接入桌面项目授权。显式隔离历史，保留旧消息的原始归属。
    state
        .conversations
        .set_memory_scope(
            &conv_id_owned,
            Some(kaya_core::memory::types::MemoryScope::Unbound),
        )
        .await;
    state
        .conversations
        .append_message(&conv_id_owned, user_message.clone())
        .await;

    // Mirror the user message to the sink so REPL echo + a future
    // `audit` UI stay consistent with the Tauri path.
    //
    // Round-15 fix: emit `safe_user_text` (post-scrub, post-truncate),
    // NOT the raw `user_text`. Today's `render.rs::render` is a
    // no-op on `UserMessageCommitted`, so this is dead data today —
    // but the round-14 backend defense-in-depth promise is that
    // a future consumer of this event (audit replay, REPL echo
    // enhancement, future IPC consumer) cannot accidentally get raw
    // secrets. The Tauri `llm_chat` path already does this; the CLI
    // was missed in round-14.
    emit_through(
        capture.as_ref(),
        LlmEvent::UserMessageCommitted {
            conversation_id: conv_id_owned.clone(),
            message_id: user_message.id.clone(),
            content: safe_user_text.clone(),
            // CLI 无 host 回合(恒 false),无摘要,恒 None。
            display_content: None,
            // CLI 无回合身份(单进程 REPL / run 子命令),恒 None ——
            // 不改变既有展示语义,身份仅桌面 / IM 渠道回路需要。
            turn_id: None,
            turn_origin: None,
            inline_optimize_attempt_id: None,
            ts: user_message.created_at,
        },
    );

    // 4. Per-turn emitter + batch loop. The batch handle is the
    //    "stop the ticker" signal; chat loop sends `true` on exit.
    let emitter = LlmEventEmitter::new();
    let batch_handle = spawn_batch_loop(capture.clone(), emitter.clone(), conv_id_owned.clone());

    // 5. Register the caller's abort_tx in `state.abort_flags` for
    //    THIS conversation. Previous sender for the same conv (if any)
    //    gets signalled first so we don't leak a turn.
    //
    //    The caller already wired this sender into `CtrlCHandler` and
    //    (REPL-only) into the rustyline `Interrupted` branch — so an
    //    external `^C` / SIGINT / SIGTERM flips the SAME channel the
    //    chat loop watches. `abort_rx` below is a fresh `Receiver`
    //    handle on that same channel; the chat loop awaits changes on
    //    it via `watch::Receiver::changed`.
    let my_sender = abort_tx.clone();
    {
        let mut flags = state.abort_flags.lock().await;
        if let Some(prev) = flags.get(&conv_id_owned) {
            let _ = prev.send_replace(true);
        }
        flags.insert(conv_id_owned.clone(), my_sender.clone());
    }
    let abort_rx = my_sender.subscribe();

    // 6. Propagate abort → batch loop. Same pattern as the Tauri
    //    command: a side task wakes the batch ticker when the user
    //    presses ⏹, so an in-flight text-delta is reflected within
    //    one frame.
    let bh = batch_handle.clone();
    let mut ar = abort_rx.clone();
    tokio::spawn(async move {
        if *ar.borrow() {
            let _ = bh.send_replace(true);
            return;
        }
        while ar.changed().await.is_ok() {
            if *ar.borrow() {
                let _ = bh.send_replace(true);
                break;
            }
        }
    });

    // 7. Tool registry snapshot + history snapshot.
    //    用 `state.tools` 的同一份 clone 作为执行 registry,并向模型广告
    //    同样的 definitions。之前每回合重建 registry 时漏掉了在
    //    `llm_setup::build_state` 里注册的 `agent_config`,导致模型看到
    //    广告却执行不了(`ToolError::NotFound`)。修复后 `tool_defs` 与
    //    执行 registry 严格同源(R3-CLI-M1)。
    let messages = state.conversations.messages(&conv_id_owned).await;
    let tools_registry = state.tools.lock().await.clone();
    // 与下方 run_chat_loop 入参同一份 locale(i18n::LOCALE OnceLock,
    // 未 init 时回退 ZhCn)。
    let locale = crate::i18n::LOCALE.get().copied().unwrap_or_default();
    let tool_defs = tools_registry.definitions(locale);

    // 8. Build the ChatRequest. `one_shot` already pre-built a fresh
    //    user message; for the CLI's "first turn in a fresh
    //    conversation" case that matches. For subsequent REPL turns
    //    the conversation store's `messages` is the source of truth
    //    — the user_message we appended above is already in there.
    let req = ChatRequest {
        model: model.clone(),
        messages,
        tools: tool_defs.clone(),
        reasoning_model: reasoning_model.clone(),
        thinking_enabled: thinking,
    };

    // 10. Spawn the chat loop. We `.await` it on this task so the
    //    caller blocks until the turn finishes (matches the desktop
    //    IPC contract — the Tauri command awaits `tokio::spawn`'d
    //    chat loop completion before returning). We do NOT wrap in
    //    `tokio::spawn` here because we need to know when the turn is
    //    done before returning the outcome.
    //
    // 用量记账(2026-10-21,spec §3.2c/§3.3):CLI 聊天恒 agent = "cli";
    // CLI 无模型库概念 → provider_id 记 "cli",model_id 记本次实际
    // 模型名(空白按 "default" 记)。目录 = 调用方注入值(测试)或
    // `usage_dir()`(None = 无落盘环境 → 不装配 meter,不留空路径写失败)。
    let usage_meter: Option<kaya_core::usage_stats::UsageMeter> = usage_dir_override
        .or_else(kaya_core::usage_stats::usage_dir)
        .map(|dir| usage_meter_for(dir, &model));
    run_chat_loop(
        capture.clone(),
        client,
        state.conversations.clone(),
        tools_registry,
        conv_id_owned.clone(),
        req.messages,
        tool_defs,
        model,
        reasoning_model,
        thinking,
        abort_rx,
        emitter,
        batch_handle,
        state.abort_flags.clone(),
        my_sender,
        // chat_session_id is the per-frontend session id used for
        // debug capture. CLI has no debug capture so empty is fine.
        String::new(),
        // debug_capture is OFF for the CLI — debug JSONL only matters
        // for the desktop debug tab.
        false,
        base_url,
        state.trusted_root.clone(),
        // CLI locale:`init()` 已经把 KAYA_LOCALE env > OS > "zh-CN" 解析到
        // `i18n::LOCALE` static。直接读,避免 UI(t!() 路径)↔ LLM 系统提示
        // 不一致(KAYA_LOCALE=en 设了之后 UI 走 en 但 LLM 还走 zh-CN 的 bug)。
        // 见 spec §6.3 + review round-1 finding C2。
        //
        // Fallback to `Locale::default()` (ZhCn) when LOCALE unset —
        // 这只发生在两种情况:(a) 集成测试直接调 run_one_turn 没走 main()
        // init,(b) 未来某条新代码路径忘了 init()。两种都是测试 / dev
        // 环境,fallback 到跟 pre-i18n 行为一致的 ZhCn 是最安全的。
        locale,
        None,
        state.debug_turn_indexes.clone(),
        // max_context_messages:CLI 无此设置,传 None(不裁剪,
        // 保持 pre-2026-08-05 既有行为)。
        None,
        // light_prompt:CLI 无快速决策层入口路由,恒 false(完整回合,
        // 行为不变)。
        false,
        // host_turn:CLI 无 host 自动回合,恒 false([silent] sentinel
        // 不特殊处理,2026-09-29 P0)。
        false,
        // must_reply:CLI 无 host 回合,恒 false(2026-09-29 复审 #3)。
        false,
        // 用量记账(2026-10-21):逐 LLM 请求记账;None = 无落盘环境。
        usage_meter,
        Some(SharedMemoryTurn::cli(user_message.id, safe_user_text)),
    )
    .await;

    // 11. Read the captured finish_reason from the sink and translate
    //     into a typed outcome.
    let reason = capture
        .finish_reason()
        .unwrap_or_else(|| "error".to_string());
    let err = capture.error();
    Ok(TurnResult {
        outcome: TurnOutcome::from_finish_reason(&reason, err.as_deref()),
        conv_id: conv_id_owned,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── 用量记账身份(2026-10-21,spec §3.1/§3.3)─────────────────────────

    /// CLI 身份四元组:provider 恒 "cli",model 取本次实际模型名;
    /// 空 / 空白模型名按 "default" 记(与 builtin 口径一致,不记空串)。
    #[test]
    fn cli_usage_identity_normalizes_model_name() {
        // 正常模型名原样(不 trim 掉有效字符)。
        assert_eq!(
            cli_usage_identity("kimi-k2"),
            ("cli".to_string(), "kimi-k2".to_string())
        );
        // 空模型 → "default"(不记空串)。
        assert_eq!(
            cli_usage_identity(""),
            ("cli".to_string(), "default".to_string())
        );
        // 纯空白 → "default"。
        assert_eq!(
            cli_usage_identity("   "),
            ("cli".to_string(), "default".to_string())
        );
        // 前后空白 trim 掉,模型名本体保留。
        assert_eq!(
            cli_usage_identity(" gpt-4 "),
            ("cli".to_string(), "gpt-4".to_string())
        );
    }
}
