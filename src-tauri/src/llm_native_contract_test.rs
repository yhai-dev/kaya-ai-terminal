use super::tests::{gate_snapshot, main_test_window, make_codex_chat_args, test_llm_state};
use super::*;
use crate::auth_state::{Plan, Status};
use crate::auth_tauri::AuthState;
use kaya_core::chat_runtime::codex_interaction::{
    CodexCollaborationMode, CodexPermissionMode, CodexReasoningEffort,
};

#[test]
fn chat_options_deserializes_native_fields_and_defaults_safely() {
    let legacy: ChatArgs = serde_json::from_value(serde_json::json!({
        "conversation_id": "c1",
        "user_text": "hello",
        "options": {
            "model": "m",
            "thinking_enabled": false,
            "runtime": "codex"
        }
    }))
    .unwrap();
    assert_eq!(legacy.options.codex_permission_mode, None);
    assert_eq!(legacy.options.codex_collaboration_mode, None);
    assert_eq!(legacy.options.codex_reasoning_effort, None);
    assert!(!legacy.options.codex_allow_external_ecosystem);

    let full: ChatArgs = serde_json::from_value(serde_json::json!({
        "conversation_id": "c1",
        "user_text": "hello",
        "options": {
            "model": "m",
            "thinking_enabled": false,
            "runtime": "codex",
            "codex_permission_mode": "auto_workspace",
            "codex_collaboration_mode": "plan",
            "codex_reasoning_effort": "xhigh",
            "codex_allow_external_ecosystem": true
        }
    }))
    .unwrap();
    assert_eq!(
        full.options.codex_permission_mode,
        Some(CodexPermissionMode::AutoWorkspace)
    );
    assert_eq!(
        full.options.codex_collaboration_mode,
        Some(CodexCollaborationMode::Plan)
    );
    assert_eq!(
        full.options.codex_reasoning_effort,
        Some(CodexReasoningEffort::XHigh)
    );
    assert!(full.options.codex_allow_external_ecosystem);
}

#[tokio::test(flavor = "current_thread")]
async fn llm_chat_enforces_server_window_label_and_turn_origin_privilege_guard() {
    use crate::codex_runtime_tauri::CodexRuntimeState;
    use crate::gateway_tauri::GatewayTauriState;
    use tauri::Manager;

    let tmp = tempfile::tempdir().unwrap();
    let app = tauri::test::mock_app();
    let gw = GatewayTauriState::new(tmp.path().into(), "com.kaya.test.priv.guard".into());
    let codex_state =
        CodexRuntimeState::with_verified_sidecar_for_test(tmp.path().into(), gw.consumer_bridge());
    assert!(!codex_state.status(&gw).native_capabilities_enabled);
    app.manage(codex_state);
    app.manage(gw);
    app.manage(AuthState::new(false));
    app.manage(test_llm_state());
    app.manage(crate::channel_tauri::ChannelState::new());
    app.manage(crate::remote_tauri::RemoteState::new());
    *app.state::<AuthState>().snapshot.write().await =
        Some(gate_snapshot(Plan::Monthly, Status::Active));

    let state = app.state::<LLMState>();
    let id = state.conversations.create().await;
    let rev = state.conversations.revision(&id).await;

    let settings_win = tauri::WebviewWindowBuilder::new(&app, "settings", Default::default())
        .build()
        .expect("build settings mock window");
    let main_win = main_test_window(&app);

    // 1. 非 "main" 窗口请求提权或开启外部生态必须 fail-closed 拒绝，零用户消息落盘。
    for (mode, eco) in [
        (Some(CodexPermissionMode::AutoWorkspace), false),
        (Some(CodexPermissionMode::FullAccess), false),
        (None, true),
    ] {
        let mut args = make_codex_chat_args(&id, false, Some("p"), "m", None, None);
        args.options.codex_permission_mode = mode;
        args.options.codex_allow_external_ecosystem = eco;
        let err = llm_chat(
            settings_win.clone(),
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
        .unwrap_err();
        assert_eq!(err, "codex_runtime:permission_denied");
    }

    // 2. 即使是 "main" 窗口，host_turn / read_only_report / inline_optimize 请求提权或外部生态也一律拒绝。
    for (host_turn, read_only_report, inline_id) in [
        (true, false, None),
        (false, true, None),
        (false, false, Some("opt-1".to_string())),
    ] {
        let mut args = make_codex_chat_args(&id, false, Some("p"), "m", None, None);
        args.host_turn = host_turn;
        args.read_only_report = read_only_report;
        args.inline_optimize_attempt_id = inline_id;
        args.options.codex_permission_mode = Some(CodexPermissionMode::FullAccess);
        let err = llm_chat(
            main_win.clone(),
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
        .unwrap_err();
        assert_eq!(err, "codex_runtime:permission_denied");
    }

    assert_eq!(state.conversations.revision(&id).await, rev);
    assert!(state.conversations.messages(&id).await.is_empty());

    // 3. 普通交互式 "main" 窗口可通过偏好校验，且 ReadOnly 降权在非 main 窗口也允许通过偏好校验。
    let mut main_ok = make_codex_chat_args(&id, false, Some("p"), "m", None, None);
    main_ok.options.codex_permission_mode = Some(CodexPermissionMode::AutoWorkspace);
    main_ok.options.codex_allow_external_ecosystem = true;
    let parsed = validate_desktop_native_preferences("main", &main_ok).unwrap();
    assert_eq!(parsed.permission_mode, CodexPermissionMode::AutoWorkspace);
    assert!(parsed.allow_external_ecosystem);

    let mut ro_ok = make_codex_chat_args(&id, false, Some("p"), "m", None, None);
    ro_ok.options.codex_permission_mode = Some(CodexPermissionMode::ReadOnly);
    assert_eq!(
        validate_desktop_native_preferences("settings", &ro_ok)
            .unwrap()
            .permission_mode,
        CodexPermissionMode::ReadOnly
    );
}
