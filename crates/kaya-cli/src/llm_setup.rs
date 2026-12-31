//! Bridge from CLI `Config` to `kaya_core::llm::state::LLMState`.
//!
//! Mirrors the desktop app's `src-tauri/src/lib.rs::setup` block:
//! resolves `home`, builds `PolicyContext`, registers the tools
//! (probe_env / run_shell / list_dir / agent_config[headless]), and
//! returns the shared `Arc<LLMState>` the REPL + `kaya run` both need.
//!
//! The Tauri-side `LLMState` constructor takes a `ConversationStore`
//! directly; for the CLI we use `new_persistent` (loads existing
//! `c_*.json` files from `~/.kaya/conversations/`) and
//! spawn the single-writer persistence task so per-turn snapshots
//! land on disk just like in the desktop app.
//!
//! All tools are constructed identically to the Tauri path:
//! - `probe_env` is a zero-sized tool (no fields).
//! - `run_shell` carries `cwd`, `shell`, shared `scrub_level`, and the
//!   `PolicyContext` (the policy gate reads `trusted_root` from here).
//! - `list_dir` carries `root` (used as a hint — see the tool impl for
//!   why it's currently a no-op for the path check).
//! - `agent_config` is registered in headless mode: `read` works with the
//!   same masking pipeline; `edit` is always auto-denied (no card UI in
//!   the CLI — no silent writes anywhere).
//!
//! Returns `Arc<LLMState>` so callers can clone it cheaply into the
//! chat-loop task and the Ctrl+C handler without lifetime juggling.

use std::sync::Arc;

use anyhow::Context;
use kaya_core::llm::conversation::ConversationStore;
use kaya_core::llm::policy::PolicyContext;
use kaya_core::llm::scrub::{scrub_env_value, ScrubLevel};
use kaya_core::llm::search_config::SearchProvidersConfig;
use kaya_core::llm::state::LLMState;
use kaya_core::llm::tool_registry::ToolRegistry;
use kaya_core::llm::tools::{agent_config, list_dir, probe_env, run_shell};
use parking_lot::RwLock;

use crate::config::Config;

/// Build the shared `LLMState` from the loaded CLI config.
///
/// Errors:
/// - `llm.api_key` not set while the endpoint is remote (the user has
///   to run `kaya config set llm.api_key …`). Local endpoints (Ollama /
///   LM Studio / vLLM on localhost) don't authenticate and skip this.
/// - Cannot resolve the user's home directory AND `cwd`/`~` expansion needs it.
/// - Cannot create `~/.kaya/conversations/` for persistence.
pub async fn build_state(config: &Config) -> anyhow::Result<Arc<LLMState>> {
    // P7: local endpoints (Ollama / LM Studio / vLLM on localhost)
    // don't authenticate — don't demand a key at startup for them.
    // Remote endpoints still need `llm.api_key`, and failing early here
    // (rather than at the first prompt) keeps the old UX.
    let needs_api_key = config
        .llm
        .base_url
        .as_deref()
        .map(|u| !kaya_core::llm::openai_compatible::is_local_base_url(u))
        .unwrap_or(true);
    if needs_api_key {
        let api_key = config.llm.api_key.clone().ok_or_else(|| {
            anyhow::anyhow!("llm.api_key is not set. Run: kaya config set llm.api_key <key>")
        })?;
        // We don't actually need the API key at state-build time (the OpenAI
        // provider is built per-turn in the chat driver). Touching it here
        // just locks the "missing api_key → bail early" behavior at startup
        // rather than at first prompt.
        let _ = api_key;
    }

    // home 走单点 `kaya_core::pty::env::get_home_dir`(Windows 移植
    // Phase 1a:$HOME → %USERPROFILE%),是全 CLI 侧 home 的唯一来源 ——
    // config path (`~/.kaya/config.toml`), history
    // (`~/.kaya/history`), conversations, audit, debug,
    // and the policy `trusted_root` (`~/.kaya`) all derive
    // from it. Reading via the shared helper keeps that contract
    // consistent with the desktop app (previously this used
    // `dirs_next::home_dir` which silently fell back to `.` if HOME
    // was unset — now we propagate the error so a broken shell env
    // surfaces immediately instead of writing audit JSONL to `/`).
    // 报错语义保留:HOME 与 USERPROFILE 都未设才 fail loudly。
    let home_path = kaya_core::pty::env::get_home_dir().ok_or_else(|| {
        anyhow::anyhow!("HOME is not set (nor %USERPROFILE%); cannot resolve ~/.kaya/conversations")
    })?;
    let home_str = home_path.to_string_lossy().into_owned();

    // Persistent conversation store (loads existing c_*.json on startup,
    // spawns a single-writer task for per-turn snapshots).
    let conv_dir = home_path.join(".kaya").join("conversations");
    std::fs::create_dir_all(&conv_dir).context("create ~/.kaya/conversations")?;
    // Product self-knowledge (2026-08-16): same sync as the desktop app —
    // the embedded user manual lands in ~/.kaya/docs/PRODUCT.md (under the
    // trusted-read root) so the CLI chat can answer kaya-self questions
    // from the manual instead of hallucinating. Non-fatal on error.
    if let Err(e) = kaya_core::product_doc::sync_product_doc(&home_path) {
        eprintln!("kaya: product doc sync failed (non-fatal): {e}");
    }
    let conversations = ConversationStore::new_persistent(conv_dir).await;
    std::mem::drop(conversations.spawn_persistence_writer());

    // Tools.
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(probe_env::ProbeEnvTool));

    // Shared scrub level (the inversion + default live in `scrub::ScrubLevel`).
    let scrub_level = Arc::new(tokio::sync::Mutex::new(
        ScrubLevel::frontend_name_or_default(config.llm.scrub_level.as_deref()),
    ));

    // Policy context — home + run_shell cwd + trusted_root. Mirrors
    // `src-tauri/src/lib.rs::setup` exactly so the policy gate enforces
    // the same boundary whether the LLM was invoked from the desktop
    // app or the CLI.
    let trusted_root = format!("{}/.kaya", home_str.trim_end_matches('/'));
    // The canonical `resolve_yh_cwd` is the single source of truth for
    // the run_shell cwd default. Replaces a previously-duplicated
    // `expand_cwd` helper in this file that fell back to `$HOME` on
    // `None` — the Tauri side falls back to `~/.kaya`, and
    // the LLM's `pwd` now matches across both apps when the user
    // hasn't configured `run_shell.cwd`.
    let run_shell_cwd = kaya_core::pty::env::resolve_yh_cwd(config.run_shell.cwd.as_deref());
    let policy_context = PolicyContext {
        home: home_str.clone(),
        cwd: run_shell_cwd.clone(),
        trusted_root: trusted_root.clone(),
        // CLI 与桌面同口径:敏感子树读限制只对 IM/远程回合生效(F3)。
        restrict_sensitive_reads: false,
    };

    // Shell for run_shell subprocess. Configured shell > canonical
    // resolve_shell() chain (`$SHELL` > `/bin/zsh` > `/bin/bash`).
    // Using the canonical helper keeps the CLI and the Tauri app in
    // sync (e.g., on a default macOS install the CLI used to fall back
    // to `/bin/bash` and the Tauri to `/bin/zsh` because of an
    // inline `/bin/bash` fallback in this file).
    let shell = config
        .run_shell
        .shell
        .clone()
        .unwrap_or_else(kaya_core::pty::env::resolve_shell);

    // Save for LLMState::new before moving into RunShellTool
    let shell_for_state = shell.clone();
    let policy_context_for_state = policy_context.clone();
    let run_shell_cwd_for_state = run_shell_cwd.clone();
    let timeout_secs = config
        .run_shell
        .timeout_secs
        .unwrap_or(run_shell::DEFAULT_TIMEOUT_SECS);
    let output_cap_bytes = config
        .run_shell
        .output_cap_bytes
        .unwrap_or(run_shell::DEFAULT_OUTPUT_CAP_BYTES);

    // —— Round-70 (2026-07-06) env capture ——
    //
    // The CLI's parent process IS the user's shell, so it already
    // inherits a full env. We still capture + scrub + inject for
    // two reasons: (1) keep `LLMState::env_snapshot` shape consistent
    // with the Tauri desktop app so `cargo test --workspace` sees
    // the same env behavior regardless of which crate is being
    // tested; (2) tests + future subprocess helpers may run with
    // a different parent (CI, `cargo test` runner) that doesn't have
    // a user shell as parent — without the snapshot, those contexts
    // lose the env. Same scrub-on-capture pipeline as the Tauri
    // side in `src-tauri/src/lib.rs::setup`.
    let raw_env = kaya_core::pty::env::capture_user_env().unwrap_or_default();
    let env_snapshot: Arc<std::collections::HashMap<String, String>> = Arc::new(
        raw_env
            .into_iter()
            .map(|(k, v)| {
                // 2026-10-08(P5):对 `key=value` 整体 scrub(名字锚定
                // pattern 才生效),与桌面端 src-tauri/src/lib.rs 共用
                // kaya-core 的 scrub_env_value。
                let (new_value, redactions) = scrub_env_value(&k, &v);
                if !redactions.is_empty() {
                    eprintln!(
                        "[YH-ENV] scrubbed env value for key {:?} \
                         (categories: {:?})",
                        k, redactions
                    );
                    (k, new_value)
                } else {
                    (k, v)
                }
            })
            .collect(),
    );

    tools.register(Arc::new(run_shell::RunShellTool {
        cwd: run_shell_cwd,
        shell,
        scrub_level: scrub_level.clone(),
        policy_context,
        timeout_secs,
        output_cap_bytes,
        env_snapshot: env_snapshot.clone(),
    }));
    // Round-14: ListDirTool now takes the same
    // PolicyContext as RunShellTool — sandbox is the
    // union of cwd / home / trusted_root (see
    // `crates/kaya-core/src/llm/tools/list_dir.rs` for rationale).
    // `policy_context` was moved into RunShellTool above; clone a
    // fresh copy here so ListDirTool gets the same roots.
    let list_dir_context = PolicyContext {
        home: home_str.clone(),
        cwd: kaya_core::pty::env::resolve_yh_cwd(config.run_shell.cwd.as_deref()),
        trusted_root: trusted_root.clone(),
        restrict_sensitive_reads: false,
    };
    tools.register(Arc::new(list_dir::ListDirTool {
        policy_context: list_dir_context,
        scrub_level: scrub_level.clone(),
    }));

    // P2-F1 (2026-08-17): agent_config —— CLI 是 headless 环境,没有
    // 授权卡片 UI,edit 一律自动拒绝、引导模型请用户手动编辑
    // (headless=true),任何环境都不允许模型的静默持久写;read 可用。
    // headless 下 sink / conversation_id / grants 均不被工具触碰,故
    // sink 用 RecordingSink 占位、conversation_id 留空。
    let config_edit_grants = kaya_core::llm::config_edit_grants::new_config_edit_grant_store();
    if let (Ok(agent_cfg_home), Ok(agent_cfg_kimi_home), Ok(agent_cfg_codex_home)) = (
        kaya_core::agents::config::agent_home("claude-code"),
        kaya_core::agents::config::agent_home("kimi-code"),
        kaya_core::agents::config::agent_home("codex"),
    ) {
        tools.register(Arc::new(agent_config::AgentConfigTool {
            home: agent_cfg_home,
            kimi_home: agent_cfg_kimi_home,
            codex_home: agent_cfg_codex_home,
            grants: config_edit_grants.clone(),
            sink: Arc::new(kaya_core::llm::agent_events::RecordingSink::default()),
            conversation_id: String::new(),
            scrub_level: scrub_level.clone(),
            headless: true,
        }));
    }

    // CLI doesn't support Tavily web search (headless mode), but
    // LLMState::new requires the field. Initialize with defaults
    // (tavily: None) so the struct is complete — no Tavily HTTP client is
    // built, so the CLI never depends on the app proxy runtime here.
    let tavily_http = None;
    let search_config = Arc::new(RwLock::new(SearchProvidersConfig::default()));

    let state = LLMState::new(
        conversations,
        tools,
        scrub_level,
        trusted_root,
        home_str,
        search_config,
        tavily_http,
        policy_context_for_state,
        run_shell_cwd_for_state,
        shell_for_state,
        timeout_secs,
        output_cap_bytes,
        env_snapshot,
        // CLI has no tabs — empty store; terminal_read is not registered here.
        kaya_core::pty::new_terminal_history_store(),
        // P1 (2026-08-16): CLI 无 tab,空 store;terminal_write 不注册。
        kaya_core::pty::TerminalWriterStore::new(),
        kaya_core::llm::control_grants::new_control_grant_store(),
        config_edit_grants,
    );
    Ok(Arc::new(state))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{LlmConfig, RunShellConfig};

    // Env mutation is serialized by the crate-level shared lock (defined
    // in main.rs::tests) so ALL bin test modules (llm_setup / repl /
    // render / main) coordinate — separate per-module locks raced each
    // other and corrupted HOME-swapping assertions when the bin test
    // binary ran them concurrently.

    fn temp_config(tmp: &std::path::Path) -> Config {
        Config {
            path: tmp.join("config.toml"),
            llm: LlmConfig {
                // build_state 对 remote/未配置 base_url 一律要求 api_key,
                // 测试里显式给一个,避免 api_key 校验先于被测分支失败。
                api_key: Some("sk-test".into()),
                ..LlmConfig::default()
            },
            run_shell: RunShellConfig::default(),
        }
    }

    #[tokio::test]
    async fn build_state_creates_kaya_dirs_and_registers_tools() {
        let _guard = crate::ENV_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        // Windows CI 修复(2026-08-25):get_home_dir 在 Windows 上
        // USERPROFILE 优先,只设 HOME 会解析到 runner 的真实用户目录;
        // 两个变量都钉到 tempdir(Unix 上 USERPROFILE 只是 HOME 缺失
        // 时的 fallback,同值无害)。
        let prev_home = std::env::var_os("HOME");
        let prev_userprofile = std::env::var_os("USERPROFILE");
        unsafe { std::env::set_var("HOME", tmp.path()) };
        unsafe { std::env::set_var("USERPROFILE", tmp.path()) };

        // 在恢复 HOME 之前捕获期望值(两个 resolve_* 都读进程内 HOME)。
        let expected_cwd = kaya_core::pty::env::resolve_yh_cwd(None);
        let result = build_state(&temp_config(tmp.path())).await;

        match prev_home {
            Some(v) => unsafe { std::env::set_var("HOME", v) },
            None => unsafe { std::env::remove_var("HOME") },
        }
        match prev_userprofile {
            Some(v) => unsafe { std::env::set_var("USERPROFILE", v) },
            None => unsafe { std::env::remove_var("USERPROFILE") },
        }
        drop(_guard);

        let state = match result {
            Ok(s) => s,
            Err(e) => panic!("build_state must succeed with HOME set: {e}"),
        };
        let home_str = tmp.path().to_string_lossy();
        assert_eq!(
            state.trusted_root,
            format!("{}/.kaya", home_str.trim_end_matches('/'))
        );
        assert_eq!(state.home.as_str(), home_str);
        assert_eq!(state.run_shell_cwd, expected_cwd);
        assert!(tmp.path().join(".kaya").join("conversations").is_dir());
        // 产品手册同步(trusted-read root 内)
        let doc = tmp.path().join(".kaya").join("docs").join("PRODUCT.md");
        assert!(doc.is_file(), "product doc must be synced on state build");
        assert_eq!(
            std::fs::read_to_string(&doc).unwrap(),
            kaya_core::product_doc::PRODUCT_DOC
        );
        // 三个工具注册 + agent_config(P2-F1:headless 模式,edit 自动拒绝)
        let tools = state
            .tools
            .lock()
            .await
            .definitions(kaya_core::llm::locale::Locale::ZhCn);
        let names: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
        for expected in ["probe_env", "run_shell", "list_dir", "agent_config"] {
            assert!(
                names.contains(&expected),
                "missing tool {expected}: {names:?}"
            );
        }
        // CLI 不注册 terminal_read
        assert!(!names.contains(&"terminal_read"));
    }

    #[tokio::test]
    async fn cli_agent_config_edit_is_auto_denied_headless() {
        // P2-F1 (2026-08-17):CLI 无授权卡片 UI,agent_config 以 headless
        // 模式注册 —— edit 必须自动拒绝(不落地任何字节),并引导模型
        // 请用户手动编辑。
        let _guard = crate::ENV_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        let prev_home = std::env::var_os("HOME");
        unsafe { std::env::set_var("HOME", tmp.path()) };

        let result = build_state(&temp_config(tmp.path())).await;

        match prev_home {
            Some(v) => unsafe { std::env::set_var("HOME", v) },
            None => unsafe { std::env::remove_var("HOME") },
        }
        drop(_guard);

        let state = result.expect("build_state must succeed with HOME set");
        let tool = state
            .tools
            .lock()
            .await
            .get("agent_config")
            .expect("agent_config registered");
        let r = tool
            .execute(
                serde_json::json!({
                    "agent_id": "claude-code",
                    "action": "edit",
                    "patch": {"theme": "dark"}
                }),
                // kaya-core 的 dummy_abort_rx 是 cfg(test) 门内物品,跨 crate
                // 不可见;本地等价物。
                tokio::sync::watch::channel(false).1,
                kaya_core::llm::locale::Locale::ZhCn,
            )
            .await
            .expect("headless edit returns a host marker, not an error");
        assert!(r.output.starts_with("[host]"), "{}", r.output);
        assert!(r.output.contains("手动编辑"), "{}", r.output);
        assert!(
            !tmp.path().join(".claude").join("settings.json").exists(),
            "headless edit 不得写入任何字节"
        );
    }

    #[tokio::test]
    async fn build_state_requires_api_key_for_remote_endpoint() {
        let _guard = crate::ENV_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        let prev_home = std::env::var_os("HOME");
        unsafe { std::env::set_var("HOME", tmp.path()) };

        let mut config = temp_config(tmp.path());
        config.llm.base_url = Some("https://api.example.com/v1".into());
        config.llm.api_key = None;
        let result = build_state(&config).await;

        match prev_home {
            Some(v) => unsafe { std::env::set_var("HOME", v) },
            None => unsafe { std::env::remove_var("HOME") },
        }
        drop(_guard);

        let err = match result {
            Err(e) => e,
            Ok(_) => panic!("remote endpoint without api_key must fail early"),
        };
        assert!(err.to_string().contains("llm.api_key"), "got: {err}");
    }

    #[tokio::test]
    async fn build_state_skips_api_key_for_local_endpoint() {
        let _guard = crate::ENV_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        let prev_home = std::env::var_os("HOME");
        unsafe { std::env::set_var("HOME", tmp.path()) };

        let mut config = temp_config(tmp.path());
        config.llm.base_url = Some("http://localhost:11434".into());
        let result = build_state(&config).await;

        match prev_home {
            Some(v) => unsafe { std::env::set_var("HOME", v) },
            None => unsafe { std::env::remove_var("HOME") },
        }
        drop(_guard);

        if result.is_err() {
            panic!(
                "local endpoint must not require api_key: {:?}",
                result.err().unwrap()
            );
        }
    }

    #[tokio::test]
    async fn build_state_errors_when_home_unset() {
        // Windows 移植 Phase 1a:HOME 缺失会 fallback %USERPROFILE%,
        // 「无 home 可用必须 fail loudly」的语义改为「HOME 与
        // USERPROFILE 都未设才报错」。
        let _guard = crate::ENV_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        let prev_home = std::env::var_os("HOME");
        let prev_userprofile = std::env::var_os("USERPROFILE");
        unsafe { std::env::remove_var("HOME") };
        unsafe { std::env::remove_var("USERPROFILE") };

        let result = build_state(&temp_config(tmp.path())).await;

        match prev_home {
            Some(v) => unsafe { std::env::set_var("HOME", v) },
            None => unsafe { std::env::remove_var("HOME") },
        }
        if let Some(v) = prev_userprofile {
            unsafe { std::env::set_var("USERPROFILE", v) };
        }
        drop(_guard);

        let err = match result {
            Err(e) => e,
            Ok(_) => panic!("unset HOME and USERPROFILE must fail loudly"),
        };
        assert!(err.to_string().contains("HOME"), "got: {err}");
    }

    #[tokio::test]
    // 与 sibling 测试同款「持 ENV_LOCK 跨 await」模式;既有实例已各自
    // 触发该 lint,这里显式 allow 避免净新增一条警告。
    #[allow(clippy::await_holding_lock)]
    async fn build_state_succeeds_with_userprofile_fallback() {
        // Windows 移植 Phase 1a:Windows GUI 进程通常没有 HOME 只有
        // %USERPROFILE%。只 unset HOME、设 USERPROFILE 时按 Windows
        // 语义应成功解析 —— build_state 照常成功,所有 ~/.kaya 派生
        // 路径落在 USERPROFILE 下。
        let _guard = crate::ENV_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        let prev_home = std::env::var_os("HOME");
        let prev_userprofile = std::env::var_os("USERPROFILE");
        unsafe { std::env::remove_var("HOME") };
        unsafe { std::env::set_var("USERPROFILE", tmp.path()) };

        let result = build_state(&temp_config(tmp.path())).await;

        match prev_home {
            Some(v) => unsafe { std::env::set_var("HOME", v) },
            None => unsafe { std::env::remove_var("HOME") },
        }
        match prev_userprofile {
            Some(v) => unsafe { std::env::set_var("USERPROFILE", v) },
            None => unsafe { std::env::remove_var("USERPROFILE") },
        }
        drop(_guard);

        let state = match result {
            Ok(s) => s,
            Err(e) => panic!("build_state must succeed via USERPROFILE fallback: {e}"),
        };
        let home_str = tmp.path().to_string_lossy();
        assert_eq!(state.home.as_str(), home_str);
        assert_eq!(
            state.trusted_root,
            format!("{}/.kaya", home_str.trim_end_matches('/'))
        );
        assert!(tmp.path().join(".kaya").join("conversations").is_dir());
    }
}
