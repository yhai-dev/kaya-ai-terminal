use super::*;
use crate::memory::scope::{GLOBAL_SCOPE_KEY, UNBOUND_SCOPE_KEY};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize};

struct RenewableGateway {
    inner: Arc<MockGatewayBridge>,
    renew_calls: AtomicUsize,
    allow_renew: AtomicBool,
}

impl RenewableGateway {
    fn new(port: u16, rev: u64, initial_ttl: Option<u64>) -> Arc<Self> {
        let inner = MockGatewayBridge::new(port, rev);
        if let Some(ttl) = initial_ttl {
            inner.set_ttl_override(Some(ttl));
        }
        Arc::new(Self {
            inner,
            renew_calls: AtomicUsize::new(0),
            allow_renew: AtomicBool::new(true),
        })
    }
}

impl GatewayConsumerBridge for RenewableGateway {
    fn live_endpoint(&self) -> Option<SocketAddr> {
        self.inner.live_endpoint()
    }
    fn snapshot_revision(&self) -> u64 {
        self.inner.snapshot_revision()
    }
    fn install_grant_with_token(
        &self,
        token: ZeroizingToken,
        kind: ConsumerKind,
        process: ProcessIdentity,
        route: EntryRoute,
        expected_revision: u64,
        ttl_secs: u64,
    ) -> Result<IssuedConsumerGrant, RuntimeError> {
        self.inner.install_grant_with_token(
            token,
            kind,
            process,
            route,
            expected_revision,
            ttl_secs,
        )
    }
    fn install_grant_with_token_and_builtin_auth(
        &self,
        token: ZeroizingToken,
        kind: ConsumerKind,
        process: ProcessIdentity,
        route: EntryRoute,
        expected_revision: u64,
        ttl_secs: u64,
        builtin_auth: Option<Arc<crate::gateway::consumer_capability::BuiltinChatAuthorization>>,
        paid_authority: Option<crate::net::proxy::SendGate>,
    ) -> Result<IssuedConsumerGrant, RuntimeError> {
        self.inner.install_grant_with_token_and_builtin_auth(
            token,
            kind,
            process,
            route,
            expected_revision,
            ttl_secs,
            builtin_auth,
            paid_authority,
        )
    }
    fn install_supervisor_grant(
        &self,
        token: ZeroizingToken,
        request: ConsumerGrantRequest,
        budget: Arc<crate::gateway::supervisor_budget::SupervisorBudget>,
        context_upper: u64,
    ) -> Result<IssuedConsumerGrant, RuntimeError> {
        self.inner
            .install_supervisor_grant(token, request, budget, context_upper)
    }
    fn attach_chat_report_permit(
        &self,
        token_key: &str,
        permit: Arc<dyn crate::gateway::supervisor_budget::SupervisorPermit>,
    ) -> Result<(), RuntimeError> {
        self.inner.attach_chat_report_permit(token_key, permit)
    }
    fn revoke_grant(&self, token_key: &str) {
        self.inner.revoke_grant(token_key);
    }
    fn renew_grant(&self, _token_key: &str, ttl_secs: u64) -> Result<u64, RuntimeError> {
        self.renew_calls.fetch_add(1, Ordering::SeqCst);
        if !self.allow_renew.load(Ordering::Acquire) {
            return Err(RuntimeError::RouteRevoked);
        }
        Ok(now_unix_secs().saturating_add(ttl_secs))
    }
}

#[derive(Default)]
struct ResidencyTrace {
    spawns: AtomicUsize,
    thread_starts: AtomicUsize,
    turn_starts: AtomicUsize,
    spawned_models: Mutex<Vec<(String, String)>>,
}

fn residency_spawner(
    epoch_counter: Arc<AtomicU64>,
    trace: Arc<ResidencyTrace>,
    turn_gate: Option<(
        Arc<parking_lot::Mutex<Option<tokio::sync::oneshot::Sender<()>>>>,
        Arc<parking_lot::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>>,
    )>,
) -> TestSpawnerFn {
    Arc::new(move |req| {
        trace.spawns.fetch_add(1, Ordering::SeqCst);
        trace
            .spawned_models
            .lock()
            .push((req.domain_key.clone(), req.wire_model.clone()));
        let epoch = epoch_counter.fetch_add(1, Ordering::SeqCst);
        let (io, mut peer) = duplex(1 << 16);
        let (client, events) =
            connect_stdio(io, epoch, req.allowed_wire_tools, req.emit_reasoning_deltas);
        let endpoint = req.endpoint;
        let wire_model = req.wire_model.clone();
        let mem_enabled = req.domain_key == SYSTEM_CHAT_SLOT;
        let trace = Arc::clone(&trace);
        let gate = turn_gate.clone();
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
                        trace.thread_starts.fetch_add(1, Ordering::SeqCst);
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
                        trace.turn_starts.fetch_add(1, Ordering::SeqCst);
                        let tid = frame["params"]["threadId"]
                            .as_str()
                            .unwrap_or("")
                            .to_string();
                        peer_write_frame(
                            &mut peer,
                            &json!({"id": frame["id"], "result": {"turn": {"id": "turn-1", "items": [], "status": "inProgress"}}}),
                        )
                        .await;
                        if let Some((entered, release)) = &gate {
                            if let Some(tx) = entered.lock().take() {
                                let _ = tx.send(());
                            }
                            let rx = release.lock().take();
                            if let Some(rx) = rx {
                                let _ = rx.await;
                            }
                        }
                        peer_write_frame(
                            &mut peer,
                            &json!({"method": "item/completed", "params": {
                                "threadId": tid, "turnId": "turn-1", "completedAtMs": 1000,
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
                pid: 9700 + epoch as i32,
                started_at: 3000 + epoch,
            },
            epoch,
            cwd: "/tmp/codex-test-domain".into(),
            client,
            events,
            on_stop: None,
        })
    })
}

fn make_residency_host(
    work: &Path,
    gateway: Arc<dyn GatewayConsumerBridge>,
    spawner: TestSpawnerFn,
    program_len: Arc<AtomicU64>,
    program_ok: Arc<AtomicBool>,
) -> CodexRuntimeHost {
    let mut host = CodexRuntimeHost::new_with_spawner(work.join("domains"), gateway, spawner);
    host.system_codex = true;
    host.system_memory_root = Some(work.join("memory"));
    host.desktop_root = Some(work.to_path_buf());
    host.test_system_program_resolver = Some(Arc::new(move || {
        if !program_ok.load(Ordering::Acquire) {
            return Err(RuntimeError::SidecarMissing);
        }
        Ok(SystemCodexProgram::synthetic_for_test(
            program_len.load(Ordering::Acquire),
        ))
    }));
    host
}

async fn make_proof(host: &CodexRuntimeHost, cid: &str) -> MemoryThreadProof {
    host.bind_conversation_memory_scope(cid, UNBOUND_SCOPE_KEY);
    host.observe_memory_authority_epoch(GLOBAL_SCOPE_KEY, Some(0))
        .await;
    host.observe_memory_authority_epoch(UNBOUND_SCOPE_KEY, Some(0))
        .await;
    host.memory_thread_proof(
        cid,
        &[
            (GLOBAL_SCOPE_KEY.to_owned(), Some(0)),
            (UNBOUND_SCOPE_KEY.to_owned(), Some(0)),
        ],
    )
    .expect("proof")
}

#[tokio::test]
async fn maintain_idle_domains_keeps_main_alive_renews_grant_and_reaps_temp_slot() {
    let work = tempfile::tempdir().unwrap();
    // 初始 TTL=180s（< GRANT_RENEW_THRESHOLD_SECS=300s），触发维护时必须立即向网关注册续期。
    let gateway = RenewableGateway::new(18421, 1, Some(180));
    let trace = Arc::new(ResidencyTrace::default());
    let prog_len = Arc::new(AtomicU64::new(100));
    let prog_ok = Arc::new(AtomicBool::new(true));
    let host = make_residency_host(
        work.path(),
        gateway.clone(),
        residency_spawner(Arc::new(AtomicU64::new(1)), trace, None),
        prog_len,
        prog_ok,
    );

    let (_tx, rx) = watch::channel(false);
    let mut main_p = base_turn_params(
        "res-main",
        "ignored",
        "p",
        "m1",
        1,
        ToolRegistry::new(),
        ConversationStore::new(),
        Arc::new(RecordingSink::default()),
        rx,
    );
    main_p.memory_thread = CodexMemoryThread::Verified(make_proof(&host, "res-main").await);
    host.run_turn(main_p).await.unwrap();
    let main_epoch = host.pool.lock().domains[SYSTEM_CHAT_SLOT]
        .live_epoch
        .load(Ordering::Acquire);

    let (_tx, rx) = watch::channel(false);
    let mut temp_p = base_turn_params(
        "res-temp",
        "ignored",
        "p",
        "m1",
        1,
        ToolRegistry::new(),
        ConversationStore::new(),
        Arc::new(RecordingSink::default()),
        rx,
    );
    temp_p.images = vec![ImageAttachment {
        mime: "image/png".into(),
        data_base64: "AAAA".into(),
    }];
    temp_p.memory_thread = CodexMemoryThread::Verified(make_proof(&host, "res-temp").await);
    host.run_turn(temp_p).await.unwrap();
    assert!(host.pool.lock().domains.contains_key(SYSTEM_CHAT_TEMP_SLOT));

    // 模拟空闲 8 分钟后 grant 剩余有效期跌破 GRANT_RENEW_THRESHOLD_SECS (300s)。
    {
        let slot = host.pool.lock().domains[SYSTEM_CHAT_SLOT].clone();
        let sess = slot.op_lock.lock().await;
        sess.as_ref()
            .unwrap()
            .grant
            .expires_at
            .store(now_unix_secs() + 120, Ordering::Release);
    }
    let renew_before = gateway.renew_calls.load(Ordering::SeqCst);

    // 推进未来时间超过 IDLE_DOMAIN_REAP_AFTER * 2：临时槽必须被回收，主槽永久常驻并完成 grant 续期。
    let report = host
        .maintain_idle_domains_at(
            IDLE_DOMAIN_REAP_AFTER,
            Instant::now() + IDLE_DOMAIN_REAP_AFTER * 2,
        )
        .await;
    assert_eq!(report.reaped_non_main, 1);
    assert!(report.main_renewed);
    assert!(!report.main_recycled_for_upgrade);
    assert!(!report.main_reclaimed_unhealthy);
    assert!(
        gateway.renew_calls.load(Ordering::SeqCst) > renew_before,
        "idle maintenance must actively renew main grant when TTL drops below threshold"
    );
    assert!(!host.pool.lock().domains.contains_key(SYSTEM_CHAT_TEMP_SLOT));
    assert_eq!(
        host.pool.lock().domains[SYSTEM_CHAT_SLOT]
            .live_epoch
            .load(Ordering::Acquire),
        main_epoch,
        "main slot must stay resident indefinitely across idle maintenance"
    );
    host.shutdown_all().await;
}

#[tokio::test]
async fn maintain_idle_domains_recycles_idle_main_on_upgrade_or_unhealthy() {
    let work = tempfile::tempdir().unwrap();
    let gateway = RenewableGateway::new(18422, 1, None);
    let trace = Arc::new(ResidencyTrace::default());
    let prog_len = Arc::new(AtomicU64::new(100));
    let prog_ok = Arc::new(AtomicBool::new(true));
    let host = make_residency_host(
        work.path(),
        gateway.clone(),
        residency_spawner(Arc::new(AtomicU64::new(1)), trace, None),
        Arc::clone(&prog_len),
        Arc::clone(&prog_ok),
    );

    // 1. 主槽空闲期间系统 Codex 升级（长度变化）-> 优雅回收并标记 main_recycled_for_upgrade。
    let (_tx, rx) = watch::channel(false);
    let mut p = base_turn_params(
        "upg-1",
        "ignored",
        "p",
        "m1",
        1,
        ToolRegistry::new(),
        ConversationStore::new(),
        Arc::new(RecordingSink::default()),
        rx,
    );
    p.memory_thread = CodexMemoryThread::Verified(make_proof(&host, "upg-1").await);
    host.run_turn(p).await.unwrap();

    prog_len.store(200, Ordering::Release);
    let report = host.maintain_idle_domains(IDLE_DOMAIN_REAP_AFTER).await;
    assert!(report.main_recycled_for_upgrade);
    assert!(!report.main_reclaimed_unhealthy);
    assert!(!host.pool.lock().domains.contains_key(SYSTEM_CHAT_SLOT));

    // 2. 新版拉起后系统 Codex 被卸载/不可验证 -> fail-closed 回收并标记 main_reclaimed_unhealthy。
    let (_tx, rx) = watch::channel(false);
    let mut p2 = base_turn_params(
        "upg-2",
        "ignored",
        "p",
        "m1",
        1,
        ToolRegistry::new(),
        ConversationStore::new(),
        Arc::new(RecordingSink::default()),
        rx,
    );
    p2.memory_thread = CodexMemoryThread::Verified(make_proof(&host, "upg-2").await);
    host.run_turn(p2).await.unwrap();

    prog_ok.store(false, Ordering::Release);
    let report2 = host.maintain_idle_domains(IDLE_DOMAIN_REAP_AFTER).await;
    assert!(!report2.main_recycled_for_upgrade);
    assert!(report2.main_reclaimed_unhealthy);
    assert!(!host.pool.lock().domains.contains_key(SYSTEM_CHAT_SLOT));
    host.shutdown_all().await;
}

#[tokio::test]
async fn system_codex_upgrade_never_interrupts_in_flight_main_turn() {
    let work = tempfile::tempdir().unwrap();
    let gateway = RenewableGateway::new(18423, 1, None);
    let trace = Arc::new(ResidencyTrace::default());
    let prog_len = Arc::new(AtomicU64::new(100));
    let prog_ok = Arc::new(AtomicBool::new(true));
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let host = Arc::new(make_residency_host(
        work.path(),
        gateway,
        residency_spawner(
            Arc::new(AtomicU64::new(1)),
            trace,
            Some((
                Arc::new(parking_lot::Mutex::new(Some(entered_tx))),
                Arc::new(parking_lot::Mutex::new(Some(release_rx))),
            )),
        ),
        Arc::clone(&prog_len),
        prog_ok,
    ));

    let (_tx, rx) = watch::channel(false);
    let mut p = base_turn_params(
        "inflight-upg",
        "ignored",
        "p",
        "m1",
        1,
        ToolRegistry::new(),
        ConversationStore::new(),
        Arc::new(RecordingSink::default()),
        rx,
    );
    p.memory_thread = CodexMemoryThread::Verified(make_proof(&host, "inflight-upg").await);
    let host_turn = Arc::clone(&host);
    let turn_task = tokio::spawn(async move { host_turn.run_turn(p).await });

    // 等待回合真正进入 turn/start 在途状态后升级系统 Codex。
    entered_rx.await.unwrap();
    prog_len.store(300, Ordering::Release);

    assert!(
        !host.recycle_idle_main_for_system_codex_change().await,
        "in-flight main turn must never be interrupted by system codex upgrade hook"
    );
    let mid_report = host.maintain_idle_domains(IDLE_DOMAIN_REAP_AFTER).await;
    assert!(!mid_report.main_recycled_for_upgrade);
    assert!(!mid_report.main_reclaimed_unhealthy);

    // 放行在途回合正常完成，随后空闲热切必须回收旧主槽。
    let _ = release_tx.send(());
    turn_task.await.unwrap().unwrap();
    assert!(
        host.recycle_idle_main_for_system_codex_change().await,
        "once idle, main slot must be recycled for upgraded system codex"
    );
    assert!(!host.pool.lock().domains.contains_key(SYSTEM_CHAT_SLOT));
    host.shutdown_all().await;
}

#[tokio::test]
async fn maintain_idle_domains_reclaims_main_when_grant_renewal_fails_or_auth_revoked() {
    let work = tempfile::tempdir().unwrap();
    // 初始 TTL=180s（需续期），续期被网关拒绝时必须立即回收空闲主槽并撤权。
    let gateway = RenewableGateway::new(18425, 1, Some(180));
    let trace = Arc::new(ResidencyTrace::default());
    let prog_len = Arc::new(AtomicU64::new(100));
    let prog_ok = Arc::new(AtomicBool::new(true));
    let host = make_residency_host(
        work.path(),
        gateway.clone(),
        residency_spawner(Arc::new(AtomicU64::new(1)), trace, None),
        prog_len,
        prog_ok,
    );

    let paid_ok = Arc::new(AtomicBool::new(true));
    let paid_flag = Arc::clone(&paid_ok);
    let paid_gate: crate::net::proxy::SendGate = Arc::new(move |send| {
        if !paid_flag.load(Ordering::Acquire) {
            return false;
        }
        send();
        true
    });

    // 1. 续期被拒 -> main_reclaimed_unhealthy = true。
    let (_tx, rx) = watch::channel(false);
    let mut p = base_turn_params(
        "renew-fail",
        "ignored",
        "p",
        "m1",
        1,
        ToolRegistry::new(),
        ConversationStore::new(),
        Arc::new(RecordingSink::default()),
        rx,
    );
    p.paid_authority = Some(Arc::clone(&paid_gate));
    p.memory_thread = CodexMemoryThread::Verified(make_proof(&host, "renew-fail").await);
    host.run_turn(p).await.unwrap();

    {
        let slot = host.pool.lock().domains[SYSTEM_CHAT_SLOT].clone();
        let sess = slot.op_lock.lock().await;
        sess.as_ref()
            .unwrap()
            .grant
            .expires_at
            .store(now_unix_secs() + 120, Ordering::Release);
    }
    gateway.allow_renew.store(false, Ordering::Release);
    let r1 = host.maintain_idle_domains(IDLE_DOMAIN_REAP_AFTER).await;
    assert!(r1.main_reclaimed_unhealthy);
    assert!(!r1.main_renewed);
    assert!(!host.pool.lock().domains.contains_key(SYSTEM_CHAT_SLOT));

    // 2. 付费权柄失活 -> 即使续期允许，同样必须回收空闲主槽。
    gateway.allow_renew.store(true, Ordering::Release);
    let (_tx, rx) = watch::channel(false);
    let mut p2 = base_turn_params(
        "auth-revoked",
        "ignored",
        "p",
        "m1",
        1,
        ToolRegistry::new(),
        ConversationStore::new(),
        Arc::new(RecordingSink::default()),
        rx,
    );
    p2.paid_authority = Some(paid_gate);
    p2.memory_thread = CodexMemoryThread::Verified(make_proof(&host, "auth-revoked").await);
    host.run_turn(p2).await.unwrap();

    paid_ok.store(false, Ordering::Release);
    let r2 = host.maintain_idle_domains(IDLE_DOMAIN_REAP_AFTER).await;
    assert!(r2.main_reclaimed_unhealthy);
    assert!(!r2.main_renewed);
    assert!(!host.pool.lock().domains.contains_key(SYSTEM_CHAT_SLOT));
    host.shutdown_all().await;
}

#[tokio::test]
async fn stale_async_program_resolve_never_reclaims_rotated_main_slot_generation() {
    let work = tempfile::tempdir().unwrap();
    let gateway = RenewableGateway::new(18426, 1, None);
    let trace = Arc::new(ResidencyTrace::default());
    let prog_len = Arc::new(AtomicU64::new(100));
    let prog_ok = Arc::new(AtomicBool::new(true));
    let mut host = make_residency_host(
        work.path(),
        gateway.clone(),
        residency_spawner(Arc::new(AtomicU64::new(1)), trace, None),
        prog_len,
        prog_ok,
    );

    // 1. 以程序 A (len=100) 启动主槽首轮回合。
    let (_tx, rx) = watch::channel(false);
    let mut t1 = base_turn_params(
        "conv-gen-a",
        "ignored",
        "p",
        "m1",
        1,
        ToolRegistry::new(),
        ConversationStore::new(),
        Arc::new(RecordingSink::default()),
        rx,
    );
    t1.memory_thread = CodexMemoryThread::Verified(make_proof(&host, "conv-gen-a").await);
    host.run_turn(t1).await.unwrap();
    let epoch_a = host.pool.lock().domains[SYSTEM_CHAT_SLOT]
        .live_epoch
        .load(Ordering::Acquire);

    // 2. 注入受控异步解析：第 1 次（维护任务）卡住并在放行后返回旧程序 A；第 2 次（并发新回合）立即返回新程序 B。
    let (maint_entered_tx, maint_entered_rx) = tokio::sync::oneshot::channel::<()>();
    let (release_stale_tx, release_stale_rx) = std::sync::mpsc::channel::<()>();
    let maint_entered = Arc::new(parking_lot::Mutex::new(Some(maint_entered_tx)));
    let release_stale = Arc::new(parking_lot::Mutex::new(Some(release_stale_rx)));
    let resolve_calls = Arc::new(AtomicUsize::new(0));
    host.test_system_program_resolver = Some(Arc::new(move || {
        let call = resolve_calls.fetch_add(1, Ordering::SeqCst);
        if call == 0 {
            if let Some(tx) = maint_entered.lock().take() {
                let _ = tx.send(());
            }
            if let Some(rx) = release_stale.lock().take() {
                let _ = rx.recv_timeout(Duration::from_secs(5));
            }
            Ok(SystemCodexProgram::synthetic_for_test(100))
        } else {
            Ok(SystemCodexProgram::synthetic_for_test(200))
        }
    }));

    let host = Arc::new(host);
    let host_maint = Arc::clone(&host);
    let maint_task = tokio::spawn(async move {
        host_maint
            .maintain_idle_domains(IDLE_DOMAIN_REAP_AFTER)
            .await
    });

    // 3. 等待维护任务捕获 epoch_a 并进入异步程序解析窗口，期间新回合在同槽位换代为程序 B 并完成。
    maint_entered_rx.await.unwrap();
    let (_tx, rx) = watch::channel(false);
    let mut t2 = base_turn_params(
        "conv-gen-b",
        "ignored",
        "p",
        "m1",
        1,
        ToolRegistry::new(),
        ConversationStore::new(),
        Arc::new(RecordingSink::default()),
        rx,
    );
    t2.memory_thread = CodexMemoryThread::Verified(make_proof(&host, "conv-gen-b").await);
    host.run_turn(t2).await.unwrap();
    let epoch_b = host.pool.lock().domains[SYSTEM_CHAT_SLOT]
        .live_epoch
        .load(Ordering::Acquire);
    assert_ne!(epoch_b, epoch_a);

    // 4. 放行陈旧解析结果 A：维护任务复核会话代际失配后必须丢弃旧结果，绝不误回收健康新代主槽。
    let _ = release_stale_tx.send(());
    let report = maint_task.await.unwrap();
    assert!(!report.main_recycled_for_upgrade);
    assert!(!report.main_reclaimed_unhealthy);
    assert!(!report.main_renewed);
    assert_eq!(
        host.pool.lock().domains[SYSTEM_CHAT_SLOT]
            .live_epoch
            .load(Ordering::Acquire),
        epoch_b,
        "rotated main slot generation B must stay alive"
    );
    assert_eq!(
        gateway.inner.active_grant_count(),
        1,
        "generation B grant must remain active"
    );
    assert!(
        host.has_conversation("conv-gen-b").await,
        "generation B conversation binding must remain valid for /compact"
    );
    host.shutdown_all().await;
}

#[tokio::test]
async fn prewarm_shared_session_warms_cold_main_zero_llm_and_is_nondestructive() {
    let work = tempfile::tempdir().unwrap();
    let gateway = RenewableGateway::new(18427, 1, None);
    let trace = Arc::new(ResidencyTrace::default());
    let prog_len = Arc::new(AtomicU64::new(100));
    let prog_ok = Arc::new(AtomicBool::new(true));
    let host = make_residency_host(
        work.path(),
        gateway.clone(),
        residency_spawner(Arc::new(AtomicU64::new(1)), Arc::clone(&trace), None),
        prog_len,
        prog_ok,
    );

    let paid_ok = Arc::new(AtomicBool::new(true));
    let paid_flag = Arc::clone(&paid_ok);
    let paid_gate: crate::net::proxy::SendGate = Arc::new(move |send| {
        if !paid_flag.load(Ordering::Acquire) {
            return false;
        }
        send();
        true
    });

    let proof = make_proof(&host, "__prewarm__").await;
    let (_tx_r, rx_r) = watch::channel(false);
    let route = base_turn_params(
        "route-src",
        "ignored",
        "p",
        "m1",
        1,
        ToolRegistry::new(),
        ConversationStore::new(),
        Arc::new(RecordingSink::default()),
        rx_r,
    )
    .route;

    let make_spec = |rev: u64, auth: Option<crate::net::proxy::SendGate>| PrewarmSharedSpec {
        provider_id: "p".into(),
        model_id: "m1".into(),
        wire_model: "kaya/p-m1".into(),
        protocol: Protocol::OpenAiResponses,
        route: route.clone(),
        route_revision: rev,
        builtin_auth: None,
        paid_authority: auth,
        memory_proof: proof.clone(),
    };

    // 1. 失权、缺权或 revision 失配时 fail-closed，零 spawn。
    assert!(!host
        .prewarm_shared_session(make_spec(1, None))
        .await
        .unwrap());
    paid_ok.store(false, Ordering::Release);
    assert!(!host
        .prewarm_shared_session(make_spec(1, Some(Arc::clone(&paid_gate))))
        .await
        .unwrap());
    paid_ok.store(true, Ordering::Release);
    assert!(!host
        .prewarm_shared_session(make_spec(99, Some(Arc::clone(&paid_gate))))
        .await
        .unwrap());
    assert_eq!(trace.spawns.load(Ordering::SeqCst), 0);

    // 2. 冷态预热：仅握手（零 thread/start、零 turn/start）。
    assert!(host
        .prewarm_shared_session(make_spec(1, Some(Arc::clone(&paid_gate))))
        .await
        .unwrap());
    assert_eq!(trace.spawns.load(Ordering::SeqCst), 1);
    assert_eq!(trace.thread_starts.load(Ordering::SeqCst), 0);
    assert_eq!(trace.turn_starts.load(Ordering::SeqCst), 0);
    let prewarm_epoch = host.pool.lock().domains[SYSTEM_CHAT_SLOT]
        .live_epoch
        .load(Ordering::Acquire);

    // 3. 已热时重复预热必须无副作用返回 false，不驱逐热主槽。
    assert!(!host
        .prewarm_shared_session(make_spec(1, Some(Arc::clone(&paid_gate))))
        .await
        .unwrap());
    assert_eq!(trace.spawns.load(Ordering::SeqCst), 1);

    // 4. 首条真实对话直接命中预热主槽，零额外冷启动。
    let (_tx, rx) = watch::channel(false);
    let mut real = base_turn_params(
        "first-chat",
        "ignored",
        "p",
        "m1",
        1,
        ToolRegistry::new(),
        ConversationStore::new(),
        Arc::new(RecordingSink::default()),
        rx,
    );
    real.route = route;
    real.paid_authority = Some(paid_gate);
    real.memory_thread = CodexMemoryThread::Verified(make_proof(&host, "first-chat").await);
    host.run_turn(real).await.unwrap();
    assert_eq!(
        trace.spawns.load(Ordering::SeqCst),
        1,
        "first real chat turn must reuse prewarmed main sidecar with zero extra spawn"
    );
    assert_eq!(
        host.pool.lock().domains[SYSTEM_CHAT_SLOT]
            .live_epoch
            .load(Ordering::Acquire),
        prewarm_epoch
    );
    host.shutdown_all().await;
}

#[tokio::test]
async fn prewarm_shared_session_cleans_up_slot_when_authority_revoked_during_handshake() {
    let work = tempfile::tempdir().unwrap();
    let gateway = RenewableGateway::new(18428, 1, None);
    let trace = Arc::new(ResidencyTrace::default());
    let prog_len = Arc::new(AtomicU64::new(100));
    let prog_ok = Arc::new(AtomicBool::new(true));
    let paid_ok = Arc::new(AtomicBool::new(true));
    let paid_for_spawn = Arc::clone(&paid_ok);
    let inner = residency_spawner(Arc::new(AtomicU64::new(1)), trace, None);
    let spawner: TestSpawnerFn = Arc::new(move |req| {
        // 模拟握手窗口期间付费权限被撤销。
        paid_for_spawn.store(false, Ordering::Release);
        inner(req)
    });
    let host = make_residency_host(work.path(), gateway.clone(), spawner, prog_len, prog_ok);

    let paid_flag = Arc::clone(&paid_ok);
    let paid_gate: crate::net::proxy::SendGate = Arc::new(move |send| {
        if !paid_flag.load(Ordering::Acquire) {
            return false;
        }
        send();
        true
    });

    let proof = make_proof(&host, "__prewarm_revoke__").await;
    let (_tx_r, rx_r) = watch::channel(false);
    let route = base_turn_params(
        "r2",
        "ignored",
        "p",
        "m1",
        1,
        ToolRegistry::new(),
        ConversationStore::new(),
        Arc::new(RecordingSink::default()),
        rx_r,
    )
    .route;

    let warmed = host
        .prewarm_shared_session(PrewarmSharedSpec {
            provider_id: "p".into(),
            model_id: "m1".into(),
            wire_model: "m1".into(),
            protocol: Protocol::OpenAiResponses,
            route,
            route_revision: 1,
            builtin_auth: None,
            paid_authority: Some(paid_gate),
            memory_proof: proof,
        })
        .await
        .unwrap();
    assert!(
        !warmed,
        "revoked authority during handshake must fail closed"
    );
    assert_eq!(host.active_domain_count(), 0);
    assert_eq!(gateway.inner.active_grant_count(), 0);
    host.shutdown_all().await;
}

#[tokio::test]
async fn prewarm_shared_session_aborts_before_spawn_if_revoked_during_program_resolve() {
    let work = tempfile::tempdir().unwrap();
    let gateway = RenewableGateway::new(18429, 1, None);
    let trace = Arc::new(ResidencyTrace::default());
    let prog_len = Arc::new(AtomicU64::new(100));
    let prog_ok = Arc::new(AtomicBool::new(true));
    let mut host = make_residency_host(
        work.path(),
        gateway.clone(),
        residency_spawner(Arc::new(AtomicU64::new(1)), Arc::clone(&trace), None),
        prog_len,
        prog_ok,
    );

    let paid_ok = Arc::new(AtomicBool::new(true));
    let paid_for_resolver = Arc::clone(&paid_ok);
    host.test_system_program_resolver = Some(Arc::new(move || {
        paid_for_resolver.store(false, Ordering::Release);
        Ok(SystemCodexProgram::synthetic_for_test(100))
    }));

    let paid_flag = Arc::clone(&paid_ok);
    let paid_gate: crate::net::proxy::SendGate = Arc::new(move |send| {
        if !paid_flag.load(Ordering::Acquire) {
            return false;
        }
        send();
        true
    });

    let proof = make_proof(&host, "__prewarm_resolve_revoke__").await;
    let (_tx_r, rx_r) = watch::channel(false);
    let route = base_turn_params(
        "r3",
        "ignored",
        "p",
        "m1",
        1,
        ToolRegistry::new(),
        ConversationStore::new(),
        Arc::new(RecordingSink::default()),
        rx_r,
    )
    .route;

    let warmed = host
        .prewarm_shared_session(PrewarmSharedSpec {
            provider_id: "p".into(),
            model_id: "m1".into(),
            wire_model: "kaya/p-m1".into(),
            protocol: Protocol::OpenAiResponses,
            route,
            route_revision: 1,
            builtin_auth: None,
            paid_authority: Some(paid_gate),
            memory_proof: proof,
        })
        .await
        .unwrap();
    assert!(!warmed);
    assert_eq!(
        trace.spawns.load(Ordering::SeqCst),
        0,
        "revocation during async program resolve must abort before spawning sidecar"
    );
    assert_eq!(gateway.inner.active_grant_count(), 0);
    assert_eq!(host.active_domain_count(), 0);
    host.shutdown_all().await;
}

#[tokio::test]
async fn prewarm_and_temp_slot_keep_isolated_builtin_turn_state() {
    let work = tempfile::tempdir().unwrap();
    let gateway = RenewableGateway::new(18430, 1, None);
    let trace = Arc::new(ResidencyTrace::default());
    let prog_len = Arc::new(AtomicU64::new(100));
    let prog_ok = Arc::new(AtomicBool::new(true));
    let host = make_residency_host(
        work.path(),
        gateway,
        residency_spawner(Arc::new(AtomicU64::new(1)), trace, None),
        prog_len,
        prog_ok,
    );

    let shared_builtin = Arc::new(
        crate::gateway::consumer_capability::BuiltinChatAuthorization::new(
            Arc::new(|send| {
                send();
                true
            }),
            Arc::new(|_, _| Box::pin(async { Ok("jwt".to_string()) })),
            Arc::new(|_| {}),
        ),
    );

    let proof = make_proof(&host, "__prewarm_builtin__").await;
    let (_tx_r, rx_r) = watch::channel(false);
    let route = base_turn_params(
        "r4",
        "ignored",
        "p",
        "m1",
        1,
        ToolRegistry::new(),
        ConversationStore::new(),
        Arc::new(RecordingSink::default()),
        rx_r,
    )
    .route;

    // 1. 临时图片回合持有 shared_builtin 进入临时槽，且 PrewarmSharedSpec::from_turn_params 拒绝从临时图片回合提取缓存。
    let (_tx, rx) = watch::channel(false);
    let mut temp_turn = base_turn_params(
        "conv-temp-builtin",
        "ignored",
        "p",
        "m1",
        1,
        ToolRegistry::new(),
        ConversationStore::new(),
        Arc::new(RecordingSink::default()),
        rx,
    );
    temp_turn.images = vec![ImageAttachment {
        mime: "image/png".into(),
        data_base64: "AAAA".into(),
    }];
    temp_turn.builtin_auth = Some(Arc::clone(&shared_builtin));
    temp_turn.memory_thread =
        CodexMemoryThread::Verified(make_proof(&host, "conv-temp-builtin").await);
    assert!(PrewarmSharedSpec::from_turn_params(&temp_turn).is_none());
    host.run_turn(temp_turn).await.unwrap();

    // 2. 即使调用方将同一个 shared_builtin 传入 prewarm_shared_session，主槽也必须隔离为独立回合状态实例。
    assert!(host
        .prewarm_shared_session(PrewarmSharedSpec {
            provider_id: "p".into(),
            model_id: "m1".into(),
            wire_model: "kaya/p-m1".into(),
            protocol: Protocol::OpenAiResponses,
            route,
            route_revision: 1,
            builtin_auth: Some(Arc::clone(&shared_builtin)),
            paid_authority: None,
            memory_proof: proof,
        })
        .await
        .unwrap());

    let main_slot = host.pool.lock().domains[SYSTEM_CHAT_SLOT].clone();
    let temp_slot = host.pool.lock().domains[SYSTEM_CHAT_TEMP_SLOT].clone();
    let main_auth = main_slot
        .op_lock
        .lock()
        .await
        .as_ref()
        .unwrap()
        .builtin_auth
        .clone()
        .unwrap();
    let temp_auth = temp_slot
        .op_lock
        .lock()
        .await
        .as_ref()
        .unwrap()
        .builtin_auth
        .clone()
        .unwrap();
    assert!(
        !Arc::ptr_eq(&main_auth, &temp_auth),
        "main slot and temp slot must never share mutable BuiltinChatAuthorization state"
    );

    // 3. 并发持守双方活跃回合：思考开关与拒绝诊断必须完全独立，互不覆盖。
    let temp_guard = temp_auth.begin_turn_requiring_attribution(true);
    let main_guard = main_auth.begin_turn_requiring_attribution(false);
    assert!(temp_auth.thinking_enabled());
    assert!(!main_auth.thinking_enabled());
    temp_auth.record_rejection("temp-reject".into());
    main_auth.record_rejection("main-reject".into());
    assert_eq!(
        temp_auth
            .take_last_rejection_for_turn(temp_guard.turn_epoch())
            .as_deref(),
        Some("temp-reject")
    );
    assert_eq!(
        main_auth
            .take_last_rejection_for_turn(main_guard.turn_epoch())
            .as_deref(),
        Some("main-reject")
    );
    host.shutdown_all().await;
}

#[tokio::test]
async fn prewarm_aborts_before_spawn_if_paid_authority_revoked_during_launch_prep() {
    let work = tempfile::tempdir().unwrap();
    let gateway = RenewableGateway::new(18431, 1, None);
    let trace = Arc::new(ResidencyTrace::default());
    let prog_len = Arc::new(AtomicU64::new(100));
    let prog_ok = Arc::new(AtomicBool::new(true));
    let mut host = make_residency_host(
        work.path(),
        gateway.clone(),
        residency_spawner(Arc::new(AtomicU64::new(1)), Arc::clone(&trace), None),
        prog_len,
        prog_ok,
    );

    let paid_ok = Arc::new(AtomicBool::new(true));
    let paid_for_prep = Arc::clone(&paid_ok);
    host.test_launch_prep_hook = Some(Arc::new(move |_| {
        let flag = Arc::clone(&paid_for_prep);
        Box::pin(async move {
            // 模拟异步二进制暂存与签名校验窗口期间付费权益被撤销。
            tokio::task::yield_now().await;
            flag.store(false, Ordering::Release);
            Ok(())
        })
    }));

    let paid_flag = Arc::clone(&paid_ok);
    let paid_gate: crate::net::proxy::SendGate = Arc::new(move |send| {
        if !paid_flag.load(Ordering::Acquire) {
            return false;
        }
        send();
        true
    });

    let proof = make_proof(&host, "__prewarm_prep_revoke__").await;
    let (_tx_r, rx_r) = watch::channel(false);
    let route = base_turn_params(
        "r5",
        "ignored",
        "p",
        "m1",
        1,
        ToolRegistry::new(),
        ConversationStore::new(),
        Arc::new(RecordingSink::default()),
        rx_r,
    )
    .route;

    let warmed = host
        .prewarm_shared_session(PrewarmSharedSpec {
            provider_id: "p".into(),
            model_id: "m1".into(),
            wire_model: "kaya/p-m1".into(),
            protocol: Protocol::OpenAiResponses,
            route,
            route_revision: 1,
            builtin_auth: None,
            paid_authority: Some(paid_gate),
            memory_proof: proof,
        })
        .await
        .unwrap();
    assert!(!warmed, "revocation during launch prep must abort prewarm");
    assert_eq!(
        trace.spawns.load(Ordering::SeqCst),
        0,
        "must not spawn sidecar after launch-prep revocation"
    );
    assert_eq!(
        gateway.inner.active_grant_count(),
        0,
        "must not install gateway grant after launch-prep revocation"
    );
    assert_eq!(
        host.active_domain_count(),
        0,
        "must leave zero residual slots after launch-prep revocation"
    );
    host.shutdown_all().await;
}

#[tokio::test]
async fn cancelled_prewarm_during_blocking_prep_gates_real_turn_until_home_lock_released() {
    let work = tempfile::tempdir().unwrap();
    let gateway = RenewableGateway::new(18432, 1, None);
    let trace = Arc::new(ResidencyTrace::default());
    let prog_len = Arc::new(AtomicU64::new(100));
    let prog_ok = Arc::new(AtomicBool::new(true));
    let mut host = make_residency_host(
        work.path(),
        gateway.clone(),
        residency_spawner(Arc::new(AtomicU64::new(1)), Arc::clone(&trace), None),
        prog_len,
        prog_ok,
    );

    let lock_file_path = work.path().join("shared-home.lock");
    std::fs::write(&lock_file_path, b"").unwrap();
    let prep_calls = Arc::new(AtomicUsize::new(0));
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
    let entered_tx = Arc::new(Mutex::new(Some(entered_tx)));
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let release_rx = Arc::new(Mutex::new(Some(release_rx)));

    let lock_path = lock_file_path.clone();
    let calls_for_hook = Arc::clone(&prep_calls);
    let entered_for_hook = Arc::clone(&entered_tx);
    let release_for_hook = Arc::clone(&release_rx);
    host.test_launch_prep_hook = Some(Arc::new(move |_| {
        let call = calls_for_hook.fetch_add(1, Ordering::SeqCst);
        let path = lock_path.clone();
        let entered = Arc::clone(&entered_for_hook);
        let release = Arc::clone(&release_for_hook);
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                // 复用真实操作系统目录/文件非阻塞独占锁语义，与 `lock_shared_profile` 完全一致。
                let file = std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(&path)
                    .map_err(|_| RuntimeError::LaunchFailed)?;
                file.try_lock().map_err(|err| match err {
                    std::fs::TryLockError::WouldBlock => RuntimeError::TurnInProgress,
                    _ => RuntimeError::LaunchFailed,
                })?;
                if call == 0 {
                    if let Some(tx) = entered.lock().take() {
                        let _ = tx.send(());
                    }
                    if let Some(rx) = release.lock().take() {
                        let _ = rx.recv();
                    }
                }
                drop(file);
                Ok(())
            })
            .await
            .map_err(|_| RuntimeError::LaunchFailed)?
        })
    }));

    let host = Arc::new(host);
    let paid_gate: crate::net::proxy::SendGate = Arc::new(|send| {
        send();
        true
    });
    let proof = make_proof(&host, "__prewarm_cancel_prep__").await;
    let (_tx_r, rx_r) = watch::channel(false);
    let route = base_turn_params(
        "r6",
        "ignored",
        "p",
        "m1",
        1,
        ToolRegistry::new(),
        ConversationStore::new(),
        Arc::new(RecordingSink::default()),
        rx_r,
    )
    .route;

    // 1. 启动后台预热并等待阻塞暂存任务真正持有共享目录锁。
    let prewarm_host = Arc::clone(&host);
    let prewarm_route = route.clone();
    let prewarm_paid = Arc::clone(&paid_gate);
    let mut prewarm_fut = Box::pin(async move {
        prewarm_host
            .prewarm_shared_session(PrewarmSharedSpec {
                provider_id: "p".into(),
                model_id: "m1".into(),
                wire_model: "kaya/p-m1".into(),
                protocol: Protocol::OpenAiResponses,
                route: prewarm_route,
                route_revision: 1,
                builtin_auth: None,
                paid_authority: Some(prewarm_paid),
                memory_proof: proof,
            })
            .await
    });
    let mut entered_rx = entered_rx;
    tokio::select! {
        _ = &mut entered_rx => {}
        res = &mut prewarm_fut => panic!("prewarm finished unexpectedly before blocking prep: {res:?}"),
    }

    // 2. 阻塞暂存仍持锁时直接取消并丢弃预热 Future，必须立即登记同域准入栅栏。
    drop(prewarm_fut);
    assert!(
        host.pool.lock().tearing_down.contains_key(SYSTEM_CHAT_SLOT),
        "dropping prewarm during blocking launch prep must register tearing_down barrier"
    );

    // 3. 立即提交真实 Chat 回合：必须等待栅栏释放，绝不能因目录锁竞争返回 TurnInProgress。
    let (_tx, rx) = watch::channel(false);
    let mut real = base_turn_params(
        "real-after-cancel-prewarm",
        "ignored",
        "p",
        "m1",
        1,
        ToolRegistry::new(),
        ConversationStore::new(),
        Arc::new(RecordingSink::default()),
        rx,
    );
    real.route = route;
    real.paid_authority = Some(paid_gate);
    real.memory_thread =
        CodexMemoryThread::Verified(make_proof(&host, "real-after-cancel-prewarm").await);
    let real_host = Arc::clone(&host);
    let real_task = tokio::spawn(async move { real_host.run_turn(real).await });

    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(
        !real_task.is_finished(),
        "real turn must wait on tearing_down barrier while cancelled prewarm holds lock"
    );
    assert_eq!(trace.spawns.load(Ordering::SeqCst), 0);

    // 4. 放行已取消的阻塞暂存任务释放目录锁，真实回合自动恢复并一次性成功完成。
    release_tx.send(()).unwrap();
    real_task
        .await
        .unwrap()
        .expect("real chat turn must succeed once cancelled prewarm releases home lock");
    assert_eq!(
        trace.spawns.load(Ordering::SeqCst),
        1,
        "only the real turn should spawn a sidecar"
    );
    assert_eq!(
        gateway.inner.active_grant_count(),
        1,
        "only the single live main session grant should exist"
    );
    assert_eq!(host.active_domain_count(), 1);
    assert!(host.pool.lock().faulted_domains.is_empty());

    host.shutdown_all().await;
    assert_eq!(gateway.inner.active_grant_count(), 0);
    assert_eq!(host.active_domain_count(), 0);
}

#[tokio::test]
async fn temp_followup_scoped_and_deferred_handoff_never_overwrite_main_prewarm_target() {
    let work = tempfile::tempdir().unwrap();
    let gateway = RenewableGateway::new(18433, 1, None);
    let trace = Arc::new(ResidencyTrace::default());
    let prog_len = Arc::new(AtomicU64::new(100));
    let prog_ok = Arc::new(AtomicBool::new(true));
    let host = make_residency_host(
        work.path(),
        gateway.clone(),
        residency_spawner(Arc::new(AtomicU64::new(1)), Arc::clone(&trace), None),
        Arc::clone(&prog_len),
        prog_ok,
    );
    let paid_gate: crate::net::proxy::SendGate = Arc::new(|send| {
        send();
        true
    });

    // 1. 普通持久回合使用模型 A 建立共享主槽 -> 宿主确认主槽预热目标为 model-a。
    let (_tx, rx) = watch::channel(false);
    let mut main_a = base_turn_params(
        "conv-main-a",
        "ignored",
        "p",
        "model-a",
        1,
        ToolRegistry::new(),
        ConversationStore::new(),
        Arc::new(RecordingSink::default()),
        rx,
    );
    main_a.paid_authority = Some(Arc::clone(&paid_gate));
    main_a.memory_thread = CodexMemoryThread::Verified(make_proof(&host, "conv-main-a").await);
    host.run_turn(main_a).await.unwrap();
    assert_eq!(
        host.confirmed_main_prewarm_spec().unwrap().model_id,
        "model-a"
    );

    // 2. 另一会话使用模型 B 发图片进入临时槽 -> 主槽预热目标仍为 model-a。
    let (_tx, rx) = watch::channel(false);
    let mut temp_b_img = base_turn_params(
        "conv-temp-b",
        "ignored",
        "p",
        "model-b",
        1,
        ToolRegistry::new(),
        ConversationStore::new(),
        Arc::new(RecordingSink::default()),
        rx,
    );
    temp_b_img.images = vec![ImageAttachment {
        mime: "image/png".into(),
        data_base64: "AAAA".into(),
    }];
    temp_b_img.paid_authority = Some(Arc::clone(&paid_gate));
    temp_b_img.memory_thread = CodexMemoryThread::Verified(make_proof(&host, "conv-temp-b").await);
    host.run_turn(temp_b_img).await.unwrap();
    assert_eq!(
        host.confirmed_main_prewarm_spec().unwrap().model_id,
        "model-a"
    );

    // 3. 同一临时会话发纯文字追问（InitialTempFollow 延续临时槽，模型 B）-> 绝不覆盖主槽预热目标。
    let (_tx, rx) = watch::channel(false);
    let mut temp_b_follow = base_turn_params(
        "conv-temp-b",
        "ignored",
        "p",
        "model-b",
        1,
        ToolRegistry::new(),
        ConversationStore::new(),
        Arc::new(RecordingSink::default()),
        rx,
    );
    temp_b_follow.paid_authority = Some(Arc::clone(&paid_gate));
    temp_b_follow.memory_thread =
        CodexMemoryThread::Verified(make_proof(&host, "conv-temp-b").await);
    host.run_turn(temp_b_follow).await.unwrap();
    assert_eq!(
        host.confirmed_main_prewarm_spec().unwrap().model_id,
        "model-a",
        "plain-text temp follow-up must not overwrite confirmed main prewarm target"
    );

    // 4. 监督上下文重路由（model-c）-> 绝不覆盖主槽预热目标。
    let (_tx, rx) = watch::channel(false);
    let mut scoped_c = base_turn_params(
        "conv-scoped-c",
        "ignored",
        "p",
        "model-c",
        1,
        ToolRegistry::new(),
        ConversationStore::new(),
        Arc::new(RecordingSink::default()),
        rx,
    );
    scoped_c.paid_authority = Some(Arc::clone(&paid_gate));
    scoped_c.memory_thread = CodexMemoryThread::Verified(make_proof(&host, "conv-scoped-c").await);
    host.run_turn_with_supervisor_context(scoped_c, || {
        Some(ScopedSupervisorContext {
            latest_text: Box::new(|| Some("scoped status".into())),
            submitted: Box::new(|| {}),
            permit: Arc::new(TestReportPermit),
        })
    })
    .await
    .unwrap();
    assert_eq!(
        host.confirmed_main_prewarm_spec().unwrap().model_id,
        "model-a",
        "scoped reroute must not overwrite confirmed main prewarm target"
    );

    // 5a. 新会话延迟历史交接重路由（precheck 阶段重路由，model-d）-> 绝不覆盖主槽预热目标。
    let convs_d = ConversationStore::new();
    convs_d
        .append_messages_with_scope_for_turn(
            "conv-handoff-d",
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
    let mut handoff_d = base_turn_params(
        "conv-handoff-d",
        "ignored",
        "p",
        "model-d",
        1,
        ToolRegistry::new(),
        convs_d,
        Arc::new(RecordingSink::default()),
        rx,
    );
    handoff_d.handoff_scope = Some(crate::memory::types::MemoryScope::Unbound);
    handoff_d.paid_authority = Some(Arc::clone(&paid_gate));
    handoff_d.memory_thread =
        CodexMemoryThread::Verified(make_proof(&host, "conv-handoff-d").await);
    host.run_turn(handoff_d).await.unwrap();
    assert_eq!(
        host.confirmed_main_prewarm_spec().unwrap().model_id,
        "model-a",
        "precheck deferred handoff reroute must not overwrite confirmed main prewarm target"
    );

    // 5b. 已有 A 主槽绑定的同一会话（conv-main-a）携带可交接原生历史切换至 model-e：
    // precheck 见 main_bound==true 放行至 ensure_healthy_session，随后 plan_thread 返回
    // RerouteToTemporary 切往临时槽——此时同样绝不得将预热目标覆盖为 model-e。
    assert!(
        host.pool.lock().conversations.contains_key("conv-main-a"),
        "conv-main-a must still hold active main-slot binding before model-e switch"
    );
    let convs_e = ConversationStore::new();
    convs_e
        .append_messages_with_scope_for_turn(
            "conv-main-a",
            vec![(
                Message {
                    id: "prev-a-1".into(),
                    turn_identity: None,
                    role: Role::User,
                    content: "prior main conversation message".into(),
                    reasoning: None,
                    tool_calls: None,
                    tool_call_id: None,
                    images: Vec::new(),
                    created_at: 1,
                },
                Some("prior main conversation message".into()),
            )],
            crate::memory::types::MemoryScope::Unbound,
            None,
            || Some(()),
        )
        .await;
    let (_tx, rx) = watch::channel(false);
    let mut plan_reroute_e = base_turn_params(
        "conv-main-a",
        "ignored",
        "p",
        "model-e",
        1,
        ToolRegistry::new(),
        convs_e,
        Arc::new(RecordingSink::default()),
        rx,
    );
    plan_reroute_e.handoff_scope = Some(crate::memory::types::MemoryScope::Unbound);
    plan_reroute_e.paid_authority = Some(Arc::clone(&paid_gate));
    plan_reroute_e.memory_thread =
        CodexMemoryThread::Verified(make_proof(&host, "conv-main-a").await);
    host.run_turn(plan_reroute_e).await.unwrap();
    assert_eq!(
        host.confirmed_main_prewarm_spec().unwrap().model_id,
        "model-a",
        "plan_thread RerouteToTemporary must not overwrite confirmed main prewarm target"
    );

    // 6. 系统 Codex 升级回收主槽后重预热：必须仍使用 model-a 拉起共享主槽。
    prog_len.store(200, Ordering::Release);
    let report = host.maintain_idle_domains(IDLE_DOMAIN_REAP_AFTER).await;
    assert!(report.main_recycled_for_upgrade);
    let rewarm_spec = host
        .confirmed_main_prewarm_spec()
        .expect("confirmed main prewarm target must survive upgrade recycle");
    assert_eq!(rewarm_spec.model_id, "model-a");
    assert!(host.prewarm_shared_session(rewarm_spec).await.unwrap());
    assert_eq!(
        trace.spawned_models.lock().last().cloned(),
        Some((SYSTEM_CHAT_SLOT.to_owned(), "kaya/p-model-a".to_owned())),
        "post-upgrade re-prewarm must use model-a, never temp/scoped/handoff models"
    );

    // 7. 撤权后主槽确认缓存必须立即清空。
    host.revoke_account();
    assert!(host.confirmed_main_prewarm_spec().is_none());
    host.shutdown_all().await;
}
