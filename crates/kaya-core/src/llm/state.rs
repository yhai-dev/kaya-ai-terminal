// crates/kaya-core/src/llm/state.rs
//
// LLMState — Tauri managed state, held for the app lifetime.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::RwLock;
use tokio::sync::{watch, Mutex};

use crate::llm::conversation::ConversationStore;
use crate::llm::policy::PolicyContext;
use crate::llm::scrub::ScrubLevel;
use crate::llm::search_config::SearchProvidersConfig;
use crate::llm::tool_registry::ToolRegistry;
use crate::llm::tools::tavily::client::TavilyClient;
use crate::pty::TerminalHistoryStore;

/// LLMState holds the shared state for the LLM backend:
/// - the conversation store (in-memory history)
/// - the tool registry
/// - per-conversation abort flags
/// - the trusted-read root (used by the chat loop's system prompt)
/// - per-conversation debug-capture turn indexes
///
/// The LLM client is **not** stored here — `llm_chat` builds a fresh
/// `OpenAiCompatibleProvider` per turn from the user's current
/// Settings (api_key, base_url, model). The historical startup-time
/// `DeepSeekProvider::new(DEEPSEEK_API_KEY)` was a no-op (see
/// `docs/superpowers/specs/2026-06-17-openai-compatible-llm-design.md`
/// §5.1) and was removed 2026-06-17.
///
/// `home` and `run_shell_cwd` are intentionally **not** cached here —
/// `lib.rs::setup` builds the `PolicyContext` once and passes it by
/// value to the tool registry, so there's no consumer of the values
/// beyond the one-shot startup. Earlier revisions held them plus a
/// `policy_context()` helper, but the helper was never called outside
/// tests, and caching the strings invited drift if `lib.rs` later
/// changed its resolution rules. Single source of truth lives in
/// `lib.rs::setup`; the tool registry holds the `PolicyContext` it
/// needs.
pub struct LLMState {
    pub turn_lifecycle: Arc<super::turn_lifecycle::TurnLifecycleRegistry>,
    pub conversations: ConversationStore,
    pub tools: Arc<tokio::sync::Mutex<ToolRegistry>>,
    /// Shared scrub level — all RunShellTool instances hold Arc clones of this.
    pub scrub_level: Arc<tokio::sync::Mutex<crate::llm::scrub::ScrubLevel>>,
    /// Per-conversation abort flags: conversation_id → sender.
    /// Wrapped in Arc so it can be cloned into long-lived tasks.
    pub abort_flags:
        Arc<Mutex<std::collections::HashMap<String, Arc<tokio::sync::watch::Sender<bool>>>>>,
    pub desktop_chat_cancellations: DesktopChatCancellations,
    desktop_chat_start_locks: Arc<Mutex<HashMap<String, std::sync::Weak<Mutex<()>>>>>,
    /// Debug-capture per-conversation turn index: conversation_id → turn-N
    /// written by the request side. The response-side `Drop` guard uses
    /// this to find the right turn file to merge into, avoiding a
    /// `last_turn_index_in` directory scan that races with a new request
    /// for the same conversation (the user can re-fire fast; the new
    /// request would bump the file index, and the older response's
    /// `Drop` would then clobber the new request's file). Set by
    /// `llm_chat` (request write), taken by `run_chat_loop`'s
    /// `DebugCaptureResponseGuard::Drop` (response merge). The map entry
    /// is removed by the response side after the merge completes; if the
    /// app dies between request and response write, the next turn's
    /// request side overwrites the entry (one stale index, no permanent
    /// leak). In-memory only — never persisted, restart resets.
    pub debug_turn_indexes: Arc<Mutex<std::collections::HashMap<String, u64>>>,
    /// Trusted read root (absolute path) — `~/.kaya` with `~`
    /// already expanded. Consumed by the chat loop's system prompt and
    /// `write_debug_request`; the policy gate reads it via the
    /// `PolicyContext` held by `RunShellTool` (built once in
    /// `lib.rs::setup`). See
    /// `docs/superpowers/specs/2026-06-17-trusted-read-root-design.md`.
    pub trusted_root: String,
    /// Captured-at-startup `$HOME` value. Round-22 fix: audit /
    /// debug IO previously called `std::env::var("HOME")` per
    /// write, which would drift from `PolicyContext.home` (also
    /// captured at startup) if the env var changed mid-process.
    /// This field is the single source of truth for the user's
    /// home directory across all subsystems; audit / debug IO
    /// surface `*_base_dir_from(&self, LLMState)` helpers that
    /// consult this. See Round-22 audit Finding 1.
    pub home: Arc<String>,
    /// Shared search providers config — the desktop app's Settings
    /// writes to this via the `update_search_config` Tauri command.
    /// CLI holds `tavily: None` (no web search in headless mode).
    pub search_config: Arc<RwLock<SearchProvidersConfig>>,
    /// HTTP client for Tavily API calls. Constructed at startup from
    /// `TavilyClient::new()`; `None` when the application proxy runtime is
    /// unavailable (fail closed — Tavily tools are not registered rather
    /// than silently going direct). Callers must use [`Self::tavily_http`]
    /// so a runtime proxy-config change also swaps this client.
    pub http: Option<Arc<TavilyClient>>,
    /// Proxy-generation-aware Tavily client cache. `http` is the startup
    /// client; this cache is refreshed when `net::proxy::generation()`
    /// changes (proxy enabled/disabled/reconfigured at runtime), so older
    /// call sites cannot keep using a client bound to the previous proxy.
    tavily_http_cache: parking_lot::Mutex<Option<Arc<TavilyClient>>>,
    /// PolicyContext for run_shell and list_dir tools. Built once
    /// at startup in `lib.rs::setup`; passed by value to each
    /// per-turn ToolRegistry so the policy gate reads the same
    /// trusted_root / home / cwd values across all turns.
    pub policy_context: PolicyContext,
    /// The working directory for run_shell subprocesses.
    pub run_shell_cwd: String,
    /// The shell binary for run_shell subprocesses.
    pub run_shell_shell: String,
    /// Timeout for run_shell subprocesses in seconds.
    pub run_shell_timeout_secs: u64,
    /// Output byte cap for run_shell subprocesses.
    pub run_shell_output_cap_bytes: u64,
    /// Snapshot of the user's full env, captured once at app boot via
    /// `pty::env::capture_user_env()` and scrubbed value-by-value at
    /// `ScrubLevel::Strict` (the "aggressive" UI preset = Tier 0+1+2
    /// patterns). Shared with `RunShellTool` via Arc clone — the tool
    /// iterates it in `run_subprocess` to inject each VAR=VALUE pair
    /// into the spawned `zsh -f -c <cmd>` subprocess so nvm / brew /
    /// JAVA_HOME / NODE_PATH / etc. are findable by the LLM.
    ///
    /// Round-70 (2026-07-06) — see spec
    /// `docs/superpowers/specs/2026-07-06-llm-run-shell-env-capture.md`.
    /// The Tauri desktop app boots capture from `lib.rs::setup` and
    /// the CLI mirrors the same wiring in
    /// `crates/kaya-cli/src/llm_setup.rs::build_state`. The CLI's
    /// parent process already inherits a full env from the user's
    /// shell, but mirroring keeps `cargo test --workspace` consistent
    /// (the CLI's `LLMState` is exercised by tests that don't have a
    /// user shell as parent).
    ///
    /// `Arc` so future Settings → "Refresh env" UI can atomically
    /// swap the snapshot without disturbing in-flight tool calls —
    /// `RunShellTool` holds its own `Arc` clone, the swap just
    /// changes what new calls see.
    pub env_snapshot: Arc<HashMap<String, String>>,
    /// Task 5 (2026-08-09, terminal_read): shared per-tab terminal
    /// history. Desktop: the same Arc the PtyState dispatcher feeds.
    /// CLI: an empty store (no tabs; terminal_read is never registered).
    pub terminal_history: TerminalHistoryStore,
    /// P1 (2026-08-16, terminal_write): shared per-tab writer channel
    /// store. Desktop: the same store PtyState registers on session
    /// create. CLI: an empty store (no tabs; terminal_write is never
    /// registered).
    pub terminal_writers: crate::pty::TerminalWriterStore,
    /// P1 (2026-08-16, terminal_write): per-tab control grant table.
    /// Desktop: the same store PtyState's control_grant_* commands
    /// mutate. CLI: an empty store (no grants → terminal_write denied).
    pub control_grants: crate::llm::control_grants::ControlGrantStore,
    /// P2-F1 (2026-08-17, agent_config edit 授权闸): per-(conversation,
    /// agent) edit grant table. Desktop: the same store PtyState's
    /// agent_config_edit_respond command mutates. CLI: 自带一份,
    /// headless 模式下工具不查它(edit 一律自动拒绝)。
    pub config_edit_grants: crate::llm::config_edit_grants::ConfigEditGrantStore,
    /// v2.4.0(2026-09-23):运行中 agent 态势注册表(watcher sink 写入;
    /// lib.rs 构造后赋值为共享实例,kaya-cli 等无 PTY 环境保持空表)。
    pub agent_state_registry: crate::agents::state_registry::AgentStateRegistry,
    /// 阶段一协调事件与项目边界；桌面 setup 注入，CLI / 纯单测保持 None。
    pub coordination: Option<crate::coordination::engine::CoordinationEngine>,
    pub owner_inputs: crate::coordination::owner_input::OwnerInputVault,
    /// 协调执行器的 coding 总闸；只由本地用户 IPC 改写，缺省 false。
    pub coordination_coding_mode: Arc<std::sync::atomic::AtomicBool>,
    pub coordination_coding_requests: Arc<std::sync::Mutex<u64>>,
    pub coordination_login_access: Arc<dyn Fn() -> bool + Send + Sync>,
    /// 态势注入指纹(按会话去重)。
    pub situation_fingerprints: crate::llm::agent_situation::SituationFingerprintStore,
    /// v2.4.0(2026-09-23,Task 7):terminal_write 重复写入兜底表
    /// (同 (tab, 会话) 60s 完全相同文本 → 软警告;必须共享,ToolRegistry
    /// 每回合重建,放 tool 实例活不过一回合)。
    pub write_dedup: crate::llm::tools::terminal_write::WriteDedupStore,
}

/// 桌面请求首次等待前登记；常规 abort_flags 仍由获准启动的回合占用。
#[derive(Default)]
pub struct DesktopChatCancellations(parking_lot::Mutex<DesktopChatCancellationState>);

type DesktopChatKey = (String, String);
type DesktopChatSender = std::sync::Weak<watch::Sender<bool>>;

#[derive(Default)]
struct DesktopChatCancellationState {
    live: Vec<(DesktopChatKey, DesktopChatSender)>,
    early_stops: VecDeque<(DesktopChatKey, Instant)>,
}

impl DesktopChatCancellations {
    pub fn register(
        &self,
        conversation_id: &str,
        turn_id: Option<&str>,
        sender: &Arc<watch::Sender<bool>>,
    ) -> bool {
        let key = (
            conversation_id.to_owned(),
            turn_id.map_or_else(|| uuid::Uuid::new_v4().to_string(), str::to_owned),
        );
        let mut state = self.0.lock();
        state.live.retain(|(_, sender)| sender.strong_count() > 0);
        state
            .early_stops
            .retain(|(_, at)| at.elapsed() < Duration::from_secs(60));
        if state.early_stops.iter().any(|(stopped, _)| stopped == &key) {
            sender.send_replace(true);
            return false;
        }
        if state.live.iter().any(|(registered, _)| registered == &key) {
            return false;
        }
        state.live.push((key, Arc::downgrade(sender)));
        true
    }

    pub fn cancel(&self, conversation_id: &str, turn_id: Option<&str>) -> bool {
        let mut state = self.0.lock();
        let current = state
            .live
            .iter()
            .rev()
            .find(|((conv, _), sender)| conv == conversation_id && sender.strong_count() > 0)
            .is_some_and(|((_, id), _)| turn_id.is_none_or(|turn| turn == id));
        let mut matched = false;
        state.live.retain(|((conv, id), sender)| {
            let Some(sender) = sender.upgrade() else {
                return false;
            };
            if conv == conversation_id && turn_id.is_none_or(|turn| turn == id) {
                sender.send_replace(true);
                matched = true;
            }
            true
        });
        // 异步 IPC 调度可能让停止先于 llm_chat 的首次 poll。
        if let Some(id) = turn_id.filter(|id| !matched && id.len() <= 128 && !id.is_empty()) {
            let key = (conversation_id.to_owned(), id.to_owned());
            state.early_stops.retain(|(existing, _)| existing != &key);
            if state.early_stops.len() == 64 {
                state.early_stops.pop_front();
            }
            state.early_stops.push_back((key, Instant::now()));
        }
        matched && current
    }

    pub fn has_turn(&self, conversation_id: &str) -> bool {
        self.0
            .lock()
            .live
            .iter()
            .any(|((conv, _), sender)| conv == conversation_id && sender.strong_count() > 0)
    }
}

impl LLMState {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        conversations: ConversationStore,
        tools: ToolRegistry,
        scrub_level: Arc<Mutex<ScrubLevel>>,
        trusted_root: String,
        home: String,
        search_config: Arc<RwLock<SearchProvidersConfig>>,
        http: Option<Arc<TavilyClient>>,
        policy_context: PolicyContext,
        run_shell_cwd: String,
        run_shell_shell: String,
        run_shell_timeout_secs: u64,
        run_shell_output_cap_bytes: u64,
        env_snapshot: Arc<HashMap<String, String>>,
        terminal_history: TerminalHistoryStore,
        terminal_writers: crate::pty::TerminalWriterStore,
        control_grants: crate::llm::control_grants::ControlGrantStore,
        config_edit_grants: crate::llm::config_edit_grants::ConfigEditGrantStore,
    ) -> Self {
        Self {
            turn_lifecycle: Arc::new(Default::default()),
            conversations,
            tools: Arc::new(Mutex::new(tools)),
            scrub_level,
            abort_flags: Arc::new(Mutex::new(Default::default())),
            desktop_chat_cancellations: DesktopChatCancellations::default(),
            desktop_chat_start_locks: Arc::new(Mutex::new(Default::default())),
            debug_turn_indexes: Arc::new(Mutex::new(Default::default())),
            trusted_root,
            home: Arc::new(home),
            search_config,
            tavily_http_cache: parking_lot::Mutex::new(http.clone()),
            http,
            policy_context,
            run_shell_cwd,
            run_shell_shell,
            run_shell_timeout_secs,
            run_shell_output_cap_bytes,
            env_snapshot,
            terminal_history,
            terminal_writers,
            control_grants,
            config_edit_grants,
            agent_state_registry: crate::agents::state_registry::new_agent_state_registry(),
            coordination: None,
            owner_inputs: Default::default(),
            coordination_coding_mode: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            coordination_coding_requests: Arc::new(std::sync::Mutex::new(0)),
            coordination_login_access: Arc::new(|| false),
            situation_fingerprints: crate::llm::agent_situation::new_situation_fingerprint_store(),
            write_dedup: crate::llm::tools::terminal_write::new_write_dedup_store(),
        }
    }

    pub async fn lock_desktop_chat_start(
        &self,
        conversation_id: &str,
    ) -> tokio::sync::OwnedMutexGuard<()> {
        let lock = {
            let mut locks = self.desktop_chat_start_locks.lock().await;
            if let Some(lock) = locks
                .get(conversation_id)
                .and_then(std::sync::Weak::upgrade)
            {
                lock
            } else {
                let lock = Arc::new(Mutex::new(()));
                locks.insert(conversation_id.to_owned(), Arc::downgrade(&lock));
                lock
            }
        };
        lock.lock_owned().await
    }

    /// Tavily HTTP client bound to the **current** proxy runtime.
    ///
    /// The client built at startup embeds the proxy configuration in effect
    /// then. Settings can change the proxy at runtime, which bumps
    /// `net::proxy::generation()`; this method then rebuilds the client and
    /// caches it, so the next Tavily request uses the new proxy (or direct
    /// path) instead of the stale one. If startup had no client (proxy
    /// runtime unavailable), a later call retries construction once the
    /// runtime becomes ready. Returns `None` when the proxy runtime is not
    /// usable (fail closed — never silently direct).
    pub fn tavily_http(&self) -> Option<Arc<TavilyClient>> {
        let mut cache = self.tavily_http_cache.lock();
        if let Some(client) = cache.as_ref() {
            if client.is_current_for_proxy() {
                return Some(client.clone());
            }
        }
        let fresh = match cache.as_ref() {
            Some(client) => client.refreshed_for_proxy(),
            None => TavilyClient::new(),
        }
        .ok()
        .map(Arc::new);
        *cache = fresh.clone();
        fresh
    }

    /// Compute the audit base dir using the captured startup
    /// `home` (NOT `std::env::var("HOME")`, which could drift
    /// mid-process — see `PolicyContext.home` round-22 audit).
    /// The pre-existing `audit_base_dir()` (free function) is kept
    /// for callers that don't have an `LLMState`; new callers
    /// should prefer this method.
    pub fn audit_base_dir(&self) -> std::path::PathBuf {
        std::path::PathBuf::from(self.home.as_str())
            .join(".kaya")
            .join("audit")
    }

    /// Same as `audit_base_dir` for the debug-capture subsystem.
    pub fn debug_base_dir(&self) -> std::path::PathBuf {
        std::path::PathBuf::from(self.home.as_str())
            .join(".kaya")
            .join("debug")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Round-3 race fix 回归保护:request 侧写盘后 put
    /// `debug_turn_indexes[conv_id] = N`,response 侧 Drop guard 必须
    /// take 到同一个 N(不会"被下一次 request 推进成 N+1"也不会丢)。
    /// 不锁这个 invariant 的话,response 侧会退化到 last_turn_index_in
    /// 扫目录,在用户快速发 turn-2 的瞬间错写到 turn-2.json 覆盖 request
    /// 侧刚写的 payload。
    #[tokio::test]
    async fn debug_turn_indexes_round_trip() {
        let state = LLMState::new(
            ConversationStore::new(),
            crate::llm::tool_registry::ToolRegistry::new(),
            Arc::new(tokio::sync::Mutex::new(
                crate::llm::scrub::ScrubLevel::Balanced,
            )),
            "/Users/test/.kaya".to_string(),
            "/Users/test".to_string(),
            Arc::new(parking_lot::RwLock::new(
                crate::llm::search_config::SearchProvidersConfig::default(),
            )),
            None,
            crate::llm::policy::PolicyContext {
                home: "/Users/test".into(),
                cwd: "/Users/test/.kaya".into(),
                trusted_root: "/Users/test/.kaya".into(),
                restrict_sensitive_reads: false,
            },
            "/Users/test/.kaya".into(),
            "/bin/zsh".into(),
            8,
            102_400,
            Arc::new(HashMap::new()),
            crate::pty::new_terminal_history_store(),
            crate::pty::TerminalWriterStore::new(),
            crate::llm::control_grants::new_control_grant_store(),
            crate::llm::config_edit_grants::new_config_edit_grant_store(),
        );
        // request 侧写盘后 put
        state
            .debug_turn_indexes
            .lock()
            .await
            .insert("conv_x".to_string(), 7);
        // response 侧 Drop guard take 同一对 entry
        let taken = state.debug_turn_indexes.lock().await.remove("conv_x");
        assert_eq!(
            taken,
            Some(7),
            "request-put turn index must match response-take"
        );
        // take 之后 entry 已清理(避免 map 无限增长)
        assert!(
            state.debug_turn_indexes.lock().await.is_empty(),
            "response side must remove the entry after take"
        );
    }

    /// Drop guard 的 try_lock fallback:取不到 lock(被 request 侧
    /// 持有着)→ 不阻塞,优雅降级。LLMState 这层要可重入,但
    /// try_lock 守门保证 fire-and-forget 不会卡住 Drop。
    #[tokio::test]
    async fn debug_turn_indexes_try_lock_succeeds_when_uncontested() {
        let state = LLMState::new(
            ConversationStore::new(),
            crate::llm::tool_registry::ToolRegistry::new(),
            Arc::new(tokio::sync::Mutex::new(
                crate::llm::scrub::ScrubLevel::Balanced,
            )),
            "/Users/test/.kaya".to_string(),
            "/Users/test".to_string(),
            Arc::new(parking_lot::RwLock::new(
                crate::llm::search_config::SearchProvidersConfig::default(),
            )),
            None,
            crate::llm::policy::PolicyContext {
                home: "/Users/test".into(),
                cwd: "/Users/test/.kaya".into(),
                trusted_root: "/Users/test/.kaya".into(),
                restrict_sensitive_reads: false,
            },
            "/Users/test/.kaya".into(),
            "/bin/zsh".into(),
            8,
            102_400,
            Arc::new(HashMap::new()),
            crate::pty::new_terminal_history_store(),
            crate::pty::TerminalWriterStore::new(),
            crate::llm::control_grants::new_control_grant_store(),
            crate::llm::config_edit_grants::new_config_edit_grant_store(),
        );
        state
            .debug_turn_indexes
            .lock()
            .await
            .insert("conv_a".to_string(), 1);
        // 没人在 hold lock,try_lock 应该成功
        let mut guard = state.debug_turn_indexes.try_lock().expect("try_lock");
        assert_eq!(guard.remove("conv_a"), Some(1));
    }

    #[tokio::test]
    async fn desktop_chat_start_lock_is_per_conversation() {
        let state = Arc::new(LLMState::new(
            ConversationStore::new(),
            crate::llm::tool_registry::ToolRegistry::new(),
            Arc::new(tokio::sync::Mutex::new(
                crate::llm::scrub::ScrubLevel::Balanced,
            )),
            "/Users/test/.kaya".to_string(),
            "/Users/test".to_string(),
            Arc::new(parking_lot::RwLock::new(
                crate::llm::search_config::SearchProvidersConfig::default(),
            )),
            None,
            crate::llm::policy::PolicyContext {
                home: "/Users/test".into(),
                cwd: "/Users/test/.kaya".into(),
                trusted_root: "/Users/test/.kaya".into(),
                restrict_sensitive_reads: false,
            },
            "/Users/test/.kaya".into(),
            "/bin/zsh".into(),
            8,
            102_400,
            Arc::new(HashMap::new()),
            crate::pty::new_terminal_history_store(),
            crate::pty::TerminalWriterStore::new(),
            crate::llm::control_grants::new_control_grant_store(),
            crate::llm::config_edit_grants::new_config_edit_grant_store(),
        ));
        let guard = state.lock_desktop_chat_start("conv-a").await;
        let other = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            state.lock_desktop_chat_start("conv-b"),
        )
        .await
        .expect("other conversation must not block");
        drop(other);

        let waiting_state = state.clone();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let waiting = tokio::spawn(async move {
            let _ = started_tx.send(());
            waiting_state.lock_desktop_chat_start("conv-a").await
        });
        started_rx.await.expect("waiting task started");
        tokio::task::yield_now().await;
        assert!(!waiting.is_finished());
        drop(guard);
        tokio::time::timeout(std::time::Duration::from_secs(1), waiting)
            .await
            .expect("same conversation acquires after release")
            .expect("lock task");
    }
}
