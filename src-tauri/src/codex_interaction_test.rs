use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use kaya_core::chat_runtime::codex_interaction::{
    ApprovalDecision, ElicitationAction, NativeInteractionBroker, NativeInteractionKind,
    NativeInteractionRequest, NativeInteractionResponse, PermissionGrantScope, UserInputOption,
    UserInputQuestion,
};
use kaya_core::chat_runtime::codex_protocol::RequestId;
use kaya_core::llm::turn_lifecycle::{TurnIdentity, TurnLifecycleRegistry};
use serde_json::{json, Value};
use tauri::{Listener, Manager};

use super::*;

fn setup_broker(
    timeout: Duration,
) -> (
    tauri::App<tauri::test::MockRuntime>,
    tauri::WebviewWindow<tauri::test::MockRuntime>,
    tauri::WebviewWindow<tauri::test::MockRuntime>,
    Arc<TurnLifecycleRegistry>,
    Arc<Broker<tauri::test::MockRuntime>>,
    Arc<parking_lot::Mutex<Vec<Value>>>,
    Arc<parking_lot::Mutex<Vec<String>>>,
) {
    let app = tauri::test::mock_app();
    let main_win = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
        .build()
        .expect("build main window");
    let other_win = tauri::WebviewWindowBuilder::new(&app, "settings", Default::default())
        .build()
        .expect("build settings window");
    let registry = Arc::new(TurnLifecycleRegistry::default());
    let broker = Arc::new(Broker::with_timeout(
        app.handle().clone(),
        Arc::clone(&registry),
        timeout,
    ));
    app.manage(Arc::clone(&broker));

    let reqs = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let reqs_c = Arc::clone(&reqs);
    main_win.listen(NATIVE_INTERACTION_REQUEST_EVENT, move |ev| {
        if let Ok(v) = serde_json::from_str::<Value>(ev.payload()) {
            reqs_c.lock().push(v);
        }
    });
    let closed = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let closed_c = Arc::clone(&closed);
    main_win.listen(NATIVE_INTERACTION_CLOSED_EVENT, move |ev| {
        if let Ok(id) = serde_json::from_str::<String>(ev.payload()) {
            closed_c.lock().push(id);
        }
    });

    (app, main_win, other_win, registry, broker, reqs, closed)
}

fn live_identity(registry: &Arc<TurnLifecycleRegistry>) -> TurnIdentity {
    let lease = registry.register(
        "conv-1".into(),
        Some("turn-1".into()),
        "desktop".into(),
        None,
        Some("sess-1".into()),
        Some("owner-1".into()),
    );
    lease.activate();
    let id = lease.identity();
    // 测试期间维持 lease 存活，避免 Drop 提前解绑。
    std::mem::forget(lease);
    id
}

async fn wait_ticket(reqs: &parking_lot::Mutex<Vec<Value>>, idx: usize) -> String {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Some(id) = reqs
                .lock()
                .get(idx)
                .and_then(|v| v["ticket_id"].as_str())
                .map(str::to_owned)
            {
                return id;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("timed out waiting for interaction request event")
}

#[tokio::test(flavor = "current_thread")]
async fn resolves_all_five_interaction_kinds_and_enforces_single_settlement() {
    let (app, main_win, _other, registry, broker, reqs, _closed) =
        setup_broker(Duration::from_secs(5));
    let id = live_identity(&registry);

    // 1. CommandExecutionApproval
    let cmd_req = NativeInteractionRequest {
        id: RequestId::Int(1),
        thread_id: "thr-1".into(),
        turn_id: Some("turn-1".into()),
        item_id: Some("it-1".into()),
        kind: NativeInteractionKind::CommandExecutionApproval {
            approval_kind: "command".into(),
            approval_id: None,
            command: Some("cargo test".into()),
            cwd: Some("/repo".into()),
            reason: None,
            additional_permissions: None,
            network_approval_context: None,
            available_decisions: vec![ApprovalDecision::Accept, ApprovalDecision::Decline],
        },
    };
    let fut = tokio::spawn(broker.request(
        "conv-1".into(),
        Some("main".into()),
        Some(id.clone()),
        cmd_req,
    ));
    let t0 = wait_ticket(&reqs, 0).await;
    let ok = codex_native_respond(
        main_win.clone(),
        app.state(),
        NativeRespondArgs {
            ticket_id: t0.clone(),
            identity: id.clone(),
            response: NativeInteractionResponse::CommandExecution {
                decision: ApprovalDecision::Accept,
            },
        },
    );
    assert!(ok);
    // 单次终结：二次应答同一票据必须返回 false。
    assert!(!codex_native_respond(
        main_win.clone(),
        app.state(),
        NativeRespondArgs {
            ticket_id: t0,
            identity: id.clone(),
            response: NativeInteractionResponse::CommandExecution {
                decision: ApprovalDecision::Decline,
            },
        },
    ));
    assert_eq!(fut.await.unwrap().to_wire(), json!({"decision": "accept"}));

    // 2. FileChangeApproval
    let fc_req = NativeInteractionRequest {
        id: RequestId::Int(2),
        thread_id: "thr-1".into(),
        turn_id: Some("turn-1".into()),
        item_id: Some("it-2".into()),
        kind: NativeInteractionKind::FileChangeApproval {
            reason: Some("apply patch".into()),
            grant_root: Some("/repo".into()),
        },
    };
    let fut = tokio::spawn(broker.request(
        "conv-1".into(),
        Some("main".into()),
        Some(id.clone()),
        fc_req,
    ));
    let t1 = wait_ticket(&reqs, 1).await;
    assert!(codex_native_respond(
        main_win.clone(),
        app.state(),
        NativeRespondArgs {
            ticket_id: t1,
            identity: id.clone(),
            response: NativeInteractionResponse::FileChange {
                decision: ApprovalDecision::AcceptForSession,
            },
        },
    ));
    assert_eq!(
        fut.await.unwrap().to_wire(),
        json!({"decision": "acceptForSession"})
    );

    // 3. PermissionsApproval（合法子集）
    let perm_req = NativeInteractionRequest {
        id: RequestId::Int(3),
        thread_id: "thr-1".into(),
        turn_id: Some("turn-1".into()),
        item_id: Some("it-3".into()),
        kind: NativeInteractionKind::PermissionsApproval {
            cwd: "/repo".into(),
            reason: None,
            permissions: json!({
                "fileSystem": {"write": ["/repo/a", "/repo/b"], "globScanMaxDepth": 3},
                "network": {"enabled": true}
            }),
        },
    };
    let fut = tokio::spawn(broker.request(
        "conv-1".into(),
        Some("main".into()),
        Some(id.clone()),
        perm_req,
    ));
    let t2 = wait_ticket(&reqs, 2).await;
    assert!(codex_native_respond(
        main_win.clone(),
        app.state(),
        NativeRespondArgs {
            ticket_id: t2,
            identity: id.clone(),
            response: NativeInteractionResponse::Permissions {
                permissions: json!({"fileSystem": {"write": ["/repo/a"], "globScanMaxDepth": 2}}),
                scope: PermissionGrantScope::Session,
            },
        },
    ));
    assert_eq!(
        fut.await.unwrap().to_wire(),
        json!({"permissions": {"fileSystem": {"write": ["/repo/a"], "globScanMaxDepth": 2}}, "scope": "session"})
    );

    // 4. UserInput
    let ui_req = NativeInteractionRequest {
        id: RequestId::Int(4),
        thread_id: "thr-1".into(),
        turn_id: Some("turn-1".into()),
        item_id: Some("it-4".into()),
        kind: NativeInteractionKind::UserInput {
            is_blocking: true,
            questions: vec![UserInputQuestion {
                id: "q1".into(),
                header: "Mode".into(),
                question: "Pick".into(),
                is_other: false,
                is_secret: false,
                options: vec![UserInputOption {
                    label: "A".into(),
                    description: "Option A".into(),
                }],
            }],
        },
    };
    let fut = tokio::spawn(broker.request(
        "conv-1".into(),
        Some("main".into()),
        Some(id.clone()),
        ui_req,
    ));
    let t3 = wait_ticket(&reqs, 3).await;
    let mut answers = BTreeMap::new();
    answers.insert("q1".into(), vec!["A".into()]);
    assert!(codex_native_respond(
        main_win.clone(),
        app.state(),
        NativeRespondArgs {
            ticket_id: t3,
            identity: id.clone(),
            response: NativeInteractionResponse::UserInput { answers },
        },
    ));
    assert_eq!(
        fut.await.unwrap().to_wire(),
        json!({"answers": {"q1": {"answers": ["A"]}}})
    );

    // 5. McpElicitation（decline 携带 content 必须被拒，合法 accept 正常终结）
    let mcp_req = NativeInteractionRequest {
        id: RequestId::Int(5),
        thread_id: "thr-1".into(),
        turn_id: None,
        item_id: None,
        kind: NativeInteractionKind::McpElicitation {
            server_name: "gh".into(),
            mode: "form".into(),
            message: Some("Input".into()),
            url: None,
            elicitation_id: None,
            title: None,
            description: None,
            challenge: None,
            requested_schema: Some(json!({"type": "object", "properties": {}})),
        },
    };
    let fut = tokio::spawn(broker.request(
        "conv-1".into(),
        Some("main".into()),
        Some(id.clone()),
        mcp_req,
    ));
    let t4 = wait_ticket(&reqs, 4).await;
    assert!(!codex_native_respond(
        main_win.clone(),
        app.state(),
        NativeRespondArgs {
            ticket_id: t4.clone(),
            identity: id.clone(),
            response: NativeInteractionResponse::McpElicitation {
                action: ElicitationAction::Decline,
                content: Some(json!({"smuggled": true})),
            },
        },
    ));
    assert!(codex_native_respond(
        main_win,
        app.state(),
        NativeRespondArgs {
            ticket_id: t4,
            identity: id,
            response: NativeInteractionResponse::McpElicitation {
                action: ElicitationAction::Accept,
                content: Some(json!({"ok": true})),
            },
        },
    ));
    assert_eq!(
        fut.await.unwrap().to_wire(),
        json!({"action": "accept", "content": {"ok": true}})
    );
}

#[tokio::test(flavor = "current_thread")]
async fn rejects_forged_scope_other_window_hijack_and_illegal_decisions_without_poisoning_ticket() {
    let (app, main_win, other_win, registry, broker, reqs, _closed) =
        setup_broker(Duration::from_secs(5));
    let id = live_identity(&registry);

    // A. 其他窗口持有效 ticket_id + identity 冒领必须被拒绝，且不得破坏 main 窗口合法票据。
    let cmd_req = NativeInteractionRequest {
        id: RequestId::Int(10),
        thread_id: "thr-1".into(),
        turn_id: Some("turn-1".into()),
        item_id: Some("it-10".into()),
        kind: NativeInteractionKind::CommandExecutionApproval {
            approval_kind: "humanCommand".into(),
            approval_id: None,
            command: Some("deploy".into()),
            cwd: Some("/repo".into()),
            reason: None,
            additional_permissions: None,
            network_approval_context: None,
            available_decisions: vec![
                ApprovalDecision::Accept,
                ApprovalDecision::Decline,
                ApprovalDecision::Cancel,
            ],
        },
    };
    let fut = tokio::spawn(broker.request(
        "conv-1".into(),
        Some("main".into()),
        Some(id.clone()),
        cmd_req,
    ));
    let t0 = wait_ticket(&reqs, 0).await;

    // 非法窗口 "settings" 冒领拒绝。
    assert!(!codex_native_respond(
        other_win.clone(),
        app.state(),
        NativeRespondArgs {
            ticket_id: t0.clone(),
            identity: id.clone(),
            response: NativeInteractionResponse::CommandExecution {
                decision: ApprovalDecision::Accept,
            },
        },
    ));
    // 非法决策（humanCommand 禁止 AcceptForSession）与错误变体均拒绝。
    assert!(!codex_native_respond(
        main_win.clone(),
        app.state(),
        NativeRespondArgs {
            ticket_id: t0.clone(),
            identity: id.clone(),
            response: NativeInteractionResponse::CommandExecution {
                decision: ApprovalDecision::AcceptForSession,
            },
        },
    ));
    assert!(!codex_native_respond(
        main_win.clone(),
        app.state(),
        NativeRespondArgs {
            ticket_id: t0.clone(),
            identity: id.clone(),
            response: NativeInteractionResponse::FileChange {
                decision: ApprovalDecision::Accept,
            },
        },
    ));
    // 跨回合身份伪造拒绝。
    let mut forged_id = id.clone();
    forged_id.owner_view_id = Some("evil-view".into());
    assert!(!codex_native_respond(
        main_win.clone(),
        app.state(),
        NativeRespondArgs {
            ticket_id: t0.clone(),
            identity: forged_id,
            response: NativeInteractionResponse::CommandExecution {
                decision: ApprovalDecision::Accept,
            },
        },
    ));
    // 上述非法尝试均未销毁合法票据，真正的 main 窗口仍可正常终结。
    assert!(codex_native_respond(
        main_win.clone(),
        app.state(),
        NativeRespondArgs {
            ticket_id: t0,
            identity: id.clone(),
            response: NativeInteractionResponse::CommandExecution {
                decision: ApprovalDecision::Accept,
            },
        },
    ));
    assert_eq!(fut.await.unwrap().to_wire(), json!({"decision": "accept"}));

    // B. PermissionsApproval 越权权限集（额外路径、未请求网络、更大扫描深度、未知键）必须拒绝，空 {} 拒绝允许通过。
    let perm_req = NativeInteractionRequest {
        id: RequestId::Int(11),
        thread_id: "thr-1".into(),
        turn_id: Some("turn-1".into()),
        item_id: Some("it-11".into()),
        kind: NativeInteractionKind::PermissionsApproval {
            cwd: "/repo".into(),
            reason: None,
            permissions: json!({"fileSystem": {"write": ["/repo/out"], "globScanMaxDepth": 2}}),
        },
    };
    let fut = tokio::spawn(broker.request(
        "conv-1".into(),
        Some("main".into()),
        Some(id.clone()),
        perm_req,
    ));
    let t1 = wait_ticket(&reqs, 1).await;
    for bad_perm in [
        json!({"fileSystem": {"write": ["/repo/out", "/etc/passwd"]}}),
        json!({"network": {"enabled": true}}),
        json!({"fileSystem": {"globScanMaxDepth": 5}}),
        json!({"fileSystem": {"entries": [{"access": "write", "path": {"type": "path", "path": "/repo"}}]}}),
        json!({"extra": {}}),
    ] {
        assert!(
            !codex_native_respond(
                main_win.clone(),
                app.state(),
                NativeRespondArgs {
                    ticket_id: t1.clone(),
                    identity: id.clone(),
                    response: NativeInteractionResponse::Permissions {
                        permissions: bad_perm.clone(),
                        scope: PermissionGrantScope::Turn,
                    },
                },
            ),
            "over-scoped permission must be rejected: {bad_perm}"
        );
    }
    assert!(codex_native_respond(
        main_win.clone(),
        app.state(),
        NativeRespondArgs {
            ticket_id: t1,
            identity: id.clone(),
            response: NativeInteractionResponse::Permissions {
                permissions: json!({}),
                scope: PermissionGrantScope::Turn,
            },
        },
    ));
    assert_eq!(
        fut.await.unwrap().to_wire(),
        json!({"permissions": {}, "scope": "turn"})
    );

    // C. UserInput 未知 question_id 与 McpElicitation decline 带 content 均拒绝。
    let ui_req = NativeInteractionRequest {
        id: RequestId::Int(12),
        thread_id: "thr-1".into(),
        turn_id: Some("turn-1".into()),
        item_id: Some("it-12".into()),
        kind: NativeInteractionKind::UserInput {
            is_blocking: true,
            questions: vec![UserInputQuestion {
                id: "q1".into(),
                header: "H".into(),
                question: "Q".into(),
                is_other: false,
                is_secret: false,
                options: vec![],
            }],
        },
    };
    let fut = tokio::spawn(broker.request(
        "conv-1".into(),
        Some("main".into()),
        Some(id.clone()),
        ui_req,
    ));
    let t2 = wait_ticket(&reqs, 2).await;
    let mut bad_ans = BTreeMap::new();
    bad_ans.insert("unknown_q".into(), vec!["x".into()]);
    assert!(!codex_native_respond(
        main_win.clone(),
        app.state(),
        NativeRespondArgs {
            ticket_id: t2.clone(),
            identity: id.clone(),
            response: NativeInteractionResponse::UserInput { answers: bad_ans },
        },
    ));
    assert!(codex_native_respond(
        main_win,
        app.state(),
        NativeRespondArgs {
            ticket_id: t2,
            identity: id,
            response: NativeInteractionResponse::UserInput {
                answers: BTreeMap::new(),
            },
        },
    ));
    assert_eq!(fut.await.unwrap().to_wire(), json!({"answers": {}}));
}

#[tokio::test(flavor = "current_thread")]
async fn auto_cancels_on_abort_window_close_detach_and_timeout() {
    let (app, main_win, _other, registry, broker, reqs, closed) =
        setup_broker(Duration::from_millis(60));
    let id = live_identity(&registry);

    let make_mcp = |n: i64| NativeInteractionRequest {
        id: RequestId::Int(n),
        thread_id: "thr-1".into(),
        turn_id: None,
        item_id: None,
        kind: NativeInteractionKind::McpElicitation {
            server_name: "gh".into(),
            mode: "url".into(),
            message: Some("Auth".into()),
            url: Some("https://example.test".into()),
            elicitation_id: Some("el-1".into()),
            title: None,
            description: None,
            challenge: None,
            requested_schema: None,
        },
    };

    // 1. 非 main 窗口发起直接回 cancel，零待决票。
    let immediate = broker
        .request(
            "conv-1".into(),
            Some("settings".into()),
            Some(id.clone()),
            make_mcp(1),
        )
        .await;
    assert_eq!(immediate.to_wire(), json!({"action": "cancel"}));
    assert!(reqs.lock().is_empty());

    // 2. 超时自动以合法 cancel_response 终结。
    let timed = broker
        .request(
            "conv-1".into(),
            Some("main".into()),
            Some(id.clone()),
            make_mcp(2),
        )
        .await;
    assert_eq!(timed.to_wire(), json!({"action": "cancel"}));
    assert!(broker.pending.0.lock().is_empty());

    // 3. 窗口关闭（cancel_window）立即以合法 cancel_response 唤醒全部待决票。
    let broker_long = Arc::new(Broker::with_timeout(
        app.handle().clone(),
        Arc::clone(&registry),
        Duration::from_secs(30),
    ));
    let fut = tokio::spawn(broker_long.request(
        "conv-1".into(),
        Some("main".into()),
        Some(id.clone()),
        make_mcp(3),
    ));
    let _t_win = wait_ticket(&reqs, 1).await;
    broker_long.cancel_window("main");
    assert_eq!(fut.await.unwrap().to_wire(), json!({"action": "cancel"}));
    assert!(broker_long.pending.0.lock().is_empty());

    // 4. 回合中止（Future Drop）立即回收待决票并广播关闭事件。
    let abort_fut = tokio::spawn(broker_long.request(
        "conv-1".into(),
        Some("main".into()),
        Some(id.clone()),
        make_mcp(4),
    ));
    let t_abort = wait_ticket(&reqs, 2).await;
    abort_fut.abort();
    let _ = abort_fut.await;
    assert!(broker_long.pending.0.lock().is_empty());
    assert!(closed.lock().iter().any(|c| c == &t_abort));

    // 5. [B2] 失权（registry.detach）后无需任何应答即可在远小于 30s 超时期限内自动取消、清票并广播关闭事件。
    let fut_det = tokio::spawn(broker_long.request(
        "conv-1".into(),
        Some("main".into()),
        Some(id.clone()),
        make_mcp(5),
    ));
    let t_det = wait_ticket(&reqs, 3).await;
    registry.detach(&id.process_epoch, &id.runtime_turn_id, "owner-1");
    let det_resp = tokio::time::timeout(Duration::from_secs(1), fut_det)
        .await
        .expect("detached ticket must settle promptly without any respond")
        .unwrap();
    assert_eq!(det_resp.to_wire(), json!({"action": "cancel"}));
    assert!(broker_long.pending.0.lock().is_empty());
    assert!(closed.lock().iter().any(|c| c == &t_det));

    // 6. [B2] 持权被同会话新回合替换后，无需应答即可及时自动取消、清票并广播关闭事件。
    let id_old = live_identity(&registry);
    let fut_rep = tokio::spawn(broker_long.request(
        "conv-1".into(),
        Some("main".into()),
        Some(id_old.clone()),
        make_mcp(6),
    ));
    let t_rep = wait_ticket(&reqs, 4).await;
    let _id_new = live_identity(&registry);
    assert!(!registry.is_live_holder(&id_old));
    let rep_resp = tokio::time::timeout(Duration::from_secs(1), fut_rep)
        .await
        .expect("replaced holder ticket must settle promptly without any respond")
        .unwrap();
    assert_eq!(rep_resp.to_wire(), json!({"action": "cancel"}));
    assert!(broker_long.pending.0.lock().is_empty());
    assert!(closed.lock().iter().any(|c| c == &t_rep));
    // 迟到的旧持权者应答仍被拒绝。
    assert!(!broker_long.respond(
        main_win.label(),
        NativeRespondArgs {
            ticket_id: t_rep,
            identity: id_old,
            response: NativeInteractionResponse::McpElicitation {
                action: ElicitationAction::Accept,
                content: None,
            },
        },
    ));
}

#[tokio::test(flavor = "current_thread")]
async fn r1_b1_permissions_subset_preserves_requested_deny_entries() {
    let (app, main_win, _other, registry, broker, reqs, _closed) =
        setup_broker(Duration::from_secs(5));
    let id = live_identity(&registry);

    let write_repo = json!({"access": "write", "path": {"type": "path", "path": "/repo"}});
    let read_docs = json!({"access": "read", "path": {"type": "path", "path": "/repo/docs"}});
    let deny_secret = json!({"access": "deny", "path": {"type": "path", "path": "/repo/.env"}});
    let make_perm_req = |n: i64| NativeInteractionRequest {
        id: RequestId::Int(n),
        thread_id: "thr-1".into(),
        turn_id: Some("turn-1".into()),
        item_id: Some(format!("it-{n}")),
        kind: NativeInteractionKind::PermissionsApproval {
            cwd: "/repo".into(),
            reason: None,
            permissions: json!({
                "fileSystem": {
                    "read": ["/repo"],
                    "entries": [write_repo, read_docs, deny_secret]
                }
            }),
        },
    };

    // 1. 删除/绕过/重排原 deny 规则必须全部被拒，且不得销毁原票据；保留 deny 的部分批准正常通过。
    let fut = tokio::spawn(broker.request(
        "conv-1".into(),
        Some("main".into()),
        Some(id.clone()),
        make_perm_req(20),
    ));
    let t0 = wait_ticket(&reqs, 0).await;
    for bad in [
        // 剥离 deny 条目仅保留目录写权限
        json!({"fileSystem": {"entries": [write_repo]}}),
        // 仅用 read 字段授予目录访问却省略带 deny 的 entries
        json!({"fileSystem": {"read": ["/repo"]}}),
        // 将 deny 提前到 write 之前，改变规则生效顺序
        json!({"fileSystem": {"entries": [deny_secret, write_repo]}}),
    ] {
        assert!(
            !codex_native_respond(
                main_win.clone(),
                app.state(),
                NativeRespondArgs {
                    ticket_id: t0.clone(),
                    identity: id.clone(),
                    response: NativeInteractionResponse::Permissions {
                        permissions: bad.clone(),
                        scope: PermissionGrantScope::Turn,
                    },
                },
            ),
            "weakening/reordering deny must be rejected: {bad}"
        );
    }
    // 原票据仍然存活，保留原顺序 deny 规则的部分批准通过。
    assert!(codex_native_respond(
        main_win.clone(),
        app.state(),
        NativeRespondArgs {
            ticket_id: t0,
            identity: id.clone(),
            response: NativeInteractionResponse::Permissions {
                permissions: json!({"fileSystem": {"entries": [write_repo, deny_secret]}}),
                scope: PermissionGrantScope::Turn,
            },
        },
    ));
    assert_eq!(
        fut.await.unwrap().to_wire(),
        json!({"permissions": {"fileSystem": {"entries": [write_repo, deny_secret]}}, "scope": "turn"})
    );

    // 2. 空对象 {} 显式拒绝正常通过。
    let fut_empty = tokio::spawn(broker.request(
        "conv-1".into(),
        Some("main".into()),
        Some(id.clone()),
        make_perm_req(21),
    ));
    let t1 = wait_ticket(&reqs, 1).await;
    assert!(codex_native_respond(
        main_win,
        app.state(),
        NativeRespondArgs {
            ticket_id: t1,
            identity: id,
            response: NativeInteractionResponse::Permissions {
                permissions: json!({}),
                scope: PermissionGrantScope::Turn,
            },
        },
    ));
    assert_eq!(
        fut_empty.await.unwrap().to_wire(),
        json!({"permissions": {}, "scope": "turn"})
    );
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn r1_b3_late_response_after_deadline_before_repoll_is_rejected_and_cancels() {
    use std::task::{Context, Poll};

    let (app, main_win, _other, registry, broker, reqs, _closed) =
        setup_broker(Duration::from_secs(5));
    let id = live_identity(&registry);

    let cmd_req = NativeInteractionRequest {
        id: RequestId::Int(30),
        thread_id: "thr-1".into(),
        turn_id: Some("turn-1".into()),
        item_id: Some("it-30".into()),
        kind: NativeInteractionKind::CommandExecutionApproval {
            approval_kind: "command".into(),
            approval_id: None,
            command: Some("ls".into()),
            cwd: Some("/repo".into()),
            reason: None,
            additional_permissions: None,
            network_approval_context: None,
            available_decisions: vec![ApprovalDecision::Accept, ApprovalDecision::Cancel],
        },
    };

    let mut fut = broker.request(
        "conv-1".into(),
        Some("main".into()),
        Some(id.clone()),
        cmd_req,
    );
    // 手动轮询一次，让事件广播并注册超时计时器，随后在过期前不再轮询 fut。
    let waker = futures::task::noop_waker();
    let mut cx = Context::from_waker(&waker);
    assert!(matches!(fut.as_mut().poll(&mut cx), Poll::Pending));
    let ticket_id = reqs.lock()[0]["ticket_id"]
        .as_str()
        .expect("ticket emitted")
        .to_owned();

    // 虚拟单调时钟推进超过 5s 期限，但等待任务尚未被重新轮询。
    tokio::time::advance(Duration::from_secs(6)).await;

    // 迟到的 Accept 应答必须被拒绝（IPC 返回 false），并触发最终结果为 cancel。
    assert!(!codex_native_respond(
        main_win,
        app.state(),
        NativeRespondArgs {
            ticket_id,
            identity: id,
            response: NativeInteractionResponse::CommandExecution {
                decision: ApprovalDecision::Accept,
            },
        },
    ));
    assert_eq!(fut.await.to_wire(), json!({"decision": "cancel"}));
    assert!(broker.pending.0.lock().is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn command_approval_always_allows_safe_cancel_when_available_decisions_empty_or_accept_only()
{
    let (app, main_win, _other, registry, broker, reqs, _closed) =
        setup_broker(Duration::from_secs(5));
    let id = live_identity(&registry);

    for (idx, available_decisions) in [vec![], vec![ApprovalDecision::Accept]]
        .into_iter()
        .enumerate()
    {
        let req = NativeInteractionRequest {
            id: RequestId::Int(40 + idx as i64),
            thread_id: "thr-1".into(),
            turn_id: Some("turn-1".into()),
            item_id: Some(format!("it-{}", 40 + idx)),
            kind: NativeInteractionKind::CommandExecutionApproval {
                approval_kind: "command".into(),
                approval_id: None,
                command: Some("echo hi".into()),
                cwd: Some("/repo".into()),
                reason: None,
                additional_permissions: None,
                network_approval_context: None,
                available_decisions,
            },
        };
        let fut = tokio::spawn(broker.request(
            "conv-1".into(),
            Some("main".into()),
            Some(id.clone()),
            req,
        ));
        let tid = wait_ticket(&reqs, idx).await;
        // 未声明的 Decline 仍被拒绝且不破坏票据。
        assert!(!codex_native_respond(
            main_win.clone(),
            app.state(),
            NativeRespondArgs {
                ticket_id: tid.clone(),
                identity: id.clone(),
                response: NativeInteractionResponse::CommandExecution {
                    decision: ApprovalDecision::Decline,
                },
            },
        ));
        // 安全取消（Cancel）始终允许终结票据。
        assert!(codex_native_respond(
            main_win.clone(),
            app.state(),
            NativeRespondArgs {
                ticket_id: tid,
                identity: id.clone(),
                response: NativeInteractionResponse::CommandExecution {
                    decision: ApprovalDecision::Cancel,
                },
            },
        ));
        assert_eq!(fut.await.unwrap().to_wire(), json!({"decision": "cancel"}));
    }
}
