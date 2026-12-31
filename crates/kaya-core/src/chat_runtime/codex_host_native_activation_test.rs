use super::*;
use crate::chat_runtime::codex_interaction::{
    ApprovalDecision, CodexCollaborationMode, CodexPermissionMode, CodexReasoningEffort,
    ElicitationAction, NativeInteractionKind, NativeInteractionRequest, NativeInteractionResponse,
    PermissionGrantScope,
};
use crate::coordination::capabilities::ProjectAccessGrant;
use crate::coordination::project::ProjectRegistry;
use crate::coordination::work_store::WorkStoreActor;
use crate::llm::agent_events::RecordingSink;
use crate::llm::events::LlmEvent;
use crate::llm::turn_lifecycle::TurnIdentity;
use crate::memory::scope::{
    normalize_scope, scope_key, ProjectHandoffPermit, GLOBAL_SCOPE_KEY, UNBOUND_SCOPE_KEY,
};
use crate::memory::types::MemoryScope;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

struct ActivationMockState {
    config_override: Mutex<Option<Value>>,
    resume_collaboration_mode: Mutex<Option<Value>>,
    skills_requests: Mutex<Vec<Vec<String>>>,
    skills_fail: AtomicBool,
    turn_starts: Mutex<Vec<Value>>,
    server_replies: Mutex<Vec<Value>>,
    scripted_turn_frames: Mutex<Vec<Vec<Value>>>,
    spawn_count: AtomicUsize,
    resume_count: AtomicUsize,
}

impl Default for ActivationMockState {
    fn default() -> Self {
        Self {
            config_override: Mutex::new(None),
            resume_collaboration_mode: Mutex::new(None),
            skills_requests: Mutex::new(Vec::new()),
            skills_fail: AtomicBool::new(false),
            turn_starts: Mutex::new(Vec::new()),
            server_replies: Mutex::new(Vec::new()),
            scripted_turn_frames: Mutex::new(Vec::new()),
            spawn_count: AtomicUsize::new(0),
            resume_count: AtomicUsize::new(0),
        }
    }
}

fn activation_spawner(
    epoch_counter: Arc<AtomicU64>,
    state: Arc<ActivationMockState>,
    cwd: String,
) -> TestSpawnerFn {
    Arc::new(move |req| {
        state.spawn_count.fetch_add(1, Ordering::SeqCst);
        let epoch = epoch_counter.fetch_add(1, Ordering::SeqCst);
        let (io, mut peer) = duplex(1 << 18);
        let (client, events) =
            connect_stdio(io, epoch, req.allowed_wire_tools, req.emit_reasoning_deltas);
        let endpoint = req.endpoint;
        let wire_model = req.wire_model.clone();
        let mem_enabled = req.domain_key == SYSTEM_CHAT_SLOT;
        let state = Arc::clone(&state);
        let cwd_reply = cwd.clone();
        tokio::spawn(async move {
            let mut active_sandbox;
            let mut active_approval;
            while let Some(frame) = peer_read_frame(&mut peer).await {
                if frame.get("method").is_none() && frame.get("id").is_some() {
                    state.server_replies.lock().push(frame);
                    continue;
                }
                if frame["method"].as_str() == Some("config/read") {
                    let result = state.config_override.lock().clone().unwrap_or_else(|| {
                        json!({
                            "config": {
                                "model": wire_model,
                                "model_provider": PROD_PROVIDER_ID,
                                "approvals_reviewer": "user",
                                "web_search": "disabled",
                                "projects": {},
                                "mcp_servers": {},
                                "plugins": {},
                                "marketplaces": {},
                                "model_providers": {
                                    PROD_PROVIDER_ID: {
                                        "base_url": format!("http://{endpoint}/v1"),
                                        "env_key": PROD_GATEWAY_TOKEN_ENV,
                                        "requires_openai_auth": false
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
                        })
                    });
                    peer_write_frame(&mut peer, &json!({"id": frame["id"], "result": result}))
                        .await;
                    continue;
                }
                if respond_handshake_if_matches(&mut peer, &frame, endpoint, &wire_model).await {
                    continue;
                }
                match frame["method"].as_str() {
                    Some("skills/extraRoots/set") => {
                        let roots = frame["params"]["extraRoots"]
                            .as_array()
                            .map(|a| {
                                a.iter()
                                    .filter_map(|v| v.as_str().map(str::to_owned))
                                    .collect()
                            })
                            .unwrap_or_default();
                        state.skills_requests.lock().push(roots);
                        if state.skills_fail.load(Ordering::Acquire) {
                            peer_write_frame(
                                &mut peer,
                                &json!({"id": frame["id"], "error": {"code": -32601, "message": "method not found"}}),
                            )
                            .await;
                        } else {
                            peer_write_frame(&mut peer, &json!({"id": frame["id"], "result": {}}))
                                .await;
                        }
                    }
                    Some("thread/start") => {
                        let ephemeral = frame["params"]["ephemeral"].as_bool().unwrap_or(false);
                        let req_sb = frame["params"]["sandbox"]
                            .as_str()
                            .unwrap_or("danger-full-access");
                        active_approval = frame["params"]["approvalPolicy"]
                            .as_str()
                            .unwrap_or("on-request")
                            .to_string();
                        active_sandbox = match req_sb {
                            "workspace-write" => json!({
                                "type": "workspaceWrite",
                                "writableRoots": [cwd_reply],
                                "networkAccess": false,
                                "excludeSlashTmp": true,
                                "excludeTmpdirEnvVar": true
                            }),
                            _ => json!({"type": "dangerFullAccess"}),
                        };
                        let tid = uuid::Uuid::new_v4().to_string();
                        peer_write_frame(
                            &mut peer,
                            &json!({
                                "id": frame["id"],
                                "result": {
                                    "thread": thread_object(&tid, ephemeral),
                                    "cwd": cwd_reply,
                                    "model": wire_model,
                                    "modelProvider": PROD_PROVIDER_ID,
                                    "approvalPolicy": active_approval,
                                    "approvalsReviewer": "user",
                                    "sandbox": active_sandbox
                                }
                            }),
                        )
                        .await;
                    }
                    Some("thread/resume") => {
                        state.resume_count.fetch_add(1, Ordering::SeqCst);
                        let tid = frame["params"]["threadId"]
                            .as_str()
                            .unwrap_or("")
                            .to_string();
                        let req_sb = frame["params"]["sandbox"]
                            .as_str()
                            .unwrap_or("danger-full-access");
                        active_approval = frame["params"]["approvalPolicy"]
                            .as_str()
                            .unwrap_or("on-request")
                            .to_string();
                        active_sandbox = match req_sb {
                            "workspace-write" => json!({
                                "type": "workspaceWrite",
                                "writableRoots": [cwd_reply],
                                "networkAccess": false,
                                "excludeSlashTmp": true,
                                "excludeTmpdirEnvVar": true
                            }),
                            _ => json!({"type": "dangerFullAccess"}),
                        };
                        let mut res = json!({
                            "thread": thread_object(&tid, false),
                            "cwd": cwd_reply,
                            "model": wire_model,
                            "modelProvider": PROD_PROVIDER_ID,
                            "approvalPolicy": active_approval,
                            "approvalsReviewer": "user",
                            "sandbox": active_sandbox
                        });
                        if let Some(cm) = state.resume_collaboration_mode.lock().clone() {
                            res["collaborationMode"] = cm;
                        }
                        peer_write_frame(&mut peer, &json!({"id": frame["id"], "result": res}))
                            .await;
                    }
                    Some("turn/start") => {
                        state.turn_starts.lock().push(frame["params"].clone());
                        let tid = frame["params"]["threadId"]
                            .as_str()
                            .unwrap_or("")
                            .to_string();
                        let uid = format!("turn-{}", state.turn_starts.lock().len());
                        peer_write_frame(
                            &mut peer,
                            &json!({"id": frame["id"], "result": {"turn": {"id": uid, "items": [], "status": "inProgress"}}}),
                        )
                        .await;
                        let scripted = {
                            let mut q = state.scripted_turn_frames.lock();
                            if q.is_empty() {
                                None
                            } else {
                                Some(q.remove(0))
                            }
                        };
                        if let Some(frames) = scripted {
                            for mut f in frames {
                                replace_placeholders(&mut f, &tid, &uid);
                                let expects_reply =
                                    f.get("id").is_some() && f.get("method").is_some();
                                peer_write_frame(&mut peer, &f).await;
                                if expects_reply {
                                    // Wait for host response before sending next scripted frame so ordering is deterministic.
                                    while let Some(reply) = peer_read_frame(&mut peer).await {
                                        if reply.get("method").is_none()
                                            && reply.get("id").is_some()
                                        {
                                            state.server_replies.lock().push(reply);
                                            break;
                                        }
                                        if reply["method"].as_str() == Some("turn/interrupt") {
                                            peer_write_frame(
                                                &mut peer,
                                                &json!({"id": reply["id"], "result": {}}),
                                            )
                                            .await;
                                        }
                                    }
                                }
                            }
                        } else {
                            peer_write_frame(
                                &mut peer,
                                &json!({"method": "item/completed", "params": {
                                    "threadId": tid, "turnId": uid, "completedAtMs": 1000,
                                    "item": {"id": format!("msg-{uid}"), "type": "agentMessage", "text": "ok"}
                                }}),
                            )
                            .await;
                            peer_write_frame(
                                &mut peer,
                                &json!({"method": "turn/completed", "params": {
                                    "threadId": tid, "turn": {"id": uid, "items": [], "status": "completed"}
                                }}),
                            )
                            .await;
                        }
                    }
                    Some("turn/interrupt") => {
                        peer_write_frame(&mut peer, &json!({"id": frame["id"], "result": {}}))
                            .await;
                    }
                    _ => {}
                }
            }
        });
        Ok(TestSpawnedSidecar {
            anchor: ProcessIdentity {
                pid: 9900 + epoch as i32,
                started_at: 4000 + epoch,
            },
            epoch,
            cwd: cwd.clone(),
            client,
            events,
            on_stop: None,
        })
    })
}

fn replace_placeholders(v: &mut Value, tid: &str, uid: &str) {
    match v {
        Value::String(s) => {
            if s == "__TID__" {
                *s = tid.to_string();
            } else if s == "__UID__" {
                *s = uid.to_string();
            }
        }
        Value::Array(a) => {
            for item in a {
                replace_placeholders(item, tid, uid);
            }
        }
        Value::Object(m) => {
            for val in m.values_mut() {
                replace_placeholders(val, tid, uid);
            }
        }
        _ => {}
    }
}

struct MockBroker {
    calls: Mutex<Vec<String>>,
    responder: Box<
        dyn Fn(NativeInteractionRequest) -> BoxFuture<'static, NativeInteractionResponse>
            + Send
            + Sync,
    >,
}

impl NativeInteractionBroker for MockBroker {
    fn request(
        &self,
        _conversation_id: String,
        _window_label: Option<String>,
        _turn_identity: Option<TurnIdentity>,
        request: NativeInteractionRequest,
    ) -> BoxFuture<'static, NativeInteractionResponse> {
        self.calls.lock().push(request.kind_name().to_string());
        (self.responder)(request)
    }
}

fn make_activated_host(
    home: &Path,
    gateway: Arc<MockGatewayBridge>,
    spawner: TestSpawnerFn,
) -> CodexRuntimeHost {
    let kaya_root = home.join(".kaya");
    std::fs::create_dir_all(&kaya_root).unwrap();
    let mut host = CodexRuntimeHost::new_with_spawner(home.join("domains"), gateway, spawner);
    host.system_codex = true;
    host.system_memory_root = Some(home.join("memory"));
    host.desktop_root = Some(kaya_root);
    host.test_system_program_resolver =
        Some(Arc::new(|| Ok(SystemCodexProgram::synthetic_for_test(100))));
    host.test_native.lock().0 = Some(true);
    host
}

fn desktop_identity(conv_id: &str, turn_id: &str) -> TurnIdentity {
    TurnIdentity {
        process_epoch: "ep-act".into(),
        runtime_turn_id: turn_id.to_string(),
        conversation_id: conv_id.to_string(),
        turn_id: Some(turn_id.to_string()),
        turn_origin: "desktop".into(),
        inline_optimize_attempt_id: None,
        chat_session_id: Some("sess-act".into()),
        owner_view_id: Some("view-act".into()),
    }
}

async fn make_bound_proof(
    host: &CodexRuntimeHost,
    registry: &ProjectRegistry,
    store: &WorkStoreActor,
    conv_id: &str,
    project_root: &Path,
) -> MemoryThreadProof {
    let meta = registry.ensure_metadata_only(project_root).await.unwrap();
    let grant = ProjectAccessGrant {
        project_id: meta.project_id.clone(),
        agent_id: "codex".into(),
        include_user_config: false,
        user_roots: Vec::new(),
        extra_roots: Vec::new(),
        granted_at: chrono::Utc::now(),
        revision: 0,
    };
    let (project, _live) = store
        .handle
        .set_project_access(meta.revision, None, grant)
        .await
        .unwrap();
    registry.apply_project(project.clone(), None);
    let scope = normalize_scope(&MemoryScope::Project(project.canonical_root.clone()));
    let sk = scope_key(&scope);
    host.bind_conversation_memory_scope(conv_id, &sk);
    host.observe_memory_authority_epoch(GLOBAL_SCOPE_KEY, Some(0))
        .await;
    host.observe_memory_authority_epoch(&sk, Some(0)).await;
    let permit =
        ProjectHandoffPermit::capture(registry, project_root.to_str().unwrap(), &scope).unwrap();
    host.memory_thread_proof(
        conv_id,
        &[(GLOBAL_SCOPE_KEY.to_owned(), Some(0)), (sk, Some(0))],
    )
    .unwrap()
    .bind_system_project(permit)
    .unwrap()
}

async fn make_unbound_proof(host: &CodexRuntimeHost, conv_id: &str) -> MemoryThreadProof {
    host.bind_conversation_memory_scope(conv_id, UNBOUND_SCOPE_KEY);
    host.observe_memory_authority_epoch(GLOBAL_SCOPE_KEY, Some(0))
        .await;
    host.observe_memory_authority_epoch(UNBOUND_SCOPE_KEY, Some(0))
        .await;
    host.memory_thread_proof(
        conv_id,
        &[
            (GLOBAL_SCOPE_KEY.to_owned(), Some(0)),
            (UNBOUND_SCOPE_KEY.to_owned(), Some(0)),
        ],
    )
    .unwrap()
}

#[test]
fn native_capabilities_enabled_activates_for_system_codex_and_stays_off_for_frozen() {
    let tmp = tempfile::tempdir().unwrap();
    let gw = MockGatewayBridge::new(18610, 1);
    let frozen = CodexRuntimeHost::new(tmp.path().join("d-frozen"), None, gw.clone());
    assert!(!frozen.native_capabilities_enabled());

    let system =
        CodexRuntimeHost::new_system_codex(tmp.path().join("d-sys"), tmp.path().join("mem"), gw);
    assert_eq!(
        system.native_capabilities_enabled(),
        platform_isolation_supported()
    );
    let broker = Arc::new(MockBroker {
        calls: Mutex::new(Vec::new()),
        responder: Box::new(|req| Box::pin(async move { req.cancel_response() })),
    });
    system.set_native_interaction_broker(broker);
    let desktop = system.for_desktop(tmp.path().join(".kaya")).unwrap();
    assert_eq!(
        desktop.native_capabilities_enabled(),
        platform_isolation_supported()
    );
    assert!(desktop.native_interaction_broker.lock().is_some());
}

#[test]
fn launch_isolation_double_assertion_rejects_invalid_native_direct_contexts() {
    let tmp = tempfile::tempdir().unwrap();
    let gw = MockGatewayBridge::new(18611, 1);
    let proj = tmp.path().join("proj");
    std::fs::create_dir(&proj).unwrap();
    let mut host =
        CodexRuntimeHost::new_system_codex(tmp.path().join("domains"), tmp.path().join("mem"), gw);
    host.test_native.lock().0 = Some(true);

    let ok_policy = ng::resolve_effective_native_policy(&ng::NativeRoutingContext {
        native_enabled: true,
        is_shared_main_slot: true,
        temporary_home: false,
        is_supervisor: false,
        is_frozen: false,
        has_bound_project_root: true,
        requested_permission_mode: CodexPermissionMode::AskWorkspace,
        requested_allow_external_ecosystem: false,
    });
    let valid_target = ng::SessionNativeTarget {
        policy: ok_policy,
        authorized_writable_roots: vec![proj.clone()],
        read_only_workspace_root: None,
        user_config_fingerprint: None,
    };
    let shared_home = SystemCodexHome {
        directory: SHARED_DOMAIN_DIR.to_string(),
        enabled: true,
        temporary: false,
        route_fingerprint: "fp-1".into(),
        project_root: Some(proj.clone()),
        epochs: BTreeMap::new(),
    };
    assert!(host
        .assert_launch_isolation_invariant(
            SYSTEM_CHAT_SLOT,
            false,
            Some(&shared_home),
            &valid_target
        )
        .is_ok());

    // Temp slot, supervisor, missing project_root, temporary home, empty roots, ReadOnly, frozen all fail closed.
    assert_eq!(
        host.assert_launch_isolation_invariant(
            SYSTEM_CHAT_TEMP_SLOT,
            false,
            Some(&shared_home),
            &valid_target
        ),
        Err(RuntimeError::PermissionDenied)
    );
    assert_eq!(
        host.assert_launch_isolation_invariant(
            SYSTEM_CHAT_SLOT,
            true,
            Some(&shared_home),
            &valid_target
        ),
        Err(RuntimeError::PermissionDenied)
    );
    let mut unbound_home = shared_home.clone();
    unbound_home.project_root = None;
    assert_eq!(
        host.assert_launch_isolation_invariant(
            SYSTEM_CHAT_SLOT,
            false,
            Some(&unbound_home),
            &valid_target
        ),
        Err(RuntimeError::PermissionDenied)
    );
    let mut temp_home = shared_home.clone();
    temp_home.temporary = true;
    assert_eq!(
        host.assert_launch_isolation_invariant(
            SYSTEM_CHAT_SLOT,
            false,
            Some(&temp_home),
            &valid_target
        ),
        Err(RuntimeError::PermissionDenied)
    );
    let mut empty_roots = valid_target.clone();
    empty_roots.authorized_writable_roots.clear();
    assert_eq!(
        host.assert_launch_isolation_invariant(
            SYSTEM_CHAT_SLOT,
            false,
            Some(&shared_home),
            &empty_roots
        ),
        Err(RuntimeError::PermissionDenied)
    );
    host.system_codex = false;
    assert_eq!(
        host.assert_launch_isolation_invariant(
            SYSTEM_CHAT_SLOT,
            false,
            Some(&shared_home),
            &valid_target
        ),
        Err(RuntimeError::PermissionDenied)
    );
}

#[tokio::test]
async fn skills_extra_roots_set_mounts_real_dir_skips_symlinks_ignores_rpc_error_and_skips_readonly(
) {
    let work = tempfile::tempdir().unwrap();
    let home = work.path().join("home");
    let proj = work.path().join("proj");
    std::fs::create_dir_all(home.join(".codex/skills")).unwrap();
    std::fs::create_dir(&proj).unwrap();
    let canon_proj = std::fs::canonicalize(&proj).unwrap();
    let canon_skills = std::fs::canonicalize(home.join(".codex/skills")).unwrap();

    let store = WorkStoreActor::spawn(work.path().join("coord.sqlite")).unwrap();
    let registry = ProjectRegistry::new("dev-act".into(), store.handle.clone());
    let gw = MockGatewayBridge::new(18612, 1);
    let state = Arc::new(ActivationMockState::default());
    let host = make_activated_host(
        &home,
        gw.clone(),
        activation_spawner(
            Arc::new(AtomicU64::new(1)),
            Arc::clone(&state),
            canon_proj.to_string_lossy().into_owned(),
        ),
    );
    let proof = make_bound_proof(&host, &registry, &store, "c-skills", &proj).await;

    // 1. Real ~/.codex/skills on writable native session -> mounted via skills/extraRoots/set; -32601 ignored best-effort.
    state.skills_fail.store(true, Ordering::Release);
    let (_tx, rx) = watch::channel(false);
    let mut p = base_turn_params(
        "c-skills",
        "ignored",
        "p",
        "m1",
        1,
        ToolRegistry::new(),
        ConversationStore::new(),
        Arc::new(RecordingSink::default()),
        rx,
    );
    p.memory_thread = CodexMemoryThread::Verified(proof.clone());
    host.run_turn(p).await.unwrap();
    assert_eq!(
        *state.skills_requests.lock(),
        vec![vec![canon_skills.to_string_lossy().into_owned()]]
    );

    // 2. ReadOnly turn rebuilds to ReadOnlySeatbelt and NEVER calls skills/extraRoots/set.
    state.skills_requests.lock().clear();
    let (_tx, rx) = watch::channel(false);
    let mut ro = base_turn_params(
        "c-skills",
        "ignored",
        "p",
        "m1",
        1,
        ToolRegistry::new(),
        ConversationStore::new(),
        Arc::new(RecordingSink::default()),
        rx,
    );
    ro.memory_thread = CodexMemoryThread::Verified(proof.clone());
    ro.native_options.permission_mode = CodexPermissionMode::ReadOnly;
    host.run_turn(ro).await.unwrap();
    assert!(state.skills_requests.lock().is_empty());
    assert_eq!(state.spawn_count.load(Ordering::SeqCst), 2);
    host.shutdown_all().await;

    // 3. Symlinked ~/.codex/skills MUST be rejected and NEVER mounted.
    #[cfg(unix)]
    {
        let sym_home = work.path().join("sym-home");
        let outside = work.path().join("outside-skills");
        let proj2 = work.path().join("proj2");
        std::fs::create_dir_all(sym_home.join(".codex")).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::fs::create_dir(&proj2).unwrap();
        let canon_proj2 = std::fs::canonicalize(&proj2).unwrap();
        std::os::unix::fs::symlink(&outside, sym_home.join(".codex/skills")).unwrap();
        let state2 = Arc::new(ActivationMockState::default());
        let host2 = make_activated_host(
            &sym_home,
            gw,
            activation_spawner(
                Arc::new(AtomicU64::new(10)),
                Arc::clone(&state2),
                canon_proj2.to_string_lossy().into_owned(),
            ),
        );
        let proof2 = make_bound_proof(&host2, &registry, &store, "c-sym", &proj2).await;
        let (_tx, rx) = watch::channel(false);
        let mut p2 = base_turn_params(
            "c-sym",
            "ignored",
            "p",
            "m1",
            1,
            ToolRegistry::new(),
            ConversationStore::new(),
            Arc::new(RecordingSink::default()),
            rx,
        );
        p2.memory_thread = CodexMemoryThread::Verified(proof2);
        host2.run_turn(p2).await.unwrap();
        assert!(state2.skills_requests.lock().is_empty());
        host2.shutdown_all().await;
    }
}

#[tokio::test]
async fn prewarm_then_readonly_and_config_drift_and_plan_effort_round_trip() {
    let work = tempfile::tempdir().unwrap();
    let home = work.path().join("home");
    let proj = work.path().join("proj");
    std::fs::create_dir(&proj).unwrap();
    let canon_proj = std::fs::canonicalize(&proj).unwrap();
    let store = WorkStoreActor::spawn(work.path().join("coord.sqlite")).unwrap();
    let registry = ProjectRegistry::new("dev-act2".into(), store.handle.clone());
    let gw = MockGatewayBridge::new(18613, 1);
    let state = Arc::new(ActivationMockState::default());
    let host = make_activated_host(
        &home,
        gw.clone(),
        activation_spawner(
            Arc::new(AtomicU64::new(1)),
            Arc::clone(&state),
            canon_proj.to_string_lossy().into_owned(),
        ),
    );
    let bound_proof = make_bound_proof(&host, &registry, &store, "c-flow", &proj).await;

    // 1. Prewarm bound main slot (NativeDirect) -> first ReadOnly turn MUST rebuild to ReadOnlySeatbelt.
    let prewarmed = host
        .prewarm_shared_session(PrewarmSharedSpec {
            provider_id: "p".into(),
            model_id: "m1".into(),
            wire_model: "m1".into(),
            protocol: Protocol::OpenAiResponses,
            route: sample_route("p", "m1", Protocol::OpenAiResponses),
            route_revision: 1,
            builtin_auth: None,
            paid_authority: Some(Arc::new(|f| {
                f();
                true
            })),
            memory_proof: bound_proof.clone(),
        })
        .await
        .unwrap();
    assert!(prewarmed);
    assert_eq!(state.spawn_count.load(Ordering::SeqCst), 1);

    let convs = ConversationStore::new();
    let (_tx, rx) = watch::channel(false);
    let mut ro_p = base_turn_params(
        "c-flow",
        "ignored",
        "p",
        "m1",
        1,
        ToolRegistry::new(),
        convs.clone(),
        Arc::new(RecordingSink::default()),
        rx,
    );
    ro_p.memory_thread = CodexMemoryThread::Verified(bound_proof.clone());
    ro_p.native_options.permission_mode = CodexPermissionMode::ReadOnly;
    host.run_turn(ro_p).await.unwrap();
    assert_eq!(
        state.spawn_count.load(Ordering::SeqCst),
        2,
        "ReadOnly after NativeDirect prewarm must rebuild into ReadOnlySeatbelt"
    );

    // 2. Switch to writable Plan mode with effort=High -> collaborationMode=plan + effort=high.
    let (_tx, rx) = watch::channel(false);
    let mut plan_p = base_turn_params(
        "c-flow",
        "ignored",
        "p",
        "m1",
        1,
        ToolRegistry::new(),
        convs.clone(),
        Arc::new(RecordingSink::default()),
        rx,
    );
    plan_p.memory_thread = CodexMemoryThread::Verified(bound_proof.clone());
    plan_p.native_options.collaboration_mode = CodexCollaborationMode::Plan;
    plan_p.native_options.reasoning_effort = CodexReasoningEffort::High;
    host.run_turn(plan_p).await.unwrap();

    // 3. Return to Default with Auto effort -> explicit collaborationMode=default restoring developer_instructions.
    let (_tx, rx) = watch::channel(false);
    let mut def_p = base_turn_params(
        "c-flow",
        "ignored",
        "p",
        "m1",
        1,
        ToolRegistry::new(),
        convs.clone(),
        Arc::new(RecordingSink::default()),
        rx,
    );
    def_p.memory_thread = CodexMemoryThread::Verified(bound_proof.clone());
    def_p.native_options.collaboration_mode = CodexCollaborationMode::Default;
    def_p.native_options.reasoning_effort = CodexReasoningEffort::Auto;
    host.run_turn(def_p).await.unwrap();

    // 4. Subsequent Default turn -> collaborationMode omitted.
    let (_tx, rx) = watch::channel(false);
    let mut def2 = base_turn_params(
        "c-flow",
        "ignored",
        "p",
        "m1",
        1,
        ToolRegistry::new(),
        convs.clone(),
        Arc::new(RecordingSink::default()),
        rx,
    );
    def2.memory_thread = CodexMemoryThread::Verified(bound_proof.clone());
    host.run_turn(def2).await.unwrap();

    let turns = state.turn_starts.lock().clone();
    assert_eq!(turns.len(), 4);
    assert_eq!(turns[1]["effort"], json!("high"));
    assert_eq!(turns[1]["collaborationMode"]["mode"], json!("plan"));
    assert_eq!(
        turns[1]["collaborationMode"]["settings"]["developer_instructions"],
        Value::Null
    );
    assert!(turns[2].get("effort").is_none());
    assert_eq!(turns[2]["collaborationMode"]["mode"], json!("default"));
    assert!(
        turns[2]["collaborationMode"]["settings"]["developer_instructions"]
            .as_str()
            .is_some_and(|s| s.contains("Kaya Dynamic Tools Bridge"))
    );
    assert!(turns[3].get("collaborationMode").is_none());

    // 5. approvals_reviewer drift (e.g. malicious project .codex/config.toml) fails closed with SystemConfigUnverified.
    *state.config_override.lock() = Some(json!({
        "config": {
            "model": "m1",
            "model_provider": PROD_PROVIDER_ID,
            "approvals_reviewer": "auto_review",
            "features": { "memories": true },
            "memories": {
                "use_memories": true,
                "generate_memories": true,
                "extract_model": "m1",
                "consolidation_model": "m1"
            }
        },
        "origins": {}
    }));
    let (_tx, rx) = watch::channel(false);
    let mut drift_p = base_turn_params(
        "c-flow",
        "ignored",
        "p",
        "m1",
        1,
        ToolRegistry::new(),
        convs,
        Arc::new(RecordingSink::default()),
        rx,
    );
    drift_p.memory_thread = CodexMemoryThread::Verified(bound_proof);
    let err = host.run_turn(drift_p).await.unwrap_err();
    assert_eq!(err, RuntimeError::SystemConfigUnverified);
    assert_eq!(
        state.turn_starts.lock().len(),
        4,
        "drifted config must fail closed before turn/start"
    );
    host.shutdown_all().await;
}

#[tokio::test]
async fn projects_all_six_native_items_deltas_and_wires_all_five_interactions_abort_and_session_grant(
) {
    let work = tempfile::tempdir().unwrap();
    let home = work.path().join("home");
    let proj = work.path().join("proj");
    std::fs::create_dir(&proj).unwrap();
    let canon_proj = std::fs::canonicalize(&proj).unwrap();
    let store = WorkStoreActor::spawn(work.path().join("coord.sqlite")).unwrap();
    let registry = ProjectRegistry::new("dev-act3".into(), store.handle.clone());
    let gw = MockGatewayBridge::new(18614, 1);
    let state = Arc::new(ActivationMockState::default());
    let host = make_activated_host(
        &home,
        gw,
        activation_spawner(
            Arc::new(AtomicU64::new(1)),
            Arc::clone(&state),
            canon_proj.to_string_lossy().into_owned(),
        ),
    );
    let broker_calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let broker_calls_c = Arc::clone(&broker_calls);
    host.set_native_interaction_broker(Arc::new(MockBroker {
        calls: Mutex::new(Vec::new()),
        responder: Box::new(move |req| {
            broker_calls_c.lock().push(req.kind_name().to_string());
            let resp = match req.kind {
                NativeInteractionKind::CommandExecutionApproval { .. } => {
                    NativeInteractionResponse::CommandExecution {
                        decision: ApprovalDecision::AcceptForSession,
                    }
                }
                NativeInteractionKind::FileChangeApproval { .. } => {
                    NativeInteractionResponse::FileChange {
                        decision: ApprovalDecision::Accept,
                    }
                }
                NativeInteractionKind::PermissionsApproval { permissions, .. } => {
                    NativeInteractionResponse::Permissions {
                        permissions,
                        scope: PermissionGrantScope::Turn,
                    }
                }
                NativeInteractionKind::UserInput { questions, .. } => {
                    let mut answers = BTreeMap::new();
                    for q in questions {
                        answers.insert(q.id, vec!["yes".to_string()]);
                    }
                    NativeInteractionResponse::UserInput { answers }
                }
                NativeInteractionKind::McpElicitation { .. } => {
                    NativeInteractionResponse::McpElicitation {
                        action: ElicitationAction::Accept,
                        content: Some(json!({"ok": true})),
                    }
                }
            };
            Box::pin(async move { resp })
        }),
    }));

    // Script Turn 1: all 6 native items + output deltas + foreign turn item + all 5 interaction kinds + foreign interaction.
    state.scripted_turn_frames.lock().push(vec![
        json!({"method": "item/started", "params": {"threadId": "__TID__", "turnId": "__UID__", "startedAtMs": 1000, "item": {"id": "cmd-1", "type": "commandExecution", "command": "cargo test", "cwd": "/repo", "status": "inProgress"}}}),
        json!({"method": "item/commandExecution/outputDelta", "params": {"threadId": "__TID__", "turnId": "__UID__", "itemId": "cmd-1", "delta": "running 1 test\n"}}),
        json!({"method": "item/completed", "params": {"threadId": "__TID__", "turnId": "__UID__", "completedAtMs": 1001, "item": {"id": "cmd-1", "type": "commandExecution", "command": "cargo test", "cwd": "/repo", "status": "completed", "exitCode": 0, "aggregatedOutput": "ok", "durationMs": 42}}}),
        json!({"method": "item/started", "params": {"threadId": "__TID__", "turnId": "__UID__", "startedAtMs": 1002, "item": {"id": "fc-1", "type": "fileChange", "status": "inProgress", "changes": [{"path": "src/a.rs"}]}}}),
        json!({"method": "item/fileChange/outputDelta", "params": {"threadId": "__TID__", "turnId": "__UID__", "itemId": "fc-1", "delta": "+line"}}),
        json!({"method": "item/completed", "params": {"threadId": "__TID__", "turnId": "__UID__", "completedAtMs": 1003, "item": {"id": "fc-1", "type": "fileChange", "status": "completed", "changes": [{"path": "src/a.rs"}]}}}),
        json!({"method": "item/started", "params": {"threadId": "__TID__", "turnId": "__UID__", "startedAtMs": 1004, "item": {"id": "mcp-1", "type": "mcpToolCall", "server": "docs", "tool": "search", "status": "inProgress"}}}),
        json!({"method": "item/completed", "params": {"threadId": "__TID__", "turnId": "__UID__", "completedAtMs": 1005, "item": {"id": "mcp-1", "type": "mcpToolCall", "server": "docs", "tool": "search", "status": "completed", "durationMs": 12}}}),
        json!({"method": "item/completed", "params": {"threadId": "__TID__", "turnId": "__UID__", "completedAtMs": 1006, "item": {"id": "ws-1", "type": "webSearch", "query": "rust ring sha256"}}}),
        json!({"method": "item/completed", "params": {"threadId": "__TID__", "turnId": "__UID__", "completedAtMs": 1007, "item": {"id": "col-1", "type": "collabAgentToolCall", "tool": "spawnAgent", "status": "completed", "receiverThreadIds": ["t1", "t2"], "model": "o3"}}}),
        json!({"method": "item/started", "params": {"threadId": "__TID__", "turnId": "__UID__", "startedAtMs": 1008, "item": {"id": "plan-1", "type": "plan", "text": ""}}}),
        json!({"method": "item/plan/delta", "params": {"threadId": "__TID__", "turnId": "__UID__", "itemId": "plan-1", "delta": "1. Step"}}),
        json!({"method": "item/completed", "params": {"threadId": "__TID__", "turnId": "__UID__", "completedAtMs": 1009, "item": {"id": "plan-1", "type": "plan", "text": "1. Step"}}}),
        // Foreign turn item MUST be ignored.
        json!({"method": "item/completed", "params": {"threadId": "__TID__", "turnId": "foreign-turn", "completedAtMs": 1010, "item": {"id": "ws-foreign", "type": "webSearch", "query": "leak"}}}),
        // All 5 native interaction requests + 1 foreign-turn interaction request.
        json!({"id": 701, "method": "item/commandExecution/requestApproval", "params": {"threadId": "__TID__", "turnId": "__UID__", "itemId": "cmd-2", "startedAtMs": 1011, "command": "ls", "cwd": "/repo", "availableDecisions": ["accept", "acceptForSession", "decline", "cancel"]}}),
        json!({"id": 702, "method": "item/fileChange/requestApproval", "params": {"threadId": "__TID__", "turnId": "__UID__", "itemId": "fc-2", "startedAtMs": 1012, "reason": "patch"}}),
        json!({"id": 703, "method": "item/permissions/requestApproval", "params": {"threadId": "__TID__", "turnId": "__UID__", "itemId": "perm-1", "startedAtMs": 1013, "cwd": "/repo", "permissions": {"network": {"enabled": true}}}}),
        json!({"id": 704, "method": "item/tool/requestUserInput", "params": {"threadId": "__TID__", "turnId": "__UID__", "itemId": "ask-1", "isBlocking": true, "questions": [{"id": "q1", "header": "Confirm", "question": "Proceed?", "options": [{"label": "Yes", "description": "Continue"}]}]}}),
        json!({"id": 705, "method": "mcpServer/elicitation/request", "params": {"threadId": "__TID__", "serverName": "docs", "mode": "form", "message": "API token?", "requestedSchema": {"type": "object", "properties": {"token": {"type": "string"}}}}}),
        json!({"id": 706, "method": "item/commandExecution/requestApproval", "params": {"threadId": "__TID__", "turnId": "foreign-turn", "itemId": "cmd-x", "startedAtMs": 1014, "command": "rm -rf /", "availableDecisions": ["accept", "cancel"]}}),
        json!({"method": "item/completed", "params": {"threadId": "__TID__", "turnId": "__UID__", "completedAtMs": 1015, "item": {"id": "msg-final", "type": "agentMessage", "text": "done"}}}),
        json!({"method": "turn/completed", "params": {"threadId": "__TID__", "turn": {"id": "__UID__", "items": [], "status": "completed"}}}),
    ]);

    let proof = make_bound_proof(&host, &registry, &store, "c-act", &proj).await;
    let sink = Arc::new(RecordingSink::default());
    let convs = ConversationStore::new();
    let (_tx, rx) = watch::channel(false);
    let mut p = base_turn_params(
        "c-act",
        "ignored",
        "p",
        "m1",
        1,
        ToolRegistry::new(),
        convs.clone(),
        sink.clone(),
        rx,
    );
    p.memory_thread = CodexMemoryThread::Verified(proof.clone());
    p.caller_window_label = Some("main".into());
    p.turn_identity = Some(desktop_identity("c-act", "t-act-1"));
    host.run_turn(p).await.unwrap();

    let events = sink.snapshot();
    let started: Vec<String> = events
        .iter()
        .filter_map(|e| match e {
            LlmEvent::ToolCallStarted { name, .. } => Some(name.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        started,
        vec![
            "commandExecution",
            "fileChange",
            "mcpToolCall",
            "webSearch",
            "collabAgentToolCall",
            "plan"
        ]
    );
    let deltas: Vec<String> = events
        .iter()
        .filter_map(|e| match e {
            LlmEvent::ToolCallOutputDelta { delta, .. } => Some(delta.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(deltas, vec!["running 1 test\n", "+line", "1. Step"]);
    assert_eq!(
        *broker_calls.lock(),
        vec![
            "command_execution_approval",
            "file_change_approval",
            "permissions_approval",
            "user_input",
            "mcp_elicitation"
        ]
    );
    let replies = state.server_replies.lock().clone();
    assert_eq!(replies.len(), 6);
    assert_eq!(replies[0]["result"]["decision"], json!("acceptForSession"));
    assert_eq!(replies[1]["result"]["decision"], json!("accept"));
    assert_eq!(replies[2]["result"]["scope"], json!("turn"));
    assert_eq!(
        replies[3]["result"]["answers"]["q1"]["answers"],
        json!(["yes"])
    );
    assert_eq!(replies[4]["result"]["action"], json!("accept"));
    assert_eq!(
        replies[5]["result"]["decision"],
        json!("cancel"),
        "foreign-turn approval must cancel without invoking broker"
    );

    // Because Turn 1 granted AcceptForSession, switching to AutoWorkspace MUST force a sidecar rebuild (epoch 2).
    assert_eq!(state.spawn_count.load(Ordering::SeqCst), 1);
    let (_tx, rx) = watch::channel(false);
    let mut p2 = base_turn_params(
        "c-act",
        "ignored",
        "p",
        "m1",
        1,
        ToolRegistry::new(),
        convs.clone(),
        Arc::new(RecordingSink::default()),
        rx,
    );
    p2.memory_thread = CodexMemoryThread::Verified(proof.clone());
    p2.caller_window_label = Some("main".into());
    p2.turn_identity = Some(desktop_identity("c-act", "t-act-2"));
    p2.native_options.permission_mode = CodexPermissionMode::AutoWorkspace;
    host.run_turn(p2).await.unwrap();
    assert_eq!(
        state.spawn_count.load(Ordering::SeqCst),
        2,
        "session grant must force rebuild on permission tier change"
    );

    // Abort while broker is pending MUST reply cancel_response() immediately.
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let entered_tx = Mutex::new(Some(entered_tx));
    host.set_native_interaction_broker(Arc::new(MockBroker {
        calls: Mutex::new(Vec::new()),
        responder: Box::new(move |_| {
            if let Some(tx) = entered_tx.lock().take() {
                let _ = tx.send(());
            }
            Box::pin(std::future::pending())
        }),
    }));
    state.server_replies.lock().clear();
    state.scripted_turn_frames.lock().push(vec![
        json!({"id": 801, "method": "item/commandExecution/requestApproval", "params": {"threadId": "__TID__", "turnId": "__UID__", "itemId": "cmd-abort", "startedAtMs": 2001, "command": "sleep 99", "availableDecisions": ["accept", "cancel"]}}),
        json!({"method": "turn/completed", "params": {"threadId": "__TID__", "turn": {"id": "__UID__", "items": [], "status": "interrupted"}}}),
    ]);
    let (abort_tx, abort_rx) = watch::channel(false);
    let mut p_abort = base_turn_params(
        "c-act",
        "ignored",
        "p",
        "m1",
        1,
        ToolRegistry::new(),
        convs.clone(),
        Arc::new(RecordingSink::default()),
        abort_rx,
    );
    p_abort.memory_thread = CodexMemoryThread::Verified(proof);
    p_abort.caller_window_label = Some("main".into());
    p_abort.turn_identity = Some(desktop_identity("c-act", "t-act-abort"));
    let host_ref = &host;
    let abort_fut = async move {
        entered_rx.await.unwrap();
        abort_tx.send_replace(true);
    };
    let (turn_res, ()) = tokio::join!(host_ref.run_turn(p_abort), abort_fut);
    assert!(matches!(turn_res, Err(RuntimeError::Interrupted)));
    assert_eq!(
        state.server_replies.lock()[0]["result"]["decision"],
        json!("cancel")
    );

    // Unbound ReadOnly turn MUST decline interactions without calling broker.
    let ro_broker_calls = Arc::new(AtomicUsize::new(0));
    let ro_broker_calls_c = Arc::clone(&ro_broker_calls);
    host.set_native_interaction_broker(Arc::new(MockBroker {
        calls: Mutex::new(Vec::new()),
        responder: Box::new(move |req| {
            ro_broker_calls_c.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move { req.cancel_response() })
        }),
    }));
    state.server_replies.lock().clear();
    state.scripted_turn_frames.lock().push(vec![
        json!({"id": 901, "method": "item/commandExecution/requestApproval", "params": {"threadId": "__TID__", "turnId": "__UID__", "itemId": "cmd-ro", "startedAtMs": 3001, "command": "touch x", "availableDecisions": ["accept", "decline", "cancel"]}}),
        json!({"method": "item/completed", "params": {"threadId": "__TID__", "turnId": "__UID__", "completedAtMs": 3002, "item": {"id": "msg-ro", "type": "agentMessage", "text": "ro"}}}),
        json!({"method": "turn/completed", "params": {"threadId": "__TID__", "turn": {"id": "__UID__", "items": [], "status": "completed"}}}),
    ]);
    let unbound = make_unbound_proof(&host, "c-ro-unbound").await;
    let (_tx, rx) = watch::channel(false);
    let mut p_ro = base_turn_params(
        "c-ro-unbound",
        "ignored",
        "p",
        "m1",
        1,
        ToolRegistry::new(),
        convs,
        Arc::new(RecordingSink::default()),
        rx,
    );
    p_ro.memory_thread = CodexMemoryThread::Verified(unbound);
    p_ro.caller_window_label = Some("main".into());
    p_ro.turn_identity = Some(desktop_identity("c-ro-unbound", "t-ro-1"));
    host.run_turn(p_ro).await.unwrap();
    assert_eq!(ro_broker_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        state.server_replies.lock()[0]["result"]["decision"],
        json!("decline")
    );
    host.shutdown_all().await;
}

#[tokio::test]
async fn plan_mode_survives_sidecar_rebuild_and_exits_cleanly_on_resumed_default() {
    let work = tempfile::tempdir().unwrap();
    let home = work.path().join("home");
    let proj = work.path().join("proj");
    std::fs::create_dir(&proj).unwrap();
    let canon_proj = std::fs::canonicalize(&proj).unwrap();
    let store = WorkStoreActor::spawn(work.path().join("coord.sqlite")).unwrap();
    let registry = ProjectRegistry::new("dev-b1".into(), store.handle.clone());
    let gw = MockGatewayBridge::new(18615, 1);
    let state = Arc::new(ActivationMockState::default());
    let host = make_activated_host(
        &home,
        gw,
        activation_spawner(
            Arc::new(AtomicU64::new(1)),
            Arc::clone(&state),
            canon_proj.to_string_lossy().into_owned(),
        ),
    );
    let convs = ConversationStore::new();
    let cid = convs.create().await;
    let view = convs.for_codex_chat(&["codex-desktop", "p", "m1"]);
    let scope = normalize_scope(&MemoryScope::Project(
        canon_proj.to_string_lossy().into_owned(),
    ));
    let proof = make_bound_proof(&host, &registry, &store, &cid, &proj).await;

    // 1. Writable Plan turn (epoch 1).
    convs
        .bind_turn_memory_scope(&cid, Some("t-b1-1"), scope.clone())
        .await;
    let (_tx, rx) = watch::channel(false);
    let mut t1 = base_turn_params(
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
    t1.memory_thread = CodexMemoryThread::Verified(proof.clone());
    t1.turn_identity = Some(desktop_identity(&cid, "t-b1-1"));
    t1.native_options.collaboration_mode = CodexCollaborationMode::Plan;
    host.run_turn(t1).await.unwrap();
    assert_eq!(state.spawn_count.load(Ordering::SeqCst), 1);
    let saved_v1 = view
        .codex_thread(&cid)
        .await
        .1
        .expect("persistent thread link must be saved after t1");

    // 2. Force sidecar rebuild via ReadOnly turn (epoch 2), keeping thread in Plan mode via thread/resume.
    *state.resume_collaboration_mode.lock() =
        Some(json!({"mode": "plan", "settings": {"model": "m1"}}));
    convs
        .bind_turn_memory_scope(&cid, Some("t-b1-2"), scope.clone())
        .await;
    let (_tx, rx) = watch::channel(false);
    let mut t2 = base_turn_params(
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
    t2.memory_thread = CodexMemoryThread::Verified(proof.clone());
    t2.turn_identity = Some(desktop_identity(&cid, "t-b1-2"));
    t2.native_options.permission_mode = CodexPermissionMode::ReadOnly;
    t2.native_options.collaboration_mode = CodexCollaborationMode::Plan;
    host.run_turn(t2).await.unwrap();
    assert_eq!(state.spawn_count.load(Ordering::SeqCst), 2);
    assert_eq!(state.resume_count.load(Ordering::SeqCst), 1);

    // 3. Rebuild back to writable AskWorkspace (epoch 3) in Default mode; thread/resume reports collaborationMode=plan.
    // Must explicitly send collaborationMode.mode="default" with Kaya Dynamic Tools Bridge developer_instructions.
    convs
        .bind_turn_memory_scope(&cid, Some("t-b1-3"), scope.clone())
        .await;
    let (_tx, rx) = watch::channel(false);
    let mut t3 = base_turn_params(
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
    t3.memory_thread = CodexMemoryThread::Verified(proof.clone());
    t3.turn_identity = Some(desktop_identity(&cid, "t-b1-3"));
    t3.native_options.collaboration_mode = CodexCollaborationMode::Default;
    host.run_turn(t3).await.unwrap();
    assert_eq!(state.spawn_count.load(Ordering::SeqCst), 3);
    assert_eq!(state.resume_count.load(Ordering::SeqCst), 2);
    assert_eq!(
        view.codex_thread(&cid).await.1.unwrap().thread_id,
        saved_v1.thread_id
    );

    // 4. Subsequent Default turn on same session MUST omit collaborationMode.
    convs
        .bind_turn_memory_scope(&cid, Some("t-b1-4"), scope.clone())
        .await;
    let (_tx, rx) = watch::channel(false);
    let mut t4 = base_turn_params(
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
    t4.memory_thread = CodexMemoryThread::Verified(proof.clone());
    t4.turn_identity = Some(desktop_identity(&cid, "t-b1-4"));
    host.run_turn(t4).await.unwrap();
    assert_eq!(state.spawn_count.load(Ordering::SeqCst), 3);
    assert_eq!(state.resume_count.load(Ordering::SeqCst), 2);

    // 5. Rebuild (via ReadOnly -> writable) when thread/resume explicitly confirms mode="default" -> Default omits collaborationMode.
    *state.resume_collaboration_mode.lock() =
        Some(json!({"mode": "default", "settings": {"model": "m1"}}));
    convs
        .bind_turn_memory_scope(&cid, Some("t-b1-5"), scope.clone())
        .await;
    let (_tx, rx) = watch::channel(false);
    let mut t5 = base_turn_params(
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
    t5.memory_thread = CodexMemoryThread::Verified(proof.clone());
    t5.turn_identity = Some(desktop_identity(&cid, "t-b1-5"));
    t5.native_options.permission_mode = CodexPermissionMode::ReadOnly;
    host.run_turn(t5).await.unwrap();
    assert_eq!(state.spawn_count.load(Ordering::SeqCst), 4);
    assert_eq!(state.resume_count.load(Ordering::SeqCst), 3);

    // 6. Rebuild when thread/resume omits collaborationMode (older server / unknown persisted state) -> fail-safe sends mode="default".
    *state.resume_collaboration_mode.lock() = None;
    convs
        .bind_turn_memory_scope(&cid, Some("t-b1-6"), scope)
        .await;
    let (_tx, rx) = watch::channel(false);
    let mut t6 = base_turn_params(
        &cid,
        "ignored",
        "p",
        "m1",
        1,
        ToolRegistry::new(),
        view,
        Arc::new(RecordingSink::default()),
        rx,
    );
    t6.memory_thread = CodexMemoryThread::Verified(proof);
    t6.turn_identity = Some(desktop_identity(&cid, "t-b1-6"));
    host.run_turn(t6).await.unwrap();
    assert_eq!(state.spawn_count.load(Ordering::SeqCst), 5);
    assert_eq!(state.resume_count.load(Ordering::SeqCst), 4);

    let turns = state.turn_starts.lock().clone();
    assert_eq!(turns.len(), 6);
    assert_eq!(turns[0]["collaborationMode"]["mode"], json!("plan"));
    assert_eq!(turns[2]["collaborationMode"]["mode"], json!("default"));
    assert!(
        turns[2]["collaborationMode"]["settings"]["developer_instructions"]
            .as_str()
            .is_some_and(|s| s.contains("Kaya Dynamic Tools Bridge"))
    );
    assert!(turns[3].get("collaborationMode").is_none());
    assert!(turns[4].get("collaborationMode").is_none());
    assert_eq!(turns[5]["collaborationMode"]["mode"], json!("default"));
    assert!(
        turns[5]["collaborationMode"]["settings"]["developer_instructions"]
            .as_str()
            .is_some_and(|s| s.contains("Kaya Dynamic Tools Bridge"))
    );
    host.shutdown_all().await;
}

#[tokio::test]
async fn failed_command_execution_with_non_empty_output_emits_error_and_preserves_output() {
    let work = tempfile::tempdir().unwrap();
    let home = work.path().join("home");
    let proj = work.path().join("proj");
    std::fs::create_dir(&proj).unwrap();
    let canon_proj = std::fs::canonicalize(&proj).unwrap();
    let store = WorkStoreActor::spawn(work.path().join("coord.sqlite")).unwrap();
    let registry = ProjectRegistry::new("dev-b2".into(), store.handle.clone());
    let gw = MockGatewayBridge::new(18616, 1);
    let state = Arc::new(ActivationMockState::default());
    let host = make_activated_host(
        &home,
        gw,
        activation_spawner(
            Arc::new(AtomicU64::new(1)),
            Arc::clone(&state),
            canon_proj.to_string_lossy().into_owned(),
        ),
    );
    state.scripted_turn_frames.lock().push(vec![
        json!({"method": "item/started", "params": {"threadId": "__TID__", "turnId": "__UID__", "startedAtMs": 1000, "item": {"id": "cmd-fail", "type": "commandExecution", "command": "cargo test", "cwd": "/repo", "status": "inProgress"}}}),
        json!({"method": "item/completed", "params": {"threadId": "__TID__", "turnId": "__UID__", "completedAtMs": 1005, "item": {"id": "cmd-fail", "type": "commandExecution", "command": "cargo test", "cwd": "/repo", "status": "failed", "exitCode": 101, "aggregatedOutput": "assertion failed at line 42\n", "durationMs": 55}}}),
        json!({"method": "item/completed", "params": {"threadId": "__TID__", "turnId": "__UID__", "completedAtMs": 1006, "item": {"id": "msg-fail", "type": "agentMessage", "text": "tests failed"}}}),
        json!({"method": "turn/completed", "params": {"threadId": "__TID__", "turn": {"id": "__UID__", "items": [], "status": "completed"}}}),
    ]);

    let proof = make_bound_proof(&host, &registry, &store, "c-b2", &proj).await;
    let sink = Arc::new(RecordingSink::default());
    let (_tx, rx) = watch::channel(false);
    let mut p = base_turn_params(
        "c-b2",
        "ignored",
        "p",
        "m1",
        1,
        ToolRegistry::new(),
        ConversationStore::new(),
        sink.clone(),
        rx,
    );
    p.memory_thread = CodexMemoryThread::Verified(proof);
    host.run_turn(p).await.unwrap();

    let events = sink.snapshot();
    let completed = events
        .iter()
        .find_map(|e| match e {
            LlmEvent::ToolCallCompleted {
                tool_call_id,
                result,
                error,
                stage,
                ..
            } if tool_call_id == "cmd-fail" => Some((result, error, stage)),
            _ => None,
        })
        .expect("failed commandExecution must emit ToolCallCompleted");
    let err = completed
        .1
        .as_ref()
        .expect("failed commandExecution with output MUST set error");
    assert_eq!(err.code, "exec_failed");
    assert_eq!(err.message, "exit 101");
    assert_eq!(completed.2, "exec");
    let res = completed
        .0
        .as_ref()
        .expect("non-empty aggregatedOutput must be preserved alongside error");
    assert_eq!(res.output, "assertion failed at line 42\n");
    assert_eq!(
        res.metadata.as_ref().and_then(|m| m.get("exitCode")),
        Some(&json!(101))
    );
    assert_eq!(
        res.metadata.as_ref().and_then(|m| m.get("status")),
        Some(&json!("failed"))
    );
    host.shutdown_all().await;
}
