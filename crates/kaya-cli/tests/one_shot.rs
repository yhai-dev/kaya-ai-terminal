//! `kaya run "<prompt>"` exit-code contract.
//!
//! 退出码映射及普通输入的端到端请求，使用本机 wiremock 模拟上游。
//!
//! Exit-code contract (locked here so a future rename of the wire
//! strings tripwires loudly):
//!   0   stop          — the LLM produced a final answer
//!   1   error         — provider/network/model error (see stderr banner)
//!   2   tool_limit    — final no-tools synthesis failed (the 12th
//!                       request's bounded retry was also empty)
//!       | idle_timeout — the LLM stream stalled for 30s mid-response
//!   130 aborted       — the user pressed Ctrl+C / sent SIGTERM
//!
//! Round-117 Task 6: `tool_limit` is now EXCEPTIONAL final-synthesis
//! failure. The agent loop reserves the 12th base request for a
//! no-tools final synthesis (and caps accepted tool calls at 12),
//! so normal "burned through the budget" exits with `stop`. The
//! `tool_limit` finish_reason now fires only when the bounded
//! empty/tool-only final-retry (the 13th request when reached) is
//! also empty — i.e. the LLM truly could not synthesize a final
//! answer, not just "ran out of tool calls". The wire string stays
//! `"tool_limit"` for back-compat with the exit-code table +
//! audit-judge log parsing; only the banner copy changed (see
//! `render.rs`). Exit code stays 2 because it's still a non-fatal
//! "user should re-prompt or paste the missing output themselves"
//! outcome.
//!
//! The exit codes are deliberately Unix-friendly so a CI script can
//! `kaya run "deploy" || exit $?` and distinguish "the model failed
//! to synthesize a final answer" from a plain error.

use kaya_cli::commands::run::exit_code_for;

#[test]
fn exit_code_zero_on_stop() {
    assert_eq!(exit_code_for("stop"), 0);
}

#[test]
fn exit_code_130_on_aborted() {
    assert_eq!(exit_code_for("aborted"), 130);
}

#[test]
fn exit_code_two_on_tool_or_idle_limit() {
    assert_eq!(exit_code_for("tool_limit"), 2);
    assert_eq!(exit_code_for("idle_timeout"), 2);
}

#[test]
fn exit_code_one_on_error() {
    // Anything that isn't a known finish_reason is treated as an
    // error (exit 1). This keeps the mapping total — a future
    // finish_reason we forgot to enumerate can't fall through to
    // 0 silently.
    assert_eq!(exit_code_for("error"), 1);
    assert_eq!(exit_code_for("some_unknown_reason"), 1);
}

/// Sanity: `TurnOutcome::as_str()` agrees with the string-mapping
/// `exit_code_for` for every variant. If these drift, the bin's exit
/// code and the test-driven contract disagree — a regression.
#[test]
fn turn_outcome_exit_code_matches_string_mapping() {
    use kaya_cli::chat_driver::TurnOutcome;
    assert_eq!(
        exit_code_for(TurnOutcome::Stop.as_str()),
        exit_code_for("stop")
    );
    assert_eq!(
        exit_code_for(TurnOutcome::Aborted.as_str()),
        exit_code_for("aborted")
    );
    assert_eq!(
        exit_code_for(TurnOutcome::ToolLimit.as_str()),
        exit_code_for("tool_limit")
    );
    assert_eq!(
        exit_code_for(TurnOutcome::IdleTimeout.as_str()),
        exit_code_for("idle_timeout")
    );
    assert_eq!(
        exit_code_for(TurnOutcome::Error("boom".into()).as_str()),
        exit_code_for("error")
    );
}

/// Sanity: `TurnOutcome::as_str()` returns the canonical wire-format
/// string for every variant. If these strings drift, the chat-loop
/// `ChatFinished.finish_reason` field and the CLI's typed enum
/// disagree — a regression.
#[test]
fn turn_outcome_as_str_matches_wire_format() {
    use kaya_cli::chat_driver::TurnOutcome;
    assert_eq!(TurnOutcome::Stop.as_str(), "stop");
    assert_eq!(TurnOutcome::Aborted.as_str(), "aborted");
    assert_eq!(TurnOutcome::ToolLimit.as_str(), "tool_limit");
    assert_eq!(TurnOutcome::IdleTimeout.as_str(), "idle_timeout");
    assert_eq!(TurnOutcome::Error("x".into()).as_str(), "error");
}

struct EnvVarGuard {
    saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
}

impl EnvVarGuard {
    fn capture(keys: &[&'static str]) -> Self {
        let saved = keys.iter().map(|&k| (k, std::env::var_os(k))).collect();
        Self { saved }
    }
}

impl Drop for EnvVarGuard {
    fn drop(&mut self) {
        for (k, prev) in self.saved.drain(..) {
            match prev {
                Some(v) => unsafe { std::env::set_var(k, v) },
                None => unsafe { std::env::remove_var(k) },
            }
        }
    }
}

#[derive(Clone, Default)]
struct SharedBuffer(std::sync::Arc<parking_lot::Mutex<Vec<u8>>>);

impl SharedBuffer {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock()).into_owned()
    }
}

impl std::io::Write for SharedBuffer {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn cli_uses_desktop_codex_summary_and_contributes_an_exchange_without_memory_tools() {
    use std::process::ExitCode;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("tokio runtime");

    let server = rt.block_on(async {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                "data: {\"id\":\"cmpl-1\",\"choices\":[{\"delta\":{\"content\":\"普通回答\",\"tool_calls\":[]},\"finish_reason\":null}]}\n\ndata: {\"id\":\"cmpl-1\",\"choices\":[{\"delta\":{\"content\":\"\",\"tool_calls\":[]},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
                "text/event-stream",
            ))
            .mount(&server)
            .await;
        server
    });

    let _guard = kaya_cli::ENV_LOCK.lock();
    let _env = EnvVarGuard::capture(&["HOME", "USERPROFILE", "KAYA_LOCALE"]);
    let tmp = tempfile::tempdir().expect("tempdir");
    unsafe { std::env::set_var("HOME", tmp.path()) };
    unsafe { std::env::set_var("USERPROFILE", tmp.path()) };
    let root = tmp.path().join(".kaya");
    let summaries = root.join("codex/memories_v2");
    let domain = kaya_core::agents::agent_host_root(tmp.path()).join("codex-memory/domains/shared");
    std::fs::create_dir_all(&summaries).unwrap();
    std::fs::create_dir_all(&domain).unwrap();
    std::fs::write(summaries.join("memory_summary.md"), "v1\n## User Profile\n## User preferences\nKAYA_FACT_synthetic\n## General Tips\n## What's in Memory\n").unwrap();
    std::fs::write(
        domain.join("memory-epochs.json"),
        r#"{"explicit-global":0}"#,
    )
    .unwrap();

    let config = kaya_cli::config::Config {
        path: tmp.path().join(".kaya").join("config.toml"),
        llm: kaya_cli::config::LlmConfig {
            api_key: Some("sk-test".into()),
            model: Some("test-model".into()),
            base_url: Some(server.uri()),
            ..Default::default()
        },
        run_shell: Default::default(),
    };
    let cli = kaya_cli::Cli {
        command: None,
        config: None,
        no_color: true,
        show_reasoning: false,
    };

    kaya_core::net::proxy::install_direct_for_cli();
    let output = SharedBuffer::default();
    let result = rt
        .block_on(kaya_cli::commands::run::run_with_writer(
            config,
            &cli,
            "记住:部署窗口是周五下午".into(),
            output.clone(),
        ))
        .unwrap();
    let requests = rt.block_on(server.received_requests()).unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(result, ExitCode::SUCCESS);
    assert!(output.text().contains("普通回答"));
    let body: serde_json::Value = requests[0].body_json().unwrap();
    assert!(body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m["role"] == "user"
            && m["content"]
                .as_str()
                .is_some_and(|s| s.ends_with("记住:部署窗口是周五下午"))));
    assert!(!output.text().contains("KAYA_FACT_synthetic"));
    assert!(body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .all(|tool| !tool["function"]["name"]
            .as_str()
            .unwrap()
            .starts_with("memory_")));
    assert!(!root.join("memory").exists());
    if !cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        assert!(!body["messages"].to_string().contains("KAYA_FACT_synthetic"));
        assert!(!kaya_core::agents::agent_host_root(root.parent().unwrap())
            .join("codex-memory/pending")
            .exists());
        return;
    }
    assert!(body["messages"].to_string().contains("KAYA_FACT_synthetic"));
    let items: Vec<_> = std::fs::read_dir(
        kaya_core::agents::agent_host_root(root.parent().unwrap()).join("codex-memory/pending"),
    )
    .unwrap()
    .flatten()
    .filter(|item| item.path().extension().is_some_and(|ext| ext == "json"))
    .collect();
    assert_eq!(items.len(), 1);
    let item: serde_json::Value =
        serde_json::from_slice(&std::fs::read(items[0].path()).unwrap()).unwrap();
    assert_eq!(item["origin"], "cli");
    assert_eq!(item["user"], "记住:部署窗口是周五下午");
    assert_eq!(item["assistant"], "普通回答");
    assert!(!item.to_string().contains("KAYA_FACT_synthetic"));
}
