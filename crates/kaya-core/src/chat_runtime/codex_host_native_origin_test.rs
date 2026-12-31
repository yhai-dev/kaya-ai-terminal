use super::*;
use crate::chat_runtime::codex_interaction::{CodexPermissionMode, NativeTurnPreferences};
use crate::llm::events::{IdentifiedLlmEventSink, LlmEvent};
use crate::llm::turn_lifecycle::TurnIdentity;
use crate::remote::protocol::{app_frame_is_droppable, AppFrame, DownPayload, EventPayload};

fn sample_turn_identity(origin: &str, inline_attempt: Option<&str>) -> TurnIdentity {
    TurnIdentity {
        process_epoch: "ep-1".into(),
        runtime_turn_id: "rt-1".into(),
        conversation_id: "c_origin".into(),
        turn_id: Some("turn-1".into()),
        turn_origin: origin.into(),
        inline_optimize_attempt_id: inline_attempt.map(str::to_owned),
        chat_session_id: Some("sess-1".into()),
        owner_view_id: Some("view-1".into()),
    }
}

#[tokio::test]
async fn host_independently_rejects_untrusted_privilege_elevation_without_spawning_sidecar() {
    let gateway = MockGatewayBridge::new(18401, 1);
    let spawns = Arc::new(AtomicUsize::new(0));
    let spawns_c = Arc::clone(&spawns);
    let spawner: TestSpawnerFn = Arc::new(move |_| {
        spawns_c.fetch_add(1, Ordering::SeqCst);
        Err(RuntimeError::LaunchFailed)
    });
    let host = CodexRuntimeHost::new_with_spawner(
        PathBuf::from("/tmp/codex-origin-guard"),
        gateway,
        spawner,
    );
    assert!(!host.native_capabilities_enabled());

    let cases: Vec<(&str, Box<dyn FnOnce(&mut CodexTurnParams)>)> = vec![
        (
            "missing_window_label_full_access",
            Box::new(|p| {
                p.native_options.permission_mode = CodexPermissionMode::FullAccess;
                p.turn_identity = Some(sample_turn_identity("desktop", None));
                p.caller_window_label = None;
            }),
        ),
        (
            "non_main_window_auto_workspace",
            Box::new(|p| {
                p.native_options.permission_mode = CodexPermissionMode::AutoWorkspace;
                p.turn_identity = Some(sample_turn_identity("desktop", None));
                p.caller_window_label = Some("settings".into());
            }),
        ),
        (
            "im_origin_external_ecosystem",
            Box::new(|p| {
                p.native_options.allow_external_ecosystem = true;
                p.turn_identity = Some(sample_turn_identity("im", None));
                p.caller_window_label = Some("main".into());
            }),
        ),
        (
            "peer_origin_full_access",
            Box::new(|p| {
                p.native_options.permission_mode = CodexPermissionMode::FullAccess;
                p.turn_identity = Some(sample_turn_identity("peer", None));
                p.caller_window_label = Some("main".into());
            }),
        ),
        (
            "inline_optimize_auto_workspace",
            Box::new(|p| {
                p.native_options.permission_mode = CodexPermissionMode::AutoWorkspace;
                p.turn_identity = Some(sample_turn_identity("desktop", Some("opt-1")));
                p.caller_window_label = Some("main".into());
            }),
        ),
        (
            "host_turn_external_ecosystem",
            Box::new(|p| {
                p.host_turn = true;
                p.native_options.allow_external_ecosystem = true;
                p.turn_identity = Some(sample_turn_identity("desktop", None));
                p.caller_window_label = Some("main".into());
            }),
        ),
        (
            "read_only_report_full_access",
            Box::new(|p| {
                p.read_only_report = true;
                p.native_options.permission_mode = CodexPermissionMode::FullAccess;
                p.turn_identity = Some(sample_turn_identity("desktop", None));
                p.caller_window_label = Some("main".into());
            }),
        ),
    ];

    for (name, configure) in cases {
        let (_tx, rx) = watch::channel(false);
        let sink = Arc::new(RecordingSink::new());
        let mut params = base_turn_params(
            "c_origin",
            "dom-origin",
            "deepseek",
            "deepseek-v4.1-flash",
            1,
            ToolRegistry::new(),
            ConversationStore::new(),
            sink.clone(),
            rx,
        );
        configure(&mut params);
        let err = host.run_turn(params).await.unwrap_err();
        assert_eq!(
            err,
            RuntimeError::PermissionDenied,
            "{name}: must fail closed with PermissionDenied"
        );
        assert_eq!(
            spawns.load(Ordering::SeqCst),
            0,
            "{name}: must never spawn sidecar"
        );
        assert!(
            sink.events.lock().unwrap().iter().any(|ev| matches!(
                ev,
                LlmEvent::ChatFinished {
                    finish_reason,
                    error: Some(e),
                    ..
                } if finish_reason == "error" && e == "codex_runtime:permission_denied"
            )),
            "{name}: must emit single ChatFinished with permission_denied"
        );
    }

    // 校验 trusted main desktop origin 允许通过来源守卫，但 supervisor 即使伪造 main 标签也必须拒绝。
    let (_tx, rx) = watch::channel(false);
    let mut trusted = base_turn_params(
        "c_origin",
        "dom-origin",
        "deepseek",
        "deepseek-v4.1-flash",
        1,
        ToolRegistry::new(),
        ConversationStore::new(),
        Arc::new(RecordingSink::new()),
        rx,
    );
    trusted.caller_window_label = Some("main".into());
    trusted.turn_identity = Some(sample_turn_identity("desktop", None));
    trusted.native_options = NativeTurnPreferences {
        permission_mode: CodexPermissionMode::FullAccess,
        allow_external_ecosystem: true,
        ..Default::default()
    };
    assert_eq!(validate_codex_turn_native_origin(&trusted, false), Ok(()));
    assert_eq!(
        validate_codex_turn_native_origin(&trusted, true),
        Err(RuntimeError::PermissionDenied)
    );
}

#[test]
fn tool_call_output_delta_stamps_turn_identity_and_matches_remote_droppable_invariant() {
    let inner = Arc::new(RecordingSink::new());
    let stamped =
        IdentifiedLlmEventSink::new(inner.clone(), Some("turn-42".into()), Some("desktop"), None);
    let ev = LlmEvent::ToolCallOutputDelta {
        conversation_id: "c1".into(),
        message_id: "m1".into(),
        tool_call_id: "tc-1".into(),
        delta: "line 1\n".into(),
        turn_id: None,
        turn_origin: None,
        inline_optimize_attempt_id: None,
        ts: 1234,
    };
    stamped.emit(ev);
    let recorded = inner.events.lock().unwrap().clone();
    assert_eq!(recorded.len(), 1);
    let val = serde_json::to_value(&recorded[0]).unwrap();
    assert_eq!(val["kind"], "tool_call_output_delta");
    assert_eq!(val["tool_call_id"], "tc-1");
    assert_eq!(val["delta"], "line 1\n");
    assert_eq!(val["turn_id"], "turn-42");
    assert_eq!(val["turn_origin"], "desktop");

    let down = DownPayload::Event(EventPayload {
        conversation_id: "c1".into(),
        generation: 1,
        event: recorded[0].clone(),
    });
    assert!(down.is_droppable());
    let frame = AppFrame {
        v: 1,
        target_device_id: None,
        from_device_id: None,
        from_client_id: None,
        payload: serde_json::to_value(&down).unwrap(),
    };
    assert!(app_frame_is_droppable(&frame));
}
