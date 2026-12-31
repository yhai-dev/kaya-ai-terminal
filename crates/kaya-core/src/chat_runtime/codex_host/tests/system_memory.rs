//! 真实官方 App Server + 本机 Responses 模拟服务。只修改临时配置的时钟字段以跳过空闲等待。
//! 测试端不代写摘要、原始材料或巩固结果，所有工件都必须由 Codex 自己产生。
use super::*;
use crate::coordination::capabilities::ProjectAccessGrant;
use crate::coordination::project::ProjectRegistry;
use crate::coordination::work_store::WorkStoreActor;
use crate::memory::lease::ScopeAuthorityStore;
use crate::memory::scope::{normalize_scope, scope_key, ProjectHandoffPermit, GLOBAL_SCOPE_KEY};
use crate::memory::types::MemoryScope;
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

pub(super) fn consolidation(request: &Request) -> bool {
    String::from_utf8_lossy(&request.body).contains("Leave a valid summary unchanged")
}

fn sse(model: &str, item: Value) -> ResponseTemplate {
    let response = json!({"id":"resp_memory", "object":"response","created_at":1,
        "status":"completed","model":model,"output":[&item],
        "usage":{"input_tokens":47,"output_tokens":11,"total_tokens":58}});
    let mut created = response.clone();
    created["output"] = json!([]);
    created["status"] = json!("in_progress");
    created["usage"] = Value::Null;
    let mut started = item.clone();
    started["status"] = json!("in_progress");
    if item["type"] == "message" {
        started["content"] = json!([]);
    } else {
        started["arguments"] = json!("");
    }
    let frames = [
        json!({"type":"response.created","response":created}),
        json!({"type":"response.output_item.added","output_index":0,"item":started}),
        json!({"type":"response.output_item.done","output_index":0,"item":item}),
        json!({"type":"response.completed","response":response}),
    ];
    let stream = frames
        .iter()
        .map(|frame| format!("data: {frame}\n\n"))
        .collect::<String>();
    ResponseTemplate::new(200).set_body_raw(stream, "text/event-stream")
}

fn mock_memory(request: &Request, marker: &str) -> ResponseTemplate {
    let body: Value = serde_json::from_slice(&request.body).unwrap();
    let model = body["model"].as_str().unwrap();
    let items = body["input"].as_array().unwrap();
    let completed = items
        .iter()
        .any(|item| item["type"] == "function_call_output");
    if consolidation(request) && !completed {
        // 只从 Codex 自行同步的 rollout_summaries 中提取测试标识。命令内没有该标识。
        let command = r#"set -e
test -z "${KAYA_CODEX_GATEWAY_TOKEN:-}"
fact=''
for f in rollout_summaries/*.md; do
  if test -f "$f"; then fact=$(/usr/bin/grep -o 'KAYA_FACT_[a-f0-9]*' "$f" | /usr/bin/head -n 1); fi
done
printf "v1\n## User Profile\n## User preferences\n%s\n## General Tips\n## What's in Memory\n" "$fact" > memory_summary.md"#;
        return sse(
            model,
            json!({"type":"function_call","id":"fc_summary","call_id":"call_summary",
            "name":"exec_command","status":"completed","arguments":json!({"cmd":command,"login":false,"shell":"/bin/bash"}).to_string()}),
        );
    }
    let text = if body["text"]["format"]["schema"].is_object() {
        let has_marker = body["input"].to_string().contains(marker);
        json!({"rollout_summary": if has_marker { marker } else { "" }, "rollout_slug":"shared-fact"}).to_string()
    } else {
        "ok".to_string()
    };
    sse(
        model,
        json!({"type":"message","id":"msg_memory","role":"assistant","status":"completed",
        "content":[{"type":"output_text","text":text}]}),
    )
}

async fn enroll(
    registry: &ProjectRegistry,
    store: &WorkStoreActor,
    root: &Path,
) -> (String, ProjectHandoffPermit) {
    let metadata = registry.ensure_metadata_only(root).await.unwrap();
    let (project, _) = store
        .handle
        .set_project_access(
            metadata.revision,
            None,
            ProjectAccessGrant {
                project_id: metadata.project_id,
                agent_id: "codex".into(),
                include_user_config: false,
                user_roots: vec![],
                extra_roots: vec![],
                granted_at: chrono::Utc::now(),
                revision: 0,
            },
        )
        .await
        .unwrap();
    let scope = normalize_scope(&MemoryScope::Project(project.canonical_root.clone()));
    registry.apply_project(project, None);
    let proof = ProjectHandoffPermit::capture(registry, root.to_str().unwrap(), &scope).unwrap();
    (scope_key(&scope), proof)
}

async fn chat(
    host: &CodexRuntimeHost,
    project: &(String, ProjectHandoffPermit),
    conversation: &str,
    provider: &str,
    message: &str,
) {
    let (_abort, rx) = watch::channel(false);
    let mut params = base_turn_params(
        conversation,
        &project.0,
        provider,
        "test",
        1,
        ToolRegistry::new(),
        ConversationStore::new(),
        Arc::new(RecordingSink::default()),
        rx,
    );
    params.user_text = message.into();
    host.bind_conversation_memory_scope(conversation, &project.0);
    let global = ScopeAuthorityStore::read_existing(
        host.system_memory_root.as_ref().unwrap(),
        GLOBAL_SCOPE_KEY,
    )
    .unwrap()
    .map_or(0, |state| state.thread_invalidation_epoch);
    let epochs = [
        (GLOBAL_SCOPE_KEY.to_owned(), Some(global)),
        (project.0.clone(), Some(0)),
    ];
    for (key, epoch) in &epochs {
        host.observe_memory_authority_epoch(key, *epoch).await;
    }
    let proof = host
        .memory_thread_proof(conversation, &epochs)
        .unwrap()
        .bind_system_project(project.1.clone())
        .unwrap();
    params.memory_thread = CodexMemoryThread::Verified(proof);
    host.run_turn(params).await.unwrap();
    let slot = host.pool.lock().domains[SYSTEM_CHAT_SLOT].clone();
    let guard = slot.op_lock.lock().await;
    let session = guard.as_ref().unwrap();
    assert_eq!(Path::new(&session.cwd), project.1.project_root());
    assert_eq!(session.bound_route.provider_id, provider);
}

#[tokio::test]
#[ignore = "需要官方 Codex CLI 和 Apple Git，仅访问本机临时模拟服务"]
async fn real_shared_home_learns_then_recalls_on_another_project_and_provider() {
    exercise_native_memory(false).await;
}

#[tokio::test]
#[ignore = "需要官方 Codex CLI 和 Apple Git，仅访问本机临时模拟服务"]
async fn real_im_and_cli_exchanges_reach_codex_without_entering_the_desktop_turn() {
    exercise_native_memory(true).await;
}

async fn exercise_native_memory(import: bool) {
    use crate::memory::shared::{MemoryOrigin, SharedTurnMemory};
    let work = tempfile::tempdir().unwrap();
    let root = work.path().canonicalize().unwrap();
    let kaya = root.join(".kaya");
    let a = root.join("project-a");
    let b = root.join("project-b");
    for path in [&kaya, &a, &b] {
        std::fs::create_dir(path).unwrap();
    }
    let store = WorkStoreActor::spawn(root.join("coord.sqlite")).unwrap();
    let registry = ProjectRegistry::new("memory-device".into(), store.handle.clone());
    let first = enroll(&registry, &store, &a).await;
    let second = enroll(&registry, &store, &b).await;
    let marker = format!("KAYA_FACT_{:08x}", uuid::Uuid::new_v4().as_u128() as u32);
    let fact = marker.clone();
    let server = MockServer::start().await;
    Mock::given(wiremock::matchers::path("/v1/responses"))
        .respond_with(move |r: &Request| mock_memory(r, &fact))
        .mount(&server)
        .await;
    let gateway = MockGatewayBridge::new(server.address().port(), 1);
    let base = CodexRuntimeHost::new_system_codex(
        kaya.join("codex-runtime/system-domains"),
        kaya.join("memory"),
        gateway.clone(),
    );
    let start = || base.for_desktop(kaya.clone()).unwrap();
    let home = kaya.join("codex");
    let summary = home.join("memories_v2/memory_summary.md");
    assert!(!home.exists());
    let host = start();
    let mut input = format!("Remember my test preference {marker}");
    if import {
        for (origin, user) in [
            (MemoryOrigin::Im, input.clone()),
            (MemoryOrigin::Cli, "KAYA_CLI_FIXTURE".to_string()),
        ] {
            SharedTurnMemory::capture(&kaya, origin)
                .unwrap()
                .contribute_if(&user, "understood", || true)
                .unwrap();
        }
        for i in 0..15 {
            SharedTurnMemory::capture(&kaya, MemoryOrigin::Im)
                .unwrap()
                .contribute_if(&format!("KAYA_BATCH_{i:02}"), "reply", || true)
                .unwrap();
        }
        assert!(
            crate::memory::shared::pending(host.desktop_memory_root().unwrap(), 0)
                .iter()
                .any(|row| row.user.contains(&marker)),
            "missing staged marker"
        );
        input = "Start first project".to_owned();
    }
    chat(&host, &first, "a", "first", &input).await;
    // 初始空仓库也可能触发一次无材料的巩固，等其结束。
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(host.shutdown_all_confirmed().await);
    assert_eq!(gateway.active_grant_count(), 0);
    assert!(!std::fs::read_to_string(&summary)
        .unwrap_or_default()
        .contains(&marker));
    if import {
        assert!(crate::memory::shared::pending(host.desktop_memory_root().unwrap(), 0).is_empty());
        for r in server.received_requests().await.unwrap() {
            let body = String::from_utf8_lossy(&r.body);
            assert!(
                !body.contains(&marker)
                    && !body.contains("KAYA_CLI_FIXTURE")
                    && !body.contains("KAYA_BATCH_")
            );
        }
    }
    let db = rusqlite::Connection::open(home.join("state_5.sqlite")).unwrap();
    if import {
        let paths: Vec<String> = db
            .prepare("SELECT rollout_path FROM threads")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(
            paths
                .iter()
                .filter(|path| std::fs::read_to_string(path).unwrap().contains(&marker))
                .count(),
            1,
            "native archive did not flush injected transcript"
        );
        let archive = paths
            .iter()
            .map(|path| std::fs::read_to_string(path).unwrap())
            .find(|rollout| rollout.contains(&marker))
            .unwrap();
        assert!(archive.contains("KAYA_CLI_FIXTURE"));
        for i in 0..15 {
            assert_eq!(archive.matches(&format!("KAYA_BATCH_{i:02}")).count(), 1);
        }
    }
    let changed = db.execute("UPDATE threads SET created_at=created_at-172800,updated_at=updated_at-172800,
        created_at_ms=created_at_ms-172800000,updated_at_ms=updated_at_ms-172800000 WHERE memory_mode='enabled'",
        []).unwrap();
    assert_eq!(changed, if import { 2 } else { 1 });
    drop(db);
    // 将首次空仓库的巩固时间同步前移，模拟真实首次使用与返回之间的冷却期。
    let db = rusqlite::Connection::open(home.join("memories_v2_1.sqlite")).unwrap();
    db.execute(
        "UPDATE jobs SET started_at=started_at-259200,finished_at=finished_at-259200
         WHERE kind='memory_consolidate_global' AND status='done'",
        [],
    )
    .unwrap();
    drop(db);
    std::fs::remove_dir(&a).unwrap();
    let host = start();
    chat(&host, &second, "b", "second", "Start the second project").await;
    for _ in 0..100 {
        if host
            .shared_memory_snapshot()
            .await
            .unwrap()
            .is_some_and(|s| {
                s.consolidated_threads > 0
                    && s.summary
                        .as_deref()
                        .is_some_and(|text| text.contains(&marker))
            })
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let snapshot = host.shared_memory_snapshot().await.unwrap().unwrap();
    assert!(host.shutdown_all_confirmed().await);
    let requests = server.received_requests().await.unwrap();
    let extractions: Vec<Value> = requests
        .iter()
        .map(|r| serde_json::from_slice::<Value>(&r.body).unwrap())
        .filter(|body| body["text"]["format"]["schema"].is_object())
        .collect();
    assert_eq!(extractions.len(), if import { 2 } else { 1 });
    assert!(extractions
        .iter()
        .all(|body| body["model"] == "kaya/second-test"));
    assert!(extractions
        .iter()
        .any(|body| body["input"].to_string().contains(&marker)));
    if import {
        assert!(extractions
            .iter()
            .any(|body| body["input"].to_string().contains("KAYA_CLI_FIXTURE")));
        for origin in [MemoryOrigin::Im, MemoryOrigin::Cli] {
            assert!(SharedTurnMemory::capture(&kaya, origin)
                .unwrap()
                .context(Locale::En)
                .unwrap()
                .contains(&marker));
        }
    }
    assert!(requests.iter().filter(|r| consolidation(r)).any(|r| {
        let body: Value = serde_json::from_slice(&r.body).unwrap();
        body["model"] == "kaya/second-test"
            && body["input"]
                .to_string()
                .contains("Process exited with code 0")
    }));
    let db = rusqlite::Connection::open(home.join("memories_v2_1.sqlite")).unwrap();
    let jobs: Vec<_> = db
        .prepare("SELECT kind, status, last_error FROM jobs")
        .unwrap()
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert!(
        std::fs::read_to_string(&summary)
            .unwrap_or_default()
            .contains(&marker),
        "missing Codex summary, jobs={jobs:?}"
    );
    assert!(
        jobs.iter().all(|(_, status, _)| status == "done"),
        "{jobs:?}"
    );
    drop(db);
    assert!(snapshot.ready);
    assert_eq!(snapshot.consolidated_threads, 1);
    assert!(snapshot.summary.unwrap().contains(&marker));
    assert!(!kaya.join(".git").exists());
    assert!(home.join("memories_v2/.git/index").is_file());
    assert_eq!(gateway.active_grant_count(), 0);
    // 重新登录后在同一个数据根创建新宿主，不复用旧网关权限，仍能跨账号召回。
    let other = start();
    chat(&other, &second, "other-login", "third", "Other account").await;
    other.revoke_account();
    assert!(other.shutdown_all_confirmed().await);
    assert_eq!(gateway.active_grant_count(), 0);
    let host = start();
    chat(&host, &second, "new-b", "third", "What are my preferences?").await;
    let current = host.shared_memory_snapshot().await.unwrap().unwrap();
    assert!(current.summary.unwrap().contains(&marker));
    let authority =
        ScopeAuthorityStore::open_or_init(host.desktop_memory_root().unwrap(), GLOBAL_SCOPE_KEY)
            .unwrap();
    let erased = authority.advance(true).unwrap();
    host.invalidate_memory_scope(GLOBAL_SCOPE_KEY, erased.thread_invalidation_epoch)
        .await;
    assert!(!host.system_home_cleanup_pending(GLOBAL_SCOPE_KEY));
    assert!(!host.has_conversation("new-b").await);
    assert!(!home.exists());
    assert!(host.shutdown_all_confirmed().await);
    let host = start();
    chat(&host, &second, "clean-b", "third", "After reset").await;
    assert!(host.shutdown_all_confirmed().await);
    let requests = server.received_requests().await.unwrap();
    let reads = requests
        .iter()
        .filter(|r| String::from_utf8_lossy(&r.body).contains("What are my preferences?"))
        .collect::<Vec<_>>();
    assert_eq!(reads.len(), 1);
    let body: Value = serde_json::from_slice(&reads[0].body).unwrap();
    assert_eq!(body["model"], "kaya/third-test");
    assert!(body["input"].to_string().contains(&marker));
    assert!(!body["input"]
        .to_string()
        .contains("Remember my test preference"));
    let other_request = requests
        .iter()
        .find(|r| String::from_utf8_lossy(&r.body).contains("Other account"))
        .unwrap();
    assert!(String::from_utf8_lossy(&other_request.body).contains(&marker));
    let clean: Vec<_> = requests
        .iter()
        .filter(|r| String::from_utf8_lossy(&r.body).contains("After reset"))
        .collect();
    assert_eq!(clean.len(), 1);
    assert!(!String::from_utf8_lossy(&clean[0].body).contains(&marker));
    assert!(!std::fs::read_to_string(&summary)
        .unwrap_or_default()
        .contains(&marker));
    assert_eq!(gateway.active_grant_count(), 0);
    let _ = store.shutdown().await;
}

#[tokio::test]
#[ignore = "实际系统 Codex 临时追问与持久恢复，仅使用本机模拟网关"]
async fn real_temporary_followups_stay_restricted_and_away_from_rollout() {
    use crate::memory::scope::UNBOUND_SCOPE_KEY;
    let work = tempfile::tempdir().unwrap();
    let kaya = work.path().canonicalize().unwrap().join(".kaya");
    let server = MockServer::start().await;
    Mock::given(wiremock::matchers::path("/v1/responses"))
        .respond_with(|req: &Request| {
            let body: Value = serde_json::from_slice(&req.body).unwrap();
            let input = body["input"].to_string();
            let reply = if input.contains("image-question") {
                "image-answer"
            } else if input.contains("handoff-question") {
                "handoff-answer"
            } else {
                "ok"
            };
            sse(
                body["model"].as_str().unwrap(),
                json!({
                    "type":"message","id":"msg_response","role":"assistant","status":"completed",
                    "content":[{"type":"output_text","text":reply}]
                }),
            )
        })
        .mount(&server)
        .await;
    let gateway = MockGatewayBridge::new(server.address().port(), 1);
    let host = CodexRuntimeHost::new_system_codex(
        kaya.join("codex-runtime/system-domains"),
        kaya.join("memory"),
        gateway.clone(),
    )
    .for_desktop(kaya)
    .unwrap();
    let store = ConversationStore::new();
    let id = store.create().await;
    let view = store.for_codex_chat(&["codex-desktop", "stub", "test"]);
    host.bind_conversation_memory_scope(&id, UNBOUND_SCOPE_KEY);
    let epochs = [
        (GLOBAL_SCOPE_KEY.to_owned(), Some(0)),
        (UNBOUND_SCOPE_KEY.to_owned(), Some(0)),
    ];
    for (key, epoch) in &epochs {
        host.observe_memory_authority_epoch(key, *epoch).await;
    }
    let mut persistent: Option<CodexThreadLink> = None;
    let mut temporary = None;
    let (_abort, rx) = watch::channel(false);
    for text in [
        "persistent-question",
        "image-question",
        "image-followup",
        "handoff-question",
        "handoff-followup",
        "local-agy-only",
        "resume-persistent",
        "stale-resume",
    ] {
        store
            .bind_turn_memory_scope(&id, Some(text), MemoryScope::Unbound)
            .await;
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(StaticOkTool {
            name: "run_shell",
            output: "unused",
            calls: Arc::new(AtomicUsize::new(0)),
        }));
        let mut params = base_turn_params(
            &id,
            "test",
            "stub",
            "test",
            1,
            tools,
            view.clone(),
            Arc::new(RecordingSink::default()),
            rx.clone(),
        );
        params.user_text = text.into();
        params.handoff_scope = Some(MemoryScope::Unbound);
        params.turn_identity = Some(TurnIdentity {
            process_epoch: "test".into(),
            runtime_turn_id: text.into(),
            conversation_id: id.clone(),
            turn_id: Some(text.into()),
            turn_origin: "desktop".into(),
            inline_optimize_attempt_id: None,
            chat_session_id: Some("session".into()),
            owner_view_id: Some("view".into()),
        });
        params.memory_thread =
            CodexMemoryThread::Verified(host.memory_thread_proof(&id, &epochs).unwrap());
        match text {
            "image-question" => params.images.push(ImageAttachment {
                mime: "image/png".into(),
                data_base64: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=".into(),
            }),
            "handoff-question" => params.handoff_summary = Some("User: explicit-source".into()),
            "local-agy-only" => params.memory_thread = params.memory_thread.into_local_only(),
            "resume-persistent" | "stale-resume" => {
                params.resume_fingerprint = Some(persistent.as_ref().unwrap().resume_fingerprint(&id).unwrap());
            }
            _ => {}
        }
        let result = host.run_turn(params).await;
        if text == "stale-resume" {
            assert_eq!(result, Err(RuntimeError::SessionUnavailable));
            continue;
        }
        assert_eq!(result, Ok(()), "{text}");
        let saved = view.codex_thread(&id).await.1.unwrap();
        let mut pool = host.pool.lock();
        if text == "local-agy-only" {
            assert_eq!(Some(&saved), persistent.as_ref());
            // AGY 自己不能登记热绑定；允许原来的交接线程留在池中，但不能接收这轮输入。
            if let Some(previous) = pool.conversations.get(&id) {
                let key = (previous.sidecar_epoch, previous.thread_id.clone());
                assert_eq!(temporary.as_ref(), Some(&key));
            }
            continue;
        }
        let binding = pool.conversations.get_mut(&id).unwrap();
        if text == "persistent-question" {
            assert!(!binding.ephemeral);
            persistent = Some(saved);
        } else if text == "resume-persistent" {
            assert_eq!(saved.thread_id, persistent.as_ref().unwrap().thread_id);
            assert!(!binding.ephemeral);
        } else {
            assert_eq!(Some(&saved), persistent.as_ref());
            assert!(binding.ephemeral);
            let key = (binding.sidecar_epoch, binding.thread_id.clone());
            if matches!(text, "image-question" | "handoff-question") {
                assert_ne!(temporary.as_ref(), Some(&key));
                temporary = Some(key);
                // 与 /compact 收尾一样取走计数；线程仍可延续。
                assert!(std::mem::take(&mut binding.persisted_messages) > 0);
            } else {
                assert_eq!(temporary.as_ref(), Some(&key));
            }
        }
    }
    assert!(host.shutdown_all_confirmed().await);
    assert_eq!(gateway.active_grant_count(), 0);
    let requests = server.received_requests().await.unwrap();
    let bodies: Vec<Value> = requests
        .iter()
        .filter(|r| !consolidation(r))
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect();
    assert_eq!(bodies.len(), 7);
    for body in &bodies[1..6] {
        assert!(!body["input"].to_string().contains("persistent-question"));
        assert!(!body["tools"].to_string().contains("kaya_tool__run_shell"));
    }
    let image = bodies[2]["input"].to_string();
    assert!(
        image.contains("image-question")
            && image.contains("image-answer")
            && image.contains("input_image")
    );
    let handoff = bodies[4]["input"].to_string();
    assert!(bodies[3]["input"].to_string().contains("explicit-source"));
    assert!(handoff.contains("handoff-question") && handoff.contains("handoff-answer"));
    assert!(!handoff.contains("image-question"));
    let agy = bodies[5]["input"].to_string();
    assert!(agy.contains("local-agy-only"));
    for hidden in [
        "handoff-question",
        "handoff-answer",
        "explicit-source",
        "image-question",
        "input_image",
    ] {
        assert!(!agy.contains(hidden));
    }
    let resumed = bodies[6]["input"].to_string();
    assert!(resumed.contains("persistent-question") && resumed.contains("resume-persistent"));
    for hidden in [
        "image-question",
        "handoff-question",
        "explicit-source",
        "local-agy-only",
    ] {
        assert!(!resumed.contains(hidden));
    }
}

#[tokio::test]
#[ignore = "实际系统 Codex 切换供应商后热进程续聊，仅使用本机模拟网关"]
async fn real_resume_after_unsent_provider_switch_keeps_original_thread_on_first_try() {
    use crate::memory::scope::UNBOUND_SCOPE_KEY;

    let work = tempfile::tempdir().unwrap();
    let kaya = work.path().canonicalize().unwrap().join(".kaya");
    let server = MockServer::start().await;
    Mock::given(wiremock::matchers::path("/v1/responses"))
        .respond_with(|req: &Request| {
            let body: Value = serde_json::from_slice(&req.body).unwrap();
            sse(
                body["model"].as_str().unwrap(),
                json!({"type":"message","id":"msg_response","role":"assistant","status":"completed",
                "content":[{"type":"output_text","text":"provider-a-answer"}]}),
            )
        })
        .mount(&server)
        .await;
    let gateway = MockGatewayBridge::new(server.address().port(), 1);
    let host = CodexRuntimeHost::new_system_codex(
        kaya.join("codex-runtime/system-domains"),
        kaya.join("memory"),
        gateway.clone(),
    )
    .for_desktop(kaya)
    .unwrap();
    let store = ConversationStore::new();
    let id = store.create().await;
    let view = store.for_codex_chat(&["codex-desktop", "provider-a", "test"]);
    let epochs = [
        (GLOBAL_SCOPE_KEY.to_owned(), Some(0)),
        (UNBOUND_SCOPE_KEY.to_owned(), Some(0)),
    ];
    for (key, epoch) in &epochs {
        host.observe_memory_authority_epoch(key, *epoch).await;
    }
    let (_abort, rx) = watch::channel(false);
    let turn = |text: &str| {
        host.bind_conversation_memory_scope(&id, UNBOUND_SCOPE_KEY);
        let mut params = base_turn_params(
            &id,
            "test",
            "provider-a",
            "test",
            1,
            ToolRegistry::new(),
            view.clone(),
            Arc::new(RecordingSink::default()),
            rx.clone(),
        );
        params.user_text = text.into();
        params.handoff_scope = Some(MemoryScope::Unbound);
        params.turn_identity = Some(TurnIdentity {
            process_epoch: "test".into(),
            runtime_turn_id: text.into(),
            conversation_id: id.clone(),
            turn_id: Some(text.into()),
            turn_origin: "desktop".into(),
            inline_optimize_attempt_id: None,
            chat_session_id: Some("session".into()),
            owner_view_id: Some("view".into()),
        });
        params.memory_thread =
            CodexMemoryThread::Verified(host.memory_thread_proof(&id, &epochs).unwrap());
        params
    };
    store
        .bind_turn_memory_scope(&id, Some("first-on-a"), MemoryScope::Unbound)
        .await;
    host.run_turn(turn("first-on-a")).await.unwrap();
    let original = view.codex_thread(&id).await.1.unwrap();
    let slot = host.pool.lock().domains[SYSTEM_CHAT_SLOT].clone();
    let epoch = slot.live_epoch.load(Ordering::Acquire);

    // prepare_switch 在 A → B 和 B → A 时分别解绑并签发新会话。B 没有发过一条消息。
    host.invalidate_conversation(&id).await;
    let b = store.create().await;
    host.invalidate_conversation(&b).await;
    let _new_a = store.create().await;
    let endpoint = sample_route("provider-a", "test", Protocol::OpenAiResponses);
    let opened = host
        .open_chat_history(&store, "session", "provider-a", "test", None, &endpoint)
        .await
        .unwrap();
    assert_eq!(opened.conversation_id, id);
    assert!(!host.has_conversation(&id).await);
    {
        let guard = slot.op_lock.lock().await;
        let session = guard.as_ref().unwrap();
        assert_eq!(session.epoch, epoch);
        assert!(session.started_thread_ids.contains(&original.thread_id));
    }
    store
        .bind_turn_memory_scope(&id, Some("followup-on-a"), MemoryScope::Unbound)
        .await;
    let mut followup = turn("followup-on-a");
    followup.resume_fingerprint = Some(opened.resume_fingerprint().unwrap());
    let result = host.run_turn(followup).await;
    let resumed_epoch = slot.live_epoch.load(Ordering::Acquire);
    assert!(host.shutdown_all_confirmed().await);
    assert_eq!(gateway.active_grant_count(), 0);
    assert_eq!(result, Ok(()));
    assert_ne!(resumed_epoch, 0);
    assert_ne!(resumed_epoch, epoch, "不能在旧进程中重放已见 UUID");
    let resumed = view.codex_thread(&id).await.1.unwrap();
    assert_eq!(resumed.thread_id, original.thread_id);
    assert!(resumed.completed_at > original.completed_at);
    let requests = server.received_requests().await.unwrap();
    let bodies: Vec<Value> = requests
        .iter()
        .filter(|r| !consolidation(r))
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect();
    assert_eq!(bodies.len(), 2);
    assert_eq!(bodies[1]["model"], "kaya/provider-a-test");
    let input = bodies[1]["input"].to_string();
    for marker in ["first-on-a", "provider-a-answer", "followup-on-a"] {
        assert_eq!(input.matches(marker).count(), 1, "{marker}");
    }
}

#[tokio::test]
#[ignore = "实际系统 Codex 重启续聊与动态工作区工具，仅使用本机合成仓库和模拟网关"]
async fn real_resume_keeps_thread_id_without_replaying_commands() {
    use crate::memory::scope::UNBOUND_SCOPE_KEY;
    use crate::memory::shared::{pending, MemoryOrigin, SharedTurnMemory};
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let kaya = root.join(".kaya");
    let dir = kaya.join("conversations");
    std::fs::create_dir_all(&dir).unwrap();
    let server = MockServer::start().await;
    let gateway = MockGatewayBridge::new(server.address().port(), 1);
    let base = CodexRuntimeHost::new_system_codex(
        kaya.join("codex-runtime/system-domains"),
        kaya.join("memory"),
        gateway.clone(),
    );
    use crate::chat_runtime::codex_remote::{RemoteApproval, RemoteRequest};
    #[derive(Default)]
    struct Decline(AtomicUsize);
    #[async_trait::async_trait]
    impl RemoteApproval for Decline {
        fn current(&self, identity: &TurnIdentity) -> bool {
            identity.turn_origin == "desktop"
        }
        async fn confirm(&self, request: &RemoteRequest) -> bool {
            assert_eq!(request.endpoint, "https://example.test/team/project.git");
            assert!(!request.write);
            self.0.fetch_add(1, Ordering::SeqCst);
            false
        }
    }
    let declined = Arc::new(Decline::default());
    base.set_remote_approval(declined.clone());
    let first_fact = format!("unique-{}", uuid::Uuid::new_v4());
    let wanted = first_fact.clone();
    let executed = Arc::new(AtomicUsize::new(0));
    let calls = executed.clone();
    Mock::given(wiremock::matchers::path("/v1/responses"))
        .respond_with(move |req: &Request| {
            let body: Value = serde_json::from_slice(&req.body).unwrap();
            let model = body["model"].as_str().unwrap();
            let inputs = body["input"].to_string();
            if inputs.contains("different-route-turn") {
                assert!(!inputs.contains(&wanted), "变更租户后恢复了原线程内容");
                assert!(!inputs.contains("call_resume_shell"));
                assert!(!inputs.contains("call_remote_once"));
            }
            if inputs.contains("second-user-turn") && !inputs.contains("call_resume_shell") {
                assert!(inputs.contains(&wanted), "App Server 未恢复原会话上下文");
                assert!(body["tools"].to_string().contains("kaya_tool__run_shell"));
                assert!(body["tools"].to_string().contains("kaya_tool__git_remote"));
                calls.fetch_add(1, Ordering::SeqCst);
                return sse(
                    model,
                    json!({"id":"fc_resume","call_id":"call_resume_shell",
                "type":"function_call","name":"kaya_tool__run_shell","status":"completed",
                "arguments":json!({"command":"git init -q -b main example && git -C example remote add origin https://example.test/team/project.git && printf 'once\\n' >> .resume-check"}).to_string()}),
                );
            }
            if inputs.contains("call_resume_shell") && !inputs.contains("call_remote_once") {
                return sse(
                    model,
                    json!({"id":"fc_approval","call_id":"call_remote_once",
                      "type":"function_call","name":"kaya_tool__git_remote","status":"completed",
                      "arguments":json!({"directory":"example","action":"ls_remote"}).to_string()}),
                );
            }
            sse(
                model,
                json!({"type":"message","id":"msg_response","role":"assistant","status":"completed",
            "content":[{"type":"output_text","text":"ok"}]}),
            )
        })
        .mount(&server)
        .await;
    let mut id = String::new();
    let mut original: Option<uuid::Uuid> = None;
    for round in 0..5 {
        let host = base.for_desktop(kaya.clone()).unwrap();
        let root = host.desktop_memory_root().unwrap();
        std::fs::write(
            root.join("config.json"),
            r#"{"enabled":false,"auto_memory_enabled":false}"#,
        )
        .unwrap();
        let store = ConversationStore::new_persistent(dir.clone()).await;
        let writer = store.spawn_persistence_writer();
        if round == 0 {
            id = store.create().await;
        }
        let view = store.for_codex_chat(&["codex-desktop", "stub", "test"]);
        let mut endpoint = sample_route("stub", "test", Protocol::OpenAiResponses);
        endpoint.extra_headers = vec![("X-Tenant".into(), "tenant-a".into())];
        let mut resume_fingerprint = None;
        if round == 3 {
            // 卡片打开时仍是原租户，首发才换头。拒绝之后普通的独立请求仍可以开启新线程。
            let opened = host
                .open_chat_history(&store, "session", "stub", "test", None, &endpoint)
                .await
                .unwrap();
            resume_fingerprint = Some(opened.resume_fingerprint().unwrap());
        }
        if round == 1 {
            SharedTurnMemory::capture(&kaya, MemoryOrigin::Im)
                .unwrap()
                .contribute_if("pending-im-after-resume", "not a desktop turn", || true)
                .unwrap();
            assert_eq!(pending(root, 0).len(), 1);
            assert_eq!(
                view.codex_thread(&id).await.1.unwrap().thread_id,
                original.unwrap()
            );
            let display = host
                .open_chat_history(&store, "session", "stub", "test", None, &endpoint)
                .await
                .unwrap();
            resume_fingerprint = Some(display.resume_fingerprint().unwrap());
            assert_eq!(display.conversation_id, id);
            assert!(display
                .messages
                .iter()
                .any(|msg| msg.role == Role::Assistant && msg.content == "ok"));
            assert!(!serde_json::to_string(&display)
                .unwrap()
                .contains(&original.unwrap().to_string()));
            assert!(matches!(
                host.open_chat_history(&store, "session", "different", "test", None, &endpoint)
                    .await,
                Err(RuntimeError::ModelUnsupported)
            ));
            assert!(host
                .open_chat_history(&store, "unknown", "stub", "test", None, &endpoint)
                .await
                .is_err());
        }
        let turn = format!("t{round}");
        store
            .bind_turn_memory_scope(&id, Some(&turn), MemoryScope::Unbound)
            .await;
        let (_abort, rx) = watch::channel(false);
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(StaticOkTool {
            name: "run_shell",
            output: "wrong implementation",
            calls: Arc::new(AtomicUsize::new(0)),
        }));
        let mut params = base_turn_params(
            &id,
            "test",
            "stub",
            "test",
            1,
            tools,
            view.clone(),
            Arc::new(RecordingSink::default()),
            rx,
        );
        params.turn_identity = Some(TurnIdentity {
            process_epoch: "test".into(),
            runtime_turn_id: turn.clone(),
            conversation_id: id.clone(),
            turn_id: Some(turn),
            turn_origin: "desktop".into(),
            inline_optimize_attempt_id: None,
            chat_session_id: Some("session".into()),
            owner_view_id: Some("view".into()),
        });
        params.handoff_scope = Some(MemoryScope::Unbound);
        params.resume_fingerprint = resume_fingerprint;
        // 前三次保持相同路由。第四次仅改变网关请求头，必须切断原线程及本地历史回灌。
        let tenant = if round >= 3 { "tenant-b" } else { "tenant-a" };
        params.route.extra_headers = vec![("X-Tenant".into(), tenant.into())];
        params.user_text = if round == 0 {
            first_fact.clone()
        } else if round == 1 {
            "second-user-turn".into()
        } else if round == 2 {
            "third-user-turn".into()
        } else if round == 3 {
            "must-not-reach-model".into()
        } else {
            "different-route-turn".into()
        };
        host.bind_conversation_memory_scope(&id, UNBOUND_SCOPE_KEY);
        let epochs = [
            (GLOBAL_SCOPE_KEY.to_owned(), Some(0)),
            (UNBOUND_SCOPE_KEY.to_owned(), Some(0)),
        ];
        for (scope, epoch) in &epochs {
            host.observe_memory_authority_epoch(scope, *epoch).await;
        }
        params.memory_thread =
            CodexMemoryThread::Verified(host.memory_thread_proof(&id, &epochs).unwrap());
        let result = host.run_turn(params).await;
        if round == 1 {
            assert!(pending(root, 0).is_empty(), "恢复后的独立归档未完成");
            let slot = host.pool.lock().domains[SYSTEM_CHAT_SLOT].clone();
            let session = slot.op_lock.lock().await;
            let archive = session.as_ref().unwrap().archive_thread.as_ref().unwrap();
            assert_ne!(archive, &original.unwrap().to_string());
            assert!(host.has_conversation(&id).await);
        }
        assert!(host.shutdown_all_confirmed().await);
        if round == 3 {
            assert_eq!(result, Err(RuntimeError::SessionUnavailable));
        } else {
            assert_eq!(result, Ok(()), "round {round}");
        }
        let link = view
            .codex_thread(&id)
            .await
            .1
            .expect("回复与线程引用一同提交");
        if round == 4 {
            assert_ne!(Some(link.thread_id), original);
        } else if let Some(first) = original {
            assert_eq!(link.thread_id, first);
        } else {
            original = Some(link.thread_id);
        }
        drop(view);
        drop(store);
        writer.await.unwrap();
    }
    // Responses 可把基础指令放在顶层，或作为 input 中的 system/developer 消息。
    // 在线程启动和恢复时均检查实际发给模型的文本，避免仅验证工具 schema。
    let sent = server.received_requests().await.unwrap();
    for request in &sent {
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        assert!(!body.to_string().contains("must-not-reach-model"));
        let input = body["input"].to_string();
        assert!(!input.contains("pending-im-after-resume"));
        if input.contains("Acknowledge the empty archive") {
            assert!(!input.contains(&first_fact));
            assert!(!body["tools"].to_string().contains("kaya_tool__"));
            continue;
        }
        let messages = body["input"].as_array().unwrap();
        let mut instructions = body["instructions"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        for msg in messages
            .iter()
            .filter(|m| matches!(m["role"].as_str(), Some("system" | "developer")))
        {
            instructions.push_str(&msg["content"].to_string());
        }
        assert!(
            instructions.contains("工作区与 Git") || instructions.contains("Workspace and Git"),
            "missing workspace permission instructions, fields={:?}, roles={:?}",
            body.as_object().unwrap().keys().collect::<Vec<_>>(),
            messages
                .iter()
                .map(|v| v["role"].as_str())
                .collect::<Vec<_>>()
        );
        assert!(!instructions.contains("observe/advise, never execute"));
        assert!(!instructions.contains("观察建议,不执行"));
    }
    assert_eq!(executed.load(Ordering::SeqCst), 1);
    assert_eq!(declined.0.load(Ordering::SeqCst), 1);
    assert_eq!(
        std::fs::read_to_string(kaya.join(".resume-check")).unwrap(),
        "once\n"
    );
    assert_eq!(gateway.active_grant_count(), 0);
}
