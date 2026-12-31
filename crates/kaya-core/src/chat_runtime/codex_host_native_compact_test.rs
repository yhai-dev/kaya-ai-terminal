use super::*;

#[derive(Clone, Copy, Debug)]
enum NativeCompactCase {
    StaleNativeStartedBeforeCompactTurnStart,
    WrongTurnNativeCompletedAfterCompactTurnStart,
    WrongTurnNativeOutputDeltaAfterCompactTurnStart,
}

async fn run_native_compact_case(case: NativeCompactCase) {
    let gateway = MockGatewayBridge::new(18291, 1);
    let stopped = Arc::new(AtomicUsize::new(0));
    let stopped_c = Arc::clone(&stopped);
    let spawner: TestSpawnerFn = Arc::new(move |req| {
        let (io, mut peer) = duplex(1 << 16);
        let (client, events) =
            connect_stdio(io, 1, req.allowed_wire_tools, req.emit_reasoning_deltas);
        client.set_native_protocol(true);
        let endpoint = req.endpoint;
        let wire_model = req.wire_model.clone();

        tokio::spawn(async move {
            while let Some(frame) = peer_read_frame(&mut peer).await {
                if respond_handshake_if_matches(&mut peer, &frame, endpoint, &wire_model).await {
                    continue;
                }
                let method = frame.get("method").and_then(Value::as_str).unwrap_or("");
                let id = frame.get("id").cloned();
                match method {
                    "thread/start" => {
                        peer_write_frame(
                            &mut peer,
                            &json!({"id": id.unwrap(), "result": {"thread": thread_object("thr_ncmp", false)}}),
                        )
                        .await;
                    }
                    "turn/start" => {
                        peer_write_frame(
                            &mut peer,
                            &json!({"id": id.unwrap(), "result": {"turn": {"id": "turn_1", "items": [], "status": "inProgress"}}}),
                        )
                        .await;
                        peer_write_frame(
                            &mut peer,
                            &json!({
                                "method": "item/agentMessage/delta",
                                "params": {"threadId": "thr_ncmp", "turnId": "turn_1", "itemId": "m", "delta": "hi"}
                            }),
                        )
                        .await;
                        peer_write_frame(
                            &mut peer,
                            &json!({
                                "method": "turn/completed",
                                "params": {"threadId": "thr_ncmp", "turn": {"id": "turn_1", "items": [], "status": "completed"}}
                            }),
                        )
                        .await;
                    }
                    "thread/compact/start" => {
                        let tid = frame["params"]["threadId"].as_str().unwrap().to_string();
                        peer_write_frame(&mut peer, &json!({"id": id.unwrap(), "result": {}}))
                            .await;
                        match case {
                            NativeCompactCase::StaleNativeStartedBeforeCompactTurnStart => {
                                peer_write_frame(
                                    &mut peer,
                                    &json!({
                                        "method": "item/started",
                                        "params": {
                                            "threadId": tid, "turnId": "turn_1", "startedAtMs": 1,
                                            "item": {
                                                "id": "cmd_stale", "type": "commandExecution",
                                                "command": "ls", "cwd": "/repo", "status": "inProgress"
                                            }
                                        }
                                    }),
                                )
                                .await;
                            }
                            NativeCompactCase::WrongTurnNativeCompletedAfterCompactTurnStart => {
                                peer_write_frame(
                                    &mut peer,
                                    &json!({
                                        "method": "turn/started",
                                        "params": {"threadId": tid, "turn": {"id": "turn_cmp", "items": [], "status": "inProgress"}}
                                    }),
                                )
                                .await;
                                peer_write_frame(
                                    &mut peer,
                                    &json!({
                                        "method": "item/completed",
                                        "params": {
                                            "threadId": tid, "turnId": "turn_wrong", "completedAtMs": 2,
                                            "item": {
                                                "id": "cmd_wrong", "type": "commandExecution",
                                                "command": "ls", "cwd": "/repo", "status": "completed"
                                            }
                                        }
                                    }),
                                )
                                .await;
                            }
                            NativeCompactCase::WrongTurnNativeOutputDeltaAfterCompactTurnStart => {
                                peer_write_frame(
                                    &mut peer,
                                    &json!({
                                        "method": "turn/started",
                                        "params": {"threadId": tid, "turn": {"id": "turn_cmp", "items": [], "status": "inProgress"}}
                                    }),
                                )
                                .await;
                                peer_write_frame(
                                    &mut peer,
                                    &json!({
                                        "method": "item/commandExecution/outputDelta",
                                        "params": {
                                            "threadId": tid, "turnId": "turn_wrong",
                                            "itemId": "cmd_wrong", "delta": "out"
                                        }
                                    }),
                                )
                                .await;
                            }
                        }
                        // 即便随后补发完整合法压缩序列，宿主也必须已在上方失配时立即失败回收。
                        // 仅在旧回合前置场景下补发 turn/started，避免另外两个场景重复发送 turn/started 导致误通过。
                        if matches!(
                            case,
                            NativeCompactCase::StaleNativeStartedBeforeCompactTurnStart
                        ) {
                            peer_write_frame(
                                &mut peer,
                                &json!({
                                    "method": "turn/started",
                                    "params": {"threadId": tid, "turn": {"id": "turn_cmp", "items": [], "status": "inProgress"}}
                                }),
                            )
                            .await;
                        }
                        peer_write_frame(
                            &mut peer,
                            &json!({
                                "method": "item/completed",
                                "params": {
                                    "threadId": tid, "turnId": "turn_cmp", "completedAtMs": 3,
                                    "item": {"id": "cmp_1", "type": "contextCompaction"}
                                }
                            }),
                        )
                        .await;
                        peer_write_frame(
                            &mut peer,
                            &json!({
                                "method": "turn/completed",
                                "params": {"threadId": tid, "turn": {"id": "turn_cmp", "items": [], "status": "completed"}}
                            }),
                        )
                        .await;
                    }
                    _ => {}
                }
            }
        });

        let stopped = Arc::clone(&stopped_c);
        Ok(TestSpawnedSidecar {
            anchor: ProcessIdentity {
                pid: 9691,
                started_at: 791,
            },
            epoch: 1,
            cwd: "/tmp/codex-test-domain".to_string(),
            client,
            events,
            on_stop: Some(Box::new(move || {
                Box::pin(async move {
                    stopped.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                })
            })),
        })
    });

    let host = CodexRuntimeHost::new_with_spawner(
        PathBuf::from("/tmp/codex-domains"),
        gateway.clone(),
        spawner,
    );
    let (_tx, rx) = watch::channel(false);
    host.run_turn(base_turn_params(
        "c_ncmp",
        "dom-ncmp",
        "deepseek",
        "deepseek-v4.1-flash",
        1,
        ToolRegistry::new(),
        ConversationStore::new(),
        Arc::new(RecordingSink::new()),
        rx.clone(),
    ))
    .await
    .expect("initial turn");
    assert!(host.has_conversation("c_ncmp").await);
    assert_eq!(gateway.active_grant_count(), 1);

    let outcome = host
        .compact_conversation("c_ncmp", ("deepseek", "deepseek-v4.1-flash"), rx)
        .await;
    assert_eq!(
        outcome.err(),
        Some(RuntimeError::ProtocolError),
        "{case:?}: must reject native item/delta from mismatched turn"
    );
    assert!(
        !host.has_conversation("c_ncmp").await,
        "{case:?}: conversation binding must be invalidated"
    );
    assert_eq!(
        gateway.active_grant_count(),
        0,
        "{case:?}: gateway grant must be revoked"
    );
    assert_eq!(
        stopped.load(Ordering::SeqCst),
        1,
        "{case:?}: sidecar must be stopped"
    );
}

#[tokio::test]
async fn r1_b2_compact_rejects_stale_and_wrong_turn_native_items_and_deltas() {
    for case in [
        NativeCompactCase::StaleNativeStartedBeforeCompactTurnStart,
        NativeCompactCase::WrongTurnNativeCompletedAfterCompactTurnStart,
        NativeCompactCase::WrongTurnNativeOutputDeltaAfterCompactTurnStart,
    ] {
        run_native_compact_case(case).await;
    }
}
