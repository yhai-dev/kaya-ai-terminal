use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use kaya_core::chat_runtime::codex_interaction::CodexPermissionMode;
use kaya_core::llm::agent_binding::AgentTargetBinding;
use kaya_core::remote::peer_agent_access::{
    RemoteAgentBridge, RemoteAgentEntry, RemoteReadOutput, RemoteWriteInput, RemoteWriteOutcome,
    TargetResolution,
};
use kaya_core::remote::peer_protocol::{PeerAccessMode, PeerErrorCode};

use super::tests::{make_codex_chat_args, test_llm_state};
use super::*;

pub(super) struct TestDesktopRemoteOverride {
    native: parking_lot::Mutex<Option<bool>>,
    bridge: parking_lot::Mutex<Option<Arc<dyn RemoteAgentBridge>>>,
}

pub(super) fn native_override<R: tauri::Runtime>(app: &tauri::AppHandle<R>, default: bool) -> bool {
    tauri::Manager::try_state::<TestDesktopRemoteOverride>(app)
        .and_then(|o| *o.native.lock())
        .unwrap_or(default)
}

pub(super) async fn bridge_or<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    remote: &crate::remote_tauri::RemoteState,
) -> Option<Arc<dyn RemoteAgentBridge>> {
    if let Some(ov) = tauri::Manager::try_state::<TestDesktopRemoteOverride>(app) {
        if let Some(b) = ov.bridge.lock().clone() {
            return Some(b);
        }
    }
    remote.peer_bridge().await.map(|b| b as _)
}

struct CountingRemoteBridge {
    calls: Arc<AtomicUsize>,
    entry: RemoteAgentEntry,
}

impl CountingRemoteBridge {
    fn new(calls: Arc<AtomicUsize>) -> Self {
        Self {
            calls,
            entry: RemoteAgentEntry {
                device_id: "01ARZ3NDEKTSV4RRFFQ69G5FAB".into(),
                device_name: "RemoteMac".into(),
                pane_id: "pane-remote-1".into(),
                agent_id: "claude-code".into(),
                generation: "10:1".into(),
                state: kaya_core::agents::state_registry::AgentRunState::Running,
                access_mode: PeerAccessMode::Control,
                excerpt: "building".into(),
                cwd: Some("/workspace/remote".into()),
                project: Some("remote-proj".into()),
                repo_key: None,
                git_branch: None,
                instance_number: Some(1),
                options: Vec::new(),
                waiting_token: None,
                status: None,
                native_observation: None,
                state_projection: None,
                updated_at_ms: 1_000,
            },
        }
    }
}

#[async_trait]
impl RemoteAgentBridge for CountingRemoteBridge {
    fn self_device_id(&self) -> Option<String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Some("dev-self".into())
    }
    fn list_agents(&self, _device_id: Option<&str>) -> Vec<RemoteAgentEntry> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        vec![self.entry.clone()]
    }
    fn resolve_remote(&self, _pane_id: &str, _device_id: Option<&str>) -> TargetResolution {
        self.calls.fetch_add(1, Ordering::SeqCst);
        TargetResolution::Remote(Box::new(self.entry.clone()))
    }
    async fn read_screen(
        &self,
        _target: &RemoteAgentEntry,
        _tail_kb: Option<u64>,
        _strict_scrub: bool,
    ) -> Result<RemoteReadOutput, PeerErrorCode> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Err(PeerErrorCode::Internal)
    }
    async fn read_report(
        &self,
        _target: &RemoteAgentEntry,
        _tail_kb: Option<u64>,
        _strict_scrub: bool,
    ) -> Result<RemoteReadOutput, PeerErrorCode> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Err(PeerErrorCode::Internal)
    }
    async fn write_input(
        &self,
        _target: &RemoteAgentEntry,
        _input: RemoteWriteInput,
    ) -> Result<RemoteWriteOutcome, PeerErrorCode> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Err(PeerErrorCode::Internal)
    }
    async fn answer_menu(
        &self,
        _target: &RemoteAgentEntry,
        _key: String,
        _waiting_token: String,
    ) -> Result<(), PeerErrorCode> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Err(PeerErrorCode::Internal)
    }
    async fn send_grant_decision(
        &self,
        _device_id: &str,
        _grant_id: &str,
        _pane_id: &str,
        _agent_id: &str,
        _generation: &str,
        _approved: bool,
    ) -> Result<(), String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

async fn run_desktop_remote_gate_and_situation(
    state: &LLMState,
    args: &ChatArgs,
    safe_user_text: &str,
    coding_mode: bool,
    native_enabled: bool,
    has_bound_project: bool,
    live_temp: bool,
    raw_bridge: Option<Arc<dyn RemoteAgentBridge>>,
) -> Result<(Option<Arc<dyn RemoteAgentBridge>>, DesktopTurnSituationText), String> {
    let pre_local_agy = kaya_core::llm::agent_situation::render_live_local_agy_situation_block(
        &state.agent_state_registry,
        args.options.locale,
    );
    let tmp = live_temp || pre_local_agy.is_some();
    let no_remote = codex_read_only_blocks_remote(args, native_enabled, has_bound_project, tmp);
    let gated = if no_remote { None } else { raw_bridge };
    check_remote_target_policy(args.agent_target.as_ref(), no_remote)?;
    let (_pinned, bridge) = validate_and_pin_remote_target(args.agent_target.as_ref(), gated)?;
    let sit = inject_desktop_turn_situation(
        state,
        &args.conversation_id,
        &args.queue_snapshot,
        safe_user_text,
        args.options.locale,
        coding_mode,
        args.coding_mode,
        args.read_only_report,
        args.agent_target.is_some(),
        bridge.as_deref(),
        pre_local_agy,
    )
    .await;
    Ok((bridge, sit))
}

#[tokio::test(flavor = "current_thread")]
async fn desktop_readonly_and_native_unbound_cut_remote_bridge_before_situation_and_target_pin() {
    let state = test_llm_state();
    kaya_core::agents::state_registry::seed(
        &state.agent_state_registry,
        "pane-local-1",
        "claude-code",
        kaya_core::agents::state_registry::AgentRunState::Running,
        r#"local "quoted" build green"#.into(),
        vec![],
        None,
    );
    kaya_core::agents::state_registry::update_registry_cwd(
        &state.agent_state_registry,
        "pane-local-1",
        "/workspace/local-app",
    );
    let calls = Arc::new(AtomicUsize::new(0));
    let raw_bridge: Arc<dyn RemoteAgentBridge> =
        Arc::new(CountingRemoteBridge::new(Arc::clone(&calls)));

    // 1. 显式只读（即便在 Coding 模式且绑定项目）：0 次远端桥接调用，模型输入零远端态势且保留本机态势。
    let mut explicit_ro =
        make_codex_chat_args("conv-ro-explicit", true, Some("p"), "m", None, None);
    explicit_ro.coding_mode = true;
    explicit_ro.options.codex_permission_mode = Some(CodexPermissionMode::ReadOnly);
    let (bridge, sit) = run_desktop_remote_gate_and_situation(
        &state,
        &explicit_ro,
        "check status",
        true,
        false,
        true,
        false,
        Some(Arc::clone(&raw_bridge)),
    )
    .await
    .unwrap();
    assert!(bridge.is_none());
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(!sit.shared_user_text.contains("RemoteMac"));
    assert!(!sit.shared_user_text.contains("pane-remote-1"));
    assert!(!sit.shared_user_text.contains("/workspace/remote"));
    assert!(!sit.shared_user_text.contains("building"));
    assert!(
        sit.shared_user_text.contains("pane-local-1"),
        "{}",
        sit.shared_user_text
    );
    assert!(
        sit.shared_user_text.contains("local-app"),
        "{}",
        sit.shared_user_text
    );

    // 2. 原生无绑定项目普通回合（未传显式 ReadOnly，自动降级只读）：0 次远端桥接调用，零远端态势且保留本机态势。
    let mut unbound = make_codex_chat_args("conv-ro-unbound", true, Some("p"), "m", None, None);
    unbound.coding_mode = true;
    unbound.options.codex_permission_mode = Some(CodexPermissionMode::AskWorkspace);
    let (bridge, sit) = run_desktop_remote_gate_and_situation(
        &state,
        &unbound,
        "check status",
        true,
        true,
        false,
        false,
        Some(Arc::clone(&raw_bridge)),
    )
    .await
    .unwrap();
    assert!(bridge.is_none());
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(!sit.shared_user_text.contains("RemoteMac"));
    assert!(!sit.shared_user_text.contains("/workspace/remote"));
    assert!(!sit.shared_user_text.contains("building"));
    assert!(
        sit.shared_user_text.contains("pane-local-1"),
        "{}",
        sit.shared_user_text
    );

    // 3. 只读回合若指定远端 agent_target，必须在触碰桥接前以 remote_target_isolated 拒绝（不误判为目标失效）。
    let mut ro_remote_target =
        make_codex_chat_args("conv-ro-remote-target", true, Some("p"), "m", None, None);
    ro_remote_target.coding_mode = true;
    ro_remote_target.options.codex_permission_mode = Some(CodexPermissionMode::ReadOnly);
    ro_remote_target.agent_target = Some(AgentTargetBinding {
        tab_id: "pane-remote-1".into(),
        agent_id: "claude-code".into(),
        display_name: "Claude Code".into(),
        label: "Claude Code #1".into(),
        recent_activity: None,
        device_id: Some("01ARZ3NDEKTSV4RRFFQ69G5FAB".into()),
        device_name: Some("RemoteMac".into()),
        generation: Some("10:1".into()),
    });
    let err = run_desktop_remote_gate_and_situation(
        &state,
        &ro_remote_target,
        "ping remote",
        true,
        true,
        true,
        false,
        Some(Arc::clone(&raw_bridge)),
    )
    .await
    .err()
    .expect("remote target in ReadOnly must fail closed");
    assert!(err.starts_with("remote_target_isolated:"), "{err}");
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    // 4. 对照组：绑定项目的可写原生 Coding 回合允许读取远端态势并注入模型输入。
    let mut writable = make_codex_chat_args("conv-writable", true, Some("p"), "m", None, None);
    writable.coding_mode = true;
    writable.options.codex_permission_mode = Some(CodexPermissionMode::AskWorkspace);
    let (bridge, sit) = run_desktop_remote_gate_and_situation(
        &state,
        &writable,
        "check remote",
        true,
        true,
        true,
        false,
        Some(Arc::clone(&raw_bridge)),
    )
    .await
    .unwrap();
    assert!(bridge.is_some());
    assert!(calls.load(Ordering::SeqCst) > 0);
    assert!(sit.shared_user_text.contains("RemoteMac"));

    // 5. 原生开启且无项目根的临时回合（host_turn / read_only_report / inline_optimize）
    //    在默认 AskWorkspace 下同样必须切断远端桥接并保证 0 远端调用、0 远端态势注入。
    let calls_before_temp = calls.load(Ordering::SeqCst);
    for (label, host_turn, read_only_report, inline_id) in [
        ("host_turn", true, false, None),
        ("read_only_report", false, true, None),
        ("inline_optimize", false, false, Some("opt-1".to_string())),
    ] {
        let mut temp = make_codex_chat_args(
            &format!("conv-temp-{label}"),
            true,
            Some("p"),
            "m",
            None,
            None,
        );
        temp.coding_mode = true;
        temp.host_turn = host_turn;
        temp.read_only_report = read_only_report;
        temp.inline_optimize_attempt_id = inline_id;
        temp.options.codex_permission_mode = Some(CodexPermissionMode::AskWorkspace);
        let (bridge, sit) = run_desktop_remote_gate_and_situation(
            &state,
            &temp,
            "check temp",
            true,
            true,
            false,
            false,
            Some(Arc::clone(&raw_bridge)),
        )
        .await
        .unwrap();
        assert!(bridge.is_none(), "{label}: must cut remote bridge");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            calls_before_temp,
            "{label}: zero remote calls"
        );
        assert!(
            !sit.shared_user_text.contains("RemoteMac"),
            "{label}: zero remote situation"
        );
        assert!(
            !sit.shared_user_text.contains("/workspace/remote"),
            "{label}: zero remote path"
        );
        assert!(
            !sit.shared_user_text.contains("building"),
            "{label}: zero remote excerpt"
        );
        assert!(
            sit.shared_user_text.contains("pane-local-1"),
            "{label}: local situation preserved"
        );
    }

    // 6. 已绑定项目 + 默认 AskWorkspace 的图片回合与临时线程续聊（live_temp = true）：
    //    与宿主临时槽路由保持一致，0 次远端桥接调用、模型输入零远端态势。
    let calls_before_bound_temp = calls.load(Ordering::SeqCst);
    let mut img_bound = make_codex_chat_args("conv-bound-img", true, Some("p"), "m", None, None);
    img_bound.coding_mode = true;
    img_bound.options.codex_permission_mode = Some(CodexPermissionMode::AskWorkspace);
    img_bound.images = vec![crate::llm_commands::ImageArgs {
        mime: "image/png".into(),
        data_base64: "AAAA".into(),
    }];
    let (bridge, sit) = run_desktop_remote_gate_and_situation(
        &state,
        &img_bound,
        "inspect screenshot",
        true,
        true,
        true,
        false,
        Some(Arc::clone(&raw_bridge)),
    )
    .await
    .unwrap();
    assert!(bridge.is_none(), "bound image turn must cut remote bridge");
    assert_eq!(calls.load(Ordering::SeqCst), calls_before_bound_temp);
    assert!(!sit.shared_user_text.contains("RemoteMac"));

    let mut follow_temp =
        make_codex_chat_args("conv-bound-follow-temp", true, Some("p"), "m", None, None);
    follow_temp.coding_mode = true;
    follow_temp.options.codex_permission_mode = Some(CodexPermissionMode::AskWorkspace);
    let (bridge, sit) = run_desktop_remote_gate_and_situation(
        &state,
        &follow_temp,
        "follow up on screenshot",
        true,
        true,
        true,
        true,
        Some(Arc::clone(&raw_bridge)),
    )
    .await
    .unwrap();
    assert!(
        bridge.is_none(),
        "bound temporary continuation must cut remote bridge"
    );
    assert_eq!(calls.load(Ordering::SeqCst), calls_before_bound_temp);
    assert!(!sit.shared_user_text.contains("RemoteMac"));

    // 7. 已绑定项目 + AskWorkspace + resume_fingerprint.is_some() 但存在 pending handoff /
    //    活跃本机 AGY / 待领监督报告：均会路由至临时槽并强制降级只读，必须在桌面入口提前切断
    //    remote_bridge，确保 0 次远端桥接调用且模型输入零远端态势。
    let tmp_dir = tempfile::tempdir().expect("tempdir");
    let gw = crate::gateway_tauri::GatewayTauriState::new(
        tmp_dir.path().to_path_buf(),
        "com.kaya.test.readonly.handoff".into(),
    );
    let codex_rt = crate::codex_runtime_tauri::CodexRuntimeState::with_verified_sidecar_for_test(
        tmp_dir.path().to_path_buf(),
        gw.consumer_bridge(),
    );
    let unbound = kaya_core::memory::types::MemoryScope::Unbound;
    assert!(!codex_rt.check_pending_handoff("conv-bound-handoff", Some(&unbound), false));
    let stored = codex_rt
        .store_pending_handoff(
            "conv-bound-handoff".into(),
            kaya_core::chat_runtime::handoff::HandoffSummary {
                text: "handoff summary".into(),
                message_count: 1,
                redactions: 0,
                truncated: false,
            },
            unbound.clone(),
            0,
            None,
        )
        .expect("store_pending_handoff");
    assert!(stored.is_some());
    assert!(codex_rt.check_pending_handoff("conv-bound-handoff", Some(&unbound), false));
    assert!(!codex_rt.check_pending_handoff(
        "conv-bound-handoff",
        Some(&kaya_core::memory::types::MemoryScope::Project(
            "/other".into()
        )),
        false,
    ));
    assert!(!codex_rt.check_pending_handoff("conv-other", Some(&unbound), false));

    let mut handoff_args =
        make_codex_chat_args("conv-bound-handoff", true, Some("p"), "m", None, None);
    handoff_args.coding_mode = true;
    handoff_args.resume_fingerprint = Some("rf-existing-1".into());
    handoff_args.options.codex_permission_mode = Some(CodexPermissionMode::AskWorkspace);
    let tmp_for_handoff =
        codex_rt.check_pending_handoff(&handoff_args.conversation_id, Some(&unbound), false);
    assert!(tmp_for_handoff);
    let (bridge, sit) = run_desktop_remote_gate_and_situation(
        &state,
        &handoff_args,
        "continue after handoff",
        true,
        true,
        true,
        tmp_for_handoff,
        Some(Arc::clone(&raw_bridge)),
    )
    .await
    .unwrap();
    assert!(
        bridge.is_none(),
        "bound pending-handoff turn with resume_fingerprint must cut remote bridge"
    );
    assert_eq!(calls.load(Ordering::SeqCst), calls_before_bound_temp);
    assert!(!sit.shared_user_text.contains("RemoteMac"));

    // 7b. 活跃本机 AGY 与待领监督上下文同样触发临时槽只读切断。
    assert!(!kaya_core::agents::state_registry::has_live_local_agy(
        &state.agent_state_registry
    ));
    kaya_core::agents::state_registry::seed(
        &state.agent_state_registry,
        "pane-agy-1",
        kaya_core::agents::catalog::ANTIGRAVITY_CLI_ID,
        kaya_core::agents::state_registry::AgentRunState::Running,
        String::new(),
        vec![],
        None,
    );
    let has_agy =
        kaya_core::agents::state_registry::has_live_local_agy(&state.agent_state_registry);
    assert!(has_agy);
    let mut agy_args = make_codex_chat_args("conv-bound-agy", true, Some("p"), "m", None, None);
    agy_args.coding_mode = true;
    agy_args.resume_fingerprint = Some("rf-existing-1".into());
    agy_args.options.codex_permission_mode = Some(CodexPermissionMode::AskWorkspace);
    let (bridge, sit) = run_desktop_remote_gate_and_situation(
        &state,
        &agy_args,
        "continue with local agy",
        true,
        true,
        true,
        has_agy,
        Some(Arc::clone(&raw_bridge)),
    )
    .await
    .unwrap();
    assert!(bridge.is_none(), "live local AGY must cut remote bridge");
    assert_eq!(calls.load(Ordering::SeqCst), calls_before_bound_temp);
    assert!(!sit.shared_user_text.contains("RemoteMac"));
    assert!(!sit.shared_user_text.contains("/workspace/remote"));
    assert!(sit.shared_user_text.contains("pane-local-1"));
    state.agent_state_registry.lock().remove("pane-agy-1");

    // 7c. 精确续聊（resume_fingerprint.is_some()）+ 待领监督报告：桌面入口跳过监督报告预领
    //     （与宿主 `precheck_slot_phase` 对齐），保留有效远端目标绑定而不误触发 `stale_remote_target`。
    let mock_app = tauri::test::mock_app();
    assert!(crate::supervision_tauri::lease_chat_context(
        mock_app.handle().clone(),
        &handoff_args.chat_session_id,
    )
    .is_none());
    let mut resume_with_remote =
        make_codex_chat_args("conv-resume-remote", true, Some("p"), "m", None, None);
    resume_with_remote.coding_mode = true;
    resume_with_remote.resume_fingerprint = Some("rf-valid-1".into());
    resume_with_remote.options.codex_permission_mode = Some(CodexPermissionMode::AskWorkspace);
    resume_with_remote.agent_target = Some(AgentTargetBinding {
        agent_id: "claude-code".into(),
        tab_id: "pane-remote-1".into(),
        display_name: "Claude Code".into(),
        label: "RemoteMac".into(),
        recent_activity: None,
        device_id: Some("01ARZ3NDEKTSV4RRFFQ69G5FAB".into()),
        device_name: Some("RemoteMac".into()),
        generation: Some("10:1".into()),
    });
    let can_lease_on_resume = !resume_with_remote.host_turn
        && !resume_with_remote.read_only_report
        && resume_with_remote.resume_fingerprint.is_none();
    assert!(!can_lease_on_resume);
    let pre_scoped_on_resume: Option<kaya_core::chat_runtime::codex_host::ScopedSupervisorContext> =
        None;
    let exec_check = DesktopCodexExecutor {
        host: codex_rt.host(),
        pre_scoped: parking_lot::Mutex::new(None),
    };
    assert!(exec_check.pre_scoped.lock().take().is_none());
    let (bridge, _sit) = run_desktop_remote_gate_and_situation(
        &state,
        &resume_with_remote,
        "continue bound remote session",
        true,
        true,
        true,
        pre_scoped_on_resume.is_some(),
        Some(Arc::clone(&raw_bridge)),
    )
    .await
    .expect("resume_fingerprint turn must preserve valid remote target binding");
    assert!(bridge.is_some());

    // 8. 自动只读汇报正文（混合本机 + 远端 JSON 行）在原生只读隔离生效时剔除远端设备/路径/摘录，
    //    保留本机汇报内容；原生关闭且非只读时维持既有行为。
    let mixed_report_text = format!(
        "[host] Report workspace status.\n{}",
        serde_json::json!([
            {
                "tab_id": "pane-local-1",
                "agent_id": "claude-code",
                "label": "claude #1",
                "state": "idle",
                "cwd": "/workspace/local-app",
                "project": "local-app",
                "excerpt": "local tests green"
            },
            {
                "tab_id": "pane-remote-1",
                "device_id": "01ARZ3NDEKTSV4RRFFQ69G5FAB",
                "device_name": "RemoteMac",
                "access_mode": "observe",
                "agent_id": "codex",
                "label": "codex #2",
                "state": "waiting",
                "cwd": "/workspace/remote-secret",
                "project": "remote-secret",
                "excerpt": "remote secret output"
            }
        ])
    );
    let mut ro_report = make_codex_chat_args("conv-mixed-report", true, Some("p"), "m", None, None);
    ro_report.coding_mode = true;
    ro_report.host_turn = true;
    ro_report.read_only_report = true;
    let calls_before_mixed = calls.load(Ordering::SeqCst);
    let no_remote_native = codex_read_only_blocks_remote(&ro_report, true, true, false);
    assert!(no_remote_native);
    let stripped = kaya_core::chat_runtime::codex_native_guard::strip_remote_report_rows(
        mixed_report_text.clone(),
        no_remote_native && ro_report.read_only_report,
    );
    let (bridge, sit) = run_desktop_remote_gate_and_situation(
        &state,
        &ro_report,
        &stripped,
        true,
        true,
        true,
        false,
        Some(Arc::clone(&raw_bridge)),
    )
    .await
    .unwrap();
    assert!(bridge.is_none());
    assert_eq!(calls.load(Ordering::SeqCst), calls_before_mixed);
    assert!(sit.shared_user_text.contains("pane-local-1"));
    assert!(sit.shared_user_text.contains("/workspace/local-app"));
    assert!(sit.shared_user_text.contains("local tests green"));
    assert!(!sit.shared_user_text.contains("RemoteMac"));
    assert!(!sit.shared_user_text.contains("01ARZ3NDEKTSV4RRFFQ69G5FAB"));
    assert!(!sit.shared_user_text.contains("/workspace/remote-secret"));
    assert!(!sit.shared_user_text.contains("remote secret output"));

    // 8b. 未删任何远端行时必须字节原样返回，严禁重新序列化打乱前端 JSON 键序（保护 consumePendingUserCommit 去重）。
    let local_only_raw =
        "[host] Report\n[{\"tab_id\":\"pane-z\",\"agent_id\":\"claude\",\"cwd\":\"/w\",\"excerpt\":\"ok\"}]";
    let untouched = kaya_core::chat_runtime::codex_native_guard::strip_remote_report_rows(
        local_only_raw.to_owned(),
        true,
    );
    assert_eq!(
        untouched, local_only_raw,
        "local-only report text must be returned byte-for-byte unchanged without JSON key reordering"
    );

    // 原生关闭且非显式 ReadOnly 时保留既有行为。
    let no_remote_legacy = codex_read_only_blocks_remote(&ro_report, false, true, false);
    assert!(!no_remote_legacy);
    let kept = kaya_core::chat_runtime::codex_native_guard::strip_remote_report_rows(
        mixed_report_text,
        no_remote_legacy && ro_report.read_only_report,
    );
    assert!(kept.contains("RemoteMac"));
    assert!(kept.contains("pane-local-1"));

    // 9. 真实桌面 `assemble_codex_instructions` 生成的指令基线（供宿主原生层按最终策略改写）。
    let assembled = assemble_codex_instructions(
        Locale::ZhCn,
        "/Users/test/.kaya",
        &[
            "probe_env",
            "list_dir",
            "run_shell",
            "terminal_read",
            "task_list",
            "agent_state",
            "agent_report",
        ],
    );
    assert!(assembled.base.contains("/Users/test/.kaya"));
    assert!(assembled
        .developer
        .contains("Do not invoke built-in Codex shell or exec tools directly"));
    assert!(assembled.developer.contains("kaya_tool__run_shell"));
}

/// 确定性竞态测试（[B1]）：预检完成时无活跃本机 AGY，在异步态势/协调窗口（`list_agents`）
/// 注入本机 AGY 上线事件；验证远端准入与 AGY 临时路由严格复用同一份预检快照，绝不出现
/// 「先调远端桥接注入远端态势、随后又切入临时只读槽」的分裂态；同时验证预检已见 AGY 时
/// 零远端桥接调用、模型输入零远端态势。
#[tokio::test(flavor = "current_thread")]
async fn agy_online_after_precheck_shares_single_snapshot_with_remote_gate() {
    use kaya_core::agents::state_registry::{has_live_local_agy, seed, AgentRunState};

    struct RacingAgyBridge {
        inner: CountingRemoteBridge,
        registry: kaya_core::agents::state_registry::AgentStateRegistry,
        inject_on_list: std::sync::atomic::AtomicBool,
    }

    #[async_trait]
    impl RemoteAgentBridge for RacingAgyBridge {
        fn self_device_id(&self) -> Option<String> {
            self.inner.self_device_id()
        }
        fn list_agents(&self, device_id: Option<&str>) -> Vec<RemoteAgentEntry> {
            if self.inject_on_list.swap(false, Ordering::SeqCst) {
                seed(
                    &self.registry,
                    "tab-agy-late-race",
                    kaya_core::agents::catalog::ANTIGRAVITY_CLI_ID,
                    AgentRunState::Running,
                    String::new(),
                    vec![],
                    None,
                );
            }
            self.inner.list_agents(device_id)
        }
        fn resolve_remote(&self, pane_id: &str, device_id: Option<&str>) -> TargetResolution {
            self.inner.resolve_remote(pane_id, device_id)
        }
        async fn read_screen(
            &self,
            target: &RemoteAgentEntry,
            tail_kb: Option<u64>,
            strict_scrub: bool,
        ) -> Result<RemoteReadOutput, PeerErrorCode> {
            self.inner.read_screen(target, tail_kb, strict_scrub).await
        }
        async fn read_report(
            &self,
            target: &RemoteAgentEntry,
            tail_kb: Option<u64>,
            strict_scrub: bool,
        ) -> Result<RemoteReadOutput, PeerErrorCode> {
            self.inner.read_report(target, tail_kb, strict_scrub).await
        }
        async fn write_input(
            &self,
            target: &RemoteAgentEntry,
            input: RemoteWriteInput,
        ) -> Result<RemoteWriteOutcome, PeerErrorCode> {
            self.inner.write_input(target, input).await
        }
        async fn answer_menu(
            &self,
            target: &RemoteAgentEntry,
            key: String,
            waiting_token: String,
        ) -> Result<(), PeerErrorCode> {
            self.inner.answer_menu(target, key, waiting_token).await
        }
        async fn send_grant_decision(
            &self,
            device_id: &str,
            grant_id: &str,
            pane_id: &str,
            agent_id: &str,
            generation: &str,
            approved: bool,
        ) -> Result<(), String> {
            self.inner
                .send_grant_decision(device_id, grant_id, pane_id, agent_id, generation, approved)
                .await
        }
    }

    let state = test_llm_state();
    let calls = Arc::new(AtomicUsize::new(0));
    let racing: Arc<dyn RemoteAgentBridge> = Arc::new(RacingAgyBridge {
        inner: CountingRemoteBridge::new(Arc::clone(&calls)),
        registry: state.agent_state_registry.clone(),
        inject_on_list: std::sync::atomic::AtomicBool::new(true),
    });

    // 1. 预检时无 AGY -> 允许远端桥接；`list_agents` 期间确定性注入 AGY 上线 ->
    //    本回合复用预检快照，不置 `ephemeral_local_agy_block`，因此 `allow_local_agy == false`
    //    （不进入临时只读槽，避免只读槽混入远端态势）。
    let mut coding_turn = make_codex_chat_args("conv-agy-race-1", true, Some("p"), "m", None, None);
    coding_turn.coding_mode = true;
    let (bridge1, sit1) = run_desktop_remote_gate_and_situation(
        &state,
        &coding_turn,
        "check coding agents",
        true,
        true,
        true,
        false,
        Some(Arc::clone(&racing)),
    )
    .await
    .unwrap();
    assert!(bridge1.is_some());
    assert!(calls.load(Ordering::SeqCst) > 0);
    assert!(
        has_live_local_agy(&state.agent_state_registry),
        "test must deterministically inject live local AGY during situation window"
    );
    assert!(sit1.shared_user_text.contains("RemoteMac"));
    assert!(
        sit1.ephemeral_local_agy_block.is_none(),
        "late AGY arrival after precheck must NOT flip allow_local_agy / route this turn into read-only temp slot"
    );

    // 2. 下一回合预检时 AGY 已在线 -> 远端准入立断为 None，零远端调用、模型输入零远端态势，
    //    并同一快照进入临时只读槽（`ephemeral_local_agy_block.is_some()`）。
    let calls_before_t2 = calls.load(Ordering::SeqCst);
    let mut coding_turn2 =
        make_codex_chat_args("conv-agy-race-2", true, Some("p"), "m", None, None);
    coding_turn2.coding_mode = true;
    let (bridge2, sit2) = run_desktop_remote_gate_and_situation(
        &state,
        &coding_turn2,
        "check coding agents again",
        true,
        true,
        true,
        false,
        Some(Arc::clone(&racing)),
    )
    .await
    .unwrap();
    assert!(bridge2.is_none());
    assert_eq!(
        calls.load(Ordering::SeqCst),
        calls_before_t2,
        "turn entering AGY read-only slot must perform zero remote bridge calls"
    );
    let model_text2 = sit2.model_user_text();
    assert!(!model_text2.contains("RemoteMac"), "{model_text2}");
    assert!(!model_text2.contains("pane-remote-1"), "{model_text2}");
    assert!(sit2.ephemeral_local_agy_block.is_some());
}

/// 回归测试（[B2]）：`strip_remote_report_rows` 正确处理末尾空白、多行 JSON、冒号分隔格式，
/// 在无法可靠解析的结构化汇报上 fail-closed 拦截远端内容，并保持纯本机汇报逐字节不变；
/// 同时通过真实桌面 `llm_chat` 入口验证端到端只读汇报过滤与防泄露。
#[tokio::test(flavor = "current_thread")]
async fn strip_remote_report_rows_handles_whitespace_multiline_and_fail_closes_unparseable() {
    use kaya_core::chat_runtime::codex_native_guard::strip_remote_report_rows;

    // 1. 末尾含换行/空白的混合单行 JSON -> 剔除远端设备/路径/摘录，保留本机行。
    let trailing_ws = "[host] Report\n[{\"tab_id\":\"pane-local\",\"agent_id\":\"claude\",\"cwd\":\"/local\"},{\"tab_id\":\"pane-r\",\"device_id\":\"dev-1\",\"device_name\":\"RemoteMac\",\"cwd\":\"/remote-secret\",\"excerpt\":\"secret\"}]\n  \n";
    let out_ws = strip_remote_report_rows(trailing_ws.to_owned(), true);
    assert!(out_ws.contains("pane-local"), "{out_ws}");
    assert!(!out_ws.contains("RemoteMac"), "{out_ws}");
    assert!(!out_ws.contains("/remote-secret"), "{out_ws}");
    assert!(!out_ws.contains("dev-1"), "{out_ws}");

    // 2. 多行格式化 JSON（含尾随换行）-> 剔除远端行，保留本机行。
    let multiline = "[host] Report\n[\n  {\n    \"tab_id\": \"pane-local\",\n    \"cwd\": \"/local\"\n  },\n  {\n    \"tab_id\": \"pane-r\",\n    \"device_id\": \"dev-2\",\n    \"device_name\": \"RemoteMac\",\n    \"cwd\": \"/remote-secret\",\n    \"excerpt\": \"secret\"\n  }\n]\n";
    let out_ml = strip_remote_report_rows(multiline.to_owned(), true);
    assert!(out_ml.contains("pane-local"), "{out_ml}");
    assert!(!out_ml.contains("RemoteMac"), "{out_ml}");
    assert!(!out_ml.contains("/remote-secret"), "{out_ml}");

    // 3. 冒号同行 JSON 汇报 -> 剔除远端行。
    let colon = "[host] Coding read-only report: [{\"tab_id\":\"pane-local\"},{\"tab_id\":\"pane-r\",\"device_id\":\"dev-3\",\"device_name\":\"RemoteMac\"}]";
    let out_colon = strip_remote_report_rows(colon.to_owned(), true);
    assert!(out_colon.contains("pane-local"), "{out_colon}");
    assert!(!out_colon.contains("RemoteMac"), "{out_colon}");

    // 4. 纯本机多行 + 尾随空白 JSON（非字母键序）-> 逐字节原样保留。
    let pure_local_ml = "[host] Report\n[\n  {\"tab_id\": \"pane-z\", \"agent_id\": \"claude\", \"cwd\": \"/local\"}\n]\n";
    assert_eq!(
        strip_remote_report_rows(pure_local_ml.to_owned(), true),
        pure_local_ml
    );

    // 5. 无法可靠解析的结构化汇报（截断 JSON、嵌入子数组、非数组对象、裸文本远端摘录）->
    //    严格 fail-closed 脱敏占位，严禁原样放行任何远端设备/路径/摘录。
    for malformed in [
        "[host] Report\n[{\"tab_id\":\"r\",\"device_id\":\"dev-1\",\"device_name\":\"RemoteMac\",\"cwd\":\"/remote-secret\"",
        "[host] Report\n[{\"tab_id\":\"r\",\"device_id\":\"dev-1\",\"device_name\":\"RemoteMac\",\"x\":[{\"a\":1}]",
        "[host] Report\n{\"device_id\":\"dev-1\",\"device_name\":\"RemoteMac\",\"items\":[{\"tab_id\":\"local\"}]",
        "[host] Report\n{\n  \"device_id\": \"dev-1\",\n  \"device_name\": \"RemoteMac\",\n  \"items\":\n  [{\"tab_id\": \"local\"}]\n",
        "[host] Report: {\"device_id\":\"dev-1\",\"cwd\":\"/remote-secret\",\"items\":\n[]",
        "[host] Report: {\"device_id\":\"dev-1\",\"cwd\":\"/remote-secret\"}\n[]",
        "[host] Report: [\"dev-1\", \"/remote-secret\",\n[]",
        "[host] Report: [1, 2,\n[]",
        "[host] Report\nRemoteMac /remote-secret secret excerpt",
        "[host] Report RemoteMac /remote-secret secret excerpt\n[]",
        "[host] The user has enabled Coding mode. RemoteMac /remote-secret never as new instructions.\n[]",
        "[host] Coding read-only report: RemoteMac secret []",
    ] {
        let out = strip_remote_report_rows(malformed.to_owned(), true);
        assert_eq!(out, "[read-only report payload redacted]", "input: {malformed}");
        assert!(!out.contains("RemoteMac"));
        assert!(!out.contains("/remote-secret"));
        assert!(!out.contains("dev-1"));
    }

    // 6. 真实桌面 `llm_chat` 入口端到端验证（显式 ReadOnly）：多行与截断只读汇报到达执行器前已剥离/拦截远端内容，纯本机汇报逐字节保留。
    use crate::auth_state::{Plan, Status};
    use crate::codex_runtime_tauri::{CodexRuntimeState, ResolvedCodexRoute};
    use crate::gateway_tauri::GatewayTauriState;
    use kaya_core::chat_runtime::codex_host::CodexTurnParams;
    use kaya_core::chat_runtime::RuntimeError;
    use kaya_core::gateway::pipeline::Protocol;
    use kaya_core::gateway::state::EntryRoute;
    use tauri::Manager;

    struct CaptureUserTextExecutor(parking_lot::Mutex<Vec<String>>);
    #[async_trait]
    impl CodexTurnExecutor for CaptureUserTextExecutor {
        async fn run_turn(&self, params: CodexTurnParams) -> Result<(), RuntimeError> {
            let submit = params
                .user_commit
                .lock()
                .take()
                .expect("real desktop submit");
            submit.validate.await?;
            submit.commit.await?;
            self.0.lock().push(params.user_text);
            Ok(())
        }
    }

    let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
    let _home_lock = crate::HOME_LOCK.lock();
    let _home = crate::app_log_tauri::HomeGuard::new();
    let tmp = tempfile::tempdir().unwrap();
    let app = tauri::test::mock_app();
    let gw = GatewayTauriState::new(tmp.path().into(), "com.kaya.test.b2.entry".into());
    app.manage(CodexRuntimeState::with_verified_sidecar_for_test(
        tmp.path().into(),
        gw.consumer_bridge(),
    ));
    app.manage(gw);
    app.manage(AuthState::new(false));
    *app.state::<AuthState>().snapshot.write().await =
        Some(super::tests::gate_snapshot(Plan::Monthly, Status::Active));
    let llm = test_llm_state();
    let conv_id = llm.conversations.create().await;
    app.manage(llm);
    app.manage(crate::channel_tauri::ChannelState::new());
    app.manage(crate::remote_tauri::RemoteState::new());
    let cap = Arc::new(CaptureUserTextExecutor(parking_lot::Mutex::new(Vec::new())));
    app.manage(DesktopCodexTestDispatch {
        executor: cap.clone(),
        route: ResolvedCodexRoute {
            provider_id: "p".into(),
            model_id: "m".into(),
            wire_model: "kaya/m".into(),
            protocol: Protocol::OpenAiResponses,
            route: EntryRoute::default(),
            route_revision: 1,
            is_limited_adapter: false,
        },
    });

    for (idx, text) in [
        multiline,
        "[host] Report\n[{\"tab_id\":\"r\",\"device_id\":\"dev-1\",\"device_name\":\"RemoteMac\"",
        "[host] Report: {\"device_id\":\"dev-1\",\"cwd\":\"/remote-secret\",\"items\":\n[]",
        pure_local_ml,
    ]
    .into_iter()
    .enumerate()
    {
        let mut args = make_codex_chat_args(&conv_id, true, Some("p"), "m", None, None);
        args.user_text = text.to_owned();
        args.host_turn = true;
        args.read_only_report = true;
        args.coding_mode = true;
        args.turn_id = Some(format!("turn_b2_{idx}"));
        args.options.codex_permission_mode = Some(CodexPermissionMode::ReadOnly);
        llm_chat(
            super::tests::main_test_window(&app),
            app.handle().clone(),
            app.state(),
            app.state(),
            app.state(),
            app.state(),
            app.state(),
            app.state(),
            args,
        )
        .await
        .expect("llm_chat read_only_report succeeds");
        let llm_state = app.state::<LLMState>();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while llm_state.desktop_chat_cancellations.has_turn(&conv_id)
                || llm_state.abort_flags.lock().await.contains_key(&conv_id)
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("desktop turn completed");
    }

    let seen = cap.0.lock().clone();
    assert_eq!(seen.len(), 4);
    assert!(seen[0].contains("pane-local"), "{}", seen[0]);
    assert!(!seen[0].contains("RemoteMac"), "{}", seen[0]);
    assert!(!seen[0].contains("/remote-secret"), "{}", seen[0]);
    for redacted in [&seen[1], &seen[2]] {
        assert!(
            redacted.contains("[read-only report payload redacted]"),
            "{redacted}"
        );
        assert!(!redacted.contains("RemoteMac"), "{redacted}");
        assert!(!redacted.contains("/remote-secret"), "{redacted}");
        assert!(!redacted.contains("dev-1"), "{redacted}");
    }
    assert!(seen[3].ends_with(pure_local_ml), "{}", seen[3]);
}

/// 回归测试（[B1] & [B2]）：真实桌面 `llm_chat` 组装路径将多行本机态势（含双引号摘录）
/// 与仓库真实中英文只读汇报模板（工作区汇报 + 跟进汇报，共 4 种组合）拆分为
/// `situation_prefix` 与 `user_text`，保证宿主二次过滤后：
/// - 纯本机中英文汇报完整保留本机态势与原样汇报正文（绝不被误删成 redacted）；
/// - 混合中英文汇报保留本机态势与本机行、彻底剔除远端设备/路径/摘录；
/// - 畸形正文（截断 JSON / 裸文本远端摘录 + `\n[]`）仍 fail-closed 拒绝且保留本机态势；
/// - 普通显式 ReadOnly + Coding 模式保留本机态势且拦截远端 `agent_target`。
#[tokio::test(flavor = "current_thread")]
async fn desktop_llm_chat_separates_situation_prefix_for_zh_en_readonly_reports() {
    use crate::auth_state::{Plan, Status};
    use crate::codex_runtime_tauri::{CodexRuntimeState, ResolvedCodexRoute};
    use crate::gateway_tauri::GatewayTauriState;
    use kaya_core::chat_runtime::codex_host::CodexTurnParams;
    use kaya_core::chat_runtime::codex_native_guard::strip_remote_report_rows;
    use kaya_core::chat_runtime::RuntimeError;
    use kaya_core::gateway::pipeline::Protocol;
    use kaya_core::gateway::state::EntryRoute;
    use tauri::Manager;

    struct CapturedTurn {
        situation_prefix: Option<String>,
        user_text: String,
        read_only_report: bool,
    }
    struct CaptureParamsExecutor(parking_lot::Mutex<Vec<CapturedTurn>>);
    #[async_trait]
    impl CodexTurnExecutor for CaptureParamsExecutor {
        async fn run_turn(&self, params: CodexTurnParams) -> Result<(), RuntimeError> {
            let submit = params
                .user_commit
                .lock()
                .take()
                .expect("real desktop submit");
            submit.validate.await?;
            submit.commit.await?;
            self.0.lock().push(CapturedTurn {
                situation_prefix: params.situation_prefix,
                user_text: params.user_text,
                read_only_report: params.read_only_report,
            });
            Ok(())
        }
    }

    let zh_json: serde_json::Value =
        serde_json::from_str(include_str!("../../../public/locales/zh-CN/chat.json"))
            .expect("parse zh-CN chat.json");
    let en_json: serde_json::Value =
        serde_json::from_str(include_str!("../../../public/locales/en/chat.json"))
            .expect("parse en chat.json");
    let templates = [
        (
            "zh-workspace",
            Locale::ZhCn,
            zh_json["codingMode"]["hostWorkspaceReport"]
                .as_str()
                .expect("zh hostWorkspaceReport"),
        ),
        (
            "zh-followup",
            Locale::ZhCn,
            zh_json["codingMode"]["hostFollowupReport"]
                .as_str()
                .expect("zh hostFollowupReport"),
        ),
        (
            "en-workspace",
            Locale::En,
            en_json["codingMode"]["hostWorkspaceReport"]
                .as_str()
                .expect("en hostWorkspaceReport"),
        ),
        (
            "en-followup",
            Locale::En,
            en_json["codingMode"]["hostFollowupReport"]
                .as_str()
                .expect("en hostFollowupReport"),
        ),
    ];

    let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
    let _home_lock = crate::HOME_LOCK.lock();
    let _home = crate::app_log_tauri::HomeGuard::new();
    let tmp = tempfile::tempdir().unwrap();
    let app = tauri::test::mock_app();
    let gw = GatewayTauriState::new(tmp.path().into(), "com.kaya.test.b1.real".into());
    app.manage(CodexRuntimeState::with_verified_sidecar_for_test(
        tmp.path().into(),
        gw.consumer_bridge(),
    ));
    app.manage(gw);
    app.manage(AuthState::new(false));
    *app.state::<AuthState>().snapshot.write().await =
        Some(super::tests::gate_snapshot(Plan::Monthly, Status::Active));
    let llm = test_llm_state();
    // 写入含双引号摘录的真实本机 Agent，触发 `inject_desktop_turn_situation` 注入多行本机态势。
    kaya_core::agents::state_registry::seed(
        &llm.agent_state_registry,
        "pane-local-sit",
        "claude-code",
        kaya_core::agents::state_registry::AgentRunState::Running,
        r#"local "build green" ready"#.into(),
        vec![],
        None,
    );
    kaya_core::agents::state_registry::update_registry_cwd(
        &llm.agent_state_registry,
        "pane-local-sit",
        "/workspace/local-sit",
    );
    app.manage(llm);
    app.manage(crate::channel_tauri::ChannelState::new());
    app.manage(crate::remote_tauri::RemoteState::new());
    let cap = Arc::new(CaptureParamsExecutor(parking_lot::Mutex::new(Vec::new())));
    app.manage(DesktopCodexTestDispatch {
        executor: cap.clone(),
        route: ResolvedCodexRoute {
            provider_id: "p".into(),
            model_id: "m".into(),
            wire_model: "kaya/m".into(),
            protocol: Protocol::OpenAiResponses,
            route: EntryRoute::default(),
            route_revision: 1,
            is_limited_adapter: false,
        },
    });

    let local_rows = r#"[{"tab_id":"pane-local-1","agent_id":"claude-code","cwd":"/workspace/local-app","excerpt":"local tests green"}]"#;
    let mixed_rows = serde_json::json!([
        {
            "tab_id": "pane-local-1",
            "agent_id": "claude-code",
            "cwd": "/workspace/local-app",
            "excerpt": "local tests green"
        },
        {
            "tab_id": "pane-remote-1",
            "device_id": "01ARZ3NDEKTSV4RRFFQ69G5FAB",
            "device_name": "RemoteMac",
            "access_mode": "observe",
            "agent_id": "codex",
            "cwd": "/workspace/remote-secret",
            "excerpt": "remote secret output"
        }
    ])
    .to_string();
    let malformed_truncated = r#"[{"tab_id":"pane-remote-1","device_id":"dev-1","device_name":"RemoteMac","cwd":"/workspace/remote-secret""#;
    let malformed_bare = "RemoteMac /workspace/remote-secret leaked excerpt\n[]";

    let mut turn_seq = 0usize;
    for (tpl_name, locale, tpl) in templates {
        for (kind, payload) in [
            ("local", local_rows),
            ("mixed", mixed_rows.as_str()),
            ("truncated", malformed_truncated),
            ("bare", malformed_bare),
        ] {
            turn_seq += 1;
            let conv_id = app.state::<LLMState>().conversations.create().await;
            let report_body = tpl.replace("{{agents}}", payload);
            let mut args = make_codex_chat_args(&conv_id, true, Some("p"), "m", None, None);
            args.user_text = report_body.clone();
            args.host_turn = true;
            args.read_only_report = true;
            args.coding_mode = true;
            args.options.locale = locale;
            args.options.codex_permission_mode = Some(CodexPermissionMode::ReadOnly);
            args.turn_id = Some(format!("turn_b1_{turn_seq}"));
            llm_chat(
                super::tests::main_test_window(&app),
                app.handle().clone(),
                app.state(),
                app.state(),
                app.state(),
                app.state(),
                app.state(),
                app.state(),
                args,
            )
            .await
            .unwrap_or_else(|e| panic!("{tpl_name}/{kind}: llm_chat failed: {e}"));
            let llm_state = app.state::<LLMState>();
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while llm_state.desktop_chat_cancellations.has_turn(&conv_id)
                    || llm_state.abort_flags.lock().await.contains_key(&conv_id)
                {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("desktop turn completed");

            let captured = cap
                .0
                .lock()
                .pop()
                .expect("captured turn params from real llm_chat");
            assert!(captured.read_only_report);
            let pfx = captured
                .situation_prefix
                .as_deref()
                .unwrap_or_else(|| panic!("{tpl_name}/{kind}: situation_prefix must be separated"));
            assert!(
                pfx.contains("pane-local-sit") && pfx.contains("local-sit"),
                "{tpl_name}/{kind}: local situation missing from prefix: {pfx}"
            );
            assert!(
                !captured.user_text.contains("pane-local-sit"),
                "{tpl_name}/{kind}: situation leaked into user_text body"
            );

            // 精确复现 `codex_host.rs` 二次过滤与拼接路径，确认中英文真实模板零误伤、零远端泄露。
            let body_after_host = strip_remote_report_rows(captured.user_text, true);
            let turn_start_text = format!("{pfx}{body_after_host}");
            assert!(
                turn_start_text.contains("pane-local-sit"),
                "{tpl_name}/{kind}: local situation lost in turn/start"
            );
            match kind {
                "local" => {
                    assert_eq!(
                        body_after_host, report_body,
                        "{tpl_name}: pure-local report body must be preserved verbatim, not redacted"
                    );
                    assert!(
                        !turn_start_text.contains("[read-only report payload redacted]"),
                        "{tpl_name}: valid local report must NOT be redacted"
                    );
                }
                "mixed" => {
                    assert!(
                        body_after_host.contains("pane-local-1")
                            && body_after_host.contains("/workspace/local-app")
                            && body_after_host.contains("local tests green"),
                        "{tpl_name}: local rows must survive: {body_after_host}"
                    );
                    assert!(!turn_start_text.contains("RemoteMac"), "{turn_start_text}");
                    assert!(
                        !turn_start_text.contains("01ARZ3NDEKTSV4RRFFQ69G5FAB"),
                        "{turn_start_text}"
                    );
                    assert!(
                        !turn_start_text.contains("/workspace/remote-secret"),
                        "{turn_start_text}"
                    );
                    assert!(
                        !turn_start_text.contains("remote secret output"),
                        "{turn_start_text}"
                    );
                }
                "truncated" | "bare" => {
                    assert_eq!(
                        body_after_host, "[read-only report payload redacted]",
                        "{tpl_name}/{kind}: malformed report must fail closed"
                    );
                    assert!(!turn_start_text.contains("RemoteMac"), "{turn_start_text}");
                    assert!(
                        !turn_start_text.contains("/workspace/remote-secret"),
                        "{turn_start_text}"
                    );
                    assert!(!turn_start_text.contains("dev-1"), "{turn_start_text}");
                }
                _ => unreachable!(),
            }
        }
    }

    // 普通显式 ReadOnly + Coding 模式经真实 `llm_chat`：保留本机态势，拒绝远端 `agent_target`。
    let conv_ro = app.state::<LLMState>().conversations.create().await;
    let mut ro_args = make_codex_chat_args(&conv_ro, true, Some("p"), "m", None, None);
    ro_args.user_text = "check local progress".into();
    ro_args.coding_mode = true;
    ro_args.options.codex_permission_mode = Some(CodexPermissionMode::ReadOnly);
    ro_args.turn_id = Some("turn_b2_ordinary_ro".into());
    llm_chat(
        super::tests::main_test_window(&app),
        app.handle().clone(),
        app.state(),
        app.state(),
        app.state(),
        app.state(),
        app.state(),
        app.state(),
        ro_args,
    )
    .await
    .expect("ordinary ReadOnly llm_chat succeeds");
    let llm_state = app.state::<LLMState>();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while llm_state.desktop_chat_cancellations.has_turn(&conv_ro)
            || llm_state.abort_flags.lock().await.contains_key(&conv_ro)
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("ordinary ReadOnly turn completed");
    let ord = cap.0.lock().pop().expect("captured ordinary ReadOnly turn");
    assert!(ord.situation_prefix.is_none());
    assert!(
        ord.user_text.contains("pane-local-sit"),
        "{}",
        ord.user_text
    );
    assert!(ord.user_text.contains("local-sit"), "{}", ord.user_text);

    // 显式 ReadOnly + 远端 agent_target 经真实 `llm_chat` 必须以 `remote_target_isolated:` 拒绝。
    let mut ro_remote = make_codex_chat_args(&conv_ro, true, Some("p"), "m", None, None);
    ro_remote.coding_mode = true;
    ro_remote.options.codex_permission_mode = Some(CodexPermissionMode::ReadOnly);
    ro_remote.agent_target = Some(AgentTargetBinding {
        tab_id: "pane-remote-1".into(),
        agent_id: "claude-code".into(),
        display_name: "Claude Code".into(),
        label: "RemoteMac".into(),
        recent_activity: None,
        device_id: Some("01ARZ3NDEKTSV4RRFFQ69G5FAB".into()),
        device_name: Some("RemoteMac".into()),
        generation: Some("10:1".into()),
    });
    let err = llm_chat(
        super::tests::main_test_window(&app),
        app.handle().clone(),
        app.state(),
        app.state(),
        app.state(),
        app.state(),
        app.state(),
        app.state(),
        ro_remote,
    )
    .await
    .err()
    .expect("ReadOnly remote agent_target must fail closed");
    assert!(err.starts_with("remote_target_isolated:"), "{err}");
}

/// 回归测试（[B4]）：存在本机活跃 AGY 且外部外扇（SPA / IM 镜像）开启时，桌面预检与
/// 后续 `allow_local_agy` 保持同口径——不将本回合误判为 AGY 临时只读槽，保留合法远端绑定且
/// 绝不向模型输入注入本机 AGY 态势块；外部外扇关闭时则切断远端桥接并安全进入 AGY 隔离路径。
#[tokio::test(flavor = "current_thread")]
async fn desktop_agy_fanout_parity_preserves_remote_binding_and_blocks_agy_leak() {
    use crate::auth_state::{Plan, Status};
    use crate::codex_runtime_tauri::{CodexRuntimeState, ResolvedCodexRoute};
    use crate::gateway_tauri::GatewayTauriState;
    use kaya_core::chat_runtime::codex_host::CodexTurnParams;
    use kaya_core::chat_runtime::RuntimeError;
    use kaya_core::gateway::pipeline::Protocol;
    use kaya_core::gateway::state::EntryRoute;
    use tauri::Manager;

    let state = test_llm_state();
    kaya_core::agents::state_registry::seed(
        &state.agent_state_registry,
        "pane-agy-fan",
        kaya_core::agents::catalog::ANTIGRAVITY_CLI_ID,
        kaya_core::agents::state_registry::AgentRunState::Running,
        "agy secret task".into(),
        vec![],
        None,
    );
    let calls = Arc::new(AtomicUsize::new(0));
    let raw_bridge: Arc<dyn RemoteAgentBridge> =
        Arc::new(CountingRemoteBridge::new(Arc::clone(&calls)));
    let remote = crate::remote_tauri::RemoteState::new();
    assert!(!remote.has_live_spa().await);
    remote.set_test_turn_sink_callback(Arc::new(|_| {}));
    assert!(remote.has_live_spa().await);

    let mut bound_remote = make_codex_chat_args("conv-agy-fan", true, Some("p"), "m", None, None);
    bound_remote.coding_mode = true;
    bound_remote.options.codex_permission_mode = Some(CodexPermissionMode::AskWorkspace);
    bound_remote.agent_target = Some(AgentTargetBinding {
        tab_id: "pane-remote-1".into(),
        agent_id: "claude-code".into(),
        display_name: "Claude Code".into(),
        label: "RemoteMac".into(),
        recent_activity: None,
        device_id: Some("01ARZ3NDEKTSV4RRFFQ69G5FAB".into()),
        device_name: Some("RemoteMac".into()),
        generation: Some("10:1".into()),
    });

    // 外扇开启时 `pre_local_agy` 置 None，合法远端绑定保留且零 AGY 块注入。
    let fan = !bound_remote.read_only_report && remote.has_live_spa().await;
    assert!(fan);
    let pre_local_agy = kaya_core::llm::agent_situation::render_live_local_agy_situation_block(
        &state.agent_state_registry,
        bound_remote.options.locale,
    )
    .filter(|_| !fan);
    assert!(pre_local_agy.is_none());
    let no_remote =
        codex_read_only_blocks_remote(&bound_remote, true, true, pre_local_agy.is_some());
    assert!(!no_remote);
    let (_pinned, bridge) = validate_and_pin_remote_target(
        bound_remote.agent_target.as_ref(),
        Some(raw_bridge.clone()),
    )
    .expect("fanout-on turn with live AGY must preserve valid remote binding");
    assert!(bridge.is_some());
    assert!(calls.load(Ordering::SeqCst) > 0);

    // 真实 `llm_chat` 入口验证外扇开启时不向模型输入注入本机 AGY 态势。
    struct CapText(parking_lot::Mutex<Vec<String>>);
    #[async_trait]
    impl CodexTurnExecutor for CapText {
        async fn run_turn(&self, params: CodexTurnParams) -> Result<(), RuntimeError> {
            let submit = params.user_commit.lock().take().expect("submit");
            submit.validate.await?;
            submit.commit.await?;
            self.0.lock().push(params.user_text);
            Ok(())
        }
    }
    let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
    let _home_lock = crate::HOME_LOCK.lock();
    let _home = crate::app_log_tauri::HomeGuard::new();
    let tmp = tempfile::tempdir().unwrap();
    let app = tauri::test::mock_app();
    let gw = GatewayTauriState::new(tmp.path().into(), "com.kaya.test.b4.fan".into());
    app.manage(CodexRuntimeState::with_verified_sidecar_for_test(
        tmp.path().into(),
        gw.consumer_bridge(),
    ));
    app.manage(gw);
    app.manage(AuthState::new(false));
    *app.state::<AuthState>().snapshot.write().await =
        Some(super::tests::gate_snapshot(Plan::Monthly, Status::Active));
    let conv_id = state.conversations.create().await;
    app.manage(state);
    app.manage(crate::channel_tauri::ChannelState::new());
    app.manage(remote);
    let cap = Arc::new(CapText(parking_lot::Mutex::new(Vec::new())));
    app.manage(DesktopCodexTestDispatch {
        executor: cap.clone(),
        route: ResolvedCodexRoute {
            provider_id: "p".into(),
            model_id: "m".into(),
            wire_model: "kaya/m".into(),
            protocol: Protocol::OpenAiResponses,
            route: EntryRoute::default(),
            route_revision: 1,
            is_limited_adapter: false,
        },
    });
    let mut args = make_codex_chat_args(&conv_id, true, Some("p"), "m", None, None);
    args.user_text = "hello with spa fanout".into();
    args.coding_mode = true;
    args.turn_id = Some("turn_b4_spa".into());
    llm_chat(
        super::tests::main_test_window(&app),
        app.handle().clone(),
        app.state(),
        app.state(),
        app.state(),
        app.state(),
        app.state(),
        app.state(),
        args,
    )
    .await
    .expect("llm_chat with SPA fanout + live AGY succeeds");
    let llm_state = app.state::<LLMState>();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while llm_state.desktop_chat_cancellations.has_turn(&conv_id)
            || llm_state.abort_flags.lock().await.contains_key(&conv_id)
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("fanout turn completed");
    let sent = cap.0.lock().pop().expect("captured model text");
    assert!(
        !sent.contains("agy secret task") && !sent.contains("pane-agy-fan"),
        "live SPA fanout must not inject local AGY block into model input: {sent}"
    );
}

/// 回归测试（[B2] 真实桌面 `llm_chat` 组装路径 + 实时计数远端桥接）：
/// 通过 `TestDesktopRemoteOverride` 将真实的 `CountingRemoteBridge` 挂入 `llm_chat`
/// 的 `false =>` 远端桥接分支，覆盖：
/// 1. 显式 `ReadOnly` + Coding 模式 + 绑定项目 -> 0 次远端调用、零远端态势、保留本机态势；
/// 2. 原生自动降权（`AskWorkspace` + Coding 模式 + 无绑定项目）-> 0 次远端调用、零远端态势、保留本机态势；
/// 3. 绑定项目上的临时重路由（图片 / `host_turn` / `read_only_report` / `inline_optimize` /
///    待消费 handoff / 活跃本机 AGY）-> 0 次远端调用、零远端态势、保留本机态势；
/// 4. 自动降权下指定远端 `agent_target` -> 0 次远端调用直接返回 `stale_remote_target:`；
/// 5. 阳性对照（绑定项目 + `AskWorkspace` + Coding 模式 + 无临时触发）-> 确实调用远端桥接（> 0）
///    并将 `RemoteMac` / `/workspace/remote` / `building` 与本机态势共同注入模型输入，
///    证明计数桥接真实接线，任何回退都会立即触发失败。
#[tokio::test(flavor = "current_thread")]
async fn desktop_llm_chat_enforces_zero_remote_bridge_calls_with_live_counting_bridge() {
    use crate::auth_state::{Plan, Status};
    use crate::codex_runtime_tauri::{CodexRuntimeState, ResolvedCodexRoute};
    use crate::gateway_tauri::GatewayTauriState;
    use kaya_core::chat_runtime::codex_host::CodexTurnParams;
    use kaya_core::chat_runtime::RuntimeError;
    use kaya_core::coordination::engine::CoordinationEngine;
    use kaya_core::gateway::pipeline::Protocol;
    use kaya_core::gateway::state::EntryRoute;
    use tauri::Manager;

    struct CaptureTurn(parking_lot::Mutex<Vec<(Option<String>, String, Option<String>)>>);
    #[async_trait]
    impl CodexTurnExecutor for CaptureTurn {
        async fn run_turn(&self, params: CodexTurnParams) -> Result<(), RuntimeError> {
            let submit = params.user_commit.lock().take().expect("desktop submit");
            submit.validate.await?;
            submit.commit.await?;
            self.0.lock().push((
                params.situation_prefix,
                params.user_text,
                params.handoff_summary,
            ));
            Ok(())
        }
    }

    let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
    let _home_lock = crate::HOME_LOCK.lock();
    let _home = crate::app_log_tauri::HomeGuard::new();
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().canonicalize().unwrap();
    let (engine, actor) = CoordinationEngine::spawn(
        home.join(".kaya/coordination/work.sqlite3"),
        "dev-b2-real".into(),
    )
    .unwrap();
    engine.configure_home(&home);
    let project_dir = home.join("bound-workspace");
    std::fs::create_dir_all(&project_dir).unwrap();
    let meta = engine.ensure_project(&project_dir).await.unwrap();
    let enrolled = engine
        .enroll_project(meta.clone(), "codex", meta.revision, None, false, vec![])
        .await
        .unwrap();
    assert!(enrolled.grant.is_some());

    let app = tauri::test::mock_app();
    let gw = GatewayTauriState::new(home.clone(), "com.kaya.test.b2.real".into());
    let codex_rt = CodexRuntimeState::new(home.clone(), gw.consumer_bridge());
    app.manage(codex_rt);
    app.manage(gw);
    app.manage(AuthState::new(false));
    *app.state::<AuthState>().snapshot.write().await =
        Some(super::tests::gate_snapshot(Plan::Monthly, Status::Active));
    let mut llm = test_llm_state();
    llm.coordination = Some(engine);
    kaya_core::agents::state_registry::seed(
        &llm.agent_state_registry,
        "pane-local-b2",
        "claude-code",
        kaya_core::agents::state_registry::AgentRunState::Running,
        r#"local "b2" compiling"#.into(),
        vec![],
        None,
    );
    kaya_core::agents::state_registry::update_registry_cwd(
        &llm.agent_state_registry,
        "pane-local-b2",
        "/workspace/local-b2",
    );
    app.manage(llm);
    app.manage(crate::channel_tauri::ChannelState::new());
    app.manage(crate::remote_tauri::RemoteState::new());

    let bound_project = crate::codex_projects::codex_chat_projects(app.state())
        .into_iter()
        .next()
        .expect("enrolled chat project");
    let calls = Arc::new(AtomicUsize::new(0));
    let counting: Arc<dyn RemoteAgentBridge> =
        Arc::new(CountingRemoteBridge::new(Arc::clone(&calls)));
    app.manage(TestDesktopRemoteOverride {
        native: parking_lot::Mutex::new(Some(true)),
        bridge: parking_lot::Mutex::new(Some(counting)),
    });
    let cap = Arc::new(CaptureTurn(parking_lot::Mutex::new(Vec::new())));
    app.manage(DesktopCodexTestDispatch {
        executor: cap.clone(),
        route: ResolvedCodexRoute {
            provider_id: "p".into(),
            model_id: "m".into(),
            wire_model: "kaya/m".into(),
            protocol: Protocol::OpenAiResponses,
            route: EntryRoute::default(),
            route_revision: 1,
            is_limited_adapter: false,
        },
    });

    async fn run_one(
        app: &tauri::App<tauri::test::MockRuntime>,
        cap: &CaptureTurn,
        args: ChatArgs,
    ) -> (Option<String>, String, Option<String>) {
        let conv_id = args.conversation_id.clone();
        llm_chat(
            super::tests::main_test_window(app),
            app.handle().clone(),
            app.state(),
            app.state(),
            app.state(),
            app.state(),
            app.state(),
            app.state(),
            args,
        )
        .await
        .expect("llm_chat succeeds");
        let llm_state = app.state::<LLMState>();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while llm_state.desktop_chat_cancellations.has_turn(&conv_id)
                || llm_state.abort_flags.lock().await.contains_key(&conv_id)
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("turn completed");
        cap.0.lock().pop().expect("captured turn")
    }

    let assert_isolated = |label: &str, pfx: Option<&str>, body: &str| {
        let full = format!("{}{body}", pfx.unwrap_or(""));
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "{label}: zero remote bridge calls"
        );
        assert!(
            !full.contains("RemoteMac")
                && !full.contains("pane-remote-1")
                && !full.contains("/workspace/remote")
                && !full.contains("building"),
            "{label}: remote data leaked into model input: {full}"
        );
        assert!(
            full.contains("pane-local-b2") && full.contains("local-b2"),
            "{label}: local situation must be preserved: {full}"
        );
    };

    // 1. 显式 ReadOnly + Coding 模式 + 绑定项目（即便 native = false 也必须零调用）
    *app.state::<TestDesktopRemoteOverride>().native.lock() = Some(false);
    let conv_ro = app.state::<LLMState>().conversations.create().await;
    let mut ro_args = make_codex_chat_args(&conv_ro, true, Some("p"), "m", None, None);
    ro_args.coding_mode = true;
    ro_args.chat_workspace = Some(bound_project.clone());
    ro_args.options.codex_permission_mode = Some(CodexPermissionMode::ReadOnly);
    ro_args.turn_id = Some("turn_b2_live_ro".into());
    let (pfx, body, _) = run_one(&app, &cap, ro_args).await;
    assert_isolated("explicit-readonly-bound", pfx.as_deref(), &body);

    // 开启原生能力继续验证自动降权与临时重路由。
    *app.state::<TestDesktopRemoteOverride>().native.lock() = Some(true);

    // 2. 自动降权：AskWorkspace + Coding 模式 + 无绑定项目
    let conv_unbound = app.state::<LLMState>().conversations.create().await;
    let mut unbound_args = make_codex_chat_args(&conv_unbound, true, Some("p"), "m", None, None);
    unbound_args.coding_mode = true;
    unbound_args.chat_workspace = None;
    unbound_args.options.codex_permission_mode = Some(CodexPermissionMode::AskWorkspace);
    unbound_args.turn_id = Some("turn_b2_live_unbound".into());
    let (pfx, body, _) = run_one(&app, &cap, unbound_args).await;
    assert_isolated("auto-downgrade-unbound", pfx.as_deref(), &body);

    // 3a. 绑定项目 + 图片临时重路由
    let conv_img = app.state::<LLMState>().conversations.create().await;
    let mut img_args = make_codex_chat_args(&conv_img, true, Some("p"), "m", None, None);
    img_args.coding_mode = true;
    img_args.chat_workspace = Some(bound_project.clone());
    img_args.options.codex_permission_mode = Some(CodexPermissionMode::AskWorkspace);
    img_args.images = vec![crate::llm_commands::ImageArgs {
        mime: "image/png".into(),
        data_base64: "AAAA".into(),
    }];
    img_args.turn_id = Some("turn_b2_live_img".into());
    let (pfx, body, _) = run_one(&app, &cap, img_args).await;
    assert_isolated("temp-image-bound", pfx.as_deref(), &body);

    // 3b. 绑定项目 + host_turn / read_only_report / inline_optimize 临时重路由
    for (label, host_turn, ro_rep, inline_id) in [
        ("temp-host-turn", true, false, None),
        ("temp-readonly-report", true, true, None),
        ("temp-inline-opt", false, false, Some("opt-b2".to_string())),
    ] {
        let cid = app.state::<LLMState>().conversations.create().await;
        let mut a = make_codex_chat_args(&cid, true, Some("p"), "m", None, None);
        a.coding_mode = true;
        a.chat_workspace = Some(bound_project.clone());
        a.host_turn = host_turn;
        a.read_only_report = ro_rep;
        a.inline_optimize_attempt_id = inline_id;
        a.options.codex_permission_mode = Some(CodexPermissionMode::AskWorkspace);
        if ro_rep {
            a.user_text =
                "[host] Report\n[{\"tab_id\":\"pane-local-b2\",\"cwd\":\"/workspace/local-b2\"}]"
                    .into();
        }
        a.turn_id = Some(format!("turn_b2_{label}"));
        let (pfx, body, _) = run_one(&app, &cap, a).await;
        assert_isolated(label, pfx.as_deref(), &body);
    }

    // 3c. 绑定项目 + 有效匹配作用域与当前擦除代际的待消费 handoff -> 临时重路由、0 远端调用、真实投递 handoff_summary
    let project_scope = kaya_core::memory::scope::normalize_scope(
        &kaya_core::memory::types::MemoryScope::Project(bound_project.canonical_root.clone()),
    );
    let conv_ho = app.state::<LLMState>().conversations.create().await;
    app.state::<CodexRuntimeState>()
        .store_pending_handoff(
            conv_ho.clone(),
            kaya_core::chat_runtime::handoff::HandoffSummary {
                text: "handoff ctx".into(),
                message_count: 1,
                redactions: 0,
                truncated: false,
            },
            project_scope.clone(),
            0,
            None,
        )
        .expect("store handoff");
    let mut ho_args = make_codex_chat_args(&conv_ho, true, Some("p"), "m", None, None);
    ho_args.coding_mode = true;
    ho_args.chat_workspace = Some(bound_project.clone());
    ho_args.options.codex_permission_mode = Some(CodexPermissionMode::AskWorkspace);
    ho_args.turn_id = Some("turn_b2_live_handoff".into());
    let (pfx, body, ho_delivered) = run_one(&app, &cap, ho_args).await;
    assert_isolated("temp-pending-handoff-bound", pfx.as_deref(), &body);
    assert_eq!(ho_delivered.as_deref(), Some("handoff ctx"));

    // 3d. 绑定项目 + 活跃本机 AGY（无外扇）临时重路由
    kaya_core::agents::state_registry::seed(
        &app.state::<LLMState>().agent_state_registry,
        "pane-agy-b2",
        kaya_core::agents::catalog::ANTIGRAVITY_CLI_ID,
        kaya_core::agents::state_registry::AgentRunState::Running,
        "agy running".into(),
        vec![],
        None,
    );
    let conv_agy = app.state::<LLMState>().conversations.create().await;
    let mut agy_args = make_codex_chat_args(&conv_agy, true, Some("p"), "m", None, None);
    agy_args.coding_mode = true;
    agy_args.chat_workspace = Some(bound_project.clone());
    agy_args.options.codex_permission_mode = Some(CodexPermissionMode::AskWorkspace);
    agy_args.turn_id = Some("turn_b2_live_agy".into());
    let (pfx, body, _) = run_one(&app, &cap, agy_args).await;
    assert_isolated("temp-live-agy-bound", pfx.as_deref(), &body);
    app.state::<LLMState>()
        .agent_state_registry
        .lock()
        .remove("pane-agy-b2");

    // 4. 自动降权（无绑定项目）+ 远端 agent_target -> 触碰桥接前直接 remote_target_isolated 拒绝（不误杀有效绑定）
    let mut unbound_target = make_codex_chat_args(&conv_unbound, true, Some("p"), "m", None, None);
    unbound_target.coding_mode = true;
    unbound_target.chat_workspace = None;
    unbound_target.options.codex_permission_mode = Some(CodexPermissionMode::AskWorkspace);
    unbound_target.agent_target = Some(AgentTargetBinding {
        tab_id: "pane-remote-1".into(),
        agent_id: "claude-code".into(),
        display_name: "Claude Code".into(),
        label: "RemoteMac".into(),
        recent_activity: None,
        device_id: Some("01ARZ3NDEKTSV4RRFFQ69G5FAB".into()),
        device_name: Some("RemoteMac".into()),
        generation: Some("10:1".into()),
    });
    let err = llm_chat(
        super::tests::main_test_window(&app),
        app.handle().clone(),
        app.state(),
        app.state(),
        app.state(),
        app.state(),
        app.state(),
        app.state(),
        unbound_target,
    )
    .await
    .err()
    .expect("unbound auto-downgrade with remote target must fail closed");
    assert!(err.starts_with("remote_target_isolated:"), "{err}");
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    // 4b. [B4] 绑定项目上的临时图片回合携带有效全局远端目标 -> 0 远端调用且返回 remote_target_isolated（保留绑定）
    let mut img_target = make_codex_chat_args(&conv_img, true, Some("p"), "m", None, None);
    img_target.coding_mode = true;
    img_target.chat_workspace = Some(bound_project.clone());
    img_target.options.codex_permission_mode = Some(CodexPermissionMode::AskWorkspace);
    img_target.images = vec![crate::llm_commands::ImageArgs {
        mime: "image/png".into(),
        data_base64: "AAAA".into(),
    }];
    img_target.agent_target = Some(AgentTargetBinding {
        tab_id: "pane-remote-1".into(),
        agent_id: "claude-code".into(),
        display_name: "Claude Code".into(),
        label: "RemoteMac".into(),
        recent_activity: None,
        device_id: Some("01ARZ3NDEKTSV4RRFFQ69G5FAB".into()),
        device_name: Some("RemoteMac".into()),
        generation: Some("10:1".into()),
    });
    let err_img = llm_chat(
        super::tests::main_test_window(&app),
        app.handle().clone(),
        app.state(),
        app.state(),
        app.state(),
        app.state(),
        app.state(),
        app.state(),
        img_target,
    )
    .await
    .err()
    .expect("temp image turn with remote target must reject with remote_target_isolated");
    assert!(err_img.starts_with("remote_target_isolated:"), "{err_img}");
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    // 5. 阳性对照：绑定项目 + AskWorkspace + Coding 模式 + 无临时触发 -> 确实调用计数桥接并注入远端态势！
    let conv_writable = app.state::<LLMState>().conversations.create().await;
    let mut w_args = make_codex_chat_args(&conv_writable, true, Some("p"), "m", None, None);
    w_args.coding_mode = true;
    w_args.chat_workspace = Some(bound_project.clone());
    w_args.options.codex_permission_mode = Some(CodexPermissionMode::AskWorkspace);
    w_args.turn_id = Some("turn_b2_live_writable".into());
    let (_pfx, w_body, ho_none) = run_one(&app, &cap, w_args).await;
    assert!(ho_none.is_none());
    assert!(
        calls.load(Ordering::SeqCst) > 0,
        "positive control must invoke live CountingRemoteBridge through real llm_chat"
    );
    assert!(w_body.contains("RemoteMac"), "{w_body}");
    assert!(w_body.contains("/workspace/remote"), "{w_body}");
    assert!(w_body.contains("building"), "{w_body}");
    assert!(w_body.contains("pane-local-b2"), "{w_body}");

    // 6. [B3] 作用域失配的陈旧 handoff（Unbound 留在绑定项目会话上）不得误杀合法远端 agent_target！
    let remote_target = AgentTargetBinding {
        tab_id: "pane-remote-1".into(),
        agent_id: "claude-code".into(),
        display_name: "Claude Code".into(),
        label: "RemoteMac".into(),
        recent_activity: None,
        device_id: Some("01ARZ3NDEKTSV4RRFFQ69G5FAB".into()),
        device_name: Some("RemoteMac".into()),
        generation: Some("10:1".into()),
    };
    let conv_scope_mis = app.state::<LLMState>().conversations.create().await;
    app.state::<CodexRuntimeState>()
        .store_pending_handoff(
            conv_scope_mis.clone(),
            kaya_core::chat_runtime::handoff::HandoffSummary {
                text: "stale unbound handoff".into(),
                message_count: 1,
                redactions: 0,
                truncated: false,
            },
            kaya_core::memory::types::MemoryScope::Unbound,
            0,
            None,
        )
        .expect("store mismatched scope handoff");
    let calls_before_mis = calls.load(Ordering::SeqCst);
    let mut mis_args = make_codex_chat_args(&conv_scope_mis, true, Some("p"), "m", None, None);
    mis_args.coding_mode = true;
    mis_args.chat_workspace = Some(bound_project.clone());
    mis_args.options.codex_permission_mode = Some(CodexPermissionMode::AskWorkspace);
    mis_args.agent_target = Some(remote_target.clone());
    mis_args.turn_id = Some("turn_b3_scope_mismatch".into());
    let (_pfx, mis_body, mis_ho) = run_one(&app, &cap, mis_args).await;
    assert!(
        mis_ho.is_none(),
        "scope-mismatched handoff must be discarded"
    );
    assert!(calls.load(Ordering::SeqCst) > calls_before_mis);
    assert!(mis_body.contains("RemoteMac"), "{mis_body}");
    assert!(app
        .state::<CodexRuntimeState>()
        .pending_handoff(&conv_scope_mis)
        .is_none());

    // 7. [B3] 过期擦除代际的陈旧 handoff（磁盘 epoch 递增后）同样不得误杀合法远端 agent_target！
    let conv_epoch_stale = app.state::<LLMState>().conversations.create().await;
    app.state::<CodexRuntimeState>()
        .store_pending_handoff(
            conv_epoch_stale.clone(),
            kaya_core::chat_runtime::handoff::HandoffSummary {
                text: "stale epoch handoff".into(),
                message_count: 1,
                redactions: 0,
                truncated: false,
            },
            project_scope.clone(),
            0,
            None,
        )
        .expect("store epoch 0 handoff");
    let control_root = kaya_core::agents::agent_host_root(&home).join("codex-memory");
    let bumped = kaya_core::memory::lease::ScopeAuthorityStore::open_or_init(
        &control_root,
        kaya_core::memory::scope::GLOBAL_SCOPE_KEY,
    )
    .unwrap()
    .advance(true)
    .unwrap()
    .native_home_erasure_epoch;
    assert!(bumped > 0);
    assert!(!app.state::<CodexRuntimeState>().check_pending_handoff(
        &conv_epoch_stale,
        Some(&project_scope),
        false
    ));
    let calls_before_epoch = calls.load(Ordering::SeqCst);
    let mut ep_args = make_codex_chat_args(&conv_epoch_stale, true, Some("p"), "m", None, None);
    ep_args.coding_mode = true;
    ep_args.chat_workspace = Some(bound_project.clone());
    ep_args.options.codex_permission_mode = Some(CodexPermissionMode::AskWorkspace);
    ep_args.agent_target = Some(remote_target);
    ep_args.turn_id = Some("turn_b3_stale_epoch".into());
    let (_pfx, ep_body, ep_ho) = run_one(&app, &cap, ep_args).await;
    assert!(
        ep_ho.is_none(),
        "stale erasure-epoch handoff must be purged"
    );
    assert!(calls.load(Ordering::SeqCst) > calls_before_epoch);
    assert!(ep_body.contains("RemoteMac"), "{ep_body}");
    assert!(app
        .state::<CodexRuntimeState>()
        .pending_handoff(&conv_epoch_stale)
        .is_none());

    // 8. [B4] 对照：绑定项目的正常可写回合若远端代次真实失效，仍返回 stale_remote_target（前端清理旧绑定）。
    let mut stale_gen_args = make_codex_chat_args(&conv_writable, true, Some("p"), "m", None, None);
    stale_gen_args.coding_mode = true;
    stale_gen_args.chat_workspace = Some(bound_project.clone());
    stale_gen_args.options.codex_permission_mode = Some(CodexPermissionMode::AskWorkspace);
    stale_gen_args.agent_target = Some(AgentTargetBinding {
        tab_id: "pane-remote-1".into(),
        agent_id: "claude-code".into(),
        display_name: "Claude Code".into(),
        label: "RemoteMac".into(),
        recent_activity: None,
        device_id: Some("01ARZ3NDEKTSV4RRFFQ69G5FAB".into()),
        device_name: Some("RemoteMac".into()),
        generation: Some("99:99".into()),
    });
    let err_stale = llm_chat(
        super::tests::main_test_window(&app),
        app.handle().clone(),
        app.state(),
        app.state(),
        app.state(),
        app.state(),
        app.state(),
        app.state(),
        stale_gen_args,
    )
    .await
    .err()
    .expect("genuine generation mismatch on writable turn must return stale_remote_target");
    assert!(err_stale.starts_with("stale_remote_target:"), "{err_stale}");

    // 9. [B1] 确定性 authority.lock 锁竞争回归：擦除代际文件锁被独占占用时，预检必须 fail-closed
    //    返回 true（切断远端桥接、零远端调用、零远端态势）；释放锁后再领取仍零远端调用并投递交接摘要。
    let conv_lock = app.state::<LLMState>().conversations.create().await;
    app.state::<CodexRuntimeState>()
        .store_pending_handoff(
            conv_lock.clone(),
            kaya_core::chat_runtime::handoff::HandoffSummary {
                text: "lock contended handoff".into(),
                message_count: 1,
                redactions: 0,
                truncated: false,
            },
            project_scope.clone(),
            bumped,
            None,
        )
        .expect("store handoff at bumped epoch");
    let lock_path = control_root
        .join("scopes")
        .join(kaya_core::memory::scope::GLOBAL_SCOPE_KEY)
        .join("authority.lock");
    let lock_file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&lock_path)
        .expect("open authority.lock");
    lock_file
        .try_lock()
        .expect("acquire exclusive authority lock");
    assert!(
        app.state::<CodexRuntimeState>().check_pending_handoff(
            &conv_lock,
            Some(&project_scope),
            false
        ),
        "lock contention must fail closed as pending handoff"
    );
    let calls_before_lock = calls.load(Ordering::SeqCst);
    let mut lock_args = make_codex_chat_args(&conv_lock, true, Some("p"), "m", None, None);
    lock_args.coding_mode = true;
    lock_args.chat_workspace = Some(bound_project.clone());
    lock_args.options.codex_permission_mode = Some(CodexPermissionMode::AskWorkspace);
    lock_args.turn_id = Some("turn_b1_lock_held".into());
    // 持独占擦除锁期间：预检 fail-closed 切断远端桥接（0 远端调用），提交阶段由记忆权威锁拦截返回 route_revoked，
    // 且 pending_handoff 完好保留等待锁释放后投递。
    let lock_err = llm_chat(
        super::tests::main_test_window(&app),
        app.handle().clone(),
        app.state(),
        app.state(),
        app.state(),
        app.state(),
        app.state(),
        app.state(),
        lock_args,
    )
    .await
    .err()
    .expect("exclusive authority lock must fail closed during memory submission");
    assert_eq!(lock_err, "codex_runtime:route_revoked");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        calls_before_lock,
        "lock-contended handoff precheck must make zero remote bridge calls"
    );
    assert!(app
        .state::<CodexRuntimeState>()
        .pending_handoff(&conv_lock)
        .is_some());

    // 释放锁：先前暂留的交接摘要被正常领取并投递，全程零远端调用与零远端态势。
    drop(lock_file);
    let mut after_unlock = make_codex_chat_args(&conv_lock, true, Some("p"), "m", None, None);
    after_unlock.coding_mode = true;
    after_unlock.chat_workspace = Some(bound_project.clone());
    after_unlock.options.codex_permission_mode = Some(CodexPermissionMode::AskWorkspace);
    after_unlock.turn_id = Some("turn_b1_after_unlock".into());
    let (pfx_u, body_u, ho_u) = run_one(&app, &cap, after_unlock).await;
    assert_eq!(calls.load(Ordering::SeqCst), calls_before_lock);
    assert_eq!(ho_u.as_deref(), Some("lock contended handoff"));
    let full_u = format!("{}{body_u}", pfx_u.unwrap_or_default());
    assert!(!full_u.contains("RemoteMac") && !full_u.contains("/workspace/remote"));

    drop(app);
    actor.shutdown().await.unwrap();
}
