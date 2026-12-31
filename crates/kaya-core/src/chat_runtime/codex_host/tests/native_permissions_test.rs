use std::borrow::Cow;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use async_trait::async_trait;
use serde_json::{json, Value};

use super::*;
use crate::chat_runtime::codex_ecosystem_config::fingerprint_user_codex_config;
use crate::chat_runtime::codex_interaction::{CodexPermissionMode, NativeTurnPreferences};
use crate::coordination::capabilities::ProjectAccessGrant;
use crate::coordination::project::ProjectRegistry;
use crate::coordination::work_store::WorkStoreActor;
use crate::llm::tool_registry::{Tool, ToolError, ToolResult};
use crate::llm::tools::terminal_read::TerminalReadTool;
use crate::llm::turn_lifecycle::TurnIdentity;
use crate::memory::scope::{
    normalize_scope, ProjectHandoffPermit, GLOBAL_SCOPE_KEY, UNBOUND_SCOPE_KEY,
};
use crate::memory::types::MemoryScope;
use crate::remote::peer_agent_access::{
    RemoteAgentBridge, RemoteAgentEntry, RemoteReadOutput, RemoteWriteInput, RemoteWriteOutcome,
    TargetResolution,
};
use crate::remote::peer_protocol::PeerErrorCode;

struct CounterTool {
    name: &'static str,
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl Tool for CounterTool {
    fn name(&self) -> &str {
        self.name
    }
    fn description(&self, _locale: Locale) -> Cow<'_, str> {
        Cow::Borrowed("test stub")
    }
    fn parameters_schema(&self, _locale: Locale) -> Value {
        json!({"type": "object", "properties": {}})
    }
    async fn execute(
        &self,
        _args: Value,
        _abort_rx: watch::Receiver<bool>,
        _locale: Locale,
    ) -> Result<ToolResult, ToolError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(ToolResult {
            output: format!("ran:{}", self.name),
            metadata: None,
        })
    }
}

struct SpyRemoteBridge {
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl RemoteAgentBridge for SpyRemoteBridge {
    fn self_device_id(&self) -> Option<String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Some("dev-self".into())
    }
    fn list_agents(&self, _device_id: Option<&str>) -> Vec<RemoteAgentEntry> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Vec::new()
    }
    fn resolve_remote(&self, _pane_id: &str, _device_id: Option<&str>) -> TargetResolution {
        self.calls.fetch_add(1, Ordering::SeqCst);
        TargetResolution::DeviceOffline {
            device_id: "peer-2".into(),
        }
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

fn make_native_system_host(
    work: &Path,
    gateway: Arc<MockGatewayBridge>,
    spawner: TestSpawnerFn,
    enable_native: bool,
) -> CodexRuntimeHost {
    let kaya_root = work.join(".kaya");
    std::fs::create_dir_all(&kaya_root).unwrap();
    let mut host = CodexRuntimeHost::new_with_spawner(work.join("domains"), gateway, spawner);
    host.system_codex = true;
    host.system_memory_root = Some(work.join("memory"));
    host.desktop_root = Some(kaya_root);
    host.test_system_program_resolver =
        Some(Arc::new(|| Ok(SystemCodexProgram::synthetic_for_test(100))));
    host.test_native.lock().0 = Some(enable_native);
    host
}

async fn make_project_proof(
    host: &CodexRuntimeHost,
    registry: &ProjectRegistry,
    store: &WorkStoreActor,
    conv_id: &str,
    project_root: &Path,
) -> (MemoryThreadProof, String) {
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
    let scope_key = crate::memory::scope::scope_key(&scope);
    host.bind_conversation_memory_scope(conv_id, &scope_key);
    host.observe_memory_authority_epoch(GLOBAL_SCOPE_KEY, Some(0))
        .await;
    host.observe_memory_authority_epoch(&scope_key, Some(0))
        .await;
    let epochs = vec![
        (GLOBAL_SCOPE_KEY.to_owned(), Some(0)),
        (scope_key.clone(), Some(0)),
    ];
    let permit =
        ProjectHandoffPermit::capture(registry, project_root.to_str().unwrap(), &scope).unwrap();
    let proof = host
        .memory_thread_proof(conv_id, &epochs)
        .unwrap()
        .bind_system_project(permit)
        .unwrap();
    (proof, project.canonical_root)
}

async fn make_unbound_proof(host: &CodexRuntimeHost, conv_id: &str) -> MemoryThreadProof {
    host.bind_conversation_memory_scope(conv_id, UNBOUND_SCOPE_KEY);
    host.observe_memory_authority_epoch(GLOBAL_SCOPE_KEY, Some(0))
        .await;
    host.observe_memory_authority_epoch(UNBOUND_SCOPE_KEY, Some(0))
        .await;
    let epochs = vec![
        (GLOBAL_SCOPE_KEY.to_owned(), Some(0)),
        (UNBOUND_SCOPE_KEY.to_owned(), Some(0)),
    ];
    host.memory_thread_proof(conv_id, &epochs).unwrap()
}

fn trusted_desktop_identity(conv_id: &str) -> TurnIdentity {
    TurnIdentity {
        process_epoch: "ep-1".into(),
        runtime_turn_id: format!("rt-{conv_id}"),
        conversation_id: conv_id.into(),
        turn_id: Some("turn-1".into()),
        turn_origin: "desktop".into(),
        inline_optimize_attempt_id: None,
        chat_session_id: Some("sess-1".into()),
        owner_view_id: Some("view-1".into()),
    }
}

#[derive(Default)]
struct NativeMockState {
    cwd: parking_lot::Mutex<String>,
    drift_config: AtomicBool,
    drift_memory_config: AtomicBool,
    bad_sandbox_resp: AtomicBool,
    config_reads: parking_lot::Mutex<Vec<Value>>,
    thread_starts: parking_lot::Mutex<Vec<Value>>,
    thread_resumes: parking_lot::Mutex<Vec<Value>>,
    turn_starts: parking_lot::Mutex<Vec<Value>>,
    compact_starts: parking_lot::Mutex<Vec<Value>>,
    interaction_replies: parking_lot::Mutex<Vec<Value>>,
    tool_calls_to_emit: parking_lot::Mutex<Vec<(&'static str, Value)>>,
    emit_approval_on_turn: AtomicBool,
}

fn native_mock_spawner(
    epoch_counter: Arc<AtomicU64>,
    state: Arc<NativeMockState>,
) -> TestSpawnerFn {
    Arc::new(move |req| {
        let epoch = epoch_counter.fetch_add(1, Ordering::SeqCst);
        let (io, mut peer) = duplex(1 << 16);
        let (client, events) =
            connect_stdio(io, epoch, req.allowed_wire_tools, req.emit_reasoning_deltas);
        let endpoint = req.endpoint;
        let wire_model = req.wire_model.clone();
        let mem_enabled = req.domain_key == SYSTEM_CHAT_SLOT;
        let cwd = state.cwd.lock().clone();
        let cwd_for_peer = cwd.clone();
        let st = Arc::clone(&state);
        tokio::spawn(async move {
            let mut active_tid = uuid::Uuid::new_v4().to_string();
            let mut next_tool_req_id: i64 = 7000;
            while let Some(frame) = peer_read_frame(&mut peer).await {
                if frame.get("method").is_none() && frame.get("id").is_some() {
                    st.interaction_replies.lock().push(frame);
                    continue;
                }
                match frame["method"].as_str() {
                    Some("config/read") => {
                        st.config_reads.lock().push(frame["params"].clone());
                        let reviewer = if st.drift_config.load(Ordering::SeqCst) {
                            "guardian_subagent"
                        } else {
                            "user"
                        };
                        let mem_drift = st.drift_memory_config.load(Ordering::SeqCst);
                        let use_mem = if mem_drift { !mem_enabled } else { mem_enabled };
                        let extract_model = if mem_drift {
                            "drifted-memory-model"
                        } else {
                            wire_model.as_str()
                        };
                        peer_write_frame(
                            &mut peer,
                            &json!({
                                "id": frame["id"],
                                "result": {
                                    "config": {
                                        "model": wire_model,
                                        "model_provider": PROD_PROVIDER_ID,
                                        "approvals_reviewer": reviewer,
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
                                            "use_memories": use_mem,
                                            "generate_memories": mem_enabled,
                                            "extract_model": extract_model,
                                            "consolidation_model": wire_model
                                        }
                                    },
                                    "origins": {}
                                }
                            }),
                        )
                        .await;
                    }
                    Some("thread/start") => {
                        st.thread_starts.lock().push(frame["params"].clone());
                        let ephemeral = frame["params"]["ephemeral"].as_bool().unwrap_or(false);
                        active_tid = uuid::Uuid::new_v4().to_string();
                        let sb_req = frame["params"]["sandbox"]
                            .as_str()
                            .unwrap_or("workspace-write");
                        let approval = frame["params"]["approvalPolicy"]
                            .as_str()
                            .unwrap_or("on-request");
                        let sandbox_obj = if st.bad_sandbox_resp.load(Ordering::SeqCst) {
                            json!({"type": "dangerFullAccess"})
                        } else if sb_req == "workspace-write" {
                            json!({
                                "type": "workspaceWrite",
                                "writableRoots": [cwd_for_peer],
                                "networkAccess": false,
                                "excludeSlashTmp": true,
                                "excludeTmpdirEnvVar": true
                            })
                        } else {
                            json!({"type": "dangerFullAccess"})
                        };
                        peer_write_frame(
                            &mut peer,
                            &json!({
                                "id": frame["id"],
                                "result": {
                                    "thread": thread_object(&active_tid, ephemeral),
                                    "model": wire_model,
                                    "modelProvider": PROD_PROVIDER_ID,
                                    "cwd": cwd_for_peer,
                                    "approvalPolicy": approval,
                                    "approvalsReviewer": "user",
                                    "sandbox": sandbox_obj
                                }
                            }),
                        )
                        .await;
                    }
                    Some("thread/resume") => {
                        st.thread_resumes.lock().push(frame["params"].clone());
                        active_tid = frame["params"]["threadId"]
                            .as_str()
                            .unwrap_or(&active_tid)
                            .to_string();
                        let sb_req = frame["params"]["sandbox"]
                            .as_str()
                            .unwrap_or("danger-full-access");
                        let approval = frame["params"]["approvalPolicy"]
                            .as_str()
                            .unwrap_or("on-request");
                        let sandbox_obj = if sb_req == "workspace-write" {
                            json!({
                                "type": "workspaceWrite",
                                "writableRoots": [cwd_for_peer],
                                "networkAccess": false,
                                "excludeSlashTmp": true,
                                "excludeTmpdirEnvVar": true
                            })
                        } else {
                            json!({"type": "dangerFullAccess"})
                        };
                        peer_write_frame(
                            &mut peer,
                            &json!({
                                "id": frame["id"],
                                "result": {
                                    "thread": thread_object(&active_tid, false),
                                    "model": wire_model,
                                    "modelProvider": PROD_PROVIDER_ID,
                                    "cwd": cwd_for_peer,
                                    "approvalPolicy": approval,
                                    "approvalsReviewer": "user",
                                    "sandbox": sandbox_obj
                                }
                            }),
                        )
                        .await;
                    }
                    Some("turn/start") => {
                        st.turn_starts.lock().push(frame["params"].clone());
                        let tid = frame["params"]["threadId"]
                            .as_str()
                            .unwrap_or(&active_tid)
                            .to_string();
                        peer_write_frame(
                            &mut peer,
                            &json!({"id": frame["id"], "result": {"turn": {"id": "turn-1", "items": [], "status": "inProgress"}}}),
                        )
                        .await;
                        if st.emit_approval_on_turn.swap(false, Ordering::SeqCst) {
                            peer_write_frame(
                                &mut peer,
                                &json!({
                                    "id": 9001,
                                    "method": "item/commandExecution/requestApproval",
                                    "params": {
                                        "threadId": tid,
                                        "turnId": "turn-1",
                                        "itemId": "cmd-1",
                                        "startedAtMs": 1,
                                        "command": "rm -rf /tmp/x"
                                    }
                                }),
                            )
                            .await;
                            if let Some(reply) = peer_read_frame(&mut peer).await {
                                st.interaction_replies.lock().push(reply);
                            }
                        }
                        let calls = std::mem::take(&mut *st.tool_calls_to_emit.lock());
                        for (tool_name, args) in calls {
                            let req_id = next_tool_req_id;
                            next_tool_req_id += 1;
                            peer_write_frame(
                                &mut peer,
                                &json!({
                                    "id": req_id,
                                    "method": "item/tool/call",
                                    "params": {
                                        "threadId": tid,
                                        "turnId": "turn-1",
                                        "callId": format!("call-{req_id}"),
                                        "tool": encode_wire_tool_name(tool_name),
                                        "arguments": args
                                    }
                                }),
                            )
                            .await;
                            if let Some(reply) = peer_read_frame(&mut peer).await {
                                st.interaction_replies.lock().push(reply);
                            }
                        }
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
                    Some("thread/compact/start") => {
                        st.compact_starts.lock().push(frame["params"].clone());
                        let tid = frame["params"]["threadId"]
                            .as_str()
                            .unwrap_or(&active_tid)
                            .to_string();
                        peer_write_frame(&mut peer, &json!({"id": frame["id"], "result": {}}))
                            .await;
                        peer_write_frame(
                            &mut peer,
                            &json!({"method": "turn/started", "params": {
                                "threadId": tid, "turn": {"id": "turn-cmp", "items": [], "status": "inProgress"}
                            }}),
                        )
                        .await;
                        peer_write_frame(
                            &mut peer,
                            &json!({"method": "item/completed", "params": {
                                "threadId": tid, "turnId": "turn-cmp", "completedAtMs": 2,
                                "item": {"id": "cmp-1", "type": "contextCompaction"}
                            }}),
                        )
                        .await;
                        peer_write_frame(
                            &mut peer,
                            &json!({"method": "turn/completed", "params": {
                                "threadId": tid, "turn": {"id": "turn-cmp", "items": [], "status": "completed"}
                            }}),
                        )
                        .await;
                    }
                    _ => {
                        let _ =
                            respond_handshake_if_matches(&mut peer, &frame, endpoint, &wire_model)
                                .await;
                    }
                }
            }
        });
        Ok(TestSpawnedSidecar {
            anchor: ProcessIdentity {
                pid: 9800 + epoch as i32,
                started_at: 1000 + epoch,
            },
            epoch,
            cwd,
            client,
            events,
            on_stop: None,
        })
    })
}

#[tokio::test]
async fn layer7_default_native_capabilities_still_disabled() {
    let work = tempfile::tempdir().unwrap();
    let gateway = MockGatewayBridge::new(18420, 1);
    let state = Arc::new(NativeMockState::default());
    let host = make_native_system_host(
        work.path(),
        gateway,
        native_mock_spawner(Arc::new(AtomicU64::new(1)), state),
        false,
    );
    assert!(!host.native_capabilities_enabled());
}

#[tokio::test]
async fn native_session_rebuild_and_warm_config_drift_end_to_end() {
    let work = tempfile::tempdir().unwrap();
    let project_a = work.path().join("project_a");
    let project_b = work.path().join("project_b");
    std::fs::create_dir(&project_a).unwrap();
    std::fs::create_dir(&project_b).unwrap();
    let user_cfg = work.path().join("user_codex_config.toml");
    std::fs::write(&user_cfg, "personality = \"pragmatic\"\n").unwrap();

    let store = WorkStoreActor::spawn(work.path().join("coord.sqlite")).unwrap();
    let registry = ProjectRegistry::new("dev-1".into(), store.handle.clone());
    let gateway = MockGatewayBridge::new(18421, 1);
    let state = Arc::new(NativeMockState::default());
    let host = make_native_system_host(
        work.path(),
        gateway,
        native_mock_spawner(Arc::new(AtomicU64::new(1)), Arc::clone(&state)),
        true,
    );
    host.test_native.lock().1 = Some(user_cfg.clone());

    let (proof_a, canon_a) =
        make_project_proof(&host, &registry, &store, "conv-a", &project_a).await;
    *state.cwd.lock() = canon_a.clone();
    let convs = ConversationStore::new();

    let mk_tools = || {
        let mut t = ToolRegistry::new();
        t.register(Arc::new(CounterTool {
            name: "run_shell",
            calls: Arc::new(AtomicUsize::new(0)),
        }));
        t.register(Arc::new(CounterTool {
            name: "git_remote",
            calls: Arc::new(AtomicUsize::new(0)),
        }));
        t.register(Arc::new(CounterTool {
            name: "list_dir",
            calls: Arc::new(AtomicUsize::new(0)),
        }));
        t
    };
    let mk_params = |conv: &str, proof: MemoryThreadProof, mode: CodexPermissionMode, ext: bool| {
        let (_tx, rx) = watch::channel(false);
        let mut p = base_turn_params(
            conv,
            "ignored",
            "p",
            "m1",
            1,
            mk_tools(),
            convs.clone(),
            Arc::new(RecordingSink::default()),
            rx,
        );
        p.memory_thread = CodexMemoryThread::Verified(proof);
        p.turn_identity = Some(trusted_desktop_identity(conv));
        p.caller_window_label = Some("main".into());
        p.native_options = NativeTurnPreferences {
            permission_mode: mode,
            allow_external_ecosystem: ext,
            ..Default::default()
        };
        p
    };

    // Turn 1: AskWorkspace on project_a -> epoch 1, drops run_shell/git_remote, keeps list_dir.
    host.run_turn(mk_params(
        "conv-a",
        proof_a.clone(),
        CodexPermissionMode::AskWorkspace,
        false,
    ))
    .await
    .unwrap();
    let ep1 = host.pool.lock().domains[SYSTEM_CHAT_SLOT]
        .live_epoch
        .load(Ordering::Acquire);
    assert_eq!(ep1, 1);
    assert_eq!(state.config_reads.lock()[0]["cwd"], json!(canon_a));
    let ts0 = state.thread_starts.lock()[0].clone();
    assert_eq!(ts0["sandbox"], "workspace-write");
    assert_eq!(ts0["approvalPolicy"], "on-request");
    assert_eq!(ts0["approvalsReviewer"], "user");
    let dyn_names: Vec<&str> = ts0["dynamicTools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v["name"].as_str())
        .collect();
    assert!(dyn_names.contains(&encode_wire_tool_name("list_dir").as_str()));
    assert!(!dyn_names.contains(&encode_wire_tool_name("run_shell").as_str()));
    assert!(!dyn_names.contains(&encode_wire_tool_name("git_remote").as_str()));
    let turn0 = state.turn_starts.lock()[0].clone();
    assert_eq!(turn0["sandboxPolicy"]["type"], "workspaceWrite");
    assert_eq!(turn0["sandboxPolicy"]["networkAccess"], false);
    assert_eq!(turn0["approvalPolicy"], "on-request");

    // Turn 2: Escalate AskWorkspace -> AutoWorkspace without session grant -> warm reuse (same epoch 1), config/read re-checked.
    let cfg_reads_before = state.config_reads.lock().len();
    host.run_turn(mk_params(
        "conv-a",
        proof_a.clone(),
        CodexPermissionMode::AutoWorkspace,
        false,
    ))
    .await
    .unwrap();
    assert_eq!(
        host.pool.lock().domains[SYSTEM_CHAT_SLOT]
            .live_epoch
            .load(Ordering::Acquire),
        ep1
    );
    assert!(state.config_reads.lock().len() > cfg_reads_before);
    assert_eq!(
        state.turn_starts.lock().last().unwrap()["approvalPolicy"],
        "never"
    );

    // Turn 3: Downgrade AutoWorkspace -> AskWorkspace -> MUST rebuild (epoch 2).
    host.run_turn(mk_params(
        "conv-a",
        proof_a.clone(),
        CodexPermissionMode::AskWorkspace,
        false,
    ))
    .await
    .unwrap();
    let ep2 = host.pool.lock().domains[SYSTEM_CHAT_SLOT]
        .live_epoch
        .load(Ordering::Acquire);
    assert!(ep2 > ep1);

    // Turn 4: Modify ~/.codex/config.toml -> MUST rebuild (epoch 3).
    std::fs::write(&user_cfg, "personality = \"friendly\"\n").unwrap();
    host.run_turn(mk_params(
        "conv-a",
        proof_a.clone(),
        CodexPermissionMode::AskWorkspace,
        false,
    ))
    .await
    .unwrap();
    let ep3 = host.pool.lock().domains[SYSTEM_CHAT_SLOT]
        .live_epoch
        .load(Ordering::Acquire);
    assert!(ep3 > ep2);

    // Turn 5: Toggle allow_external_ecosystem -> MUST rebuild (epoch 4).
    host.run_turn(mk_params(
        "conv-a",
        proof_a.clone(),
        CodexPermissionMode::AskWorkspace,
        true,
    ))
    .await
    .unwrap();
    let ep4 = host.pool.lock().domains[SYSTEM_CHAT_SLOT]
        .live_epoch
        .load(Ordering::Acquire);
    assert!(ep4 > ep3);

    // Turn 6: Session grant present + mode change AskWorkspace -> AutoWorkspace -> MUST rebuild (epoch 5).
    {
        let slot = Arc::clone(&host.pool.lock().domains[SYSTEM_CHAT_SLOT]);
        let mut sess = slot.op_lock.lock().await;
        sess.as_mut().unwrap().native_state.has_session_grant = true;
    }
    host.run_turn(mk_params(
        "conv-a",
        proof_a.clone(),
        CodexPermissionMode::AutoWorkspace,
        true,
    ))
    .await
    .unwrap();
    let ep5 = host.pool.lock().domains[SYSTEM_CHAT_SLOT]
        .live_epoch
        .load(Ordering::Acquire);
    assert!(ep5 > ep4);

    // Turn 7: Switch bound project_a -> project_b -> MUST rebuild (epoch 6).
    let (proof_b, canon_b) =
        make_project_proof(&host, &registry, &store, "conv-b", &project_b).await;
    *state.cwd.lock() = canon_b.clone();
    host.run_turn(mk_params(
        "conv-b",
        proof_b.clone(),
        CodexPermissionMode::AutoWorkspace,
        true,
    ))
    .await
    .unwrap();
    let ep6 = host.pool.lock().domains[SYSTEM_CHAT_SLOT]
        .live_epoch
        .load(Ordering::Acquire);
    assert!(ep6 > ep5);

    // Turn 8: Warm config drift -> rebuilds and fails closed with SystemConfigUnverified when drifted.
    state.drift_config.store(true, Ordering::SeqCst);
    let err = host
        .run_turn(mk_params(
            "conv-b",
            proof_b,
            CodexPermissionMode::AutoWorkspace,
            true,
        ))
        .await
        .unwrap_err();
    assert_eq!(err, RuntimeError::SystemConfigUnverified);
    assert_eq!(
        host.pool
            .lock()
            .domains
            .get(SYSTEM_CHAT_SLOT)
            .map(|s| s.live_epoch.load(Ordering::Acquire))
            .unwrap_or(0),
        0
    );
    host.shutdown_all().await;
}

#[tokio::test]
async fn readonly_hard_isolation_blocks_write_tools_remote_bridge_and_declines_interactions() {
    let work = tempfile::tempdir().unwrap();
    let gateway = MockGatewayBridge::new(18422, 1);
    let state = Arc::new(NativeMockState::default());
    *state.cwd.lock() = work.path().join(".kaya").to_string_lossy().into_owned();
    let host = make_native_system_host(
        work.path(),
        gateway,
        native_mock_spawner(Arc::new(AtomicU64::new(1)), Arc::clone(&state)),
        true,
    );

    let remote_calls = Arc::new(AtomicUsize::new(0));
    let task_calls = Arc::new(AtomicUsize::new(0));
    let mk_tools = || {
        let mut t = ToolRegistry::new();
        t.register(Arc::new(TerminalReadTool {
            store: crate::pty::new_terminal_history_store(),
            scrub_level: Arc::new(tokio::sync::Mutex::new(
                crate::llm::scrub::ScrubLevel::Strict,
            )),
            writers: crate::pty::writer_store::TerminalWriterStore::new(),
            grants: crate::llm::control_grants::new_control_grant_store(),
            catalog: Arc::new(crate::agents::catalog::load_catalog_from(None)),
            conversation_id: "conv-ro".into(),
            allowed_tabs: None,
            remote_bridge: Some(Arc::new(SpyRemoteBridge {
                calls: Arc::clone(&remote_calls),
            })),
            strict_scrub: true,
            allow_local_agy: false,
            state_registry: None,
        }));
        t.register(Arc::new(CounterTool {
            name: "task_list",
            calls: Arc::clone(&task_calls),
        }));
        t.register(Arc::new(CounterTool {
            name: "run_shell",
            calls: Arc::clone(&task_calls),
        }));
        t.register(Arc::new(CounterTool {
            name: "list_dir",
            calls: Arc::new(AtomicUsize::new(0)),
        }));
        t
    };

    // Unbound project (auto-downgraded to ReadOnly even when requesting AskWorkspace):
    // emit approval request + terminal_read({}) + terminal_read({"device_id":"peer-2"}) + task_list({}).
    state.emit_approval_on_turn.store(true, Ordering::SeqCst);
    *state.tool_calls_to_emit.lock() = vec![
        ("terminal_read", json!({})),
        ("terminal_read", json!({"device_id": "peer-2"})),
        ("task_list", json!({"action": "create"})),
    ];
    let proof = make_unbound_proof(&host, "conv-ro").await;
    let (_tx, rx) = watch::channel(false);
    let mut p = base_turn_params(
        "conv-ro",
        "ignored",
        "p",
        "m1",
        1,
        mk_tools(),
        ConversationStore::new(),
        Arc::new(RecordingSink::default()),
        rx,
    );
    p.memory_thread = CodexMemoryThread::Verified(proof);
    p.turn_identity = Some(trusted_desktop_identity("conv-ro"));
    p.caller_window_label = Some("main".into());
    p.native_options.permission_mode = CodexPermissionMode::AskWorkspace;
    host.run_turn(p).await.unwrap();

    // 1. 持久原生线程（含只读）统一注册动态工具（仅剔除 run_shell/git_remote），逐回合按权限限制执行。
    let ts_ro = state.thread_starts.lock()[0].clone();
    let dyn_names: Vec<&str> = ts_ro["dynamicTools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v["name"].as_str())
        .collect();
    assert!(dyn_names.contains(&encode_wire_tool_name("terminal_read").as_str()));
    assert!(dyn_names.contains(&encode_wire_tool_name("list_dir").as_str()));
    assert!(dyn_names.contains(&encode_wire_tool_name("task_list").as_str()));
    assert!(!dyn_names.contains(&encode_wire_tool_name("run_shell").as_str()));

    // 2. Native interaction request in ReadOnly MUST receive decline (not cancel/accept).
    let replies = state.interaction_replies.lock().clone();
    let approval_reply = replies
        .iter()
        .find(|r| r["id"] == json!(9001))
        .expect("approval reply");
    assert_eq!(approval_reply["result"]["decision"], "decline");

    // 3. Zero remote bridge calls (even on zero-arg terminal_read({}) and device_id=peer-2) & zero task_list executions.
    assert_eq!(remote_calls.load(Ordering::SeqCst), 0);
    assert_eq!(task_calls.load(Ordering::SeqCst), 0);
    let remote_arg_reply = replies
        .iter()
        .find(|r| r["id"] == json!(7001))
        .expect("terminal_read remote reply");
    assert_eq!(remote_arg_reply["result"]["success"], json!(false));

    // 4. ForcedTemp + ReadOnly (image turn) ALSO blocks write tools & remote bridge.
    *state.tool_calls_to_emit.lock() = vec![
        ("terminal_read", json!({})),
        ("task_list", json!({"action": "create"})),
    ];
    let (_tx, rx) = watch::channel(false);
    let mut temp_ro = base_turn_params(
        "conv-temp-ro",
        "ignored",
        "p",
        "m1",
        1,
        mk_tools(),
        ConversationStore::new(),
        Arc::new(RecordingSink::default()),
        rx,
    );
    temp_ro.images = vec![ImageAttachment {
        mime: "image/png".into(),
        data_base64: "AAAA".into(),
    }];
    temp_ro.memory_thread = CodexMemoryThread::Untracked;
    temp_ro.native_options.permission_mode = CodexPermissionMode::ReadOnly;
    host.run_turn(temp_ro).await.unwrap();
    let ts_temp = state.thread_starts.lock().last().unwrap().clone();
    let temp_dyn: Vec<&str> = ts_temp["dynamicTools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v["name"].as_str())
        .collect();
    assert!(!temp_dyn.contains(&encode_wire_tool_name("task_list").as_str()));
    assert_eq!(remote_calls.load(Ordering::SeqCst), 0);
    assert_eq!(task_calls.load(Ordering::SeqCst), 0);

    // 5. 原生开启 + 默认 AskWorkspace 下的临时隔离回合（host_turn / inline_optimize / read_only_report）
    //    无绑定项目根即归一为 ReadOnly：零写工具执行、零远端桥接调用、不向动态工具暴露写工具。
    for (tag, is_host_turn, is_ro_report, inline_id) in [
        ("host-turn", true, false, None),
        ("inline-opt", false, false, Some("opt-1")),
        ("ro-report", false, true, None),
    ] {
        *state.tool_calls_to_emit.lock() = vec![
            ("terminal_read", json!({})),
            ("terminal_read", json!({"device_id": "peer-2"})),
            ("task_list", json!({"action": "create"})),
        ];
        let conv_id = format!("conv-iso-{tag}");
        let proof = make_unbound_proof(&host, &conv_id).await;
        let (_tx, rx) = watch::channel(false);
        let mut iso = base_turn_params(
            &conv_id,
            "ignored",
            "p",
            "m1",
            1,
            mk_tools(),
            ConversationStore::new(),
            Arc::new(RecordingSink::default()),
            rx,
        );
        iso.memory_thread = CodexMemoryThread::Verified(proof);
        iso.host_turn = is_host_turn;
        iso.read_only_report = is_ro_report;
        let mut ident = trusted_desktop_identity(&conv_id);
        ident.inline_optimize_attempt_id = inline_id.map(str::to_owned);
        iso.turn_identity = Some(ident);
        iso.caller_window_label = Some("main".into());
        iso.native_options.permission_mode = CodexPermissionMode::AskWorkspace;
        host.run_turn(iso).await.unwrap();
        let ts_iso = state.thread_starts.lock().last().unwrap().clone();
        let iso_dyn: Vec<&str> = ts_iso["dynamicTools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v["name"].as_str())
            .collect();
        assert!(
            !iso_dyn.contains(&encode_wire_tool_name("task_list").as_str()),
            "{tag}"
        );
        assert!(
            !iso_dyn.contains(&encode_wire_tool_name("run_shell").as_str()),
            "{tag}"
        );
        assert_eq!(remote_calls.load(Ordering::SeqCst), 0, "{tag}");
        assert_eq!(task_calls.load(Ordering::SeqCst), 0, "{tag}");
    }
    host.shutdown_all().await;
}

#[tokio::test]
async fn writable_to_readonly_downgrade_resumes_persistent_thread_and_accepts_legacy_fingerprint() {
    let work = tempfile::tempdir().unwrap();
    let project_a = work.path().join("project_a");
    std::fs::create_dir(&project_a).unwrap();
    std::fs::write(project_a.join("hello.txt"), "hi").unwrap();
    let store = WorkStoreActor::spawn(work.path().join("coord.sqlite")).unwrap();
    let registry = ProjectRegistry::new("dev-1".into(), store.handle.clone());
    let gateway = MockGatewayBridge::new(18423, 1);
    let state = Arc::new(NativeMockState::default());
    let host = make_native_system_host(
        work.path(),
        gateway,
        native_mock_spawner(Arc::new(AtomicU64::new(1)), Arc::clone(&state)),
        true,
    );
    let convs = ConversationStore::new().for_codex_chat(&["p", "m1"]);
    let conv_id = convs.create().await;
    let (proof_a, canon_a) =
        make_project_proof(&host, &registry, &store, &conv_id, &project_a).await;
    *state.cwd.lock() = canon_a.clone();

    let list_dir_calls = Arc::new(AtomicUsize::new(0));
    let mk_tools = |with_run_shell: bool| {
        let mut t = ToolRegistry::new();
        t.register(Arc::new(CounterTool {
            name: "list_dir",
            calls: Arc::clone(&list_dir_calls),
        }));
        if with_run_shell {
            t.register(Arc::new(CounterTool {
                name: "run_shell",
                calls: Arc::new(AtomicUsize::new(0)),
            }));
        }
        t
    };

    // Turn 1: AskWorkspace persists thread_id.
    let (_tx, rx) = watch::channel(false);
    let mut t1 = base_turn_params(
        &conv_id,
        "ignored",
        "p",
        "m1",
        1,
        mk_tools(false),
        convs.clone(),
        Arc::new(RecordingSink::default()),
        rx,
    );
    t1.memory_thread = CodexMemoryThread::Verified(proof_a.clone());
    t1.turn_identity = Some(trusted_desktop_identity(&conv_id));
    t1.caller_window_label = Some("main".into());
    t1.native_options.permission_mode = CodexPermissionMode::AskWorkspace;
    host.run_turn(t1).await.unwrap();
    let ep1 = host.pool.lock().domains[SYSTEM_CHAT_SLOT]
        .live_epoch
        .load(Ordering::Acquire);
    let (_, saved) = convs.codex_thread(&conv_id).await;
    let saved = saved.expect("persistent thread link saved");

    // Turn 2: Downgrade to ReadOnly -> rebuilds to ReadOnlySeatbelt, resumes same thread via thread/resume, allows list_dir.
    *state.tool_calls_to_emit.lock() = vec![("list_dir", json!({"path": canon_a}))];
    let (_tx, rx) = watch::channel(false);
    let mut t2 = base_turn_params(
        &conv_id,
        "ignored",
        "p",
        "m1",
        1,
        mk_tools(false),
        convs.clone(),
        Arc::new(RecordingSink::default()),
        rx,
    );
    t2.memory_thread = CodexMemoryThread::Verified(proof_a.clone());
    t2.turn_identity = Some(trusted_desktop_identity(&conv_id));
    t2.caller_window_label = Some("main".into());
    t2.native_options.permission_mode = CodexPermissionMode::ReadOnly;
    host.run_turn(t2).await.unwrap();
    let ep2 = host.pool.lock().domains[SYSTEM_CHAT_SLOT]
        .live_epoch
        .load(Ordering::Acquire);
    assert!(ep2 > ep1);
    assert_eq!(state.thread_resumes.lock().len(), 1);
    assert_eq!(
        state.thread_resumes.lock()[0]["threadId"],
        saved.thread_id.to_string()
    );
    assert_eq!(
        state.thread_resumes.lock()[0]["sandbox"],
        "danger-full-access"
    );
    assert_eq!(
        state.thread_resumes.lock()[0]["approvalPolicy"],
        "on-request"
    );
    assert_eq!(state.thread_resumes.lock()[0]["approvalsReviewer"], "user");
    let list_reply = state
        .interaction_replies
        .lock()
        .iter()
        .find(|r| r["id"] == json!(7000))
        .cloned()
        .expect("list_dir reply");
    assert_eq!(list_reply["result"]["success"], json!(true));
    assert!(list_reply["result"]["contentItems"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .contains("hello.txt"));

    // Pre-upgrade legacy fingerprint (computed with run_shell) still matches native session via matches_saved_thread.
    let slot = Arc::clone(&host.pool.lock().domains[SYSTEM_CHAT_SLOT]);
    let sess_guard = slot.op_lock.lock().await;
    let sess = sess_guard.as_ref().unwrap();
    let (_tx, rx) = watch::channel(false);
    let mut legacy_p = base_turn_params(
        &conv_id,
        "ignored",
        "p",
        "m1",
        1,
        mk_tools(true),
        convs.clone(),
        Arc::new(RecordingSink::default()),
        rx,
    );
    legacy_p.memory_thread = CodexMemoryThread::Verified(proof_a);
    legacy_p.turn_identity = Some(trusted_desktop_identity(&conv_id));
    let legacy_fp = host
        .thread_fingerprint(
            sess,
            &legacy_p,
            Some(compute_tool_profile_hash(&legacy_p.tools)),
        )
        .unwrap();
    let mut legacy_link = saved;
    legacy_link.fingerprint = legacy_fp;
    legacy_p.tools = mk_tools(false);
    assert!(host.matches_saved_thread(sess, &legacy_p, &legacy_link));
    drop(sess_guard);
    host.shutdown_all().await;
}

#[tokio::test]
async fn thread_sandbox_response_mismatch_fails_closed_before_turn_start() {
    let work = tempfile::tempdir().unwrap();
    let project_a = work.path().join("project_a");
    std::fs::create_dir(&project_a).unwrap();
    std::fs::write(project_a.join("hello.txt"), "hi").unwrap();
    let store = WorkStoreActor::spawn(work.path().join("coord.sqlite")).unwrap();
    let registry = ProjectRegistry::new("dev-1".into(), store.handle.clone());
    let gateway = MockGatewayBridge::new(18424, 1);
    let state = Arc::new(NativeMockState::default());
    state.bad_sandbox_resp.store(true, Ordering::SeqCst);
    let host = make_native_system_host(
        work.path(),
        gateway,
        native_mock_spawner(Arc::new(AtomicU64::new(1)), Arc::clone(&state)),
        true,
    );
    let (proof_a, canon_a) =
        make_project_proof(&host, &registry, &store, "conv-bad-sb", &project_a).await;
    *state.cwd.lock() = canon_a;

    let (_tx, rx) = watch::channel(false);
    let mut p = base_turn_params(
        "conv-bad-sb",
        "ignored",
        "p",
        "m1",
        1,
        ToolRegistry::new(),
        ConversationStore::new(),
        Arc::new(RecordingSink::default()),
        rx,
    );
    p.memory_thread = CodexMemoryThread::Verified(proof_a);
    p.turn_identity = Some(trusted_desktop_identity("conv-bad-sb"));
    p.caller_window_label = Some("main".into());
    p.native_options.permission_mode = CodexPermissionMode::AskWorkspace;

    let err = host.run_turn(p).await.unwrap_err();
    assert_eq!(err, RuntimeError::SystemConfigUnverified);
    assert!(state.turn_starts.lock().is_empty());
    assert_eq!(
        host.pool
            .lock()
            .domains
            .get(SYSTEM_CHAT_SLOT)
            .map(|s| s.live_epoch.load(Ordering::Acquire))
            .unwrap_or(0),
        0
    );
    host.shutdown_all().await;
}

#[tokio::test]
async fn legacy_thread_resume_preserves_display_binding_and_isolates_other_epochs() {
    let work = tempfile::tempdir().unwrap();
    let project_a = work.path().join("project_a");
    std::fs::create_dir(&project_a).unwrap();
    let store = WorkStoreActor::spawn(work.path().join("coord.sqlite")).unwrap();
    let registry = ProjectRegistry::new("dev-1".into(), store.handle.clone());
    let gateway = MockGatewayBridge::new(18425, 1);
    let state = Arc::new(NativeMockState::default());
    let host = make_native_system_host(
        work.path(),
        gateway,
        native_mock_spawner(Arc::new(AtomicU64::new(1)), Arc::clone(&state)),
        false,
    );
    let convs = ConversationStore::new().for_codex_chat(&["p", "m1"]);
    let conv_id = convs.create().await;
    let (proof_a, canon_a) =
        make_project_proof(&host, &registry, &store, &conv_id, &project_a).await;
    *state.cwd.lock() = canon_a.clone();
    let scope = MemoryScope::Project(canon_a);
    convs.set_memory_scope(&conv_id, Some(scope.clone())).await;

    let mk_tools = |with_run_shell: bool| {
        let mut t = ToolRegistry::new();
        t.register(Arc::new(CounterTool {
            name: "list_dir",
            calls: Arc::new(AtomicUsize::new(0)),
        }));
        if with_run_shell {
            t.register(Arc::new(CounterTool {
                name: "run_shell",
                calls: Arc::new(AtomicUsize::new(0)),
            }));
        }
        t
    };

    // Turn 1: 旧版非原生（含 run_shell）提交可见用户+助手消息并落盘旧指纹。
    let mut id1 = trusted_desktop_identity(&conv_id);
    id1.runtime_turn_id = "rt-legacy-1".into();
    let u1 = Message {
        turn_identity: Some(id1.clone()),
        images: Vec::new(),
        id: "m_user_1".into(),
        role: Role::User,
        content: "legacy question".into(),
        reasoning: None,
        tool_calls: None,
        tool_call_id: None,
        created_at: now_millis(),
    };
    convs
        .bind_turn_memory_scope(&conv_id, Some("rt-legacy-1"), scope.clone())
        .await;
    convs
        .append_turn_messages_with_authority(
            &conv_id,
            vec![(u1, Some("legacy question".into()))],
            scope.clone(),
            Some("rt-legacy-1"),
            || Some(()),
            None,
        )
        .await
        .unwrap();
    let (_tx, rx) = watch::channel(false);
    let mut t1 = base_turn_params(
        &conv_id,
        "ignored",
        "p",
        "m1",
        1,
        mk_tools(true),
        convs.clone(),
        Arc::new(RecordingSink::default()),
        rx,
    );
    t1.memory_thread = CodexMemoryThread::Verified(proof_a.clone());
    t1.handoff_scope = Some(scope.clone());
    t1.turn_identity = Some(id1);
    t1.caller_window_label = Some("main".into());
    host.run_turn(t1).await.unwrap();

    // 注入一条其他作用域/代际的隔离消息，验证重加载历史绝不泄露该消息。
    let other_msg = Message {
        turn_identity: None,
        images: Vec::new(),
        id: "m_other_epoch".into(),
        role: Role::User,
        content: "isolated-other-epoch".into(),
        reasoning: None,
        tool_calls: None,
        tool_call_id: None,
        created_at: now_millis(),
    };
    convs
        .append_message_with_scope(&conv_id, other_msg, MemoryScope::Global)
        .await;

    // 升级开启原生能力后（工具集不再含 run_shell），复用旧线程完成 Turn 2。
    host.test_native.lock().0 = Some(true);
    let mut id2 = trusted_desktop_identity(&conv_id);
    id2.runtime_turn_id = "rt-native-2".into();
    let u2 = Message {
        turn_identity: Some(id2.clone()),
        images: Vec::new(),
        id: "m_user_2".into(),
        role: Role::User,
        content: "native followup".into(),
        reasoning: None,
        tool_calls: None,
        tool_call_id: None,
        created_at: now_millis(),
    };
    convs
        .bind_turn_memory_scope(&conv_id, Some("rt-native-2"), scope.clone())
        .await;
    convs
        .append_turn_messages_with_authority(
            &conv_id,
            vec![(u2, Some("native followup".into()))],
            scope.clone(),
            Some("rt-native-2"),
            || Some(()),
            None,
        )
        .await
        .unwrap();
    let (_tx, rx) = watch::channel(false);
    let mut t2 = base_turn_params(
        &conv_id,
        "ignored",
        "p",
        "m1",
        1,
        mk_tools(false),
        convs.clone(),
        Arc::new(RecordingSink::default()),
        rx,
    );
    t2.memory_thread = CodexMemoryThread::Verified(proof_a);
    t2.handoff_scope = Some(scope);
    t2.turn_identity = Some(id2);
    t2.caller_window_label = Some("main".into());
    host.run_turn(t2).await.unwrap();

    assert_eq!(state.thread_resumes.lock().len(), 1);
    let history = convs
        .codex_history("sess-1", |_| true)
        .await
        .expect("reloaded history must remain visible");
    let contents: Vec<&str> = history
        .messages
        .iter()
        .map(|m| m.content.as_str())
        .collect();
    assert!(contents.contains(&"legacy question"), "{contents:?}");
    assert!(contents.contains(&"native followup"), "{contents:?}");
    assert_eq!(
        contents.iter().filter(|c| **c == "ok").count(),
        2,
        "{contents:?}"
    );
    assert!(!contents.contains(&"isolated-other-epoch"));
    host.shutdown_all().await;
}

#[tokio::test]
async fn readonly_created_thread_upgrade_to_ask_workspace_restores_tools_and_downgrade_denies() {
    let work = tempfile::tempdir().unwrap();
    let project_a = work.path().join("project_a");
    std::fs::create_dir(&project_a).unwrap();
    let store = WorkStoreActor::spawn(work.path().join("coord.sqlite")).unwrap();
    let registry = ProjectRegistry::new("dev-1".into(), store.handle.clone());
    let gateway = MockGatewayBridge::new(18426, 1);
    let state = Arc::new(NativeMockState::default());
    let host = make_native_system_host(
        work.path(),
        gateway,
        native_mock_spawner(Arc::new(AtomicU64::new(1)), Arc::clone(&state)),
        true,
    );
    let convs = ConversationStore::new().for_codex_chat(&["p", "m1"]);
    let conv_id = convs.create().await;
    let (proof_a, canon_a) =
        make_project_proof(&host, &registry, &store, &conv_id, &project_a).await;
    *state.cwd.lock() = canon_a;

    let task_calls = Arc::new(AtomicUsize::new(0));
    let mk_tools = || {
        let mut t = ToolRegistry::new();
        t.register(Arc::new(CounterTool {
            name: "task_list",
            calls: Arc::clone(&task_calls),
        }));
        t.register(Arc::new(CounterTool {
            name: "list_dir",
            calls: Arc::new(AtomicUsize::new(0)),
        }));
        t.register(Arc::new(CounterTool {
            name: "run_shell",
            calls: Arc::new(AtomicUsize::new(0)),
        }));
        t
    };
    let mk_turn = |mode: CodexPermissionMode| {
        let (_tx, rx) = watch::channel(false);
        let mut p = base_turn_params(
            &conv_id,
            "ignored",
            "p",
            "m1",
            1,
            mk_tools(),
            convs.clone(),
            Arc::new(RecordingSink::default()),
            rx,
        );
        p.memory_thread = CodexMemoryThread::Verified(proof_a.clone());
        p.turn_identity = Some(trusted_desktop_identity(&conv_id));
        p.caller_window_label = Some("main".into());
        p.native_options.permission_mode = mode;
        p
    };

    // Turn 1: ReadOnly 建线程，task_list 已注册于动态工具定义，但本回合执行被拒（0 次执行）。
    *state.tool_calls_to_emit.lock() = vec![("task_list", json!({}))];
    host.run_turn(mk_turn(CodexPermissionMode::ReadOnly))
        .await
        .unwrap();
    assert_eq!(task_calls.load(Ordering::SeqCst), 0);
    let (_, saved) = convs.codex_thread(&conv_id).await;
    let tid = saved.expect("saved thread").thread_id.to_string();

    // Turn 2: 升权至 AskWorkspace 复用同一持久线程（thread/resume），task_list 恢复可执行（1 次）。
    *state.tool_calls_to_emit.lock() = vec![("task_list", json!({}))];
    host.run_turn(mk_turn(CodexPermissionMode::AskWorkspace))
        .await
        .unwrap();
    assert_eq!(state.thread_resumes.lock().len(), 1);
    assert_eq!(state.thread_resumes.lock()[0]["threadId"], tid);
    assert_eq!(task_calls.load(Ordering::SeqCst), 1);

    // Turn 3: 再次降权回 ReadOnly 复用同一线程，task_list 再次被阻断（仍为 1 次）。
    *state.tool_calls_to_emit.lock() = vec![("task_list", json!({}))];
    host.run_turn(mk_turn(CodexPermissionMode::ReadOnly))
        .await
        .unwrap();
    assert_eq!(state.thread_resumes.lock().len(), 2);
    assert_eq!(state.thread_resumes.lock()[1]["threadId"], tid);
    assert_eq!(task_calls.load(Ordering::SeqCst), 1);
    host.shutdown_all().await;
}

#[tokio::test]
async fn config_toctou_a_b_a_records_launched_fingerprint_and_rebuilds_on_revert() {
    let work = tempfile::tempdir().unwrap();
    let project_a = work.path().join("project_a");
    std::fs::create_dir(&project_a).unwrap();
    let user_cfg = work.path().join("user_codex_config.toml");
    let cfg_a = "personality = \"pragmatic\"\n";
    let cfg_b = "personality = \"friendly\"\n";
    std::fs::write(&user_cfg, cfg_a).unwrap();
    let fp_b = fingerprint_user_codex_config(&user_cfg);
    // 先取 B 的指纹，再恢复 A 作为首次前置读取内容。
    std::fs::write(&user_cfg, cfg_b).unwrap();
    let expected_fp_b = fingerprint_user_codex_config(&user_cfg);
    assert_ne!(fp_b, expected_fp_b);
    std::fs::write(&user_cfg, cfg_a).unwrap();

    let store = WorkStoreActor::spawn(work.path().join("coord.sqlite")).unwrap();
    let registry = ProjectRegistry::new("dev-1".into(), store.handle.clone());
    let gateway = MockGatewayBridge::new(18428, 1);
    let state = Arc::new(NativeMockState::default());
    let mut host = make_native_system_host(
        work.path(),
        gateway,
        native_mock_spawner(Arc::new(AtomicU64::new(1)), Arc::clone(&state)),
        true,
    );
    host.test_native.lock().1 = Some(user_cfg.clone());
    let flipped = Arc::new(AtomicBool::new(false));
    let flipped_c = Arc::clone(&flipped);
    let cfg_path_c = user_cfg.clone();
    // 确定性注入 A -> B 竞态：resolve_session_native_target 读完 A 后、策略读取前覆写为 B。
    host.test_launch_prep_hook = Some(Arc::new(move |_| {
        let flipped = Arc::clone(&flipped_c);
        let path = cfg_path_c.clone();
        Box::pin(async move {
            if !flipped.swap(true, Ordering::SeqCst) {
                std::fs::write(&path, cfg_b).unwrap();
            }
            Ok(())
        })
    }));

    let (proof_a, canon_a) =
        make_project_proof(&host, &registry, &store, "conv-toctou", &project_a).await;
    *state.cwd.lock() = canon_a;

    let mk_turn = || {
        let (_tx, rx) = watch::channel(false);
        let mut p = base_turn_params(
            "conv-toctou",
            "ignored",
            "p",
            "m1",
            1,
            ToolRegistry::new(),
            ConversationStore::new(),
            Arc::new(RecordingSink::default()),
            rx,
        );
        p.memory_thread = CodexMemoryThread::Verified(proof_a.clone());
        p.turn_identity = Some(trusted_desktop_identity("conv-toctou"));
        p.caller_window_label = Some("main".into());
        p.native_options.permission_mode = CodexPermissionMode::AskWorkspace;
        p
    };

    // Turn 1: 前置读 A，启动期读到 B -> 会话必须记录实际加载的 B。
    host.run_turn(mk_turn()).await.unwrap();
    let ep1 = host.pool.lock().domains[SYSTEM_CHAT_SLOT]
        .live_epoch
        .load(Ordering::Acquire);
    {
        let slot = Arc::clone(&host.pool.lock().domains[SYSTEM_CHAT_SLOT]);
        let guard = slot.op_lock.lock().await;
        assert_eq!(
            guard
                .as_ref()
                .unwrap()
                .native_state
                .target
                .user_config_fingerprint,
            expected_fp_b
        );
    }

    // 磁盘配置回退为 A -> Turn 2 必须检测到 B != A 并强制重建，绝不复用加载 B 的进程！
    std::fs::write(&user_cfg, cfg_a).unwrap();
    host.run_turn(mk_turn()).await.unwrap();
    let ep2 = host.pool.lock().domains[SYSTEM_CHAT_SLOT]
        .live_epoch
        .load(Ordering::Acquire);
    assert!(
        ep2 > ep1,
        "process loaded with config B must not be reused after revert to A"
    );
    host.shutdown_all().await;
}

#[tokio::test]
async fn warm_reuse_detects_memory_config_drift_and_fails_closed() {
    let work = tempfile::tempdir().unwrap();
    let project_a = work.path().join("project_a");
    std::fs::create_dir(&project_a).unwrap();
    let store = WorkStoreActor::spawn(work.path().join("coord.sqlite")).unwrap();
    let registry = ProjectRegistry::new("dev-1".into(), store.handle.clone());
    let gateway = MockGatewayBridge::new(18430, 1);
    let state = Arc::new(NativeMockState::default());
    let host = make_native_system_host(
        work.path(),
        gateway,
        native_mock_spawner(Arc::new(AtomicU64::new(1)), Arc::clone(&state)),
        true,
    );
    let (proof_a, canon_a) =
        make_project_proof(&host, &registry, &store, "conv-mem-drift", &project_a).await;
    *state.cwd.lock() = canon_a;

    let mk_turn = || {
        let (_tx, rx) = watch::channel(false);
        let mut p = base_turn_params(
            "conv-mem-drift",
            "ignored",
            "p",
            "m1",
            1,
            ToolRegistry::new(),
            ConversationStore::new(),
            Arc::new(RecordingSink::default()),
            rx,
        );
        p.memory_thread = CodexMemoryThread::Verified(proof_a.clone());
        p.turn_identity = Some(trusted_desktop_identity("conv-mem-drift"));
        p.caller_window_label = Some("main".into());
        p.native_options.permission_mode = CodexPermissionMode::AskWorkspace;
        p
    };

    // Turn 1: 正常建立热会话（epoch 1）。
    host.run_turn(mk_turn()).await.unwrap();
    assert_eq!(state.turn_starts.lock().len(), 1);

    // 仅漂移记忆开关与阶段模型（网关/审批/用户配置指纹均未变）：
    // 热复用必须拒绝继续在旧进程发 turn/start，重建后仍失配则返回 SystemConfigUnverified。
    state.drift_memory_config.store(true, Ordering::SeqCst);
    let err = host.run_turn(mk_turn()).await.unwrap_err();
    assert_eq!(err, RuntimeError::SystemConfigUnverified);
    assert_eq!(state.turn_starts.lock().len(), 1);
    assert_eq!(
        host.pool
            .lock()
            .domains
            .get(SYSTEM_CHAT_SLOT)
            .map(|s| s.live_epoch.load(Ordering::Acquire))
            .unwrap_or(0),
        0
    );
    host.shutdown_all().await;
}

/// 构造与桌面 `llm_commands::assemble_codex_instructions` 逐字一致的真实指令输入。
fn desktop_assembled_instructions(
    locale: crate::llm::locale::Locale,
    trusted_root: &str,
    tool_names: &[&str],
) -> (String, String) {
    let base = crate::llm::system_prompt::load_system_prompt(locale, trusted_root, tool_names);
    let mut lines = vec![
        "[Kaya Dynamic Tools Bridge]".to_string(),
        "All Kaya tools in this Codex session are registered with the `kaya_tool__` wire \
         prefix. Do not invoke built-in Codex shell or exec tools directly; call only the \
         registered Kaya dynamic tools below:"
            .to_string(),
    ];
    for name in tool_names {
        let wire = encode_wire_tool_name(name);
        lines.push(format!("- `{name}` -> `{wire}`"));
    }
    (base, lines.join("\n"))
}

#[tokio::test]
async fn native_writable_and_readonly_instructions_align_on_thread_start_and_resume() {
    let work = tempfile::tempdir().unwrap();
    let work_root = std::fs::canonicalize(work.path()).unwrap();
    let project_a = work_root.join("project_a");
    std::fs::create_dir(&project_a).unwrap();
    let store = WorkStoreActor::spawn(work_root.join("coord.sqlite")).unwrap();
    let registry = ProjectRegistry::new("dev-1".into(), store.handle.clone());
    let gateway = MockGatewayBridge::new(18431, 1);
    let state = Arc::new(NativeMockState::default());
    let host = make_native_system_host(
        &work_root,
        gateway,
        native_mock_spawner(Arc::new(AtomicU64::new(1)), Arc::clone(&state)),
        true,
    );
    let convs = ConversationStore::new().for_codex_chat(&["p", "m1"]);
    let conv_id = convs.create().await;
    let (proof_a, canon_a) =
        make_project_proof(&host, &registry, &store, &conv_id, &project_a).await;
    *state.cwd.lock() = canon_a;

    let all_names = [
        "probe_env",
        "list_dir",
        "run_shell",
        "terminal_read",
        "task_list",
        "agent_state",
        "agent_report",
    ];
    let mk_tools = || {
        let mut t = ToolRegistry::new();
        for n in all_names {
            t.register(Arc::new(CounterTool {
                name: n,
                calls: Arc::new(AtomicUsize::new(0)),
            }));
        }
        t
    };
    let (real_base, real_dev) = desktop_assembled_instructions(
        crate::llm::locale::Locale::ZhCn,
        &work_root.to_string_lossy(),
        &all_names,
    );
    assert!(real_dev.contains("Do not invoke built-in Codex shell or exec tools directly"));
    assert!(real_dev.contains("kaya_tool__run_shell"));

    let mk_turn = |mode: CodexPermissionMode| {
        let (_tx, rx) = watch::channel(false);
        let mut p = base_turn_params(
            &conv_id,
            "ignored",
            "p",
            "m1",
            1,
            mk_tools(),
            convs.clone(),
            Arc::new(RecordingSink::default()),
            rx,
        );
        p.base_instructions = real_base.clone();
        p.developer_instructions = real_dev.clone();
        p.memory_thread = CodexMemoryThread::Verified(proof_a.clone());
        p.turn_identity = Some(trusted_desktop_identity(&conv_id));
        p.caller_window_label = Some("main".into());
        p.native_options.permission_mode = mode;
        p
    };

    // 1. 原生可写 thread/start：省略 Kaya baseInstructions，developerInstructions 不禁止内建执行且不含 run_shell/git_remote。
    host.run_turn(mk_turn(CodexPermissionMode::AskWorkspace))
        .await
        .unwrap();
    let ts0 = state.thread_starts.lock()[0].clone();
    assert!(
        ts0.get("baseInstructions").is_none(),
        "native writable thread/start must omit Kaya baseInstructions: {ts0}"
    );
    let dev0 = ts0["developerInstructions"].as_str().unwrap_or("");
    assert!(dev0.contains("Built-in Codex tools are enabled"));
    assert!(!dev0.contains("Do not invoke built-in Codex shell"));
    assert!(!dev0.contains("kaya_tool__run_shell"));
    assert!(!dev0.contains("kaya_tool__git_remote"));
    assert!(dev0.contains("kaya_tool__list_dir"));
    assert!(dev0.contains("kaya_tool__task_list"));

    // 2. 降权至 ReadOnly 触发重建 + thread/resume：developerInstructions 切回严格只读且仅列只读宿主工具。
    host.run_turn(mk_turn(CodexPermissionMode::ReadOnly))
        .await
        .unwrap();
    let tr0 = state.thread_resumes.lock()[0].clone();
    assert!(tr0.get("baseInstructions").is_none());
    let rdev0 = tr0["developerInstructions"].as_str().unwrap_or("");
    assert!(rdev0.contains("strictly read-only"));
    assert!(rdev0.contains("Do not invoke built-in Codex shell"));
    assert!(rdev0.contains("kaya_tool__list_dir"));
    assert!(rdev0.contains("kaya_tool__probe_env"));
    assert!(!rdev0.contains("kaya_tool__task_list"));
    assert!(!rdev0.contains("kaya_tool__run_shell"));

    // 3. 再次升回 AskWorkspace 触发重建 + thread/resume：恢复原生可写指令且不再禁止内建执行或引导 run_shell。
    host.run_turn(mk_turn(CodexPermissionMode::AskWorkspace))
        .await
        .unwrap();
    let tr1 = state.thread_resumes.lock()[1].clone();
    assert!(tr1.get("baseInstructions").is_none());
    let rdev1 = tr1["developerInstructions"].as_str().unwrap_or("");
    assert!(rdev1.contains("Built-in Codex tools are enabled"));
    assert!(!rdev1.contains("strictly read-only"));
    assert!(!rdev1.contains("Do not invoke built-in Codex shell"));
    assert!(!rdev1.contains("kaya_tool__run_shell"));
    assert!(rdev1.contains("kaya_tool__task_list"));
    host.shutdown_all().await;

    // 4. 非原生路径（native_enabled = false）：完整保留既有 Kaya baseInstructions 与 developerInstructions 约束。
    let project_legacy = work_root.join("project_legacy");
    std::fs::create_dir(&project_legacy).unwrap();
    let state_legacy = Arc::new(NativeMockState::default());
    let host_legacy = make_native_system_host(
        &work_root,
        MockGatewayBridge::new(18432, 1),
        native_mock_spawner(Arc::new(AtomicU64::new(10)), Arc::clone(&state_legacy)),
        false,
    );
    let convs_l = ConversationStore::new().for_codex_chat(&["p", "m1"]);
    let conv_l = convs_l.create().await;
    let (proof_l, canon_l) =
        make_project_proof(&host_legacy, &registry, &store, &conv_l, &project_legacy).await;
    *state_legacy.cwd.lock() = canon_l.clone();
    let (_tx, rx) = watch::channel(false);
    let mut p_legacy = base_turn_params(
        &conv_l,
        "ignored",
        "p",
        "m1",
        1,
        mk_tools(),
        convs_l.clone(),
        Arc::new(RecordingSink::default()),
        rx,
    );
    p_legacy.base_instructions = real_base;
    p_legacy.developer_instructions = real_dev;
    p_legacy.memory_thread = CodexMemoryThread::Verified(proof_l);
    p_legacy.turn_identity = Some(trusted_desktop_identity(&conv_l));
    p_legacy.caller_window_label = Some("main".into());
    host_legacy.run_turn(p_legacy).await.unwrap();
    let ts_l = state_legacy.thread_starts.lock()[0].clone();
    assert!(
        ts_l["baseInstructions"]
            .as_str()
            .unwrap_or("")
            .contains(&work_root.to_string_lossy().to_string()),
        "non-native path must preserve Kaya baseInstructions"
    );
    let dev_l = ts_l["developerInstructions"].as_str().unwrap_or("");
    assert!(dev_l.contains("Do not invoke built-in Codex shell or exec tools directly"));
    assert!(dev_l.contains("kaya_tool__run_shell"));
    host_legacy.shutdown_all().await;

    // 4b. 非原生路径重启后经 thread/resume 恢复，同样完整保留既有 Kaya baseInstructions 与 developerInstructions。
    let state_legacy2 = Arc::new(NativeMockState::default());
    let host_legacy2 = make_native_system_host(
        &work_root,
        MockGatewayBridge::new(18432, 1),
        native_mock_spawner(Arc::new(AtomicU64::new(20)), Arc::clone(&state_legacy2)),
        false,
    );
    let scope_l = normalize_scope(&MemoryScope::Project(canon_l.clone()));
    let sk_l = crate::memory::scope::scope_key(&scope_l);
    host_legacy2.bind_conversation_memory_scope(&conv_l, &sk_l);
    host_legacy2
        .observe_memory_authority_epoch(GLOBAL_SCOPE_KEY, Some(0))
        .await;
    host_legacy2
        .observe_memory_authority_epoch(&sk_l, Some(0))
        .await;
    let epochs_l2 = vec![(GLOBAL_SCOPE_KEY.to_owned(), Some(0)), (sk_l, Some(0))];
    let permit_l2 =
        ProjectHandoffPermit::capture(&registry, project_legacy.to_str().unwrap(), &scope_l)
            .unwrap();
    let proof_l2 = host_legacy2
        .memory_thread_proof(&conv_l, &epochs_l2)
        .unwrap()
        .bind_system_project(permit_l2)
        .unwrap();
    *state_legacy2.cwd.lock() = canon_l;
    let (_tx2, rx2) = watch::channel(false);
    let (real_base2, real_dev2) = desktop_assembled_instructions(
        crate::llm::locale::Locale::ZhCn,
        &work_root.to_string_lossy(),
        &all_names,
    );
    let mut p_legacy2 = base_turn_params(
        &conv_l,
        "resume legacy",
        "p",
        "m1",
        1,
        mk_tools(),
        convs_l,
        Arc::new(RecordingSink::default()),
        rx2,
    );
    p_legacy2.base_instructions = real_base2;
    p_legacy2.developer_instructions = real_dev2;
    p_legacy2.memory_thread = CodexMemoryThread::Verified(proof_l2);
    p_legacy2.turn_identity = Some(trusted_desktop_identity(&conv_l));
    p_legacy2.caller_window_label = Some("main".into());
    host_legacy2.run_turn(p_legacy2).await.unwrap();
    let tr_l = state_legacy2.thread_resumes.lock()[0].clone();
    assert!(tr_l["baseInstructions"]
        .as_str()
        .unwrap_or("")
        .contains(&work_root.to_string_lossy().to_string()));
    let rdev_l = tr_l["developerInstructions"].as_str().unwrap_or("");
    assert!(rdev_l.contains("Do not invoke built-in Codex shell or exec tools directly"));
    assert!(rdev_l.contains("kaya_tool__run_shell"));
    host_legacy2.shutdown_all().await;
}

#[tokio::test]
async fn manual_compact_verifies_native_config_and_fingerprint_and_rejects_drift() {
    let work = tempfile::tempdir().unwrap();
    let project_a = work.path().join("project_a");
    std::fs::create_dir(&project_a).unwrap();
    let user_cfg = work.path().join("user_codex_config.toml");
    std::fs::write(&user_cfg, "personality = \"pragmatic\"\n").unwrap();

    let store = WorkStoreActor::spawn(work.path().join("coord.sqlite")).unwrap();
    let registry = ProjectRegistry::new("dev-1".into(), store.handle.clone());
    let gateway = MockGatewayBridge::new(18437, 1);
    let state = Arc::new(NativeMockState::default());
    let host = make_native_system_host(
        work.path(),
        gateway.clone(),
        native_mock_spawner(Arc::new(AtomicU64::new(1)), Arc::clone(&state)),
        true,
    );
    host.test_native.lock().1 = Some(user_cfg.clone());
    let convs = ConversationStore::new().for_codex_chat(&["p", "m1"]);
    let conv_id = convs.create().await;
    let (proof_a, canon_a) =
        make_project_proof(&host, &registry, &store, &conv_id, &project_a).await;
    *state.cwd.lock() = canon_a;

    let run_init_turn = || {
        let proof = proof_a.clone();
        let convs = convs.clone();
        let conv_id = conv_id.clone();
        let host = &host;
        async move {
            let (_tx, rx) = watch::channel(false);
            let mut p = base_turn_params(
                &conv_id,
                "ignored",
                "p",
                "m1",
                1,
                ToolRegistry::new(),
                convs,
                Arc::new(RecordingSink::default()),
                rx,
            );
            p.memory_thread = CodexMemoryThread::Verified(proof);
            p.turn_identity = Some(trusted_desktop_identity(&conv_id));
            p.caller_window_label = Some("main".into());
            p.native_options.permission_mode = CodexPermissionMode::AskWorkspace;
            host.run_turn(p).await.unwrap();
        }
    };

    // 1. 用户 ~/.codex/config.toml 指纹漂移后直接压缩：必须撤权回收且 0 次 thread/compact/start。
    run_init_turn().await;
    assert_eq!(gateway.active_grant_count(), 1);
    std::fs::write(&user_cfg, "personality = \"friendly\"\n").unwrap();
    let (_tx, rx) = watch::channel(false);
    let err = host
        .compact_conversation(&conv_id, ("p", "m1"), rx)
        .await
        .unwrap_err();
    assert_eq!(err, RuntimeError::SystemConfigUnverified);
    assert_eq!(state.compact_starts.lock().len(), 0);
    assert_eq!(gateway.active_grant_count(), 0);
    assert!(!host.has_conversation(&conv_id).await);

    // 2. 生效审批配置漂移后直接压缩：必须撤权回收且 0 次 thread/compact/start。
    run_init_turn().await;
    assert_eq!(gateway.active_grant_count(), 1);
    state.drift_config.store(true, Ordering::SeqCst);
    let (_tx, rx) = watch::channel(false);
    let err = host
        .compact_conversation(&conv_id, ("p", "m1"), rx)
        .await
        .unwrap_err();
    assert_eq!(err, RuntimeError::SystemConfigUnverified);
    assert_eq!(state.compact_starts.lock().len(), 0);
    assert_eq!(gateway.active_grant_count(), 0);
    assert!(!host.has_conversation(&conv_id).await);
    state.drift_config.store(false, Ordering::SeqCst);

    // 3. 生效记忆配置漂移后直接压缩：必须撤权回收且 0 次 thread/compact/start。
    run_init_turn().await;
    assert_eq!(gateway.active_grant_count(), 1);
    state.drift_memory_config.store(true, Ordering::SeqCst);
    let (_tx, rx) = watch::channel(false);
    let err = host
        .compact_conversation(&conv_id, ("p", "m1"), rx)
        .await
        .unwrap_err();
    assert_eq!(err, RuntimeError::SystemConfigUnverified);
    assert_eq!(state.compact_starts.lock().len(), 0);
    assert_eq!(gateway.active_grant_count(), 0);
    assert!(!host.has_conversation(&conv_id).await);
    state.drift_memory_config.store(false, Ordering::SeqCst);

    // 4. 配置未漂移时直接压缩：发送 config/read(cwd) 核验通过后成功执行 1 次 thread/compact/start。
    run_init_turn().await;
    let reads_before = state.config_reads.lock().len();
    let (_tx, rx) = watch::channel(false);
    host.compact_conversation(&conv_id, ("p", "m1"), rx)
        .await
        .unwrap();
    assert!(state.config_reads.lock().len() > reads_before);
    assert_eq!(state.compact_starts.lock().len(), 1);
    host.shutdown_all().await;
}

#[tokio::test]
async fn test_spawner_explicit_native_protocol_is_preserved_across_spawn_and_compact() {
    let gateway = MockGatewayBridge::new(18438, 1);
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
                            &json!({"id": id.unwrap(), "result": {"thread": thread_object("thr_preserve", false)}}),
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
                            &json!({"method": "turn/completed", "params": {"threadId": "thr_preserve", "turn": {"id": "turn_1", "items": [], "status": "completed"}}}),
                        )
                        .await;
                    }
                    "thread/compact/start" => {
                        let tid = frame["params"]["threadId"].as_str().unwrap().to_string();
                        peer_write_frame(&mut peer, &json!({"id": id.unwrap(), "result": {}}))
                            .await;
                        peer_write_frame(
                            &mut peer,
                            &json!({"method": "turn/started", "params": {"threadId": tid, "turn": {"id": "turn_cmp", "items": [], "status": "inProgress"}}}),
                        )
                        .await;
                        // 仅当传输层保持 native_protocol=true 时才允许解析原生 outputDelta；
                        // 若 spawn_and_handshake 误将其覆写为 false，传输层会直接报 ProtocolError。
                        peer_write_frame(
                            &mut peer,
                            &json!({"method": "item/commandExecution/outputDelta", "params": {
                                "threadId": tid, "turnId": "turn_cmp", "itemId": "cmd_1", "delta": "ok"
                            }}),
                        )
                        .await;
                        peer_write_frame(
                            &mut peer,
                            &json!({"method": "item/completed", "params": {
                                "threadId": tid, "turnId": "turn_cmp", "completedAtMs": 2,
                                "item": {"id": "cmp_1", "type": "contextCompaction"}
                            }}),
                        )
                        .await;
                        peer_write_frame(
                            &mut peer,
                            &json!({"method": "turn/completed", "params": {"threadId": tid, "turn": {"id": "turn_cmp", "items": [], "status": "completed"}}}),
                        )
                        .await;
                    }
                    _ => {}
                }
            }
        });
        Ok(TestSpawnedSidecar {
            anchor: ProcessIdentity {
                pid: 9891,
                started_at: 891,
            },
            epoch: 1,
            cwd: "/tmp/codex-test-domain".into(),
            client,
            events,
            on_stop: None,
        })
    });
    let host =
        CodexRuntimeHost::new_with_spawner(PathBuf::from("/tmp/codex-domains"), gateway, spawner);
    let (_tx, rx) = watch::channel(false);
    host.run_turn(base_turn_params(
        "c_preserve",
        "dom-preserve",
        "p",
        "m1",
        1,
        ToolRegistry::new(),
        ConversationStore::new(),
        Arc::new(RecordingSink::new()),
        rx.clone(),
    ))
    .await
    .unwrap();
    host.compact_conversation("c_preserve", ("p", "m1"), rx)
        .await
        .expect("native_protocol=true set by test spawner must stay enabled");
    host.shutdown_all().await;
}

#[tokio::test]
async fn supervisor_turn_preserves_snapshot_tool_when_native_enabled_and_blocks_write_tools() {
    struct AlwaysPermit;
    impl SupervisorPermit for AlwaysPermit {
        fn is_current(&self) -> bool {
            true
        }
        fn with_current(&self, send: &mut dyn FnMut()) -> bool {
            send();
            true
        }
    }

    let work = tempfile::tempdir().unwrap();
    let gateway = MockGatewayBridge::new(18427, 1);
    let state = Arc::new(NativeMockState::default());
    *state.cwd.lock() = work.path().to_string_lossy().into_owned();
    let host = make_native_system_host(
        work.path(),
        gateway,
        native_mock_spawner(Arc::new(AtomicU64::new(1)), Arc::clone(&state)),
        true,
    );

    let snap_calls = Arc::new(AtomicUsize::new(0));
    let snap_c = Arc::clone(&snap_calls);
    *state.tool_calls_to_emit.lock() = vec![
        (crate::gateway::supervisor_wire::SNAPSHOT_TOOL, json!({})),
        ("task_list", json!({})),
    ];
    let (_tx, rx) = watch::channel(false);
    let mut route = EntryRoute::default();
    route.provider_id = "p".into();
    route.model = "m1".into();
    route.alias = "m1".into();
    route.protocol = Some(Protocol::OpenAiResponses);
    let out = host
        .run_supervisor_turn(SupervisorCodexTurn {
            relation_id: uuid::Uuid::new_v4(),
            owner_epoch: 1,
            task_revision: 1,
            route: SupervisorCodexRoute {
                route,
                revision: 1,
                context_upper: 4096,
            },
            locale: Locale::En,
            context: "observe".into(),
            snapshot: Arc::new(move || {
                snap_c.fetch_add(1, Ordering::SeqCst);
                Some("observed snapshot".into())
            }),
            budget: crate::gateway::supervisor_budget::SupervisorBudget::new(
                crate::gateway::supervisor_budget::SupervisorBudgetLimits {
                    max_tokens: 10_000,
                    max_nanousd: 10_000_000,
                    max_input_per_attempt: 4_096,
                    max_output_per_attempt: 2_048,
                    input_nanousd_per_token: 1,
                    output_nanousd_per_token: 1,
                },
            )
            .unwrap(),
            permit: Arc::new(AlwaysPermit),
            expires_ms: u64::MAX,
            abort_rx: rx,
        })
        .await
        .unwrap();
    assert_eq!(out, "ok");
    let ts = state.thread_starts.lock()[0].clone();
    let dyn_names: Vec<&str> = ts["dynamicTools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v["name"].as_str())
        .collect();
    assert_eq!(
        dyn_names,
        vec![encode_wire_tool_name(
            crate::gateway::supervisor_wire::SNAPSHOT_TOOL
        )]
    );
    assert_eq!(snap_calls.load(Ordering::SeqCst), 1);
    let replies = state.interaction_replies.lock().clone();
    assert_eq!(
        replies.iter().find(|r| r["id"] == json!(7000)).unwrap()["result"]["success"],
        json!(true)
    );
    assert!(replies
        .iter()
        .find(|r| r["id"] == json!(7001))
        .unwrap()
        .get("error")
        .is_some());
    let (_tx_chk, rx_chk) = watch::channel(false);
    let chk = base_turn_params(
        "c-chk",
        "d",
        "p",
        "m",
        1,
        ToolRegistry::new(),
        ConversationStore::new(),
        Arc::new(RecordingSink::default()),
        rx_chk,
    );
    assert!(!read_only_tool_allowed(
        "task_list",
        DomainLane::Supervisor,
        &chk,
        None,
    ));
    assert!(!read_only_tool_allowed(
        "run_shell",
        DomainLane::Supervisor,
        &chk,
        None,
    ));
    assert!(!read_only_tool_allowed(
        crate::gateway::supervisor_wire::SNAPSHOT_TOOL,
        DomainLane::Main,
        &chk,
        None,
    ));
    host.shutdown_all().await;
}

#[tokio::test]
async fn non_native_readonly_thread_upgrade_to_ask_workspace_restores_full_dynamic_tools() {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    struct SpyRemoteApproval {
        calls: Arc<AtomicUsize>,
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[async_trait]
    impl crate::chat_runtime::codex_remote::RemoteApproval for SpyRemoteApproval {
        async fn confirm(
            &self,
            _request: &crate::chat_runtime::codex_remote::RemoteRequest,
        ) -> bool {
            self.calls.fetch_add(1, Ordering::SeqCst);
            false
        }
        fn current(&self, _identity: &TurnIdentity) -> bool {
            true
        }
    }

    let work = tempfile::tempdir().unwrap();
    let work_root = std::fs::canonicalize(work.path()).unwrap();
    let project_a = work_root.join("project_a");
    std::fs::create_dir(&project_a).unwrap();
    let store = WorkStoreActor::spawn(work_root.join("coord.sqlite")).unwrap();
    let registry = ProjectRegistry::new("dev-1".into(), store.handle.clone());
    let gateway = MockGatewayBridge::new(18429, 1);
    let state = Arc::new(NativeMockState::default());
    let host = make_native_system_host(
        &work_root,
        gateway,
        native_mock_spawner(Arc::new(AtomicU64::new(1)), Arc::clone(&state)),
        false,
    );
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    let remote_approval_calls = Arc::new(AtomicUsize::new(0));
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    host.set_remote_approval(Arc::new(SpyRemoteApproval {
        calls: Arc::clone(&remote_approval_calls),
    }));
    assert!(!host.native_capabilities_enabled());
    let convs = ConversationStore::new().for_codex_chat(&["p", "m1"]);
    let conv_id = convs.create().await;
    let (proof_a, canon_a) =
        make_project_proof(&host, &registry, &store, &conv_id, &project_a).await;
    *state.cwd.lock() = canon_a;

    let task_calls = Arc::new(AtomicUsize::new(0));
    let mk_tools = || {
        let mut t = ToolRegistry::new();
        t.register(Arc::new(CounterTool {
            name: "run_shell",
            calls: Arc::new(AtomicUsize::new(0)),
        }));
        t.register(Arc::new(CounterTool {
            name: "task_list",
            calls: Arc::clone(&task_calls),
        }));
        t.register(Arc::new(CounterTool {
            name: "list_dir",
            calls: Arc::new(AtomicUsize::new(0)),
        }));
        t
    };
    let mk_turn = |mode: CodexPermissionMode| {
        let (_tx, rx) = watch::channel(false);
        let mut p = base_turn_params(
            &conv_id,
            "ignored",
            "p",
            "m1",
            1,
            mk_tools(),
            convs.clone(),
            Arc::new(RecordingSink::default()),
            rx,
        );
        p.memory_thread = CodexMemoryThread::Verified(proof_a.clone());
        p.turn_identity = Some(trusted_desktop_identity(&conv_id));
        p.caller_window_label = Some("main".into());
        p.native_options.permission_mode = mode;
        p
    };

    let clone_args = json!({
        "action": "clone",
        "url": "https://github.com/org/repo.git",
        "branch": "main",
        "destination": "sub",
    });
    *state.tool_calls_to_emit.lock() =
        vec![("task_list", json!({})), ("git_remote", clone_args.clone())];
    host.run_turn(mk_turn(CodexPermissionMode::ReadOnly))
        .await
        .unwrap();
    let ts0 = state.thread_starts.lock()[0].clone();
    let dyn_names: Vec<&str> = ts0["dynamicTools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v["name"].as_str())
        .collect();
    assert!(dyn_names.contains(&encode_wire_tool_name("task_list").as_str()));
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    assert!(dyn_names.contains(&encode_wire_tool_name("git_remote").as_str()));
    assert_eq!(task_calls.load(Ordering::SeqCst), 0);
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    assert_eq!(remote_approval_calls.load(Ordering::SeqCst), 0);

    *state.tool_calls_to_emit.lock() = vec![("task_list", json!({})), ("git_remote", clone_args)];
    host.run_turn(mk_turn(CodexPermissionMode::AskWorkspace))
        .await
        .unwrap();
    assert_eq!(state.thread_starts.lock().len(), 1);
    assert_eq!(task_calls.load(Ordering::SeqCst), 1);
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    assert_eq!(remote_approval_calls.load(Ordering::SeqCst), 1);
    host.shutdown_all().await;
}

#[tokio::test]
async fn pre_leased_supervisor_context_and_mixed_report_stripping_end_to_end() {
    struct StaticPermit;
    impl crate::gateway::supervisor_budget::SupervisorPermit for StaticPermit {
        fn is_current(&self) -> bool {
            true
        }
        fn with_current(&self, send: &mut dyn FnMut()) -> bool {
            send();
            true
        }
        fn is_inflight_authorized(&self) -> bool {
            true
        }
    }

    let work = tempfile::tempdir().unwrap();
    let work_root = std::fs::canonicalize(work.path()).unwrap();
    let project_a = work_root.join("project_a");
    std::fs::create_dir(&project_a).unwrap();
    let store = WorkStoreActor::spawn(work_root.join("coord.sqlite")).unwrap();
    let registry = ProjectRegistry::new("dev-1".into(), store.handle.clone());
    let gateway = MockGatewayBridge::new(18433, 1);
    let state = Arc::new(NativeMockState::default());
    let host = make_native_system_host(
        &work_root,
        gateway,
        native_mock_spawner(Arc::new(AtomicU64::new(1)), Arc::clone(&state)),
        true,
    );
    let convs = ConversationStore::new().for_codex_chat(&["p", "m1"]);
    let conv_id = convs.create().await;
    let (proof_a, canon_a) =
        make_project_proof(&host, &registry, &store, &conv_id, &project_a).await;
    *state.cwd.lock() = canon_a;

    let pending_queue: Arc<parking_lot::Mutex<Option<String>>> =
        Arc::new(parking_lot::Mutex::new(None));
    let acknowledged = Arc::new(AtomicUsize::new(0));
    let lease_once = |can_lease: bool| {
        if !can_lease {
            return None;
        }
        let text = pending_queue.lock().take()?;
        let ack = Arc::clone(&acknowledged);
        Some(ScopedSupervisorContext {
            latest_text: Box::new(move || Some(text.clone())),
            submitted: Box::new(move || {
                ack.fetch_add(1, Ordering::SeqCst);
            }),
            permit: Arc::new(StaticPermit),
        })
    };

    let mk_turn = |text: &str, resume_fp: Option<String>| {
        let (_tx, rx) = watch::channel(false);
        let mut p = base_turn_params(
            &conv_id,
            "ignored",
            "p",
            "m1",
            1,
            ToolRegistry::new(),
            convs.clone(),
            Arc::new(RecordingSink::default()),
            rx,
        );
        p.user_text = text.to_owned();
        p.memory_thread = CodexMemoryThread::Verified(proof_a.clone());
        p.turn_identity = Some(trusted_desktop_identity(&conv_id));
        p.caller_window_label = Some("main".into());
        p.resume_fingerprint = resume_fp;
        p.native_options.permission_mode = CodexPermissionMode::AskWorkspace;
        p
    };

    assert!(!host.has_live_temporary_binding(&conv_id));
    let pre_a = lease_once(true);
    assert!(pre_a.is_none());
    *pending_queue.lock() = Some("late-arriving supervisor report".into());
    host.run_turn_with_supervisor_context(
        mk_turn("ordinary turn with remote situation", None),
        move || pre_a,
    )
    .await
    .unwrap();
    assert_eq!(acknowledged.load(Ordering::SeqCst), 0);
    assert!(pending_queue.lock().is_some());
    assert_eq!(state.thread_starts.lock()[0]["ephemeral"], json!(false));

    let (_, link) = convs.codex_thread(&conv_id).await;
    let rf = link.unwrap().resume_fingerprint(&conv_id).unwrap();
    let pre_b = lease_once(false);
    host.run_turn_with_supervisor_context(mk_turn("resume", Some(rf)), move || pre_b)
        .await
        .unwrap();
    assert_eq!(acknowledged.load(Ordering::SeqCst), 0);

    let pre_c = lease_once(true);
    host.run_turn_with_supervisor_context(mk_turn("consume", None), move || pre_c)
        .await
        .unwrap();
    assert_eq!(acknowledged.load(Ordering::SeqCst), 1);
    assert!(pending_queue.lock().is_none());
    assert_eq!(state.thread_starts.lock()[1]["ephemeral"], json!(true));

    let mut img = mk_turn("with image", None);
    img.images = vec![ImageAttachment {
        mime: "image/png".into(),
        data_base64: "AAAA".into(),
    }];
    host.run_turn(img).await.unwrap();
    assert!(host.has_live_temporary_binding(&conv_id));

    let mixed_report_payload = format!(
        "[host] Report\n{}",
        json!([
            {"tab_id": "pane-local-1", "agent_id": "claude-code", "cwd": "/workspace/local-app", "excerpt": "local build green"},
            {"tab_id": "pane-remote-9", "device_id": "01ARZ3NDEKTSV4RRFFQ69G5FAB", "device_name": "RemoteMac", "cwd": "/workspace/remote-secret", "excerpt": "remote secret output"}
        ])
    );
    let quoted_situation = "[host] Live agent roster:\n- claude (tab t1) — busy [app · ~/app]: \"done\" native={\"activity\":\"running\",\"pending_count\":0} (0m ago)\n\n";
    let mut rep = mk_turn(&mixed_report_payload, None);
    rep.host_turn = true;
    rep.read_only_report = true;
    rep.situation_prefix = Some(quoted_situation.to_owned());
    host.run_turn(rep).await.unwrap();
    let rep_wire = state.turn_starts.lock().last().unwrap()["input"][0]["text"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(rep_wire.starts_with(quoted_situation));
    assert!(rep_wire.contains("pane-local-1"));
    assert!(!rep_wire.contains("RemoteMac"));
    assert!(!rep_wire.contains("/workspace/remote-secret"));

    let local_only = "[host] Report\n[\n  {\"tab_id\":\"pane-z\",\"agent_id\":\"claude\",\"cwd\":\"/w\",\"excerpt\":\"ok\"}\n]\n";
    let mut loc = mk_turn(local_only, None);
    loc.host_turn = true;
    loc.read_only_report = true;
    loc.situation_prefix = Some(quoted_situation.to_owned());
    host.run_turn(loc).await.unwrap();
    assert_eq!(
        state.turn_starts.lock().last().unwrap()["input"][0]["text"]
            .as_str()
            .unwrap(),
        format!("{quoted_situation}{local_only}")
    );

    for broken_report in [
        "[host] Report\n[{\"tab_id\":\"pane-r\",\"device_id\":\"dev-bad\",\"device_name\":\"RemoteMac\"",
        "[host] Report: {\"device_id\":\"dev-1\",\"cwd\":\"/remote-secret\",\"items\":\n[]",
        "[host] Report\nRemoteMac /remote-secret secret excerpt\n[{\"tab_id\":\"local\"}]",
    ] {
        let mut br = mk_turn(broken_report, None);
        br.host_turn = true;
        br.read_only_report = true;
        host.run_turn(br).await.unwrap();
        assert_eq!(
            state.turn_starts.lock().last().unwrap()["input"][0]["text"]
                .as_str()
                .unwrap(),
            "[read-only report payload redacted]"
        );
    }
    host.shutdown_all().await;
}

#[tokio::test]
async fn native_enabled_host_dispatch_config_analyze_and_scoped_local_task_queue_work() {
    use crate::llm::tools::task_queue::{QueueItem, QueueItemState, TaskQueueTool};

    let work = tempfile::tempdir().unwrap();
    let gateway = MockGatewayBridge::new(18436, 1);
    let state = Arc::new(NativeMockState::default());
    let host = make_native_system_host(
        work.path(),
        gateway,
        native_mock_spawner(Arc::new(AtomicU64::new(1)), Arc::clone(&state)),
        true,
    );
    let term_writes = Arc::new(AtomicUsize::new(0));
    let cfg_analyzes = Arc::new(AtomicUsize::new(0));
    let task_creates = Arc::new(AtomicUsize::new(0));

    let sample_queue = || {
        vec![
            QueueItem {
                id: "q-local-1".into(),
                seq: 1,
                title: "local fix".into(),
                brief: "fix test".into(),
                state: QueueItemState::Running,
                target_agent_id: "claude-code".into(),
                target_pane_id: Some("pane-local-1".into()),
                target_device_id: None,
                precondition: None,
                fail_reason: None,
                reflection: None,
                fail_cause: None,
            },
            QueueItem {
                id: "q-remote-2".into(),
                seq: 2,
                title: "remote task".into(),
                brief: "remote build".into(),
                state: QueueItemState::Running,
                target_agent_id: "claude-code".into(),
                target_pane_id: Some("remote:peer-2:tab-9".into()),
                target_device_id: Some("peer-2".into()),
                precondition: None,
                fail_reason: None,
                reflection: None,
                fail_cause: None,
            },
            QueueItem {
                id: "q-other-3".into(),
                seq: 3,
                title: "unrelated local".into(),
                brief: "other".into(),
                state: QueueItemState::Pending,
                target_agent_id: "claude-code".into(),
                target_pane_id: Some("pane-local-3".into()),
                target_device_id: None,
                precondition: None,
                fail_reason: None,
                reflection: None,
                fail_cause: None,
            },
        ]
    };

    let mk_tools = |conv: &str, sink: Arc<RecordingSink>, queue_item_ids: Vec<String>| {
        let mut t = ToolRegistry::new();
        t.register(Arc::new(CounterTool {
            name: "terminal_write",
            calls: Arc::clone(&term_writes),
        }));
        t.register(Arc::new(CounterTool {
            name: "agent_config_analyze",
            calls: Arc::clone(&cfg_analyzes),
        }));
        t.register(Arc::new(CounterTool {
            name: "task_list",
            calls: Arc::clone(&task_creates),
        }));
        t.register(Arc::new(CounterTool {
            name: "run_shell",
            calls: Arc::clone(&task_creates),
        }));
        t.register(Arc::new(TaskQueueTool {
            queue: sample_queue(),
            queue_item_ids,
            sink,
            conversation_id: conv.to_owned(),
            coordination: None,
            source_trigger_id: None,
            local_tabs: None,
            state_registry: None,
            remote_bridge: None,
            strict_scrub: true,
        }));
        t
    };

    let mk_turn = |conv: &str,
                   proof: MemoryThreadProof,
                   sink: Arc<RecordingSink>,
                   queue_item_ids: Vec<String>,
                   host_turn: bool,
                   read_only_report: bool,
                   inline_opt: Option<&str>,
                   mode: CodexPermissionMode| {
        let (_tx, rx) = watch::channel(false);
        let mut p = base_turn_params(
            conv,
            "ignored",
            "p",
            "m1",
            1,
            mk_tools(conv, Arc::clone(&sink), queue_item_ids),
            ConversationStore::new(),
            sink,
            rx,
        );
        p.memory_thread = CodexMemoryThread::Verified(proof);
        p.host_turn = host_turn;
        p.read_only_report = read_only_report;
        let mut ident = trusted_desktop_identity(conv);
        ident.inline_optimize_attempt_id = inline_opt.map(str::to_owned);
        p.turn_identity = Some(ident);
        p.caller_window_label = Some("main".into());
        p.native_options.permission_mode = mode;
        p
    };

    // 1. 本机 perceive/reflect host_turn（含有效本机 queue_item_ids）：
    //    允许 task_queue(report/reflect) 作用于授权本机条目（短引用 task_ref_1 与真实 ID 均通过），
    //    同时拒绝远端条目 task_ref_2、非本回合条目 q-other-3、以及 list/create/dispatch 动作！
    let sink_q = Arc::new(RecordingSink::default());
    *state.tool_calls_to_emit.lock() = vec![
        (
            "task_queue",
            json!({
                "action": "report",
                "item_id": "task_ref_1",
                "verdict": "completed",
                "verdict_summary": "local build green"
            }),
        ),
        (
            "task_queue",
            json!({
                "action": "reflect",
                "item_id": "q-local-1",
                "cause": "agent_blocked",
                "suggestion": "retry with clean env"
            }),
        ),
        (
            "task_queue",
            json!({
                "action": "report",
                "item_id": "task_ref_2",
                "verdict": "completed",
                "verdict_summary": "remote"
            }),
        ),
        (
            "task_queue",
            json!({
                "action": "report",
                "item_id": "q-other-3",
                "verdict": "completed",
                "verdict_summary": "foreign"
            }),
        ),
        ("task_queue", json!({"action": "list"})),
        (
            "task_queue",
            json!({"action": "create", "title": "x", "brief": "y", "target_agent_id": "claude-code"}),
        ),
        (
            "task_queue",
            json!({"action": "dispatch", "item_id": "task_ref_1"}),
        ),
        (
            "terminal_write",
            json!({"tab_id": "pane-local-1", "text": "fix test\n"}),
        ),
        (
            "terminal_write",
            json!({"tab_id": "pane-r", "device_id": "peer-2", "text": "x"}),
        ),
        ("task_list", json!({"action": "create"})),
    ];
    let p1 = make_unbound_proof(&host, "conv-b1-perceive").await;
    host.run_turn(mk_turn(
        "conv-b1-perceive",
        p1,
        Arc::clone(&sink_q),
        vec!["q-local-1".into(), "q-remote-2".into()],
        true,
        false,
        None,
        CodexPermissionMode::AskWorkspace,
    ))
    .await
    .unwrap();
    let ts1 = state.thread_starts.lock().last().unwrap().clone();
    let dyn1: Vec<&str> = ts1["dynamicTools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v["name"].as_str())
        .collect();
    assert!(dyn1.contains(&encode_wire_tool_name("task_queue").as_str()));
    assert!(dyn1.contains(&encode_wire_tool_name("terminal_write").as_str()));
    assert!(!dyn1.contains(&encode_wire_tool_name("task_list").as_str()));
    let mutations: Vec<(String, Option<String>)> = sink_q
        .snapshot()
        .into_iter()
        .filter_map(|e| match e {
            LlmEvent::QueueMutationRequested {
                action, item_id, ..
            } => Some((action, item_id)),
            _ => None,
        })
        .collect();
    assert_eq!(
        mutations,
        vec![
            ("report".into(), Some("q-local-1".into())),
            ("reflect".into(), Some("q-local-1".into())),
        ],
        "only authorized local report/reflect may emit QueueMutationRequested"
    );
    assert_eq!(term_writes.load(Ordering::SeqCst), 1);
    assert_eq!(task_creates.load(Ordering::SeqCst), 0);

    // 2. 纯远端队列项或空 queue_item_ids 的 host_turn、read_only_report、显式 ReadOnly、普通未绑定回合：
    //    task_queue 一律不得暴露（在临时/只读槽）且任何 report/reflect 调用均产生 0 条 QueueMutationRequested。
    for (tag, ids, host_turn, ro_rep, mode) in [
        (
            "remote-only",
            vec!["q-remote-2".into()],
            true,
            false,
            CodexPermissionMode::AskWorkspace,
        ),
        (
            "empty-ids",
            vec![],
            true,
            false,
            CodexPermissionMode::AskWorkspace,
        ),
        (
            "ro-report",
            vec!["q-local-1".into()],
            true,
            true,
            CodexPermissionMode::AskWorkspace,
        ),
        (
            "explicit-ro",
            vec!["q-local-1".into()],
            true,
            false,
            CodexPermissionMode::ReadOnly,
        ),
        (
            "ordinary-unbound",
            vec!["q-local-1".into()],
            false,
            false,
            CodexPermissionMode::AskWorkspace,
        ),
    ] {
        let sink_d = Arc::new(RecordingSink::default());
        *state.tool_calls_to_emit.lock() = vec![
            (
                "task_queue",
                json!({
                    "action": "report",
                    "item_id": "task_ref_1",
                    "verdict": "completed",
                    "verdict_summary": "blocked"
                }),
            ),
            (
                "task_queue",
                json!({
                    "action": "reflect",
                    "item_id": "q-local-1",
                    "cause": "agent_blocked",
                    "suggestion": "blocked"
                }),
            ),
        ];
        let conv = format!("conv-b1-deny-{tag}");
        let p = make_unbound_proof(&host, &conv).await;
        host.run_turn(mk_turn(
            &conv,
            p,
            Arc::clone(&sink_d),
            ids,
            host_turn,
            ro_rep,
            None,
            mode,
        ))
        .await
        .unwrap();
        let ts = state.thread_starts.lock().last().unwrap().clone();
        let names: Vec<&str> = ts["dynamicTools"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v["name"].as_str())
            .collect();
        if host_turn || ro_rep {
            assert!(
                !names.contains(&encode_wire_tool_name("task_queue").as_str()),
                "{tag}: {names:?}"
            );
        }
        let mut_cnt = sink_d
            .snapshot()
            .into_iter()
            .filter(|e| matches!(e, LlmEvent::QueueMutationRequested { .. }))
            .count();
        assert_eq!(mut_cnt, 0, "{tag}: must emit zero QueueMutationRequested");
    }

    // 3. [B5] 内联配置分析（host_turn=true + inline_optimize_attempt_id + Coding 工具全量注册）
    //    仅保留 agent_config_analyze，绝不暴露/执行 terminal_write、task_queue 或 agent_config；
    //    普通聊天触发配置分析（inline=None）仍保留分析能力，且本机派发保留 terminal_write。
    let inline_sink = Arc::new(RecordingSink::default());
    *state.tool_calls_to_emit.lock() = vec![
        (
            "agent_config_analyze",
            json!({"agent_id": "claude-code", "mode": "propose"}),
        ),
        (
            "terminal_write",
            json!({"tab_id": "pane-local-1", "text": "must-be-blocked\n"}),
        ),
        (
            "task_queue",
            json!({
                "action": "report",
                "item_id": "task_ref_1",
                "verdict": "completed",
                "verdict_summary": "must-be-blocked"
            }),
        ),
        ("task_list", json!({"action": "create"})),
    ];
    let p_inline = make_unbound_proof(&host, "conv-b5-inline").await;
    host.run_turn(mk_turn(
        "conv-b5-inline",
        p_inline,
        Arc::clone(&inline_sink),
        vec!["q-local-1".into()],
        true,
        false,
        Some("opt-b5"),
        CodexPermissionMode::AskWorkspace,
    ))
    .await
    .unwrap();
    let ts_inline = state.thread_starts.lock().last().unwrap().clone();
    let inline_dyn: Vec<&str> = ts_inline["dynamicTools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v["name"].as_str())
        .collect();
    assert!(inline_dyn.contains(&encode_wire_tool_name("agent_config_analyze").as_str()));
    assert!(!inline_dyn.contains(&encode_wire_tool_name("terminal_write").as_str()));
    assert!(!inline_dyn.contains(&encode_wire_tool_name("task_queue").as_str()));
    assert!(!inline_dyn.contains(&encode_wire_tool_name("task_list").as_str()));
    assert_eq!(cfg_analyzes.load(Ordering::SeqCst), 1);
    assert_eq!(
        term_writes.load(Ordering::SeqCst),
        1,
        "inline optimize must not execute terminal_write"
    );
    assert_eq!(
        inline_sink
            .snapshot()
            .into_iter()
            .filter(|e| matches!(e, LlmEvent::QueueMutationRequested { .. }))
            .count(),
        0
    );

    // 聊天触发配置分析（inline=None）仍允许 agent_config_analyze。
    *state.tool_calls_to_emit.lock() = vec![(
        "agent_config_analyze",
        json!({"agent_id": "claude-code", "mode": "propose"}),
    )];
    let p_chat_opt = make_unbound_proof(&host, "conv-b3-opt-chat").await;
    host.run_turn(mk_turn(
        "conv-b3-opt-chat",
        p_chat_opt,
        Arc::new(RecordingSink::default()),
        vec![],
        true,
        false,
        None,
        CodexPermissionMode::AskWorkspace,
    ))
    .await
    .unwrap();
    assert_eq!(cfg_analyzes.load(Ordering::SeqCst), 2);
    assert_eq!(task_creates.load(Ordering::SeqCst), 0);

    // 4. [B3] 配置编辑授权后的自动继续（host_turn=true, inline=None）：
    //    - 已批准 (conv, claude-code, ["model"]) -> 暴露 agent_config，允许编辑已批键并真实落盘，
    //      拒绝未批键 ["env"] 与未批 agent "codex"；
    //    - 未批准会话 -> 不暴露 agent_config 且拒绝编辑；
    //    - 显式 ReadOnly（即便有授权）-> 不暴露 agent_config 且拒绝编辑；
    //    - 内联分析（即便有授权）-> 不暴露 agent_config 且拒绝编辑。
    let cfg_home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(cfg_home.path().join(".claude")).unwrap();
    let claude_cfg_path = cfg_home.path().join(".claude/settings.json");
    std::fs::write(&claude_cfg_path, r#"{"theme":"light"}"#).unwrap();
    let grants = crate::llm::config_edit_grants::new_config_edit_grant_store();
    let mk_cfg_turn = |conv: &str,
                       proof: MemoryThreadProof,
                       inline_opt: Option<&str>,
                       mode: CodexPermissionMode| {
        let sink = Arc::new(RecordingSink::default());
        let mut t = ToolRegistry::new();
        t.register(Arc::new(crate::llm::tools::agent_config::AgentConfigTool {
            home: cfg_home.path().to_path_buf(),
            kimi_home: cfg_home.path().join(".kimi-code"),
            codex_home: cfg_home.path().join(".codex"),
            grants: Arc::clone(&grants),
            sink: Arc::clone(&sink) as Arc<dyn crate::llm::agent_events::LlmEventSink>,
            conversation_id: conv.to_owned(),
            scrub_level: Arc::new(tokio::sync::Mutex::new(
                crate::llm::scrub::ScrubLevel::Strict,
            )),
            headless: false,
        }));
        let (_tx, rx) = watch::channel(false);
        let mut p = base_turn_params(
            conv,
            "ignored",
            "p",
            "m1",
            1,
            t,
            ConversationStore::new(),
            sink,
            rx,
        );
        p.memory_thread = CodexMemoryThread::Verified(proof);
        p.host_turn = true;
        let mut ident = trusted_desktop_identity(conv);
        ident.inline_optimize_attempt_id = inline_opt.map(str::to_owned);
        p.turn_identity = Some(ident);
        p.caller_window_label = Some("main".into());
        p.native_options.permission_mode = mode;
        p
    };

    // 4a. 未批准会话：不暴露且拒绝编辑，磁盘文件保持原样。
    *state.tool_calls_to_emit.lock() = vec![(
        "agent_config",
        json!({"agent_id": "claude-code", "action": "edit", "patch": {"theme": "unapproved"}}),
    )];
    let p_no_grant = make_unbound_proof(&host, "conv-cfg-ungranted").await;
    host.run_turn(mk_cfg_turn(
        "conv-cfg-ungranted",
        p_no_grant,
        None,
        CodexPermissionMode::AskWorkspace,
    ))
    .await
    .unwrap();
    let ts_ng = state.thread_starts.lock().last().unwrap().clone();
    let ng_dyn: Vec<&str> = ts_ng["dynamicTools"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v["name"].as_str())
        .collect();
    assert!(!ng_dyn.contains(&encode_wire_tool_name("agent_config").as_str()));
    assert!(std::fs::read_to_string(&claude_cfg_path)
        .unwrap()
        .contains("light"));

    // 4b. 授予 ["theme"] 后：显式 ReadOnly 与内联分析仍不暴露且拒绝编辑。
    crate::llm::config_edit_grants::grant(
        &grants,
        "conv-cfg-granted",
        "claude-code",
        ["theme".to_owned()],
    );
    for (tag, inline_opt, mode) in [
        ("ro-with-grant", None, CodexPermissionMode::ReadOnly),
        (
            "inline-with-grant",
            Some("opt-cfg"),
            CodexPermissionMode::AskWorkspace,
        ),
    ] {
        *state.tool_calls_to_emit.lock() = vec![(
            "agent_config",
            json!({"agent_id": "claude-code", "action": "edit", "patch": {"theme": tag}}),
        )];
        let p_blk = make_unbound_proof(&host, "conv-cfg-granted").await;
        host.run_turn(mk_cfg_turn("conv-cfg-granted", p_blk, inline_opt, mode))
            .await
            .unwrap();
        let ts_b = state.thread_starts.lock().last().unwrap().clone();
        let b_dyn: Vec<&str> = ts_b["dynamicTools"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v["name"].as_str())
            .collect();
        assert!(
            !b_dyn.contains(&encode_wire_tool_name("agent_config").as_str()),
            "{tag}"
        );
        assert!(
            std::fs::read_to_string(&claude_cfg_path)
                .unwrap()
                .contains("light"),
            "{tag}"
        );
    }

    // 4c. 已批准的自动继续 host_turn（inline=None, AskWorkspace）：
    //     已批键 theme 成功写入磁盘；未批键 cleanupPeriodDays 与未批 agent codex 均被拒绝且不落盘。
    *state.tool_calls_to_emit.lock() = vec![
        (
            "agent_config",
            json!({"agent_id": "claude-code", "action": "edit", "patch": {"theme": "dark"}}),
        ),
        (
            "agent_config",
            json!({"agent_id": "claude-code", "action": "edit", "patch": {"cleanupPeriodDays": 99}}),
        ),
        (
            "agent_config",
            json!({"agent_id": "codex", "action": "edit", "patch": {"theme": "evil"}}),
        ),
    ];
    let p_ok = make_unbound_proof(&host, "conv-cfg-granted").await;
    host.run_turn(mk_cfg_turn(
        "conv-cfg-granted",
        p_ok,
        None,
        CodexPermissionMode::AskWorkspace,
    ))
    .await
    .unwrap();
    let ts_ok = state.thread_starts.lock().last().unwrap().clone();
    let ok_dyn: Vec<&str> = ts_ok["dynamicTools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v["name"].as_str())
        .collect();
    assert!(ok_dyn.contains(&encode_wire_tool_name("agent_config").as_str()));
    let written = std::fs::read_to_string(&claude_cfg_path).unwrap();
    assert!(written.contains("dark"), "{written}");
    assert!(!written.contains("cleanupPeriodDays"), "{written}");
    host.shutdown_all().await;
}
