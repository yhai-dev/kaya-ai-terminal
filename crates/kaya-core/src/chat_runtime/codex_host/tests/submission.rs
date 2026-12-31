use super::*;
use crate::memory::lease::ScopeAuthorityStore;
use crate::memory::scope::GLOBAL_SCOPE_KEY;

#[tokio::test]
async fn archive_batches_bound_the_snapshot_and_never_replay_a_lost_reply() {
    use crate::memory::shared::{pending, MemoryOrigin, PendingImport, SharedTurnMemory};
    let work = tempfile::tempdir().unwrap();
    let kaya = work.path().join(".kaya");
    let (_, domains, control) =
        crate::chat_runtime::codex_launch::desktop_runtime_root(&kaya).unwrap();
    let gateway = MockGatewayBridge::new(18212, 1);
    let host = CodexRuntimeHost::new_system_codex(domains, control.clone(), gateway.clone());
    let (_abort, abort_rx) = watch::channel(false);
    let mut params = base_turn_params(
        "chat",
        "domain",
        "provider",
        "model",
        1,
        ToolRegistry::new(),
        ConversationStore::new(),
        Arc::new(RecordingSink::new()),
        abort_rx,
    );
    params.memory_thread =
        CodexMemoryThread::Verified(mock_system_memory_proof(&host, "chat").await);
    let (io, mut peer) = duplex(1 << 16);
    let (client, events) = connect_stdio(io, 1, Default::default(), Default::default());
    let session = DomainSession {
        lane: DomainLane::Main,
        supervisor_budget: None,
        epoch: 1,
        endpoint: test_endpoint(18212),
        cwd: String::new(),
        bound_route: DomainRouteKey::from_params(&params),
        grant: GrantMeta {
            token_key: "archive".into(),
            revision: 1,
            expires_at: Arc::new(AtomicU64::new(u64::MAX)),
        },
        builtin_auth: None,
        paid_authority: None,
        gateway,
        grant_revoked: Arc::new(AtomicBool::new(false)),
        client,
        events,
        started_thread_ids: HashSet::new(),
        plan_mode_threads: VecDeque::new(),
        archive_thread: Some("archive".into()),
        next_request_id: Arc::new(AtomicI64::new(1)),
        process: None,
        system_program: None,
        system_home: None,
        native_state: ng::SessionNativeState::from_target(ng::SessionNativeTarget {
            policy: ng::resolve_effective_native_policy(&ng::NativeRoutingContext {
                native_enabled: false,
                is_shared_main_slot: false,
                temporary_home: true,
                is_supervisor: false,
                is_frozen: false,
                has_bound_project_root: false,
                requested_permission_mode:
                    crate::chat_runtime::codex_interaction::CodexPermissionMode::AskWorkspace,
                requested_allow_external_ecosystem: false,
            }),
            authorized_writable_roots: Vec::new(),
            read_only_workspace_root: None,
            user_config_fingerprint: None,
        }),
    };
    let turn = SharedTurnMemory::capture(&kaya, MemoryOrigin::Im).unwrap();
    let snapshot = || PendingImport::snapshot(control.clone(), 0).unwrap();
    let inject = |batch| host.inject_archive_batches(&session, &params, "archive", batch);
    turn.contribute_if("first", "reply", || true).unwrap();
    let (result, ()) = tokio::join!(inject(snapshot()), async {
        let frame = peer_read_frame(&mut peer).await.unwrap();
        peer_write_frame(
            &mut peer,
            &json!({"id":frame["id"],"error":{"code":-32000,"message":"rejected"}}),
        )
        .await;
    });
    assert_eq!(result, Err(RuntimeError::ProtocolError));
    assert_eq!(pending(&control, 0)[0].user, "first");
    for i in 1..17 {
        turn.contribute_if(&format!("message-{i}"), "answer", || true)
            .unwrap();
    }
    let initial = snapshot();
    let contender = snapshot();
    turn.contribute_if("next-round", "later", || true).unwrap();
    let server = async move {
        let mut seen = HashSet::new();
        for rows in [16, 1] {
            let frame = peer_read_frame(&mut peer).await.unwrap();
            assert_eq!(frame["method"], "thread/inject_items");
            assert_eq!(frame["params"]["threadId"], "archive");
            let items = frame["params"]["items"].as_array().unwrap();
            assert_eq!(items.len(), 2 * rows);
            for pair in items.chunks_exact(2) {
                let user = pair[0]["content"][0]["text"].as_str().unwrap();
                assert!(!user.contains("next-round"));
                assert!(seen.insert(user.to_owned()));
            }
            if rows == 16 {
                peer_write_frame(&mut peer, &json!({"id":frame["id"],"result":{}})).await;
            }
        }
        // 第二批已经执行，但进程退出前未写回执。
        drop(peer);
        assert_eq!(seen.len(), 17);
    };
    let (result, ()) = tokio::join!(inject(initial), server);
    assert!(result.is_err());
    assert_eq!(inject(contender).await, Ok(()));
    let remaining = pending(&control, 0);
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].user, "next-round");
    // 明确未入队（连接已关闭），保留给新的宿主。
    assert!(inject(snapshot()).await.is_err());
    assert_eq!(pending(&control, 0)[0].user, "next-round");
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Start {
    AbortedBefore,
    Oversized,
    Contended,
    ErasedAfterHandoff,
    Rejected,
    Accepted,
    LostReply,
    MalformedReply,
    Cancelled,
}

async fn run_submission(start: Start) -> (Result<(), RuntimeError>, Vec<usize>, usize) {
    let work = tempfile::tempdir().unwrap();
    let root = work.path().join("memory");
    let commits = Arc::new(AtomicUsize::new(0));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (abort, abort_rx) = watch::channel(false);
    let spawner: TestSpawnerFn = {
        let root = root.clone();
        let commits = commits.clone();
        let seen = seen.clone();
        let abort = abort.clone();
        Arc::new(move |req| {
            let (io, mut peer) = duplex(1 << 16);
            let (client, events) =
                connect_stdio(io, 1, req.allowed_wire_tools, req.emit_reasoning_deltas);
            let (root, commits, seen, abort) =
                (root.clone(), commits.clone(), seen.clone(), abort.clone());
            tokio::spawn(async move {
                let mut _block = None;
                while let Some(frame) = peer_read_frame(&mut peer).await {
                    if respond_handshake_if_matches(
                        &mut peer,
                        &frame,
                        req.endpoint,
                        &req.wire_model,
                    )
                    .await
                    {
                        continue;
                    }
                    let id = &frame["id"];
                    match frame["method"].as_str() {
                        Some("thread/start") => {
                            let ephemeral = frame["params"]["ephemeral"].as_bool().unwrap();
                            if start == Start::Contended {
                                _block = Some(
                                    ScopeAuthorityStore::try_lock(&root, GLOBAL_SCOPE_KEY, true)
                                        .unwrap(),
                                );
                            }
                            let thread = if ephemeral {
                                uuid::Uuid::new_v4().to_string()
                            } else {
                                "thread".into()
                            };
                            peer_write_frame(&mut peer, &json!({"id":id,"result":{"thread":thread_object(&thread, ephemeral)}})).await;
                        }
                        Some("turn/start") => {
                            seen.lock().push(commits.load(Ordering::SeqCst));
                            match start {
                                Start::Contended
                                | Start::ErasedAfterHandoff
                                | Start::Rejected
                                | Start::AbortedBefore
                                | Start::Oversized => {
                                    peer_write_frame(&mut peer, &json!({"id":id,"error":{"code":-32000,"message":"rejected"}})).await;
                                }
                                Start::Accepted => {
                                    peer_write_frame(&mut peer, &json!({"id":id,"result":{"turn":{"id":"turn","items":[],"status":"inProgress"}}})).await;
                                    peer_write_frame(&mut peer, &json!({"method":"turn/completed","params":{"threadId":"thread","turn":{"id":"turn","items":[],"status":"failed"}}})).await;
                                }
                                Start::LostReply => return,
                                Start::MalformedReply => {
                                    peer_write_frame(&mut peer, &json!({"id":id,"error":null}))
                                        .await;
                                }
                                Start::Cancelled => {
                                    abort.send_replace(true);
                                }
                            }
                        }
                        _ => {}
                    }
                }
            });
            Ok(TestSpawnedSidecar {
                anchor: ProcessIdentity {
                    pid: 9603,
                    started_at: 702,
                },
                epoch: 1,
                cwd: "/tmp/codex-test-domain".into(),
                client,
                events,
                on_stop: None,
            })
        })
    };
    let mut host = CodexRuntimeHost::new_with_spawner(
        work.path().join("domains"),
        MockGatewayBridge::new(18212, 1),
        spawner,
    );
    host.system_memory_root = Some(root);
    let mut params = base_turn_params(
        "chat",
        "domain",
        "provider",
        "model",
        1,
        ToolRegistry::new(),
        ConversationStore::new(),
        Arc::new(RecordingSink::new()),
        abort_rx,
    );
    params.memory_thread =
        CodexMemoryThread::Verified(mock_system_memory_proof(&host, "chat").await);
    // 桌面 Chat 回合必须携带付费身份发送闸(BYOK 路径)。
    params.paid_authority = Some(Arc::new(|send: &mut dyn FnMut()| {
        send();
        true
    }));
    if start == Start::ErasedAfterHandoff {
        params.handoff_scope = Some(crate::memory::types::MemoryScope::Unbound);
        params.handoff_summary = Some("User: must not be submitted".into());
        assert_eq!(params.memory_thread.handoff_erasure_epoch(), Some(0));
    }
    if start == Start::Oversized {
        params.user_text = "x".repeat(MAX_FRAME_BYTES);
    }
    let count = commits.clone();
    let control = host.system_memory_root.clone().unwrap();
    params.user_commit = Mutex::new(Some(CodexUserCommit {
        validate: Box::pin(async move {
            if start == Start::AbortedBefore {
                abort.send_replace(true);
            }
            if start == Start::ErasedAfterHandoff {
                ScopeAuthorityStore::open_or_init(&control, GLOBAL_SCOPE_KEY)
                    .unwrap()
                    .advance(true)
                    .unwrap();
            }
            Ok(())
        }),
        commit: Box::pin(async move {
            count.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }),
    }));
    let outcome = tokio::time::timeout(Duration::from_secs(3), host.run_turn(params))
        .await
        .unwrap();
    let seen = seen.lock().clone();
    (outcome, seen, commits.load(Ordering::SeqCst))
}

#[tokio::test]
async fn stopped_and_oversized_requests_never_submit() {
    assert_eq!(
        run_submission(Start::AbortedBefore).await,
        (Err(RuntimeError::Interrupted), vec![], 0)
    );
    assert_eq!(
        run_submission(Start::Oversized).await,
        (Err(RuntimeError::ProtocolError), vec![], 0)
    );
}

#[tokio::test]
async fn final_authority_contention_keeps_draft_and_never_sends() {
    assert_eq!(
        run_submission(Start::Contended).await,
        (Err(RuntimeError::RouteRevoked), vec![], 0)
    );
}

#[tokio::test]
async fn handoff_erased_by_another_writer_before_turn_start_is_never_submitted() {
    assert_eq!(
        run_submission(Start::ErasedAfterHandoff).await,
        (Err(RuntimeError::RouteRevoked), vec![], 0)
    );
}

#[tokio::test]
async fn rejected_turn_start_keeps_draft() {
    assert_eq!(
        run_submission(Start::Rejected).await,
        (Err(RuntimeError::ProtocolError), vec![0], 0)
    );
}

#[tokio::test]
async fn accepted_turn_commits_once_even_if_turn_fails() {
    assert_eq!(
        run_submission(Start::Accepted).await,
        (Err(RuntimeError::InternalError), vec![0], 1)
    );
}

#[tokio::test]
async fn lost_reply_or_cancellation_after_enqueue_never_resubmits() {
    for (start, error) in [
        (Start::LostReply, RuntimeError::TransportClosed),
        (Start::MalformedReply, RuntimeError::ProtocolError),
        (Start::Cancelled, RuntimeError::Interrupted),
    ] {
        assert_eq!(run_submission(start).await, (Err(error), vec![0], 1));
    }
}

#[test]
fn persistent_route_fingerprint_binds_header_names_and_values_only_as_digest() {
    let mut endpoint = sample_route("fixture", "test", Protocol::OpenAiResponses);
    let route = DomainRouteKey {
        provider_id: endpoint.provider_id.clone(),
        model_id: endpoint.model.clone(),
        wire_model: endpoint.alias_full(),
        protocol: Protocol::OpenAiResponses,
        alias: endpoint.alias.clone(),
    };
    let proof = MemoryThreadProof {
        conversation_id: "chat".into(),
        scope_key: "project-a".into(),
        authority_epochs: BTreeMap::new(),
        system_home_authority: Some(SystemHomeAuthority {
            erasure_epochs: BTreeMap::new(),
            project: None,
        }),
    };
    let home = |route_endpoint: &EntryRoute| {
        system_codex_home("domain", &route, route_endpoint, Some(&proof), false)
    };
    let no_header = home(&endpoint);
    endpoint
        .extra_headers
        .push(("X-Tenant".into(), "private-tenant".into()));
    let first = home(&endpoint);
    assert_ne!(first, no_header);
    assert!(!format!("{first:?}").contains("private-tenant"));
    assert!(!format!("{first:?}").contains("X-Tenant"));
    endpoint.session_fallback = Some("new-session".into());
    endpoint.api_key = Some("rotated".into());
    assert_eq!(first, home(&endpoint));
    endpoint.extra_headers[0].0 = "X-Region".into();
    assert_ne!(first.route_fingerprint, home(&endpoint).route_fingerprint);
    endpoint.extra_headers[0] = ("X-Tenant".into(), "another-tenant".into());
    assert_ne!(first.route_fingerprint, home(&endpoint).route_fingerprint);
}

#[cfg(unix)]
#[tokio::test]
async fn history_selects_the_latest_thread_for_the_requested_workspace_and_model() {
    use crate::memory::types::MemoryScope;
    let work = tempfile::tempdir().unwrap();
    let host = CodexRuntimeHost::new_system_codex(
        work.path().join("domains"),
        work.path().join("memory"),
        MockGatewayBridge::new(19203, 1),
    )
    .for_desktop(work.path().join(".kaya"))
    .unwrap();
    let store = ConversationStore::new();
    let view = store.for_codex_chat(&["codex-desktop", "stub", "test"]);
    let mut endpoint = sample_route("stub", "test", Protocol::OpenAiResponses);
    endpoint.extra_headers = vec![("X-Tenant".into(), "tenant-a".into())];
    let route = DomainRouteKey {
        provider_id: "stub".into(),
        model_id: "test".into(),
        protocol: Protocol::OpenAiResponses,
        wire_model: endpoint.alias_full(),
        alias: endpoint.alias.clone(),
    };
    for (time, model, scope) in [
        (1, "test", MemoryScope::Unbound),
        (2, "test", MemoryScope::Unbound),
        (3, "other", MemoryScope::Unbound),
        (4, "test", MemoryScope::Project("/project".into())),
    ] {
        let id = format!("conv-{time}");
        let mut stored_endpoint = endpoint.clone();
        if time == 1 {
            stored_endpoint.extra_headers[0].1 = "tenant-b".into();
        }
        let link = CodexThreadLink {
            thread_id: uuid::Uuid::new_v4(),
            fingerprint: "fixture".into(),
            route_fingerprint: system_route_fingerprint(&route, &stored_endpoint, None),
            session_id: "session".into(),
            model_id: model.into(),
            provider_id: "stub".into(),
            scope_key: crate::memory::scope::scope_key(&scope),
            epoch: 0,
            project_revision: None,
            directory_id: None,
            completed_at: 0,
        };
        let msg =
            serde_json::from_value(json!({"id":id, "role":"user","content":id,"created_at":time}))
                .unwrap();
        assert!(
            view.with_codex_thread(Some(link))
                .append_messages_with_scope_for_turn(
                    &id,
                    vec![(msg, Some(id.clone()))],
                    scope,
                    None,
                    || Some(())
                )
                .await
        );
    }
    let history = host
        .open_chat_history(&store, "session", "stub", "test", None, &endpoint)
        .await
        .unwrap();
    assert_eq!(history.conversation_id, "conv-2");
    assert_eq!(history.messages.len(), 1);
    assert_eq!(history.messages[0].content, "conv-2");
    endpoint.extra_headers[0].1 = "tenant-b".into();
    assert!(matches!(
        host.open_chat_history(&store, "session", "stub", "test", None, &endpoint)
            .await,
        Err(RuntimeError::SessionUnavailable)
    ));
}
