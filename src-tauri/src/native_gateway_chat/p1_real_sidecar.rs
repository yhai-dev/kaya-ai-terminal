//! G1 隔离验证。两种运行时使用同一回环模型与同一只读工具，Codex 走固定私有 sidecar。

use std::{
    borrow::Cow, collections::HashMap, panic::AssertUnwindSafe, path::PathBuf, sync::Arc,
    time::Duration,
};

use futures::FutureExt;
use kaya_core::chat_runtime::{codex_host::CodexTurnParams, RuntimeError};
use kaya_core::gateway::config;
use kaya_core::gateway::state::{AdapterKind, CatalogEntry, RouteSnapshot};
use kaya_core::llm::{
    agent::run_chat_loop,
    agent_events::LlmEventSink,
    conversation::ConversationStore,
    events::{LlmEvent, LlmEventEmitter},
    locale::Locale,
    scrub::ScrubLevel,
    tool_registry::{Tool, ToolError, ToolRegistry, ToolResult},
    types::Role,
};
use serde_json::{json, Value};
use tokio::sync::{watch, Mutex};
use wiremock::{matchers::method, matchers::path, Mock, MockServer, ResponseTemplate};

use crate::codex_runtime_tauri::CodexRuntimeState;

use super::*;

const PROVIDER: &str = "g1-fixture";
const MODEL: &str = "g1-fixture-model";
const TOOL: &str = "fixture_observation";
const USER_TEXT: &str = "Call the fixture observation tool once and report the result.";
const FINAL_TEXT: &str = "Fixture observation confirmed.";

struct FixtureObservation;

#[async_trait::async_trait]
impl Tool for FixtureObservation {
    fn name(&self) -> &str {
        TOOL
    }

    fn description(&self, _locale: Locale) -> Cow<'_, str> {
        "Read the fixture observation".into()
    }

    fn parameters_schema(&self, _locale: Locale) -> Value {
        json!({"type":"object", "properties":{}, "additionalProperties":false})
    }

    async fn execute(
        &self,
        _args: Value,
        _abort: watch::Receiver<bool>,
        _locale: Locale,
    ) -> Result<ToolResult, ToolError> {
        Ok(ToolResult {
            output: "fixture observation".into(),
            metadata: None,
        })
    }
}

#[derive(Default)]
struct RecordingSink(parking_lot::Mutex<Vec<LlmEvent>>);

impl LlmEventSink for RecordingSink {
    fn emit(&self, event: LlmEvent) {
        self.0.lock().push(event);
    }
}

fn fixture_response(body: &[u8]) -> ResponseTemplate {
    let body: Value = serde_json::from_slice(body).expect("fixture request JSON");
    if body["model"] != MODEL {
        return ResponseTemplate::new(400);
    }
    let messages = body["messages"].as_array().expect("Chat protocol messages");
    let (delta, finish) = if messages.iter().any(|entry| entry["role"] == "tool") {
        (json!({"role":"assistant", "content":FINAL_TEXT}), "stop")
    } else {
        let name = fixture_tool(&body);
        if name.is_none() {
            return ResponseTemplate::new(400);
        }
        (
            json!({"role":"assistant", "tool_calls":[{
                "index":0, "id":"call_fixture", "type":"function",
                "function":{"name":name, "arguments":"{}"}
            }]}),
            "tool_calls",
        )
    };
    let chunk = |delta: Value, reason: Value| {
        json!({"id":"chatcmpl-fixture", "object":"chat.completion.chunk", "created":1,
            "model":MODEL, "choices":[{"index":0, "delta":delta, "finish_reason":reason}]})
    };
    ResponseTemplate::new(200).set_body_raw(
        format!(
            "data: {}\n\ndata: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
            chunk(delta, Value::Null),
            chunk(json!({}), json!(finish)),
            json!({"id":"chatcmpl-fixture", "object":"chat.completion.chunk", "created":1, "model":MODEL,
                "choices":[], "usage":{"prompt_tokens":10,"completion_tokens":2,"total_tokens":12}}),
        ),
        "text/event-stream",
    )
}

fn fixture_tool(body: &Value) -> Option<&str> {
    body["tools"].as_array()?.iter().find_map(|tool| {
        let name = tool["function"]["name"].as_str()?;
        matches!(name, TOOL | "kaya_tool__fixture_observation").then_some(name)
    })
}

fn seed_catalog(gateway: &GatewayTauriState, origin: &str) {
    let route = EntryRoute {
        base_url: format!("{origin}/v1"),
        provider_id: PROVIDER.into(),
        model: MODEL.into(),
        route_id: format!("{PROVIDER}:{MODEL}"),
        alias: MODEL.into(),
        api_key: Some("fixture-api-key".into()),
        auth: RouteAuth::Bearer,
        protocol: Some(Protocol::OpenAiChat),
        ..EntryRoute::default()
    };
    let responses = EntryRoute {
        protocol: Some(Protocol::OpenAiResponses),
        adapter: Some(AdapterKind::ResponsesToChat),
        ..route.clone()
    };
    let entry = CatalogEntry {
        provider_id: PROVIDER.into(),
        model_id: MODEL.into(),
        slug: Some(MODEL.into()),
        routes: [
            (Protocol::OpenAiChat, route),
            (Protocol::OpenAiResponses, responses),
        ]
        .into(),
        ..CatalogEntry::default()
    };
    gateway.core.swap_snapshot(RouteSnapshot::assemble(
        HashMap::new(),
        HashMap::new(),
        [(format!("{PROVIDER}:{MODEL}"), entry)].into(),
        ScrubLevel::Strict,
        false,
        config::DEFAULT_STREAM_IDLE_TIMEOUT_SECS,
    ));
}

async fn assert_finished(store: &ConversationStore, id: &str, sink: &RecordingSink) {
    let messages = store.messages(id).await;
    assert!(messages
        .iter()
        .any(|row| row.role == Role::Tool && row.content == "fixture observation"));
    assert!(messages
        .iter()
        .any(|row| row.role == Role::Assistant && row.content == FINAL_TEXT));
    assert!(sink.0.lock().iter().any(|event| matches!(event,
        LlmEvent::ChatFinished { finish_reason, error: None, .. } if finish_reason == "stop")));
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires the locked macOS arm64 private sidecar under target/p0-private-sidecar"]
async fn g1_real_sidecar_and_native_share_model_read_only_tool_and_gateway_stop() {
    let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
    let sidecar = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../target/p0-private-sidecar/codex-app-server");
    let tmp = tempfile::tempdir().unwrap();
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(|request: &wiremock::Request| fixture_response(&request.body))
        .mount(&upstream)
        .await;
    config::save_config(
        tmp.path(),
        &config::GatewayConfig {
            port: 0,
            ..Default::default()
        },
    )
    .unwrap();
    let gateway = GatewayTauriState::new(tmp.path().to_path_buf(), "com.kaya.test.g1".into());
    gateway.core.set_app_log(false);
    gateway.core.set_audit(false);
    gateway.core.set_usage(false);
    gateway.core.set_privacy(false);
    gateway.start_live_listener_for_test().await.unwrap();
    seed_catalog(&gateway, &upstream.uri());

    let codex = CodexRuntimeState::with_sidecar_override(
        tmp.path().join("codex-home"),
        None,
        Some(sidecar),
        gateway.consumer_bridge(),
    );
    let host = codex.host();
    let verified = async {
        let spec = NativeChatRouteSpec::Library {
            provider_id: PROVIDER.into(),
            model: MODEL.into(),
        };
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(FixtureObservation));
        let store = ConversationStore::new();
        let native_id = store.create().await;
        let client =
            resolve_native_gateway_client_with_state(&gateway, spec, None, Some(&native_id))
                .await
                .unwrap()
                .client;
        let native_sink = Arc::new(RecordingSink::default());
        let request = ChatRequest::one_shot(
            MODEL.into(),
            USER_TEXT.into(),
            tools.definitions(Locale::En),
        );
        store
            .append_message(&native_id, request.messages[0].clone())
            .await;
        let (tx, rx) = watch::channel(false);
        let sender = Arc::new(tx);
        let (batch_tx, _batch_rx) = watch::channel(false);
        run_chat_loop(
            native_sink.clone(),
            client.clone(),
            store.clone(),
            tools.clone(),
            native_id.clone(),
            request.messages,
            request.tools,
            MODEL.into(),
            None,
            false,
            rx.clone(),
            LlmEventEmitter::new(),
            Arc::new(batch_tx),
            Arc::new(Mutex::new(HashMap::new())),
            sender.clone(),
            "g1-kaya".into(),
            false,
            upstream.uri(),
            String::new(),
            Locale::En,
            None,
            Arc::new(Mutex::new(HashMap::new())),
            None,
            false,
            false,
            false,
            None,
            None,
        )
        .await;
        assert_finished(&store, &native_id, &native_sink).await;

        let binding = codex
            .resolve_turn_route(&gateway, PROVIDER, MODEL)
            .await
            .unwrap();
        let codex_id = store.create().await;
        let codex_sink = Arc::new(RecordingSink::default());
        let codex_result = host
            .run_turn(CodexTurnParams {
                conversation_id: codex_id.clone(),
                resume_fingerprint: None,
                domain_key: "g1-domain".into(),
                user_text: USER_TEXT.into(),
                situation_prefix: None,
                images: Vec::new(),
                handoff_summary: None,
                handoff_scope: None,
                user_commit: parking_lot::Mutex::new(None),
                provider_id: binding.provider_id,
                model_id: binding.model_id,
                wire_model: binding.wire_model,
                protocol: binding.protocol,
                route: binding.route,
                route_revision: binding.route_revision,
                builtin_auth: None,
                paid_authority: Some(Arc::new(|send: &mut dyn FnMut()| {
                    send();
                    true
                })),
                thinking_enabled: false,
                read_only_report: false,
                host_turn: false,
                must_reply: false,
                locale: Locale::En,
                reply_language: Locale::En,
                tools,
                conversations: store.clone(),
                base_instructions: "Use the provided fixture tool for the user request.".into(),
                developer_instructions: String::new(),
                memory_thread: Default::default(),
                turn_identity: None,
                native_options: Default::default(),
                caller_window_label: None,
                sink: codex_sink.clone(),
                abort_rx: rx.clone(),
            })
            .await;
        if let Err(error) = codex_result {
            let finish_code = codex_sink.0.lock().iter().find_map(|event| match event {
                LlmEvent::ChatFinished { error, .. } => error.clone(),
                _ => None,
            });
            let upstream_cases = upstream
                .received_requests()
                .await
                .unwrap()
                .iter()
                .map(|request| {
                    let body: Value = serde_json::from_slice(&request.body).unwrap();
                    let result = body["messages"]
                        .as_array()
                        .is_some_and(|items| items.iter().any(|item| item["role"] == "tool"));
                    (
                        body["model"] == MODEL,
                        fixture_tool(&body).is_some(),
                        result,
                    )
                })
                .collect::<Vec<_>>();
            panic!("fixture Codex path failed: {error:?}, finish={finish_code:?}, upstream model/tool/result={upstream_cases:?}");
        }
        assert_finished(&store, &codex_id, &codex_sink).await;

        let sent = upstream.received_requests().await.unwrap().len();
        assert_eq!(
            sent, 4,
            "each runtime sends a tool call and a final synthesis"
        );
        gateway.stop_live_listener_for_test().await;
        assert!(client
            .stream_chat(
                ChatRequest::one_shot(MODEL.into(), USER_TEXT.into(), vec![]),
                rx
            )
            .await
            .is_err());
        assert_eq!(
            codex
                .resolve_turn_route(&gateway, PROVIDER, MODEL)
                .await
                .unwrap_err(),
            format!("codex_runtime:{}", RuntimeError::GatewayUnavailable.code())
        );
        assert_eq!(upstream.received_requests().await.unwrap().len(), sent);
    };
    let result = tokio::time::timeout(
        Duration::from_secs(25),
        AssertUnwindSafe(verified).catch_unwind(),
    )
    .await;
    host.shutdown_all().await;
    if let Err(panic) = result.expect("real G1 fixture timeout") {
        std::panic::resume_unwind(panic);
    }
}

// P2：仍使用真实私有 sidecar 与生产网关，仅模型上游为隔离回环夹具。
struct FixturePermit(parking_lot::Mutex<bool>);

impl kaya_core::gateway::supervisor_budget::SupervisorPermit for FixturePermit {
    fn is_current(&self) -> bool {
        *self.0.lock()
    }

    fn with_current(&self, send: &mut dyn FnMut()) -> bool {
        let current = self.0.lock();
        if *current {
            send();
            true
        } else {
            false
        }
    }
}

fn p2_response(request: &wiremock::Request) -> ResponseTemplate {
    let body: Value = serde_json::from_slice(&request.body).unwrap();
    let raw = String::from_utf8_lossy(&request.body);
    let messages = body["messages"].as_array().unwrap();
    eprintln!(
        "p2 upstream request: model={} tools={} has_tool_result={}",
        body["model"],
        body["tools"].as_array().map_or(0, Vec::len),
        messages.iter().any(|m| m["role"] == "tool")
    );
    eprintln!(
        "p2 upstream tool names/types: {:?}",
        body["tools"].as_array().map(|items| items
            .iter()
            .map(|tool| (
                tool["type"].as_str().unwrap_or(""),
                tool["function"]["name"].as_str().unwrap_or("")
            ))
            .collect::<Vec<_>>())
    );
    let supervisor_tool = body["tools"].as_array().and_then(|tools| {
        tools.iter().find_map(|tool| {
            let name = tool["function"]["name"].as_str()?;
            name.ends_with("supervisor_snapshot")
                .then_some(name.to_string())
        })
    });
    // 主 Chat 不注册 Supervisor 工具，复用 G1 的只读工具夹具。
    if supervisor_tool.is_none() && !raw.contains("p2-supervisor") {
        return fixture_response(&request.body);
    }
    if (raw.contains("p2-cap") || raw.contains("p2-retry"))
        && body["stream_options"]["include_usage"] == true
    {
        return ResponseTemplate::new(400);
    }
    let has_result = messages.iter().any(|message| message["role"] == "tool");
    let (delta, finish) = if has_result {
        (
            json!({"role":"assistant", "content":r#"{"facts":["observed"],"inference":null,"blocker":null,"next_step":null,"user_action":null}"#}),
            "stop",
        )
    } else {
        let Some(name) = supervisor_tool else {
            return ResponseTemplate::new(400);
        };
        (
            json!({"role":"assistant", "tool_calls":[{"index":0,"id":"call_supervisor","type":"function","function":{"name":name,"arguments":"{}"}}]}),
            "tool_calls",
        )
    };
    let chunk = |delta: Value, reason: Value| json!({"id":"chatcmpl-p2","object":"chat.completion.chunk","created":1,"model":MODEL,"choices":[{"index":0,"delta":delta,"finish_reason":reason}]});
    let usage = if raw.contains("p2-cap") {
        String::new()
    } else {
        format!(
            "data: {}\n\n",
            json!({"id":"chatcmpl-p2","object":"chat.completion.chunk","created":1,"model":MODEL,"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":2,"total_tokens":12}})
        )
    };
    let response = ResponseTemplate::new(200).set_body_raw(
        format!(
            "data: {}\n\ndata: {}\n\n{}data: [DONE]\n\n",
            chunk(delta, Value::Null),
            chunk(json!({}), json!(finish)),
            usage
        ),
        "text/event-stream",
    );
    if raw.contains("p2-busy") {
        response.set_delay(Duration::from_secs(600))
    } else if raw.contains("p2-revoke") {
        response.set_delay(Duration::from_secs(2))
    } else {
        response
    }
}

fn p2_budget(max_tokens: u64) -> Arc<kaya_core::gateway::supervisor_budget::SupervisorBudget> {
    use kaya_core::gateway::supervisor_budget::{SupervisorBudget, SupervisorBudgetLimits};
    SupervisorBudget::new(SupervisorBudgetLimits {
        max_tokens,
        max_nanousd: max_tokens * 2,
        max_input_per_attempt: 2048,
        max_output_per_attempt: 128,
        input_nanousd_per_token: 1,
        output_nanousd_per_token: 1,
    })
    .unwrap()
}

fn p2_supervisor_turn(
    route: &crate::codex_runtime_tauri::ResolvedCodexRoute,
    id: uuid::Uuid,
    label: &str,
    budget: Arc<kaya_core::gateway::supervisor_budget::SupervisorBudget>,
    permit: Arc<FixturePermit>,
    abort_rx: watch::Receiver<bool>,
) -> kaya_core::chat_runtime::codex_host::SupervisorCodexTurn {
    use kaya_core::chat_runtime::codex_host::{SupervisorCodexRoute, SupervisorCodexTurn};
    SupervisorCodexTurn {
        relation_id: id,
        owner_epoch: 1,
        task_revision: 1,
        route: SupervisorCodexRoute {
            route: route.route.clone(),
            revision: route.route_revision,
            context_upper: 2048,
        },
        locale: Locale::En,
        context: format!("p2-supervisor {label}"),
        snapshot: Arc::new(|| Some("fixture observation".into())),
        budget,
        permit,
        expires_ms: kaya_core::gateway::supervisor_budget::monotonic_ms() + 900_000,
        abort_rx,
    }
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires the locked macOS arm64 private sidecar under target/p0-private-sidecar"]
async fn p2_real_sidecar_supervisor_budget_revocation_and_foreground_capacity() {
    let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
    let sidecar = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../target/p0-private-sidecar/codex-app-server");
    let tmp = tempfile::tempdir().unwrap();
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(p2_response)
        .mount(&upstream)
        .await;
    config::save_config(
        tmp.path(),
        &config::GatewayConfig {
            port: 0,
            ..Default::default()
        },
    )
    .unwrap();
    let gateway = GatewayTauriState::new(tmp.path().to_path_buf(), "com.kaya.test.p2".into());
    gateway.core.set_app_log(false);
    gateway.core.set_audit(false);
    gateway.core.set_usage(false);
    gateway.core.set_privacy(false);
    gateway.start_live_listener_for_test().await.unwrap();
    seed_catalog(&gateway, &upstream.uri());
    let codex = CodexRuntimeState::with_sidecar_override(
        tmp.path().join("codex-home"),
        None,
        Some(sidecar),
        gateway.consumer_bridge(),
    );
    let host = codex.host();
    let verified = async {
        let route = codex
            .resolve_turn_route(&gateway, PROVIDER, MODEL)
            .await
            .unwrap();
        let (_tx, rx) = watch::channel(false);
        let mut busy = Vec::new();
        let mut cancellations = Vec::new();
        for _ in 0..3 {
            let (cancel, cancel_rx) = watch::channel(false);
            let request = p2_supervisor_turn(
                &route,
                uuid::Uuid::new_v4(),
                "p2-busy",
                p2_budget(20_000),
                Arc::new(FixturePermit(parking_lot::Mutex::new(true))),
                cancel_rx,
            );
            let worker = host.clone();
            busy.push(tokio::spawn(async move {
                worker.run_supervisor_turn(request).await
            }));
            cancellations.push(cancel);
        }
        loop {
            if upstream.received_requests().await.unwrap().len() >= 3 {
                break;
            }
            if let Some(done) = busy.iter().position(|job| job.is_finished()) {
                let outcome = busy.swap_remove(done).await;
                panic!(
                    "busy supervisor task exited early (upstream received {}): {outcome:?}",
                    upstream.received_requests().await.unwrap().len()
                );
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(host.active_domain_count(), 3);
        assert!(busy.iter().all(|job| !job.is_finished()));
        let store = ConversationStore::new();
        let id = store.create().await;
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(FixtureObservation));
        let sink = Arc::new(RecordingSink::default());
        host.run_turn(CodexTurnParams {
            conversation_id: id.clone(),
            resume_fingerprint: None,
            domain_key: "p2-main".into(),
            user_text: USER_TEXT.into(),
            situation_prefix: None,
            images: Vec::new(),
            handoff_summary: None,
            handoff_scope: None,
            user_commit: parking_lot::Mutex::new(None),
            provider_id: route.provider_id.clone(),
            model_id: route.model_id.clone(),
            wire_model: route.wire_model.clone(),
            protocol: route.protocol,
            route: route.route.clone(),
            route_revision: route.route_revision,
            builtin_auth: None,
            paid_authority: Some(Arc::new(|send: &mut dyn FnMut()| {
                send();
                true
            })),
            thinking_enabled: false,
            read_only_report: false,
            host_turn: false,
            must_reply: false,
            locale: Locale::En,
            reply_language: Locale::En,
            tools,
            conversations: store.clone(),
            base_instructions: "Use the provided fixture tool for the user request.".into(),
            developer_instructions: String::new(),
            memory_thread: Default::default(),
            turn_identity: None,
            native_options: Default::default(),
            caller_window_label: None,
            sink: sink.clone(),
            abort_rx: rx.clone(),
        })
        .await
        .unwrap();
        assert_finished(&store, &id, &sink).await;
        assert_eq!(host.active_domain_count(), 4);
        assert_eq!(upstream.received_requests().await.unwrap().len(), 5);
        assert!(
            busy.iter().all(|job| !job.is_finished()),
            "main Chat completed while all three Supervisor turns were in flight"
        );
        for cancel in cancellations {
            cancel.send_replace(true);
        }
        for job in busy {
            assert!(job.await.unwrap().is_err());
        }

        let stable_id = uuid::Uuid::new_v4();
        let stable_budget = p2_budget(20_000);
        let stable_permit = Arc::new(FixturePermit(parking_lot::Mutex::new(true)));
        let report = host
            .run_supervisor_turn(p2_supervisor_turn(
                &route,
                stable_id,
                "normal",
                stable_budget.clone(),
                stable_permit.clone(),
                rx.clone(),
            ))
            .await
            .unwrap();
        assert!(report.contains("observed"));
        assert_eq!(upstream.received_requests().await.unwrap().len(), 7);

        let capped = p2_budget(2048 + 128);
        let result = host
            .run_supervisor_turn(p2_supervisor_turn(
                &route,
                uuid::Uuid::new_v4(),
                "p2-cap",
                capped.clone(),
                Arc::new(FixturePermit(parking_lot::Mutex::new(true))),
                rx.clone(),
            ))
            .await;
        assert!(
            result.is_err(),
            "400 compatibility retry must exceed the retained first reservation"
        );
        assert_eq!(upstream.received_requests().await.unwrap().len(), 8);
        assert_eq!(capped.spent().tokens, 2048 + 128);
        let cap_requests = upstream.received_requests().await.unwrap();
        let capped_wire: Value = serde_json::from_slice(&cap_requests[7].body).unwrap();
        assert_eq!(capped_wire["stream_options"]["include_usage"], true);

        // 同一 relation 与 budget 保持原 sidecar/thread；这次允许兼容重试，
        // 证明两个试次都真实到达回环上游，并由模型请求历史证明线程复用。
        let report = host
            .run_supervisor_turn(p2_supervisor_turn(
                &route,
                stable_id,
                "p2-retry",
                stable_budget,
                stable_permit,
                rx.clone(),
            ))
            .await
            .unwrap();
        assert!(report.contains("observed"));
        let retry_requests = upstream.received_requests().await.unwrap();
        assert_eq!(retry_requests.len(), 10);
        let first_retry: Value = serde_json::from_slice(&retry_requests[8].body).unwrap();
        let second_retry: Value = serde_json::from_slice(&retry_requests[9].body).unwrap();
        assert_eq!(first_retry["stream_options"]["include_usage"], true);
        assert!(second_retry.get("stream_options").is_none());
        assert!(first_retry["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["role"] == "tool"));

        let permit = Arc::new(FixturePermit(parking_lot::Mutex::new(true)));
        let request = p2_supervisor_turn(
            &route,
            uuid::Uuid::new_v4(),
            "p2-revoke",
            p2_budget(20_000),
            permit.clone(),
            rx,
        );
        let turn = host.run_supervisor_turn(request);
        tokio::pin!(turn);
        let revocation = async {
            loop {
                if upstream.received_requests().await.unwrap().len() >= 11 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            *permit.0.lock() = false;
        };
        let (result, ()) = tokio::join!(turn, revocation);
        assert!(result.is_err());
        assert_eq!(
            upstream.received_requests().await.unwrap().len(),
            11,
            "revocation after first send forbids subsequent sends"
        );
        let requests = upstream.received_requests().await.unwrap();
        for request in requests
            .iter()
            .filter(|request| String::from_utf8_lossy(&request.body).contains("p2-supervisor"))
        {
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            assert!(body["max_tokens"]
                .as_u64()
                .is_some_and(|value| value > 0 && value <= 128));
            let tools = body["tools"].as_array().expect("Supervisor tool list");
            assert_eq!(tools.len(), 1);
            assert_eq!(tools[0]["type"], "function");
            assert_eq!(
                tools[0]["function"]["name"],
                "kaya_tool__supervisor_snapshot"
            );
        }
    };
    let result = tokio::time::timeout(
        Duration::from_secs(900),
        AssertUnwindSafe(verified).catch_unwind(),
    )
    .await;
    host.shutdown_all().await;
    if let Err(panic) = result.expect("real P2 fixture timeout") {
        std::panic::resume_unwind(panic);
    }
}
