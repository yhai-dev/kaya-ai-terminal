use super::*;
use crate::memory::lease::ScopeAuthorityStore;
use crate::memory::scope::{GLOBAL_SCOPE_KEY, UNBOUND_SCOPE_KEY};
use std::sync::atomic::{AtomicU64, AtomicUsize};

fn make_system_slot_host(
    work: &Path,
    gateway: Arc<MockGatewayBridge>,
    spawner: TestSpawnerFn,
) -> CodexRuntimeHost {
    let mut host = CodexRuntimeHost::new_with_spawner(work.join("domains"), gateway, spawner);
    host.system_codex = true;
    host.system_memory_root = Some(work.join("memory"));
    host.desktop_root = Some(work.to_path_buf());
    host.test_system_program_resolver =
        Some(Arc::new(|| Ok(SystemCodexProgram::synthetic_for_test(100))));
    host
}

async fn make_unbound_proof_at(
    host: &CodexRuntimeHost,
    conv_id: &str,
    global_epoch: u64,
) -> MemoryThreadProof {
    host.bind_conversation_memory_scope(conv_id, UNBOUND_SCOPE_KEY);
    host.observe_memory_authority_epoch(GLOBAL_SCOPE_KEY, Some(global_epoch))
        .await;
    host.observe_memory_authority_epoch(UNBOUND_SCOPE_KEY, Some(0))
        .await;
    let epochs = vec![
        (GLOBAL_SCOPE_KEY.to_owned(), Some(global_epoch)),
        (UNBOUND_SCOPE_KEY.to_owned(), Some(0)),
    ];
    host.memory_thread_proof(conv_id, &epochs)
        .expect("unbound proof must be issued")
}

async fn make_unbound_proof(host: &CodexRuntimeHost, conv_id: &str) -> MemoryThreadProof {
    make_unbound_proof_at(host, conv_id, 0).await
}

fn slot_test_spawner_with_log(
    epoch_counter: Arc<AtomicU64>,
    spawned_domains: Option<Arc<parking_lot::Mutex<Vec<String>>>>,
) -> TestSpawnerFn {
    Arc::new(move |req| {
        if let Some(log) = &spawned_domains {
            log.lock().push(req.domain_key.clone());
        }
        let epoch = epoch_counter.fetch_add(1, Ordering::SeqCst);
        let (io, mut peer) = duplex(1 << 16);
        let (client, events) =
            connect_stdio(io, epoch, req.allowed_wire_tools, req.emit_reasoning_deltas);
        let endpoint = req.endpoint;
        let wire_model = req.wire_model.clone();
        let mem_enabled = req.domain_key == SYSTEM_CHAT_SLOT;
        tokio::spawn(async move {
            while let Some(frame) = peer_read_frame(&mut peer).await {
                if frame["method"].as_str() == Some("config/read") {
                    if let Some(id) = frame.get("id") {
                        peer_write_frame(
                            &mut peer,
                            &json!({
                                "id": id,
                                "result": {
                                    "config": {
                                        "model": wire_model,
                                        "model_provider": PROD_PROVIDER_ID,
                                        "approvals_reviewer": "user",
                                        "web_search": "disabled",
                                        "model_providers": {
                                            PROD_PROVIDER_ID: {
                                                "base_url": format!("http://{endpoint}/v1"),
                                                "env_key": PROD_GATEWAY_TOKEN_ENV
                                            }
                                        },
                                        "features": { "memories": mem_enabled },
                                        "memories": {
                                            "use_memories": mem_enabled,
                                            "generate_memories": mem_enabled,
                                            "extract_model": wire_model,
                                            "consolidation_model": wire_model
                                        }
                                    },
                                    "origins": {}
                                }
                            }),
                        )
                        .await;
                    }
                    continue;
                }
                if respond_handshake_if_matches(&mut peer, &frame, endpoint, &wire_model).await {
                    continue;
                }
                match frame["method"].as_str() {
                    Some("thread/start") => {
                        let ephemeral = frame["params"]["ephemeral"].as_bool().unwrap_or(false);
                        let tid = uuid::Uuid::new_v4().to_string();
                        peer_write_frame(
                            &mut peer,
                            &json!({
                                "id": frame["id"],
                                "result": {
                                    "thread": thread_object(&tid, ephemeral),
                                    "cwd": "/tmp/codex-test-domain",
                                    "model": wire_model,
                                    "modelProvider": PROD_PROVIDER_ID,
                                    "approvalPolicy": "on-request",
                                    "approvalsReviewer": "user",
                                    "sandbox": { "type": "dangerFullAccess" }
                                }
                            }),
                        )
                        .await;
                    }
                    Some("turn/start") => {
                        let tid = frame["params"]["threadId"]
                            .as_str()
                            .unwrap_or("thr")
                            .to_string();
                        peer_write_frame(
                            &mut peer,
                            &json!({"id": frame["id"], "result": {"turn": {"id": "turn-1", "items": [], "status": "inProgress"}}}),
                        )
                        .await;
                        peer_write_frame(
                            &mut peer,
                            &json!({"method": "item/completed", "params": {
                                "threadId": tid, "turnId": "turn-1", "completedAtMs": 1,
                                "item": {"id": "msg-1", "type": "agentMessage", "text": "ok"}
                            }}),
                        )
                        .await;
                        peer_write_frame(
                            &mut peer,
                            &json!({"method": "turn/completed", "params": {
                                "threadId": tid, "turn": {"id": "turn-1", "items": [], "status": "completed"}
                            }}),
                        )
                        .await;
                    }
                    _ => {}
                }
            }
        });
        Ok(TestSpawnedSidecar {
            anchor: ProcessIdentity {
                pid: 9800 + epoch as i32,
                started_at: 1000 + epoch,
            },
            epoch,
            cwd: "/tmp/codex-test-domain".into(),
            client,
            events,
            on_stop: None,
        })
    })
}

fn slot_test_spawner(epoch_counter: Arc<AtomicU64>) -> TestSpawnerFn {
    slot_test_spawner_with_log(epoch_counter, None)
}

#[tokio::test]
async fn dual_slot_isolates_temp_turns_and_preserves_warm_main_slot() {
    let work = tempfile::tempdir().unwrap();
    let gateway = MockGatewayBridge::new(18401, 1);
    let host = make_system_slot_host(
        work.path(),
        gateway.clone(),
        slot_test_spawner(Arc::new(AtomicU64::new(1))),
    );

    let (_tx, rx) = watch::channel(false);
    let mut main_p = base_turn_params(
        "conv-main",
        "ignored",
        "p",
        "m1",
        1,
        ToolRegistry::new(),
        ConversationStore::new(),
        Arc::new(RecordingSink::default()),
        rx,
    );
    main_p.memory_thread =
        CodexMemoryThread::Verified(make_unbound_proof(&host, "conv-main").await);
    host.run_turn(main_p).await.unwrap();
    let main_epoch = host.pool.lock().domains[SYSTEM_CHAT_SLOT]
        .live_epoch
        .load(Ordering::Acquire);
    assert!(main_epoch > 0);

    // 图片回合走临时槽且不驱逐主槽。
    let (_tx, rx) = watch::channel(false);
    let mut img_p = base_turn_params(
        "conv-img",
        "ignored",
        "p",
        "m1",
        1,
        ToolRegistry::new(),
        ConversationStore::new(),
        Arc::new(RecordingSink::default()),
        rx,
    );
    img_p.images = vec![ImageAttachment {
        mime: "image/png".into(),
        data_base64: "AAAA".into(),
    }];
    img_p.memory_thread = CodexMemoryThread::Verified(make_unbound_proof(&host, "conv-img").await);
    host.run_turn(img_p).await.unwrap();
    assert_eq!(
        host.pool.lock().domains[SYSTEM_CHAT_SLOT]
            .live_epoch
            .load(Ordering::Acquire),
        main_epoch
    );
    assert!(host.pool.lock().domains.contains_key(SYSTEM_CHAT_TEMP_SLOT));

    // read_only_report 走临时槽且不驱逐主槽。
    let (_tx, rx) = watch::channel(false);
    let mut ro_p = base_turn_params(
        "conv-ro",
        "ignored",
        "p",
        "m1",
        1,
        ToolRegistry::new(),
        ConversationStore::new(),
        Arc::new(RecordingSink::default()),
        rx,
    );
    ro_p.read_only_report = true;
    ro_p.memory_thread = CodexMemoryThread::Verified(make_unbound_proof(&host, "conv-ro").await);
    host.run_turn(ro_p).await.unwrap();

    // Untracked（缺少 system_home_authority）直接走临时槽，不驱逐主槽。
    let (_tx, rx) = watch::channel(false);
    let mut untracked = base_turn_params(
        "conv-untracked",
        "ignored",
        "p",
        "m1",
        1,
        ToolRegistry::new(),
        ConversationStore::new(),
        Arc::new(RecordingSink::default()),
        rx,
    );
    untracked.memory_thread = CodexMemoryThread::Untracked;
    host.run_turn(untracked).await.unwrap();

    // 换模型 m2 + scoped 监督报告：前置无副作用准入绝不提前拆毁主槽，直接转临时槽执行。
    let (_tx, rx) = watch::channel(false);
    let mut scoped_p = base_turn_params(
        "conv-scoped",
        "ignored",
        "p",
        "m2",
        1,
        ToolRegistry::new(),
        ConversationStore::new(),
        Arc::new(RecordingSink::default()),
        rx,
    );
    scoped_p.memory_thread =
        CodexMemoryThread::Verified(make_unbound_proof(&host, "conv-scoped").await);
    host.run_turn_with_supervisor_context(scoped_p, || {
        Some(ScopedSupervisorContext {
            latest_text: Box::new(|| Some("read-only supervisor note".into())),
            submitted: Box::new(|| {}),
            permit: Arc::new(TestReportPermit),
        })
    })
    .await
    .unwrap();

    // 延迟历史交接摘要（主槽初判后发现需临时交接）同样不得拆毁主槽。
    let history = ConversationStore::new();
    history
        .append_messages_with_scope_for_turn(
            "conv-prior",
            vec![(
                Message {
                    id: "prev-1".into(),
                    turn_identity: None,
                    role: Role::User,
                    content: "prior user message".into(),
                    reasoning: None,
                    tool_calls: None,
                    tool_call_id: None,
                    images: Vec::new(),
                    created_at: 1,
                },
                Some("prior user message".into()),
            )],
            crate::memory::types::MemoryScope::Unbound,
            None,
            || Some(()),
        )
        .await;
    let (_tx, rx) = watch::channel(false);
    let mut prior_p = base_turn_params(
        "conv-prior",
        "ignored",
        "p",
        "m1",
        1,
        ToolRegistry::new(),
        history,
        Arc::new(RecordingSink::default()),
        rx,
    );
    prior_p.handoff_scope = Some(crate::memory::types::MemoryScope::Unbound);
    prior_p.memory_thread =
        CodexMemoryThread::Verified(make_unbound_proof(&host, "conv-prior").await);
    host.run_turn(prior_p).await.unwrap();

    assert_eq!(
        host.pool.lock().domains[SYSTEM_CHAT_SLOT]
            .live_epoch
            .load(Ordering::Acquire),
        main_epoch,
        "warm main slot must survive all temporary, untracked, scoped, and handoff turns"
    );
    host.shutdown_all().await;
}

#[tokio::test]
async fn temp_followup_two_hop_reroute_and_explicit_resume_routing() {
    let work = tempfile::tempdir().unwrap();
    let gateway = MockGatewayBridge::new(18402, 1);
    let spawned_domains = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let host = make_system_slot_host(
        work.path(),
        gateway.clone(),
        slot_test_spawner_with_log(Arc::new(AtomicU64::new(1)), Some(spawned_domains.clone())),
    );

    // 1. 图片回合在临时槽建立绑定；无图片追问延续临时槽不触碰主槽。
    let history = ConversationStore::new();
    let (_tx, rx) = watch::channel(false);
    let mut first = base_turn_params(
        "conv-follow",
        "ignored",
        "p",
        "m1",
        1,
        ToolRegistry::new(),
        history.clone(),
        Arc::new(RecordingSink::default()),
        rx,
    );
    first.images = vec![ImageAttachment {
        mime: "image/png".into(),
        data_base64: "AAAA".into(),
    }];
    first.memory_thread =
        CodexMemoryThread::Verified(make_unbound_proof(&host, "conv-follow").await);
    host.run_turn(first).await.unwrap();
    let temp_epoch = host.pool.lock().domains[SYSTEM_CHAT_TEMP_SLOT]
        .live_epoch
        .load(Ordering::Acquire);
    assert!(!host.pool.lock().domains.contains_key(SYSTEM_CHAT_SLOT));

    let (_tx, rx) = watch::channel(false);
    let mut followup = base_turn_params(
        "conv-follow",
        "ignored",
        "p",
        "m1",
        1,
        ToolRegistry::new(),
        history.clone(),
        Arc::new(RecordingSink::default()),
        rx,
    );
    followup.memory_thread =
        CodexMemoryThread::Verified(make_unbound_proof(&host, "conv-follow").await);
    host.run_turn(followup).await.unwrap();
    assert_eq!(
        host.pool.lock().domains[SYSTEM_CHAT_TEMP_SLOT]
            .live_epoch
            .load(Ordering::Acquire),
        temp_epoch
    );
    assert!(!host.pool.lock().domains.contains_key(SYSTEM_CHAT_SLOT));

    // 2. 临时槽换代使旧绑定失效 + 历史记录触发动态交接：验证 InitialTempFollow -> Main -> ForcedTemp 两跳有向转移。
    {
        let mut pool = host.pool.lock();
        let next_ver = pool.next_binding_version();
        let b = pool.conversations.get_mut("conv-follow").unwrap();
        b.sidecar_epoch = temp_epoch + 77;
        b.binding_version = next_ver;
        pool.domains[SYSTEM_CHAT_TEMP_SLOT]
            .live_epoch
            .store(temp_epoch + 77, Ordering::Release);
    }
    history
        .append_messages_with_scope_for_turn(
            "conv-follow",
            vec![(
                Message {
                    id: "h-1".into(),
                    turn_identity: None,
                    role: Role::User,
                    content: "old context".into(),
                    reasoning: None,
                    tool_calls: None,
                    tool_call_id: None,
                    images: Vec::new(),
                    created_at: 1,
                },
                Some("old context".into()),
            )],
            crate::memory::types::MemoryScope::Unbound,
            None,
            || Some(()),
        )
        .await;
    let (_tx, rx) = watch::channel(false);
    let mut two_hop = base_turn_params(
        "conv-follow",
        "ignored",
        "p",
        "m1",
        1,
        ToolRegistry::new(),
        history.clone(),
        Arc::new(RecordingSink::default()),
        rx,
    );
    two_hop.handoff_scope = Some(crate::memory::types::MemoryScope::Unbound);
    two_hop.memory_thread =
        CodexMemoryThread::Verified(make_unbound_proof(&host, "conv-follow").await);
    host.run_turn(two_hop).await.unwrap();
    assert_eq!(
        host.pool.lock().conversations["conv-follow"].domain_key,
        SYSTEM_CHAT_TEMP_SLOT
    );
    assert!(
        host.pool
            .lock()
            .domains
            .get(SYSTEM_CHAT_SLOT)
            .is_none_or(|s| s.live_epoch.load(Ordering::Acquire) == 0),
        "2-hop reroute must not spawn a sidecar on main slot"
    );

    // 3. 即使存在活跃临时绑定，显式 resume_fingerprint 必须直接进入主槽而非临时槽。
    let temp_epoch_before_resume = host.pool.lock().domains[SYSTEM_CHAT_TEMP_SLOT]
        .live_epoch
        .load(Ordering::Acquire);
    let (_tx, rx) = watch::channel(false);
    let mut explicit_resume = base_turn_params(
        "conv-follow",
        "ignored",
        "p",
        "m1",
        1,
        ToolRegistry::new(),
        history,
        Arc::new(RecordingSink::default()),
        rx,
    );
    explicit_resume.resume_fingerprint = Some("nonexistent-fingerprint".into());
    explicit_resume.memory_thread =
        CodexMemoryThread::Verified(make_unbound_proof(&host, "conv-follow").await);
    let err = host.run_turn(explicit_resume).await.unwrap_err();
    assert_eq!(err, RuntimeError::SessionUnavailable);
    assert!(
        spawned_domains.lock().iter().any(|d| d == SYSTEM_CHAT_SLOT),
        "explicit resume_fingerprint must route to and spawn on main slot rather than temp follow"
    );
    assert_eq!(
        host.pool.lock().domains[SYSTEM_CHAT_TEMP_SLOT]
            .live_epoch
            .load(Ordering::Acquire),
        temp_epoch_before_resume,
        "explicit resume_fingerprint failure on main slot must not disturb warm temp slot"
    );

    host.shutdown_all().await;
}

#[tokio::test]
async fn concurrent_handoff_pending_binding_is_not_deleted_on_stale_temp_follow_check() {
    let work = tempfile::tempdir().unwrap();
    let gateway = MockGatewayBridge::new(18406, 1);
    let host = make_system_slot_host(
        work.path(),
        gateway,
        slot_test_spawner(Arc::new(AtomicU64::new(1))),
    );

    let (_tx, rx) = watch::channel(false);
    let mut first = base_turn_params(
        "conv-handoff-race",
        "ignored",
        "p",
        "m1",
        1,
        ToolRegistry::new(),
        ConversationStore::new(),
        Arc::new(RecordingSink::default()),
        rx,
    );
    first.images = vec![ImageAttachment {
        mime: "image/png".into(),
        data_base64: "AAAA".into(),
    }];
    first.memory_thread =
        CodexMemoryThread::Verified(make_unbound_proof(&host, "conv-handoff-race").await);
    host.run_turn(first).await.unwrap();

    // 捕获旧版本号，模拟并发更新使同一绑定进入 handoff_pending 且版本号推进。
    let (captured_tid, captured_epoch, captured_ver) = {
        let mut pool = host.pool.lock();
        let next_ver = pool.next_binding_version();
        let b = pool.conversations.get_mut("conv-handoff-race").unwrap();
        let snapshot = (b.thread_id.clone(), b.sidecar_epoch, b.binding_version);
        b.handoff_pending = true;
        b.binding_version = next_ver;
        snapshot
    };
    assert!(!host.verify_or_prune_temp_follow(
        "conv-handoff-race",
        (&captured_tid, captured_epoch, captured_ver),
        captured_epoch + 1,
    ));
    assert!(
        host.pool
            .lock()
            .conversations
            .get("conv-handoff-race")
            .is_some_and(|b| b.handoff_pending),
        "concurrent handoff_pending binding with newer version must NOT be deleted"
    );
    host.shutdown_all().await;
}

#[tokio::test]
async fn global_invalidation_retires_both_main_and_temp_slots() {
    let work = tempfile::tempdir().unwrap();
    let gateway = MockGatewayBridge::new(18403, 1);
    let host = make_system_slot_host(
        work.path(),
        gateway.clone(),
        slot_test_spawner(Arc::new(AtomicU64::new(1))),
    );

    for (cid, has_img) in [("c-main", false), ("c-temp", true)] {
        let (_tx, rx) = watch::channel(false);
        let mut p = base_turn_params(
            cid,
            "ignored",
            "p",
            "m1",
            1,
            ToolRegistry::new(),
            ConversationStore::new(),
            Arc::new(RecordingSink::default()),
            rx,
        );
        if has_img {
            p.images = vec![ImageAttachment {
                mime: "image/png".into(),
                data_base64: "AAAA".into(),
            }];
        }
        p.memory_thread = CodexMemoryThread::Verified(make_unbound_proof(&host, cid).await);
        host.run_turn(p).await.unwrap();
    }
    assert!(host.pool.lock().domains.contains_key(SYSTEM_CHAT_SLOT));
    assert!(host.pool.lock().domains.contains_key(SYSTEM_CHAT_TEMP_SLOT));

    let next_global_epoch =
        ScopeAuthorityStore::open_or_init(&work.path().join("memory"), GLOBAL_SCOPE_KEY)
            .unwrap()
            .advance(false)
            .unwrap()
            .thread_invalidation_epoch;
    host.invalidate_memory_scope(GLOBAL_SCOPE_KEY, next_global_epoch)
        .await;
    assert!(!host.pool.lock().domains.contains_key(SYSTEM_CHAT_SLOT));
    assert!(!host.pool.lock().domains.contains_key(SYSTEM_CHAT_TEMP_SLOT));
    assert_eq!(gateway.active_grant_count(), 0);

    for (cid, has_img) in [("c-main-2", false), ("c-temp-2", true)] {
        let (_tx, rx) = watch::channel(false);
        let mut p = base_turn_params(
            cid,
            "ignored",
            "p",
            "m1",
            1,
            ToolRegistry::new(),
            ConversationStore::new(),
            Arc::new(RecordingSink::default()),
            rx,
        );
        if has_img {
            p.images = vec![ImageAttachment {
                mime: "image/png".into(),
                data_base64: "AAAA".into(),
            }];
        }
        p.memory_thread =
            CodexMemoryThread::Verified(make_unbound_proof_at(&host, cid, next_global_epoch).await);
        host.run_turn(p).await.unwrap();
    }
    host.invalidate_all_memory_threads().await;
    assert!(!host.pool.lock().domains.contains_key(SYSTEM_CHAT_SLOT));
    assert!(!host.pool.lock().domains.contains_key(SYSTEM_CHAT_TEMP_SLOT));
    assert_eq!(gateway.active_grant_count(), 0);
}

#[tokio::test]
async fn cross_slot_reroute_aborts_if_global_memory_invalidates_before_forced_temp() {
    let work = tempfile::tempdir().unwrap();
    let gateway = MockGatewayBridge::new(18407, 1);
    let host = Arc::new(make_system_slot_host(
        work.path(),
        gateway,
        slot_test_spawner(Arc::new(AtomicU64::new(1))),
    ));

    let (_tx, rx) = watch::channel(false);
    let mut scoped_p = base_turn_params(
        "conv-reroute-revoke",
        "ignored",
        "p",
        "m1",
        1,
        ToolRegistry::new(),
        ConversationStore::new(),
        Arc::new(RecordingSink::default()),
        rx,
    );
    scoped_p.memory_thread =
        CodexMemoryThread::Verified(make_unbound_proof(&host, "conv-reroute-revoke").await);

    // 在 scoped 回调触发重路由时并发推进全局记忆失效代次，ForcedTemp 持锁复核必须返回 RouteRevoked。
    let host_for_cb = Arc::clone(&host);
    let err = host
        .run_turn_with_supervisor_context(scoped_p, move || {
            host_for_cb.pool.lock().global_memory_epoch += 1;
            Some(ScopedSupervisorContext {
                latest_text: Box::new(|| Some("stale supervisor context".into())),
                submitted: Box::new(|| {}),
                permit: Arc::new(TestReportPermit),
            })
        })
        .await
        .unwrap_err();
    assert_eq!(err, RuntimeError::RouteRevoked);
    assert!(!host.pool.lock().domains.contains_key(SYSTEM_CHAT_TEMP_SLOT));
    host.shutdown_all().await;
}

#[tokio::test]
async fn lru_eviction_protects_system_main_slot_over_temp_and_other_slots() {
    let work = tempfile::tempdir().unwrap();
    let gateway = MockGatewayBridge::new(18408, 1);
    let spawned = Arc::new(AtomicUsize::new(0));
    let spawned_c = Arc::clone(&spawned);
    let inner = slot_test_spawner(Arc::new(AtomicU64::new(1)));
    let spawner: TestSpawnerFn = Arc::new(move |req| {
        spawned_c.fetch_add(1, Ordering::SeqCst);
        inner(req)
    });
    let host = make_system_slot_host(work.path(), gateway, spawner);

    // 预热主槽（最旧 LRU），再建立临时槽，然后填满剩余槽位触发淘汰。
    let (_tx, rx) = watch::channel(false);
    let mut m = base_turn_params(
        "lru-main",
        "ignored",
        "p",
        "m1",
        1,
        ToolRegistry::new(),
        ConversationStore::new(),
        Arc::new(RecordingSink::default()),
        rx,
    );
    m.memory_thread = CodexMemoryThread::Verified(make_unbound_proof(&host, "lru-main").await);
    host.run_turn(m).await.unwrap();
    let main_epoch = host.pool.lock().domains[SYSTEM_CHAT_SLOT]
        .live_epoch
        .load(Ordering::Acquire);

    let (_tx, rx) = watch::channel(false);
    let mut t = base_turn_params(
        "lru-temp",
        "ignored",
        "p",
        "m1",
        1,
        ToolRegistry::new(),
        ConversationStore::new(),
        Arc::new(RecordingSink::default()),
        rx,
    );
    t.images = vec![ImageAttachment {
        mime: "image/png".into(),
        data_base64: "AAAA".into(),
    }];
    t.memory_thread = CodexMemoryThread::Verified(make_unbound_proof(&host, "lru-temp").await);
    host.run_turn(t).await.unwrap();

    // 人为塞入 2 个空闲其他域使总槽数达到 MAX_ACTIVE_DOMAINS (4)，再申请第 5 个域触发 LRU 淘汰。
    for extra in ["extra-1", "extra-2"] {
        let (_tx, rx) = watch::channel(false);
        let (slot, _lease, _g) = host
            .acquire_locked_slot(extra, DomainLane::Supervisor, &rx)
            .await
            .unwrap();
        slot.live_epoch.store(900, Ordering::Release);
    }
    let (_tx, rx) = watch::channel(false);
    let _ = host
        .acquire_locked_slot("extra-3", DomainLane::Main, &rx)
        .await
        .unwrap();

    assert_eq!(
        host.pool.lock().domains[SYSTEM_CHAT_SLOT]
            .live_epoch
            .load(Ordering::Acquire),
        main_epoch,
        "LRU eviction must protect SYSTEM_CHAT_SLOT ahead of other idle slots"
    );
    host.shutdown_all().await;
}

#[derive(Default)]
struct SlotTrace {
    spawns: parking_lot::Mutex<Vec<String>>,
    starts: parking_lot::Mutex<Vec<(String, String, bool)>>,
    resumes: parking_lot::Mutex<Vec<(String, String)>>,
    turns: parking_lot::Mutex<Vec<(String, String, String)>>,
}

fn desktop_turn_identity(cid: &str, turn_id: &str) -> TurnIdentity {
    TurnIdentity {
        process_epoch: "test".into(),
        runtime_turn_id: turn_id.into(),
        conversation_id: cid.into(),
        turn_id: Some(turn_id.into()),
        turn_origin: "desktop".into(),
        inline_optimize_attempt_id: None,
        chat_session_id: Some("sess-1".into()),
        owner_view_id: Some("view-1".into()),
    }
}

fn tracing_slot_spawner(
    epoch_counter: Arc<AtomicU64>,
    trace: Arc<SlotTrace>,
    temp_peer_drop: Option<Arc<parking_lot::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>>>,
) -> TestSpawnerFn {
    let completed_ms = Arc::new(AtomicU64::new(1000));
    Arc::new(move |req| {
        let domain_key = req.domain_key.clone();
        trace.spawns.lock().push(domain_key.clone());
        let epoch = epoch_counter.fetch_add(1, Ordering::SeqCst);
        let (io, mut peer) = duplex(1 << 16);
        let (client, events) =
            connect_stdio(io, epoch, req.allowed_wire_tools, req.emit_reasoning_deltas);
        let endpoint = req.endpoint;
        let wire_model = req.wire_model.clone();
        let mem_enabled = domain_key == SYSTEM_CHAT_SLOT;
        let trace = Arc::clone(&trace);
        let completed_ms = Arc::clone(&completed_ms);
        let mut kill_rx = if domain_key == SYSTEM_CHAT_TEMP_SLOT {
            temp_peer_drop.as_ref().and_then(|slot| slot.lock().take())
        } else {
            None
        };
        tokio::spawn(async move {
            loop {
                let frame = if let Some(rx) = kill_rx.as_mut() {
                    tokio::select! {
                        biased;
                        _ = rx => break,
                        f = peer_read_frame(&mut peer) => match f {
                            Some(f) => f,
                            None => break,
                        }
                    }
                } else {
                    match peer_read_frame(&mut peer).await {
                        Some(f) => f,
                        None => break,
                    }
                };
                if frame["method"].as_str() == Some("config/read") {
                    if let Some(id) = frame.get("id") {
                        peer_write_frame(
                            &mut peer,
                            &json!({
                                "id": id,
                                "result": {
                                    "config": {
                                        "model": wire_model,
                                        "model_provider": PROD_PROVIDER_ID,
                                        "approvals_reviewer": "user",
                                        "web_search": "disabled",
                                        "model_providers": {
                                            PROD_PROVIDER_ID: {
                                                "base_url": format!("http://{endpoint}/v1"),
                                                "env_key": PROD_GATEWAY_TOKEN_ENV
                                            }
                                        },
                                        "features": { "memories": mem_enabled },
                                        "memories": {
                                            "use_memories": mem_enabled,
                                            "generate_memories": mem_enabled,
                                            "extract_model": wire_model,
                                            "consolidation_model": wire_model
                                        }
                                    },
                                    "origins": {}
                                }
                            }),
                        )
                        .await;
                    }
                    continue;
                }
                if respond_handshake_if_matches(&mut peer, &frame, endpoint, &wire_model).await {
                    continue;
                }
                match frame["method"].as_str() {
                    Some("thread/start") => {
                        let ephemeral = frame["params"]["ephemeral"].as_bool().unwrap_or(false);
                        let tid = uuid::Uuid::new_v4().to_string();
                        trace
                            .starts
                            .lock()
                            .push((domain_key.clone(), tid.clone(), ephemeral));
                        peer_write_frame(
                            &mut peer,
                            &json!({
                                "id": frame["id"],
                                "result": {
                                    "thread": thread_object(&tid, ephemeral),
                                    "cwd": "/tmp/codex-test-domain",
                                    "model": wire_model,
                                    "modelProvider": PROD_PROVIDER_ID,
                                    "approvalPolicy": "on-request",
                                    "approvalsReviewer": "user",
                                    "sandbox": { "type": "dangerFullAccess" }
                                }
                            }),
                        )
                        .await;
                    }
                    Some("thread/resume") => {
                        let tid = frame["params"]["threadId"]
                            .as_str()
                            .unwrap_or("")
                            .to_string();
                        trace.resumes.lock().push((domain_key.clone(), tid.clone()));
                        peer_write_frame(
                            &mut peer,
                            &json!({
                                "id": frame["id"],
                                "result": {
                                    "thread": thread_object(&tid, false),
                                    "cwd": "/tmp/codex-test-domain",
                                    "model": wire_model,
                                    "modelProvider": PROD_PROVIDER_ID,
                                    "approvalPolicy": "on-request",
                                    "approvalsReviewer": "user",
                                    "sandbox": { "type": "dangerFullAccess" }
                                }
                            }),
                        )
                        .await;
                    }
                    Some("turn/start") => {
                        let tid = frame["params"]["threadId"]
                            .as_str()
                            .unwrap_or("")
                            .to_string();
                        let input = frame["params"]["input"].to_string();
                        trace
                            .turns
                            .lock()
                            .push((domain_key.clone(), tid.clone(), input));
                        let ts = completed_ms.fetch_add(1000, Ordering::SeqCst);
                        peer_write_frame(
                            &mut peer,
                            &json!({"id": frame["id"], "result": {"turn": {"id": "turn-1", "items": [], "status": "inProgress"}}}),
                        )
                        .await;
                        peer_write_frame(
                            &mut peer,
                            &json!({"method": "item/completed", "params": {
                                "threadId": tid, "turnId": "turn-1", "completedAtMs": ts,
                                "item": {"id": "msg-1", "type": "agentMessage", "text": "ok"}
                            }}),
                        )
                        .await;
                        peer_write_frame(
                            &mut peer,
                            &json!({"method": "turn/completed", "params": {
                                "threadId": tid, "turn": {"id": "turn-1", "items": [], "status": "completed"}
                            }}),
                        )
                        .await;
                    }
                    _ => {}
                }
            }
        });
        Ok(TestSpawnedSidecar {
            anchor: ProcessIdentity {
                pid: 9900 + epoch as i32,
                started_at: 2000 + epoch,
            },
            epoch,
            cwd: "/tmp/codex-test-domain".into(),
            client,
            events,
            on_stop: None,
        })
    })
}

#[tokio::test]
async fn valid_persistent_resume_succeeds_while_active_temp_binding_exists() {
    let work = tempfile::tempdir().unwrap();
    let gateway = MockGatewayBridge::new(18411, 1);
    let trace = Arc::new(SlotTrace::default());
    let host = make_system_slot_host(
        work.path(),
        gateway,
        tracing_slot_spawner(Arc::new(AtomicU64::new(1)), Arc::clone(&trace), None),
    );
    let store = ConversationStore::new();
    let cid = store.create().await;
    let view = store.for_codex_chat(&["codex-desktop", "p", "m1"]);

    let make_turn = |turn_id: &str, rx: watch::Receiver<bool>| {
        let mut p = base_turn_params(
            &cid,
            "ignored",
            "p",
            "m1",
            1,
            ToolRegistry::new(),
            view.clone(),
            Arc::new(RecordingSink::default()),
            rx,
        );
        p.user_text = turn_id.into();
        p.handoff_scope = Some(crate::memory::types::MemoryScope::Unbound);
        p.turn_identity = Some(desktop_turn_identity(&cid, turn_id));
        p
    };

    // 1. 持久回合在主槽创建持久线程并落盘 CodexThreadLink。
    store
        .bind_turn_memory_scope(&cid, Some("t1"), crate::memory::types::MemoryScope::Unbound)
        .await;
    let (_tx, rx) = watch::channel(false);
    let mut t1 = make_turn("t1", rx);
    t1.memory_thread = CodexMemoryThread::Verified(make_unbound_proof(&host, &cid).await);
    host.run_turn(t1).await.unwrap();
    let saved_v1 = view
        .codex_thread(&cid)
        .await
        .1
        .expect("persistent thread link must be saved");
    let main_epoch_v1 = host.pool.lock().domains[SYSTEM_CHAT_SLOT]
        .live_epoch
        .load(Ordering::Acquire);
    let fp_v1 = saved_v1.resume_fingerprint(&cid).unwrap();

    // 2. 同会话图片回合在临时槽覆盖 pool.conversations，主槽热进程与 started_thread_ids 保持不变。
    store
        .bind_turn_memory_scope(&cid, Some("t2"), crate::memory::types::MemoryScope::Unbound)
        .await;
    let (_tx, rx) = watch::channel(false);
    let mut t2 = make_turn("t2", rx);
    t2.images = vec![ImageAttachment {
        mime: "image/png".into(),
        data_base64: "AAAA".into(),
    }];
    t2.memory_thread = CodexMemoryThread::Verified(make_unbound_proof(&host, &cid).await);
    host.run_turn(t2).await.unwrap();
    assert_eq!(
        host.pool.lock().conversations[&cid].domain_key,
        SYSTEM_CHAT_TEMP_SLOT
    );
    assert_eq!(
        host.pool.lock().domains[SYSTEM_CHAT_SLOT]
            .live_epoch
            .load(Ordering::Acquire),
        main_epoch_v1
    );

    // 3. 携带有效持久指纹首次恢复：必须换代主槽并通过 thread/resume 保持同一 UUID。
    store
        .bind_turn_memory_scope(&cid, Some("t3"), crate::memory::types::MemoryScope::Unbound)
        .await;
    let (_tx, rx) = watch::channel(false);
    let mut t3 = make_turn("t3", rx);
    t3.resume_fingerprint = Some(fp_v1.clone());
    t3.memory_thread = CodexMemoryThread::Verified(make_unbound_proof(&host, &cid).await);
    host.run_turn(t3).await.unwrap();

    let saved_v3 = view.codex_thread(&cid).await.1.unwrap();
    assert_eq!(saved_v3.thread_id, saved_v1.thread_id);
    assert_ne!(
        host.pool.lock().domains[SYSTEM_CHAT_SLOT]
            .live_epoch
            .load(Ordering::Acquire),
        main_epoch_v1,
        "restart_for_resume must rotate main slot epoch while preserving seen-UUID replay guard"
    );
    assert!(trace
        .resumes
        .lock()
        .iter()
        .any(|(dom, tid)| dom == SYSTEM_CHAT_SLOT && *tid == saved_v1.thread_id.to_string()));
    assert!(!host.pool.lock().conversations[&cid].ephemeral);
    assert_eq!(
        host.pool.lock().conversations[&cid].domain_key,
        SYSTEM_CHAT_SLOT
    );

    // 4. 过期指纹必须仍然被拒（保留防重放与过期保护）。
    store
        .bind_turn_memory_scope(&cid, Some("t4"), crate::memory::types::MemoryScope::Unbound)
        .await;
    let (_tx, rx) = watch::channel(false);
    let mut t4 = make_turn("t4", rx);
    t4.resume_fingerprint = Some(fp_v1);
    t4.memory_thread = CodexMemoryThread::Verified(make_unbound_proof(&host, &cid).await);
    assert_eq!(
        host.run_turn(t4).await.unwrap_err(),
        RuntimeError::SessionUnavailable
    );

    host.shutdown_all().await;
}

#[tokio::test]
async fn scoped_report_after_persistent_turn_preserves_thread_for_plain_followup() {
    let work = tempfile::tempdir().unwrap();
    let gateway = MockGatewayBridge::new(18412, 1);
    let trace = Arc::new(SlotTrace::default());
    let host = make_system_slot_host(
        work.path(),
        gateway,
        tracing_slot_spawner(Arc::new(AtomicU64::new(1)), Arc::clone(&trace), None),
    );
    let store = ConversationStore::new();
    let cid = store.create().await;
    let view = store.for_codex_chat(&["codex-desktop", "p", "m1"]);

    let make_turn = |turn_id: &str, rx: watch::Receiver<bool>| {
        let mut p = base_turn_params(
            &cid,
            "ignored",
            "p",
            "m1",
            1,
            ToolRegistry::new(),
            view.clone(),
            Arc::new(RecordingSink::default()),
            rx,
        );
        p.user_text = turn_id.into();
        p.handoff_scope = Some(crate::memory::types::MemoryScope::Unbound);
        p.turn_identity = Some(desktop_turn_identity(&cid, turn_id));
        p
    };

    // 1. 持久回合建立主槽热绑定与持久引用。
    store
        .bind_turn_memory_scope(&cid, Some("p1"), crate::memory::types::MemoryScope::Unbound)
        .await;
    let (_tx, rx) = watch::channel(false);
    let mut p1 = make_turn("p1", rx);
    p1.memory_thread = CodexMemoryThread::Verified(make_unbound_proof(&host, &cid).await);
    host.run_turn(p1).await.unwrap();
    let persistent_tid = view.codex_thread(&cid).await.1.unwrap().thread_id;
    let main_epoch = host.pool.lock().domains[SYSTEM_CHAT_SLOT]
        .live_epoch
        .load(Ordering::Acquire);
    let main_starts_before = trace
        .starts
        .lock()
        .iter()
        .filter(|(d, _, _)| d == SYSTEM_CHAT_SLOT)
        .count();

    // 2. 同会话领取 scoped 监督报告：在临时槽隔离执行，不得清除主槽持久绑定。
    let report = "SUPERVISOR_ONLY_SECRET_REPORT";
    store
        .bind_turn_memory_scope(&cid, Some("p2"), crate::memory::types::MemoryScope::Unbound)
        .await;
    let (_tx, rx) = watch::channel(false);
    let mut p2 = make_turn("p2", rx);
    p2.memory_thread = CodexMemoryThread::Verified(make_unbound_proof(&host, &cid).await);
    host.run_turn_with_supervisor_context(p2, move || {
        Some(ScopedSupervisorContext {
            latest_text: Box::new(move || Some(report.into())),
            submitted: Box::new(|| {}),
            permit: Arc::new(TestReportPermit),
        })
    })
    .await
    .unwrap();
    assert_eq!(
        host.pool.lock().domains[SYSTEM_CHAT_SLOT]
            .live_epoch
            .load(Ordering::Acquire),
        main_epoch
    );

    // 3. 无指纹普通追问：必须直接复用原持久线程，不新建空线程，且报告不泄露进持久上下文。
    store
        .bind_turn_memory_scope(&cid, Some("p3"), crate::memory::types::MemoryScope::Unbound)
        .await;
    let (_tx, rx) = watch::channel(false);
    let mut p3 = make_turn("p3", rx);
    p3.memory_thread = CodexMemoryThread::Verified(make_unbound_proof(&host, &cid).await);
    host.run_turn(p3).await.unwrap();

    let saved_after = view.codex_thread(&cid).await.1.unwrap();
    assert_eq!(saved_after.thread_id, persistent_tid);
    let main_starts_after = trace
        .starts
        .lock()
        .iter()
        .filter(|(d, _, _)| d == SYSTEM_CHAT_SLOT)
        .count();
    assert_eq!(
        main_starts_after, main_starts_before,
        "plain follow-up after scoped report must reuse original persistent thread without starting an empty thread"
    );
    let turns = trace.turns.lock();
    let last_turn = turns.last().unwrap();
    assert_eq!(last_turn.0, SYSTEM_CHAT_SLOT);
    assert_eq!(last_turn.1, persistent_tid.to_string());
    assert!(!last_turn.2.contains(report));

    host.shutdown_all().await;
}

#[tokio::test]
async fn temp_follow_transport_crash_during_program_resolve_never_starts_shared_home() {
    for warm_main in [true, false] {
        let work = tempfile::tempdir().unwrap();
        let gateway = MockGatewayBridge::new(if warm_main { 18413 } else { 18414 }, 1);
        let trace = Arc::new(SlotTrace::default());
        let (kill_tx, kill_rx) = tokio::sync::oneshot::channel::<()>();
        let kill_rx_slot = Arc::new(parking_lot::Mutex::new(Some(kill_rx)));
        let mut host = make_system_slot_host(
            work.path(),
            gateway,
            tracing_slot_spawner(
                Arc::new(AtomicU64::new(1)),
                Arc::clone(&trace),
                Some(kill_rx_slot),
            ),
        );
        let main_epoch = if warm_main {
            let (_tx, rx) = watch::channel(false);
            let mut m = base_turn_params(
                "conv-main-b3",
                "ignored",
                "p",
                "m1",
                1,
                ToolRegistry::new(),
                ConversationStore::new(),
                Arc::new(RecordingSink::default()),
                rx,
            );
            m.memory_thread =
                CodexMemoryThread::Verified(make_unbound_proof(&host, "conv-main-b3").await);
            host.run_turn(m).await.unwrap();
            Some(
                host.pool.lock().domains[SYSTEM_CHAT_SLOT]
                    .live_epoch
                    .load(Ordering::Acquire),
            )
        } else {
            None
        };

        // 1. 建立临时槽绑定。
        let (_tx, rx) = watch::channel(false);
        let mut img = base_turn_params(
            "conv-b3-race",
            "ignored",
            "p",
            "m1",
            1,
            ToolRegistry::new(),
            ConversationStore::new(),
            Arc::new(RecordingSink::default()),
            rx,
        );
        img.images = vec![ImageAttachment {
            mime: "image/png".into(),
            data_base64: "AAAA".into(),
        }];
        img.memory_thread =
            CodexMemoryThread::Verified(make_unbound_proof(&host, "conv-b3-race").await);
        host.run_turn(img).await.unwrap();
        let spawns_before = trace.spawns.lock().len();

        // 2. 在 resolve_system_program_checked 的异步窗口内触发真实 EOF，等待 watch_transport_close 清除绑定。
        let pool_ref = Arc::clone(&host.pool);
        let kill_tx_cell = Arc::new(parking_lot::Mutex::new(Some(kill_tx)));
        host.test_system_program_resolver = Some(Arc::new(move || {
            if let Some(tx) = kill_tx_cell.lock().take() {
                let _ = tx.send(());
                let deadline = std::time::Instant::now() + Duration::from_secs(2);
                while std::time::Instant::now() < deadline {
                    let cleared = !pool_ref.lock().conversations.contains_key("conv-b3-race");
                    if cleared {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                assert!(
                    !pool_ref.lock().conversations.contains_key("conv-b3-race"),
                    "watch_transport_close must clear temp binding during program resolve window"
                );
            }
            Ok(SystemCodexProgram::synthetic_for_test(100))
        }));

        // 3. 普通无图追问命中 InitialTempFollow，但在异步程序解析窗口失去临时绑定 -> 必须 fail-closed 且绝不在临时槽启动共享 Home。
        let (_tx, rx) = watch::channel(false);
        let mut followup = base_turn_params(
            "conv-b3-race",
            "ignored",
            "p",
            "m1",
            1,
            ToolRegistry::new(),
            ConversationStore::new(),
            Arc::new(RecordingSink::default()),
            rx,
        );
        followup.memory_thread =
            CodexMemoryThread::Verified(make_unbound_proof(&host, "conv-b3-race").await);
        let err = host.run_turn(followup).await.unwrap_err();
        assert_eq!(err, RuntimeError::SessionUnavailable);
        assert_eq!(
            trace.spawns.lock().len(),
            spawns_before,
            "SYSTEM_CHAT_TEMP_SLOT must never spawn a shared home after losing temp binding (warm_main={warm_main})"
        );
        if let Some(expected_main) = main_epoch {
            assert_eq!(
                host.pool.lock().domains[SYSTEM_CHAT_SLOT]
                    .live_epoch
                    .load(Ordering::Acquire),
                expected_main
            );
        } else {
            assert!(!host.pool.lock().domains.contains_key(SYSTEM_CHAT_SLOT));
        }

        host.shutdown_all().await;
    }
}
