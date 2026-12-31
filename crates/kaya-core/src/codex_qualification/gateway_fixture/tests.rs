use super::*;
use crate::codex_qualification::affinity::{reasoning_replay, ReasoningReplay};
use crate::codex_qualification::tracked_serve::duplicate_handle;
use crate::gateway::consumer_capability::{
    self, consumer_token_key, new_scope_id, ConsumerGrant, ConsumerGrantRequest,
    ConsumerInstallError, ConsumerKind,
};
use crate::gateway::qualification_budget::AttemptTotals;
use crate::gateway::request_log::{self, RequestEvent, RequestEventFilter};
use crate::gateway::server::ConsumerGateRejectReason;
use crate::net::proxy_test_support::ProxyRuntimeTestGuard;
use crate::process::identity::ProcessIdentity;
use futures::FutureExt;
use peer::{ARGUMENTS, CALL_ID, DELTA, HALF, HISTORY, OUTPUT, PENDING, QUESTION, TOOL, TRANSPORT};
use serde_json::{json, Value};
use std::os::fd::AsRawFd as _;
use std::panic::{resume_unwind, AssertUnwindSafe};
use std::path::Path;
use std::sync::atomic::Ordering::Relaxed;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const RESPONSE_LIMIT: usize = 16 * 1024;
const WIRES: [WireProtocol; 2] = [WireProtocol::Responses, WireProtocol::ChatCompletions];

fn route(protocol: WireProtocol) -> RouteIdentity {
    RouteIdentity {
        provider_id: match protocol {
            WireProtocol::Responses => "qualification-native",
            WireProtocol::ChatCompletions => "qualification-chat",
            WireProtocol::Anthropic => "qualification-anthropic",
        }
        .into(),
        model_id: "qualification-model".into(),
        protocol,
    }
}

#[tokio::test(flavor = "current_thread")]
async fn starts_only_fixed_loopback_fixture() {
    let _proxy = ProxyRuntimeTestGuard::new();
    let fixture = GatewayFixture::start(route(WireProtocol::Responses), UpstreamScenario::Success)
        .await
        .expect("fixed synthetic route must start");
    let address = fixture.endpoint();
    fixture.stop().await.expect("fixture must drain");
    assert!(address.ip() == Ipv4Addr::LOCALHOST && address.port() != 0);
}

/// I2：前门 accepted 计数是**真实 TCP accept** 级，不是合成上游收单数 ——
/// 只建连、不发请求时它必须增长，而 `upstream_seen` 必须保持不变。
#[tokio::test(flavor = "current_thread")]
async fn front_door_accepted_counts_real_connections_not_synthetic_upstream() {
    let _proxy = ProxyRuntimeTestGuard::new();
    let fixture = GatewayFixture::start(route(WireProtocol::Responses), UpstreamScenario::Success)
        .await
        .expect("fixed synthetic route must start");
    let baseline_front = fixture.front_door_accepted_for_test();
    let baseline_upstream = fixture.upstream_seen();
    let socket = TcpStream::connect(fixture.endpoint())
        .await
        .expect("synthetic front-door connect");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while fixture.front_door_accepted_for_test() != baseline_front + 1 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "front-door accept must be counted"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        fixture.upstream_seen(),
        baseline_upstream,
        "a bare TCP connect must not count as a synthetic upstream request"
    );
    drop(socket);
    tokio::time::sleep(Duration::from_millis(50)).await;
    fixture.stop().await.expect("fixture must drain");
}

#[tokio::test(flavor = "current_thread")]
async fn rejects_anthropic_and_undeclared_tuples() {
    let _proxy = ProxyRuntimeTestGuard::new();
    let mut wrong_model = route(WireProtocol::Responses);
    wrong_model.model_id.push_str("-other");
    let mut wrong_wire = route(WireProtocol::ChatCompletions);
    wrong_wire.protocol = WireProtocol::Responses;
    for identity in [route(WireProtocol::Anthropic), wrong_model, wrong_wire] {
        match GatewayFixture::start(identity, UpstreamScenario::Success).await {
            Err(error) => assert_eq!(error, ProbeError::FixtureRoute),
            Ok(fixture) => {
                fixture.stop().await.expect("fixture must drain");
                panic!("undeclared route started a fixture");
            }
        }
    }
}

fn run(
    wire: WireProtocol,
    scenario: UpstreamScenario,
    observe: bool,
    test: impl AsyncFnOnce(&GatewayFixture, Option<&Path>),
) {
    let _proxy = ProxyRuntimeTestGuard::new();
    let dir = observe.then(|| {
        let builder = tempfile::Builder::new();
        #[cfg(unix)]
        let builder = {
            use std::os::unix::fs::PermissionsExt;
            let mut builder = builder;
            builder.permissions(std::fs::Permissions::from_mode(0o700));
            builder
        };
        builder.tempdir().expect("private observation directory")
    });
    // 生产观察器异步落盘；runtime 结束后才删除临时目录，避免晚到写入重建目录。
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("fixture runtime");
    runtime.block_on(async {
        let fixture = GatewayFixture::start(route(wire), scenario)
            .await
            .expect("fixed synthetic route must start");
        let path = dir.as_ref().map(tempfile::TempDir::path);
        let (body, cleanup) = run_with_drain(fixture, async |fixture| {
            if let Some(path) = path {
                fixture.state.set_privacy_dir(path.to_owned());
                fixture.state.set_privacy(true);
            }
            test(fixture, path).await;
        })
        .await;
        cleanup.expect("fixture cleanup failed after test body");
        if let Err(panic) = body {
            resume_unwind(panic);
        }
    });
}

async fn run_with_drain(
    fixture: GatewayFixture,
    test: impl AsyncFnOnce(&GatewayFixture),
) -> (std::thread::Result<()>, Result<(), ProbeError>) {
    let body = AssertUnwindSafe(async { test(&fixture).await })
        .catch_unwind()
        .await;
    (body, fixture.stop().await)
}

fn request(input: Value, stream: bool) -> Value {
    json!({"model":"kaya/qualification-fixture","input":input,"stream":stream})
}

fn question(text: &str) -> Value {
    json!([peer::message("user", text)])
}

fn with_tool(input: Value) -> Value {
    let mut body = request(input, true);
    body["tools"] = json!([{"type":"function","name":TOOL,"parameters":peer::parameters()}]);
    body
}

async fn post(fixture: &GatewayFixture, path: &str, body: Value) -> reqwest::Response {
    reqwest::Client::builder()
        .no_proxy()
        .http1_only()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .timeout(WAIT)
        .build()
        .unwrap_or_else(|_| panic!("synthetic client creation failed"))
        .post(format!("http://{}{path}", fixture.endpoint()))
        .header("x-api-key", PLACEHOLDER)
        .json(&body)
        .send()
        .await
        .unwrap_or_else(|_| panic!("synthetic gateway request failed"))
}

async fn read_body(mut response: reqwest::Response) -> Vec<u8> {
    let mut result = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .unwrap_or_else(|_| panic!("synthetic gateway body read failed"))
    {
        assert!(
            chunk.len() <= RESPONSE_LIMIT - result.len(),
            "synthetic response exceeded body limit"
        );
        result.extend_from_slice(&chunk);
    }
    result
}

async fn json_body(response: reqwest::Response, status: u16) -> Value {
    let code = response.status();
    let bytes = read_body(response).await;
    assert_eq!(code.as_u16(), status);
    serde_json::from_slice(&bytes).unwrap_or_else(|_| panic!("invalid synthetic JSON response"))
}

struct Events(Vec<Value>);

impl Events {
    async fn read(response: reqwest::Response) -> Self {
        Self::read_with_prefix(response, &[]).await
    }

    async fn read_with_prefix(response: reqwest::Response, prefix: &[u8]) -> Self {
        let status = response.status();
        let is_sse = response
            .headers()
            .get("content-type")
            .is_some_and(|value| value == "text/event-stream");
        let tail = read_body(response).await;
        assert!(prefix.len() <= RESPONSE_LIMIT - tail.len());
        let bytes = if prefix.is_empty() {
            tail
        } else {
            [prefix, tail.as_slice()].concat()
        };
        assert_eq!(status.as_u16(), 200);
        assert!(is_sse, "expected Responses SSE");
        let text = std::str::from_utf8(&bytes)
            .unwrap_or_else(|_| panic!("invalid synthetic SSE UTF-8"))
            .replace("\r\n", "\n");
        let mut events = Vec::new();
        // SSE 只能按明确空行提交事件。未闭合的末帧不算终局。
        for frame in text
            .split_inclusive("\n\n")
            .filter_map(|frame| frame.strip_suffix("\n\n"))
        {
            let lines = frame.lines().filter_map(|line| line.strip_prefix("data:"));
            let data = lines.collect::<Vec<_>>().join("\n");
            if data.is_empty() {
                continue;
            }
            let value: Value = serde_json::from_str(&data)
                .unwrap_or_else(|_| panic!("invalid complete Responses SSE frame"));
            let event = frame
                .lines()
                .find_map(|line| line.strip_prefix("event:"))
                .map(str::trim);
            assert!(
                event.is_some() && event == value["type"].as_str(),
                "Responses SSE event and payload types disagree"
            );
            events.push(value);
        }
        Self(events)
    }

    fn count(&self, kind: &str) -> usize {
        self.0.iter().filter(|event| event["type"] == kind).count()
    }

    fn has_delta(&self) -> bool {
        self.0
            .iter()
            .any(|event| event["type"] == "response.output_text.delta" && event["delta"] == DELTA)
    }

    fn completed(&self) {
        assert_eq!(self.count("response.completed"), 1, "completion count");
        assert_eq!(self.count("response.failed"), 0, "failure count");
        assert!(
            self.0
                .last()
                .is_some_and(|event| event["type"] == "response.completed"
                    && event["response"]["status"] == "completed"),
            "explicit successful terminal must be last"
        );
    }

    fn failed(&self) {
        assert_eq!(self.count("response.completed"), 0, "completion count");
        assert_eq!(self.count("response.failed"), 1, "failure count");
        assert!(
            self.0
                .last()
                .is_some_and(|event| event["type"] == "response.failed"
                    && event["response"]["status"] == "failed"),
            "explicit failed terminal must be last"
        );
    }
}

fn assert_calls(fixture: &GatewayFixture, expected: usize) {
    let reserved = fixture.state.qualification_budget().unwrap().reserved();
    let received = fixture.seen.received.load(Relaxed);
    let matched = fixture.seen.matched.load(Relaxed);
    assert_eq!(
        (reserved, received, matched),
        (expected, expected, expected),
        "(budget reservations, peer HTTP receipts, peer path/model/wire/shape matches)"
    );
}

async fn observation(dir: &Path) -> RequestEvent {
    tokio::time::timeout(WAIT, async {
        loop {
            let events = request_log::events(dir, &RequestEventFilter::default())
                .unwrap_or_else(|_| panic!("synthetic observation read failed"));
            // writer 未公开 join；这里只等首条，不能断言最终条数。
            if let Some(event) = events.into_iter().next() {
                return event;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("synthetic request event not written")
}

fn assert_outcome(event: &RequestEvent, outcome: &str) {
    assert_eq!(event.upstream_status, Some(200));
    assert!(event.stream);
    let actual = match event.outcome.as_str() {
        "completed" => "completed",
        "upstream_error" => "upstream_error",
        "client_aborted" => "client_aborted",
        _ => "other",
    };
    assert_eq!(actual, outcome, "zero-content request event outcome");
}

#[test]
fn gateway_protocol_matrix_success_has_one_explicit_terminal() {
    for wire in WIRES {
        run(
            wire,
            UpstreamScenario::Success,
            true,
            async |fixture, dir| {
                let response = post(fixture, RESPONSES, request(question(QUESTION), true)).await;
                let events = Events::read(response).await;
                assert_calls(fixture, 1);
                assert!(events.has_delta(), "missing synthetic content delta");
                events.completed();
                assert_outcome(&observation(dir.unwrap()).await, "completed");
            },
        );
    }
}

#[test]
fn gateway_protocol_matrix_tool_roundtrip_replays_complete_followup() {
    for wire in WIRES {
        run(
            wire,
            UpstreamScenario::ToolRoundtrip,
            false,
            async |fixture, _| {
                let response = post(fixture, RESPONSES, with_tool(question(QUESTION))).await;
                let first = Events::read(response).await;
                assert_calls(fixture, 1);
                first.completed();
                let calls: Vec<_> = first
                    .0
                    .iter()
                    .filter(|e| {
                        e["type"] == "response.output_item.done"
                            && e["item"]["type"] == "function_call"
                    })
                    .collect();
                assert_eq!(calls.len(), 1, "completed function call count");
                let call = &calls[0]["item"];
                let call_id = call["call_id"].as_str().expect("missing function call id");
                assert!(
                    call_id == CALL_ID && call["name"] == TOOL && call["arguments"] == ARGUMENTS,
                    "unexpected function call identity or arguments"
                );
                let next = json!([
                    peer::message("user", QUESTION),
                    call,
                    {"type":"function_call_output","call_id":call_id,"output":OUTPUT}
                ]);
                let response = post(fixture, RESPONSES, with_tool(next)).await;
                let second = Events::read(response).await;
                assert_calls(fixture, 2);
                assert!(second.has_delta(), "missing post-tool content delta");
                second.completed();
            },
        );
    }
}

#[test]
fn gateway_protocol_matrix_http_200_explicit_error_is_not_success() {
    for wire in WIRES {
        run(wire, UpstreamScenario::Error, true, async |fixture, dir| {
            let response = post(fixture, RESPONSES, request(question(QUESTION), true)).await;
            let events = Events::read(response).await;
            assert_calls(fixture, 1);
            events.failed();
            assert_outcome(&observation(dir.unwrap()).await, "upstream_error");
        });
    }
}

#[test]
fn gateway_protocol_matrix_transport_break_is_not_success() {
    for wire in WIRES {
        run(
            wire,
            UpstreamScenario::Truncated,
            true,
            async |fixture, dir| {
                let mut response =
                    post(fixture, RESPONSES, request(question(TRANSPORT), true)).await;
                let first = response
                    .chunk()
                    .await
                    .expect("read first downstream body chunk")
                    .expect("missing body before upstream transport break");
                fixture.stream_error.send_replace(true);
                let events = Events::read_with_prefix(response, &first).await;
                assert_calls(fixture, 1);
                assert_eq!(
                    fixture.state.upstream_counters(),
                    (0, 1),
                    "expected one stream transport error and no idle timeout"
                );
                assert!(events.has_delta(), "missing delta before transport break");
                assert_eq!(events.count("response.incomplete"), 0);
                let terminal = events.0.last().unwrap();
                if wire == WireProtocol::Responses {
                    // 该原生 delta 无 response id，网关发送独立的 error 事件。
                    assert_eq!(events.count("response.completed"), 0);
                    assert_eq!(events.count("response.failed"), 0);
                    assert_eq!(events.count("error"), 1);
                    assert_eq!(terminal["type"], "error");
                    assert_eq!(terminal["code"], "kaya_gateway_upstream_idle");
                } else {
                    events.failed();
                    assert_eq!(events.count("error"), 0);
                    let created = &events.0[0];
                    assert_eq!(created["type"], "response.created");
                    assert!(created["response"]["id"].is_string());
                    assert_eq!(terminal["response"]["id"], created["response"]["id"]);
                    assert_eq!(
                        terminal["response"]["error"]["type"],
                        "kaya_gateway_upstream_idle"
                    );
                }
                assert_outcome(&observation(dir.unwrap()).await, "upstream_error");
            },
        );
    }
}

#[test]
fn adapter_half_frame_is_not_success() {
    run(
        WireProtocol::ChatCompletions,
        UpstreamScenario::Truncated,
        true,
        async |fixture, dir| {
            let response = post(fixture, RESPONSES, request(question(HALF), true)).await;
            let events = Events::read(response).await;
            assert_calls(fixture, 1);
            assert_eq!(
                fixture.state.upstream_counters(),
                (0, 0),
                "HTTP body must complete"
            );
            assert!(events.has_delta(), "missing delta preceding half frame");
            events.failed();
            assert_outcome(&observation(dir.unwrap()).await, "upstream_error");
        },
    );
}

#[test]
fn adapter_clean_eof_wire_does_not_complete() {
    run(
        WireProtocol::ChatCompletions,
        UpstreamScenario::Truncated,
        false,
        async |fixture, _| {
            let response = post(fixture, RESPONSES, request(question(QUESTION), true)).await;
            let events = Events::read(response).await;
            assert_calls(fixture, 1);
            assert_eq!(
                fixture.state.upstream_counters(),
                (0, 0),
                "HTTP body must complete"
            );
            assert!(events.has_delta(), "valid initial delta did not arrive");
            events.failed();
            assert_eq!(events.count("response.output_item.done"), 0, "done count");
        },
    );
}

#[test]
fn adapter_clean_eof_observation_is_upstream_error() {
    run(
        WireProtocol::ChatCompletions,
        UpstreamScenario::Truncated,
        true,
        async |fixture, dir| {
            let response = post(fixture, RESPONSES, request(question(QUESTION), true)).await;
            let status = response.status();
            // 只排空 HTTP body；观察断言不依赖下游 SSE 形状。
            drop(read_body(response).await);
            assert_eq!(status.as_u16(), 200);
            assert_calls(fixture, 1);
            assert_eq!(
                fixture.state.upstream_counters(),
                (0, 0),
                "HTTP body must complete"
            );
            assert_outcome(&observation(dir.unwrap()).await, "upstream_error");
        },
    );
}

#[test]
fn native_eof_wire_has_delta_but_no_terminal() {
    for marker in [QUESTION, HALF] {
        run(
            WireProtocol::Responses,
            UpstreamScenario::Truncated,
            false,
            async |fixture, _| {
                let response = post(fixture, RESPONSES, request(question(marker), true)).await;
                let events = Events::read(response).await;
                assert_calls(fixture, 1);
                assert_eq!(
                    fixture.state.upstream_counters(),
                    (0, 0),
                    "HTTP body must complete"
                );
                assert!(events.has_delta(), "missing delta preceding EOF");
                assert_eq!(events.0.len(), 1, "native EOF must only pass the delta");
            },
        );
    }
}

fn assert_native_eof_observation(marker: &str) {
    run(
        WireProtocol::Responses,
        UpstreamScenario::Truncated,
        true,
        async |fixture, dir| {
            let response = post(fixture, RESPONSES, request(question(marker), true)).await;
            assert_eq!(response.status().as_u16(), 200);
            // 只排空 HTTP body；观察断言不依赖下游 SSE 形状。
            drop(read_body(response).await);
            assert_calls(fixture, 1);
            assert_eq!(
                fixture.state.upstream_counters(),
                (0, 0),
                "HTTP body must complete"
            );
            assert_outcome(&observation(dir.unwrap()).await, "upstream_error");
        },
    );
}

#[test]
fn native_clean_eof_observation_is_upstream_error() {
    assert_native_eof_observation(QUESTION);
}

#[test]
fn native_half_frame_observation_is_upstream_error() {
    assert_native_eof_observation(HALF);
}

#[test]
fn native_null_reasoning_history_preserves_shape_and_affinity_class() {
    run(
        WireProtocol::Responses,
        UpstreamScenario::NullReasoning,
        true,
        async |fixture, dir| {
            let reasoning = peer::reasoning_item();
            assert_eq!(
                reasoning_replay(&reasoning),
                ReasoningReplay::ServerReferenced
            );
            let input = json!([
                peer::message("user", QUESTION),
                reasoning,
                peer::message("user", "Next synthetic question")
            ]);
            let response = post(fixture, RESPONSES, request(input, true)).await;
            Events::read(response).await.completed();
            assert_calls(fixture, 1);
            assert_eq!(
                fixture.seen.server_referenced.load(Relaxed),
                1,
                "reasoning item altered or absent"
            );
            let event = observation(dir.unwrap()).await;
            assert_outcome(&event, "completed");
            assert_eq!(event.transformed_fields, 0);
            assert!(
                event.category_counts.is_empty(),
                "unexpected scrub classification"
            );
        },
    );
}

#[test]
fn gateway_protocol_matrix_bounded_history_preserves_order_and_tool_association() {
    for wire in WIRES {
        run(
            wire,
            UpstreamScenario::LongHistory,
            false,
            async |fixture, _| {
                let mut messages: Vec<_> = HISTORY
                    .iter()
                    .map(|(role, text)| peer::message(role, text))
                    .collect();
                messages.splice(
                    6..6,
                    [
                        peer::responses_call(),
                        json!({"type":"function_call_output","call_id":CALL_ID,"output":OUTPUT}),
                    ],
                );
                let response = post(fixture, RESPONSES, with_tool(json!(messages))).await;
                let events = Events::read(response).await;
                assert_calls(fixture, 1);
                assert!(events.has_delta(), "missing history response delta");
                events.completed();
            },
        );
    }
}

#[test]
fn native_compaction_forwards_compact_then_replays_returned_item() {
    run(
        WireProtocol::Responses,
        UpstreamScenario::Compaction,
        false,
        async |fixture, _| {
            let response = post(fixture, COMPACT, request(question(QUESTION), false)).await;
            let compact = json_body(response, 200).await;
            assert_calls(fixture, 1);
            assert!(
                compact["object"] == "response.compaction",
                "unexpected compact response shape"
            );
            let Some([item]) = compact["output"].as_array().map(Vec::as_slice) else {
                panic!("compact output must contain one item");
            };
            assert!(
                *item == peer::compact_item(),
                "synthetic compaction item altered"
            );
            let input = json!([item, peer::message("user", QUESTION)]);
            let response = post(fixture, RESPONSES, request(input, true)).await;
            Events::read(response).await.completed();
            assert_calls(fixture, 2);
        },
    );
}

#[test]
fn adapter_rejects_compact_and_previous_response_id_without_reservations() {
    run(
        WireProtocol::ChatCompletions,
        UpstreamScenario::Compaction,
        false,
        async |fixture, _| {
            let compact = post(fixture, COMPACT, request(question(QUESTION), false)).await;
            let mut next = request(question(QUESTION), true);
            next["previous_response_id"] = json!("resp_fixture_previous");
            let compact_error = json_body(compact, 400).await;
            assert_calls(fixture, 0);
            let response = post(fixture, RESPONSES, next).await;
            let previous_error = json_body(response, 400).await;
            assert_calls(fixture, 0);
            for body in [compact_error, previous_error] {
                assert!(
                    body["error"]["type"] == "invalid_request_error"
                        && body["error"]["code"] == "kaya_gateway_adapter_unsupported",
                    "unexpected fixed adapter refusal"
                );
            }
        },
    );
}

#[tokio::test(flavor = "current_thread")]
async fn panic_drains_pending_peer_handler_and_releases_both_listeners() {
    let _proxy = ProxyRuntimeTestGuard::new();
    let fixture =
        GatewayFixture::start(route(WireProtocol::Responses), UpstreamScenario::Truncated)
            .await
            .expect("fixed synthetic route must start");
    let gateway = fixture.endpoint();
    let addresses = [gateway, fixture.peer_addr];
    let seen = fixture.seen.clone();
    let mut downstream = None;
    let (body, cleanup) = run_with_drain(fixture, async |fixture| {
        tokio::time::timeout(WAIT, async {
            let socket = downstream.insert(
                TcpStream::connect(gateway)
                    .await
                    .expect("synthetic gateway connect"),
            );
            let body = request(question(PENDING), true).to_string();
            let http = format!(
                "POST {RESPONSES} HTTP/1.1\r\nHost: {gateway}\r\nx-api-key: {PLACEHOLDER}\r\n\
                 Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            socket
                .write_all(http.as_bytes())
                .await
                .expect("synthetic request write");
            while !seen.waiting_for_headers.load(Relaxed) {
                tokio::task::yield_now().await;
            }
            assert_calls(fixture, 1);
            // 不读走任何字节；证明 503/EOF 不是停机前已有的回执。
            assert!(
                matches!(socket.try_read(&mut [0]), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock),
                "downstream must still be waiting for headers before stop"
            );
        })
        .await
        .expect("synthetic peer handler did not enter");
        panic!("synthetic test body failed");
    })
    .await;
    cleanup.expect("fixture cleanup failed after test body panic");
    assert_eq!(
        body.expect_err("missing synthetic body panic")
            .downcast_ref::<&str>(),
        Some(&"synthetic test body failed"),
        "unexpected original body panic"
    );
    assert!(
        !seen.waiting_for_headers.load(Relaxed),
        "peer pending headers wait survived fixture stop"
    );
    let mut bytes = Vec::new();
    let mut socket = downstream
        .expect("retain synthetic downstream across panic")
        .take(4096);
    tokio::time::timeout(WAIT, socket.read_to_end(&mut bytes))
        .await
        .expect("synthetic downstream did not reach EOF after stop")
        .expect("synthetic downstream read failed after stop");
    assert!(
        bytes.len() < 4096 && bytes.starts_with(b"HTTP/1.1 503 "),
        "pending synthetic handler was not canceled with a finite 503"
    );
    for address in addresses {
        assert!(
            TcpListener::bind(address).await.is_ok(),
            "fixture listener not released after stop"
        );
    }
}

// ── Task 3(2026-11-23):consumer 准入真实 handler 回归 ─────────────────
//
// 零上游 / 零预算扣账的证据全部由真实 handler + 合成上游 Seen + 预算
// 计数提供(不是纯 verify 断言):每个负向用例都断言 peer 未收到请求
// (Seen.received == 0)且预算预留/合计不变。负向矩阵跨平台可跑(非
// macOS 的 OS 属主解析恒 Unsupported,consumer 一律 fail-closed);正例
// 需要真实 socket 属主 = 本测试进程,仅 macOS。

/// 形状合法的合成 consumer token(`kayap0_` + 64 小写 hex)。
fn consumer_token(fill: char) -> String {
    format!("kayap0_{}", fill.to_string().repeat(64))
}

/// 把随机 scope 的完整路由放进**同一份快照**(克隆当前快照后 swap),
/// 返回 scope id。consumer grant 与 scope 路由由此同源。
fn add_scope_route(fixture: &GatewayFixture) -> String {
    fixture.add_consumer_scope_route_for_test()
}

fn grant_for(fixture: &GatewayFixture, scope_id: &str, process: ProcessIdentity) -> ConsumerGrant {
    ConsumerGrant {
        scope_id: scope_id.to_string(),
        endpoint: fixture.endpoint(),
        process,
        // 合法身份由 fixture 的公开投影派生（负向用例只做定向变异）。
        route: fixture.consumer_route_for_test(),
        kind: ConsumerKind::CodexSidecar,
        expires_at: consumer_capability::now_unix_secs() + 600,
        revision: 0,
    }
}

/// 本进程身份(真实 socket 属主必须等于它;仅 macOS 可取)。
#[cfg(target_os = "macos")]
fn own_identity() -> ProcessIdentity {
    let pid = i32::try_from(std::process::id()).unwrap();
    ProcessIdentity {
        pid,
        started_at: crate::process::identity::identity_started_at(pid),
    }
}

#[cfg(target_os = "macos")]
fn grant_for_own_process(fixture: &GatewayFixture, scope_id: &str) -> ConsumerGrant {
    grant_for(fixture, scope_id, own_identity())
}

/// 非 macOS 占位:负向矩阵不需要真实属主(平台恒 Unsupported → 拒绝)。
#[cfg(not(target_os = "macos"))]
fn grant_for_own_process(fixture: &GatewayFixture, scope_id: &str) -> ConsumerGrant {
    grant_for(
        fixture,
        scope_id,
        ProcessIdentity {
            pid: 4242,
            started_at: 777,
        },
    )
}

async fn post_token(fixture: &GatewayFixture, path: &str, token: &str, body: Value) -> Value {
    let response = post_client(&synthetic_client(), fixture, path, token, body).await;
    json_body(response, 401).await
}

fn synthetic_client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .http1_only()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .timeout(WAIT)
        .build()
        .unwrap_or_else(|_| panic!("synthetic client creation failed"))
}

async fn post_client(
    client: &reqwest::Client,
    fixture: &GatewayFixture,
    path: &str,
    token: &str,
    body: Value,
) -> reqwest::Response {
    client
        .post(format!("http://{}{path}", fixture.endpoint()))
        .header("x-api-key", token)
        .json(&body)
        .send()
        .await
        .unwrap_or_else(|_| panic!("synthetic gateway request failed"))
}

/// 负向组合的统一断言:固定 401 + 零内容错误体(不含 token / 地址 /
/// 路径),且 Seen / 预算计数证明零上游、零预留、零结算。
fn assert_consumer_denied(fixture: &GatewayFixture, body: &Value, token: &str) {
    assert_eq!(
        body["error"]["type"], "kaya_gateway_consumer_auth",
        "consumer 拒绝必须只有固定错误码: {body}"
    );
    assert_eq!(
        body["error"]["message"], "consumer request denied",
        "拒绝文案必须固定零内容: {body}"
    );
    let text = body.to_string();
    assert!(
        !text.contains(token.trim_start_matches("kayap0_")),
        "错误体不得回显 token: {text}"
    );
    assert!(
        !text.contains("127.0.0.1"),
        "错误体不得回显完整地址: {text}"
    );
    assert_no_calls(fixture);
}

fn assert_no_calls(fixture: &GatewayFixture) {
    let budget = fixture.state.qualification_budget().unwrap();
    let reserved = budget.reserved();
    let received = fixture.seen.received.load(Relaxed);
    let matched = fixture.seen.matched.load(Relaxed);
    assert_eq!(
        (reserved, received, matched),
        (0, 0, 0),
        "consumer 拒绝必须是零上游预留、零 peer 收单、零形状匹配"
    );
    assert_eq!(
        budget.totals(),
        AttemptTotals::default(),
        "consumer 拒绝必须零结算零扣账"
    );
}

/// 负向矩阵:每个用例独立 fixture,全部返回同一零内容 401,且零上游、
/// 零预算扣账(真实 handler / Seen / 预算证据)。
#[test]
fn consumer_denies_every_negative_with_zero_upstream_and_zero_debit() {
    // (用例名, scope 路由是否入快照, grant 变换)
    let token = consumer_token('a');
    let cases: Vec<(
        &str,
        bool,
        Box<dyn Fn(&GatewayFixture, &str) -> ConsumerGrant>,
    )> = vec![
        (
            "expired",
            true,
            Box::new(|fixture, scope| {
                let mut grant = grant_for_own_process(fixture, scope);
                grant.expires_at = consumer_capability::now_unix_secs();
                grant
            }),
        ),
        (
            "wrong_process",
            true,
            Box::new(|fixture, scope| {
                let mut grant = grant_for_own_process(fixture, scope);
                grant.process.pid += 1;
                grant
            }),
        ),
        (
            "reused_pid",
            true,
            Box::new(|fixture, scope| {
                let mut grant = grant_for_own_process(fixture, scope);
                grant.process.started_at += 1;
                grant
            }),
        ),
        (
            "wrong_endpoint",
            true,
            Box::new(|fixture, scope| {
                let mut grant = grant_for_own_process(fixture, scope);
                grant.endpoint.set_port(grant.endpoint.port() + 1);
                grant
            }),
        ),
        (
            "missing_scope_route",
            false,
            Box::new(grant_for_own_process),
        ),
        (
            "wrong_provider",
            true,
            Box::new(|fixture, scope| {
                let mut grant = grant_for_own_process(fixture, scope);
                grant.route.provider_id = "other".into();
                grant
            }),
        ),
        (
            "wrong_model",
            true,
            Box::new(|fixture, scope| {
                let mut grant = grant_for_own_process(fixture, scope);
                grant.route.model_id = "other".into();
                grant
            }),
        ),
        (
            "wrong_protocol",
            true,
            Box::new(|fixture, scope| {
                let mut grant = grant_for_own_process(fixture, scope);
                grant.route.protocol = Protocol::Anthropic;
                grant
            }),
        ),
        (
            "wrong_alias",
            true,
            Box::new(|fixture, scope| {
                let mut grant = grant_for_own_process(fixture, scope);
                grant.route.alias = "other".into();
                grant
            }),
        ),
    ];
    for (name, with_scope, grant_for_case) in cases {
        run(
            WireProtocol::Responses,
            UpstreamScenario::Success,
            false,
            async |fixture, _| {
                let scope_id = with_scope.then(|| add_scope_route(fixture));
                let scope_id = scope_id.unwrap_or_else(|| new_scope_id());
                fixture
                    .state
                    .install_consumer_for_test(&token, grant_for_case(fixture, &scope_id));
                let body = post_token(
                    fixture,
                    RESPONSES,
                    &token,
                    request(question(QUESTION), true),
                )
                .await;
                assert_consumer_denied(fixture, &body, &token);
            },
        );
        eprintln!("consumer negative case ok: {name}");
    }
}

/// 未登记 token(错误 token):不进 consumer 表即拒绝,零上游零扣账;
/// 普通占位 token 的行为不受影响(既有工具流回归另案覆盖)。
#[test]
fn consumer_rejects_unregistered_token_without_upstream_or_debit() {
    run(
        WireProtocol::Responses,
        UpstreamScenario::Success,
        false,
        async |fixture, _| {
            let token = consumer_token('f');
            let body = post_token(
                fixture,
                RESPONSES,
                &token,
                request(question(QUESTION), true),
            )
            .await;
            assert_consumer_denied(fixture, &body, &token);
        },
    );
}

/// 桌面 Chat consumer 的成功转发必须携带发送闸（生产规则，缺闸即 fail-closed）。
/// 夹具用恒放行闸保持原有 revision / 同代共存语义覆盖。
fn install_gated_main_chat(
    fixture: &GatewayFixture,
    req: ConsumerGrantRequest,
) -> consumer_capability::IssuedConsumerGrant {
    fixture
        .state
        .install_consumer_with_send_authority(
            req,
            std::sync::Arc::new(|send: &mut dyn FnMut()| {
                send();
                true
            }),
        )
        .expect("gated production install must succeed")
}

/// (a) 生产 `install_consumer` 保持快照 revision 不变，同代共存的既有 grant 保持有效且可正常转发；
/// (b) 真实快照换代 (`swap_snapshot`) 递增 revision 并清空 consumer（拒绝码 `MissingOrRevokedGrant`），
/// 滞留旧 grant 发生 revision 漂移时（grant 仍在快照中但 revision 不匹配）拒绝，零上游零扣账。
#[test]
fn production_install_consumer_preserves_revision_and_keeps_existing_grants_valid() {
    run(
        WireProtocol::Responses,
        UpstreamScenario::Success,
        false,
        async |fixture, _| {
            let base_rev = fixture.state.snapshot_revision();
            let req_for = || ConsumerGrantRequest {
                kind: ConsumerKind::CodexMainChat,
                endpoint: fixture.endpoint(),
                process: {
                    #[cfg(target_os = "macos")]
                    {
                        own_identity()
                    }
                    #[cfg(not(target_os = "macos"))]
                    {
                        ProcessIdentity {
                            pid: 4242,
                            started_at: 777,
                        }
                    }
                },
                route: fixture.consumer_scope_route(),
                expected_revision: base_rev,
                ttl_secs: 600,
            };

            let grant_a = fixture
                .state
                .install_consumer(req_for())
                .expect("first production install_consumer must succeed");
            assert_eq!(fixture.state.snapshot_revision(), base_rev);
            assert_eq!(grant_a.revision, base_rev);

            let grant_b = fixture
                .state
                .install_consumer(req_for())
                .expect("second production install_consumer must succeed on same revision");
            assert_eq!(fixture.state.snapshot_revision(), base_rev);
            assert_eq!(grant_b.revision, base_rev);

            let snap = fixture.state.snapshot();
            assert_eq!(
                snap.consumers.get(&grant_a.token_key).map(|g| g.revision),
                Some(base_rev),
                "installing a second consumer must preserve existing grant and its revision"
            );
            assert_eq!(
                snap.consumers.get(&grant_b.token_key).map(|g| g.revision),
                Some(base_rev)
            );

            #[cfg(target_os = "macos")]
            {
                // 桌面 Chat consumer 的成功转发必须携带发送闸（生产规则：缺闸
                // fail-closed）。同代共存语义改由带闸 grant 验证，缺闸拒绝路径
                // 由网关自身用例覆盖，此处不放宽生产核验。
                let grant_c = install_gated_main_chat(fixture, req_for());
                assert_eq!(fixture.state.snapshot_revision(), base_rev);
                assert_eq!(grant_c.revision, base_rev);
                let client = synthetic_client();
                let response = post_client(
                    &client,
                    fixture,
                    RESPONSES,
                    grant_c.token.as_str(),
                    request(question(QUESTION), true),
                )
                .await;
                let events = Events::read(response).await;
                events.completed();
                assert_calls(fixture, 1);
            }
        },
    );

    #[cfg(target_os = "macos")]
    run(
        WireProtocol::Responses,
        UpstreamScenario::ToolRoundtrip,
        false,
        async |fixture, _| {
            let base_rev = fixture.state.snapshot_revision();
            let req = ConsumerGrantRequest {
                kind: ConsumerKind::CodexMainChat,
                endpoint: fixture.endpoint(),
                process: own_identity(),
                route: fixture.consumer_scope_route(),
                expected_revision: base_rev,
                ttl_secs: 600,
            };
            let grant_a = install_gated_main_chat(fixture, req.clone());
            let grant_b = install_gated_main_chat(fixture, req);
            assert_eq!(fixture.state.snapshot_revision(), base_rev);
            assert_eq!(grant_a.revision, base_rev);
            assert_eq!(grant_b.revision, base_rev);
            let client = synthetic_client();
            let response_a = post_client(
                &client,
                fixture,
                RESPONSES,
                grant_a.token.as_str(),
                with_tool(question(QUESTION)),
            )
            .await;
            Events::read(response_a).await.completed();
            assert_calls(fixture, 1);

            let followup = json!([
                peer::message("user", QUESTION),
                peer::responses_call(),
                {"type":"function_call_output","call_id":CALL_ID,"output":OUTPUT}
            ]);
            let response_b = post_client(
                &client,
                fixture,
                RESPONSES,
                grant_b.token.as_str(),
                with_tool(followup),
            )
            .await;
            Events::read(response_b).await.completed();
            assert_calls(fixture, 2);
        },
    );
}

#[test]
fn consumer_revision_drift_and_swap_snapshot_reject_with_exact_reason() {
    run(
        WireProtocol::Responses,
        UpstreamScenario::Success,
        false,
        async |fixture, _| {
            // (1) 真实快照换代 swap_snapshot：递增 revision、清空 consumer，
            //     重放以 MissingOrRevokedGrant 拒绝，陈旧 expected_revision 签发以 RevisionDrift 拒绝。
            let base_rev = fixture.state.snapshot_revision();
            let req = ConsumerGrantRequest {
                kind: ConsumerKind::CodexMainChat,
                endpoint: fixture.endpoint(),
                process: {
                    #[cfg(target_os = "macos")]
                    {
                        own_identity()
                    }
                    #[cfg(not(target_os = "macos"))]
                    {
                        ProcessIdentity {
                            pid: 4242,
                            started_at: 777,
                        }
                    }
                },
                route: fixture.consumer_scope_route(),
                expected_revision: base_rev,
                ttl_secs: 600,
            };
            let issued = fixture
                .state
                .install_consumer(req.clone())
                .expect("production install_consumer must succeed");
            assert!(fixture
                .state
                .snapshot()
                .consumers
                .contains_key(&issued.token_key));

            fixture.state.swap_snapshot(RouteSnapshot::default());
            assert_eq!(fixture.state.snapshot_revision(), base_rev + 1);
            assert!(
                !fixture
                    .state
                    .snapshot()
                    .consumers
                    .contains_key(&issued.token_key),
                "swap_snapshot must clear existing grants"
            );
            assert_eq!(
                fixture.state.install_consumer(req).unwrap_err(),
                ConsumerInstallError::RevisionDrift
            );

            let gate_before_swap = fixture.front_door_gate_events_len_for_test();
            let swap_body = post_token(
                fixture,
                RESPONSES,
                issued.token.as_str(),
                request(question(QUESTION), true),
            )
            .await;
            assert_consumer_denied(fixture, &swap_body, issued.token.as_str());
            let swap_events = fixture.front_door_gate_events_since_for_test(gate_before_swap);
            assert_eq!(swap_events.len(), 1);
            assert_eq!(swap_events[0].http_status, 401);
            assert_eq!(
                swap_events[0].consumer_reject,
                Some(ConsumerGateRejectReason::MissingOrRevokedGrant)
            );

            // (2) 滞留 grant 的 revision 漂移：grant 仍留在快照中但其 revision < snapshot.revision，
            //     按当前快照裁决拒绝（macOS 属主解析成功后精确命中 VerificationFailed）。
            let first_scope = add_scope_route(fixture);
            let second_scope = add_scope_route(fixture);
            let first = consumer_token('a');
            fixture
                .state
                .install_consumer_for_test(&first, grant_for_own_process(fixture, &first_scope));
            let second = consumer_token('b');
            fixture
                .state
                .install_consumer_for_test(&second, grant_for_own_process(fixture, &second_scope));

            let snap = fixture.state.snapshot();
            let first_key = consumer_token_key(&first);
            let retained = snap
                .consumers
                .get(&first_key)
                .expect("test seam retains first grant in consumers map");
            assert_ne!(
                retained.revision, snap.revision,
                "retained grant must have stale revision relative to current snapshot"
            );

            let gate_before_drift = fixture.front_door_gate_events_len_for_test();
            let drift_body = post_token(
                fixture,
                RESPONSES,
                &first,
                request(question(QUESTION), true),
            )
            .await;
            assert_consumer_denied(fixture, &drift_body, &first);
            let drift_events = fixture.front_door_gate_events_since_for_test(gate_before_drift);
            assert_eq!(drift_events.len(), 1);
            assert_eq!(drift_events[0].http_status, 401);
            #[cfg(target_os = "macos")]
            assert_eq!(
                drift_events[0].consumer_reject,
                Some(ConsumerGateRejectReason::VerificationFailed)
            );
            #[cfg(not(target_os = "macos"))]
            assert_eq!(
                drift_events[0].consumer_reject,
                Some(ConsumerGateRejectReason::OwnerUnresolved)
            );
        },
    );
}

/// 撤销与快照替换:revoke seam 与生产 swap 都清除/漂移 consumer,
/// 重放一律拒绝,零上游零扣账。
#[test]
fn consumer_revoke_and_snapshot_replacement_deny_replay() {
    for replace in [false, true] {
        run(
            WireProtocol::Responses,
            UpstreamScenario::Success,
            false,
            async |fixture, _| {
                let scope_id = add_scope_route(fixture);
                let token = consumer_token('c');
                fixture
                    .state
                    .install_consumer_for_test(&token, grant_for_own_process(fixture, &scope_id));
                if replace {
                    // 生产替换:清除全部 consumer(模型删除 / scope 关闭同语义)。
                    fixture.state.swap_snapshot(RouteSnapshot::default());
                } else {
                    fixture.state.revoke_consumer_for_test(&token);
                }
                let body = post_token(
                    fixture,
                    RESPONSES,
                    &token,
                    request(question(QUESTION), true),
                )
                .await;
                assert_consumer_denied(fixture, &body, &token);
            },
        );
        eprintln!("consumer replay case ok: replace={replace}");
    }
}

/// 正例(macOS):真实 socket 属主 = 本测试进程,grant 全字段匹配 →
/// 进入既有路径与别名闸,合成上游完成显式终局,预算/Seen 各记一次。
#[cfg(target_os = "macos")]
#[test]
fn consumer_admission_accepts_own_process_and_completes() {
    run(
        WireProtocol::Responses,
        UpstreamScenario::Success,
        false,
        async |fixture, _| {
            let scope_id = add_scope_route(fixture);
            let token = consumer_token('d');
            fixture
                .state
                .install_consumer_for_test(&token, grant_for_own_process(fixture, &scope_id));
            let response = post_client(
                &synthetic_client(),
                fixture,
                RESPONSES,
                &token,
                request(question(QUESTION), true),
            )
            .await;
            let events = Events::read(response).await;
            events.completed();
            assert_calls(fixture, 1);
        },
    );
}

/// 共享 keep-alive 连接上逐请求裁决(macOS):同一连接上 未登记拒绝 →
/// consumer 正例放行 → 撤销后重放拒绝 → 普通占位 token 工具流不变,
/// 全程按当前快照逐请求裁决,不因首次放行而缓存永久授权。
#[cfg(target_os = "macos")]
#[test]
fn consumer_judged_per_request_on_shared_keepalive() {
    run(
        WireProtocol::Responses,
        UpstreamScenario::ToolRoundtrip,
        false,
        async |fixture, _| {
            let scope_id = add_scope_route(fixture);
            let token = consumer_token('e');
            fixture
                .state
                .install_consumer_for_test(&token, grant_for_own_process(fixture, &scope_id));
            let client = reqwest::Client::builder()
                .no_proxy()
                .http1_only()
                .pool_max_idle_per_host(1)
                .redirect(reqwest::redirect::Policy::none())
                .retry(reqwest::retry::never())
                .timeout(WAIT)
                .build()
                .unwrap_or_else(|_| panic!("synthetic client creation failed"));
            // 1) 未登记 consumer token:同一连接先拒绝(零上游)。
            let ghost = consumer_token('f');
            let response = post_client(
                &client,
                fixture,
                RESPONSES,
                &ghost,
                request(question(QUESTION), true),
            )
            .await;
            let body = json_body(response, 401).await;
            assert_consumer_denied(fixture, &body, &ghost);
            // 2) 合法 consumer token:放行,function_call 终局(上游 1 次)。
            let response = post_client(
                &client,
                fixture,
                RESPONSES,
                &token,
                with_tool(question(QUESTION)),
            )
            .await;
            let events = Events::read(response).await;
            events.completed();
            assert_calls(fixture, 1);
            // 3) 撤销后同 token 重放:拒绝(同一固定零内容码),上游与
            //    预算计数不增(仍 1 次)—— 不因首次放行而缓存永久授权。
            fixture.state.revoke_consumer_for_test(&token);
            let response = post_client(
                &client,
                fixture,
                RESPONSES,
                &token,
                request(question(QUESTION), true),
            )
            .await;
            let body = json_body(response, 401).await;
            assert_eq!(body["error"]["type"], "kaya_gateway_consumer_auth");
            assert_eq!(body["error"]["message"], "consumer request denied");
            assert!(
                !body
                    .to_string()
                    .contains(token.trim_start_matches("kayap0_")),
                "错误体不得回显 token: {body}"
            );
            assert_calls(fixture, 1);
            // 4) 普通占位 token 既有工具流不变(第二轮,function_call_output)。
            let followup = json!([
                peer::message("user", QUESTION),
                peer::responses_call(),
                {"type":"function_call_output","call_id":CALL_ID,"output":OUTPUT}
            ]);
            let response = post_client(
                &client,
                fixture,
                RESPONSES,
                PLACEHOLDER,
                with_tool(followup),
            )
            .await;
            let events = Events::read(response).await;
            events.completed();
            assert_calls(fixture, 2);
        },
    );
}

// ── Task 4A(2026-11-23):公开路由投影与内部合成上游解耦 ─────────────────
//
// 公开 catalog / consumer scope / grant / evidence 使用真实 DeepSeek 四元组；
// 上游仍是本机合成 peer（只证明 real-binary 行为）。既有调用方的默认
// `qualification-native` 行为必须逐字不变。

fn run_projected(
    public: PublicRoute,
    scenario: UpstreamScenario,
    test: impl AsyncFnOnce(&GatewayFixture),
) {
    let _proxy = ProxyRuntimeTestGuard::new();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("fixture runtime");
    runtime.block_on(async {
        let fixture = GatewayFixture::start_projected(public.route_identity(), public, scenario)
            .await
            .expect("projected synthetic route must start");
        let (body, cleanup) = run_with_drain(fixture, test).await;
        cleanup.expect("fixture cleanup failed after test body");
        if let Err(panic) = body {
            resume_unwind(panic);
        }
    });
}

/// catalog 条目、random scope 路由与派生 grant 必须由同一投影产生；上游
/// 仍是本机合成 peer（零真实供应商）。
#[test]
fn projected_public_route_keeps_catalog_scope_and_grant_in_one_source() {
    let _proxy = ProxyRuntimeTestGuard::new();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("fixture runtime");
    runtime.block_on(async {
        let public = PublicRoute::deepseek_v4_1_flash();
        assert_eq!(public.provider_id(), "p_571181de");
        assert_eq!(public.model_id(), "deepseek-v4.1-flash");
        assert_eq!(public.wire_alias(), "kaya/deepseek-v4-1-flash");
        let fixture = GatewayFixture::start_projected(
            public.route_identity(),
            public.clone(),
            UpstreamScenario::Success,
        )
        .await
        .expect("projected synthetic route must start");
        assert_eq!(fixture.public_route(), &public);
        let snapshot = fixture.state.snapshot();
        assert_eq!(snapshot.catalog.len(), 1);
        let entry = snapshot.catalog.values().next().expect("one catalog row");
        assert_eq!(entry.provider_id, "p_571181de");
        assert_eq!(entry.model_id, "deepseek-v4.1-flash");
        assert_eq!(entry.slug.as_deref(), Some("deepseek-v4-1-flash"));
        let scope_id = fixture.add_consumer_scope_route_for_test();
        let snapshot = fixture.state.snapshot();
        let route = snapshot.routes.get(&scope_id).expect("scope route");
        assert_eq!(route.provider_id, "p_571181de");
        assert_eq!(route.model, "deepseek-v4.1-flash");
        assert_eq!(route.alias, "deepseek-v4-1-flash");
        assert_eq!(route.protocol, Some(Protocol::OpenAiResponses));
        let grant = fixture.consumer_grant_for_test(ProcessIdentity {
            pid: std::process::id() as i32,
            started_at: 1,
        });
        assert_eq!(grant.route.provider_id, "p_571181de");
        assert_eq!(grant.route.model_id, "deepseek-v4.1-flash");
        assert_eq!(grant.route.protocol, Protocol::OpenAiResponses);
        assert_eq!(grant.route.alias, "deepseek-v4-1-flash");
        fixture.stop().await.expect("fixture must drain");
    });
}

/// 公开投影下的真实 consumer 请求：真实 handler 接受 `kaya/deepseek-v4-1-flash`
/// 别名，出网关重写成公开 model，合成上游按同一 model 匹配；旧的
/// `kaya/qualification-fixture` 不再存在（无隐藏双路由）。
#[cfg(target_os = "macos")]
#[test]
fn projected_public_route_serves_the_public_alias_and_hides_the_fixture_alias() {
    run_projected(
        PublicRoute::deepseek_v4_1_flash(),
        UpstreamScenario::Success,
        async |fixture| {
            let token = consumer_token('9');
            fixture.install_consumer_grant_for_test(&token, own_identity());
            let response = post_client(
                &synthetic_client(),
                fixture,
                RESPONSES,
                &token,
                json!({
                    "model": fixture.public_route().wire_alias(),
                    "input": question(QUESTION),
                    "stream": true
                }),
            )
            .await;
            let events = Events::read(response).await;
            events.completed();
            assert_calls(fixture, 1);
            let stale = post_client(
                &synthetic_client(),
                fixture,
                RESPONSES,
                &token,
                request(question(QUESTION), true),
            )
            .await;
            let body = json_body(stale, 400).await;
            assert_eq!(
                body["error"]["code"], "kaya_gateway_unknown_model",
                "旧 fixture 别名不得在公开投影下存在: {body}"
            );
            assert_calls(fixture, 1);
        },
    );
}

/// 默认投影逐字不变：`qualification-native` 的 catalog / grant 仍是原值，
/// 且公开 DeepSeek 别名在默认夹具里不可解析（不会悄悄形成第二条路由）。
#[cfg(target_os = "macos")]
#[test]
fn default_fixture_keeps_qualification_native_and_rejects_the_public_alias() {
    run(
        WireProtocol::Responses,
        UpstreamScenario::Success,
        false,
        async |fixture, _| {
            assert_eq!(
                fixture.public_route(),
                &PublicRoute::qualification(WireProtocol::Responses)
            );
            let scope_id = add_scope_route(fixture);
            let token = consumer_token('8');
            fixture
                .state
                .install_consumer_for_test(&token, grant_for_own_process(fixture, &scope_id));
            let response = post_client(
                &synthetic_client(),
                fixture,
                RESPONSES,
                &token,
                json!({
                    "model": "kaya/deepseek-v4-1-flash",
                    "input": question(QUESTION),
                    "stream": true
                }),
            )
            .await;
            let body = json_body(response, 400).await;
            assert_eq!(body["error"]["code"], "kaya_gateway_unknown_model");
            assert_calls(fixture, 0);
        },
    );
}

/// 投影与批准路由不一致时 fail-closed：绝不启动一个“公开身份与批准路由
/// 不同源”的夹具。
#[test]
fn projected_start_rejects_a_route_that_differs_from_the_public_projection() {
    let _proxy = ProxyRuntimeTestGuard::new();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("fixture runtime");
    runtime.block_on(async {
        let error = GatewayFixture::start_projected(
            route(WireProtocol::Responses),
            PublicRoute::deepseek_v4_1_flash(),
            UpstreamScenario::Success,
        )
        .await
        .err()
        .expect("mismatched public projection must not start");
        assert_eq!(error, ProbeError::FixtureRoute);
    });
}

/// #32：200+ 顺序短连接在运行期间即时回收 dup 句柄至 0，不随连接总数线性泄漏 FD。
#[tokio::test(flavor = "current_thread")]
async fn front_door_reclaims_handles_across_200_sequential_short_lived_connections() {
    let _proxy = ProxyRuntimeTestGuard::new();
    let fixture = GatewayFixture::start(route(WireProtocol::Responses), UpstreamScenario::Success)
        .await
        .expect("fixture must start");
    let addr = fixture.endpoint();
    let active_counter = fixture.front_door_active_counter_for_test();
    for _ in 0..210 {
        let mut stream = TcpStream::connect(addr).await.expect("connect");
        let _ = stream
            .write_all(b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
            .await;
        let mut sink = [0u8; 512];
        let _ = tokio::time::timeout(Duration::from_secs(2), stream.read(&mut sink)).await;
        drop(stream);
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        if active_counter.load(Ordering::SeqCst) == 0
            && fixture.front_door_active_handles_for_test() == 0
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(active_counter.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.front_door_active_handles_for_test(), 0);
    fixture.stop().await.expect("clean fixture must drain");
}

/// #32：超出有界活跃连接上限时直接丢弃超额连接（绝不放行未追踪连接）并锁存故障，使 `stop()` 报 `FixtureStop`。
#[tokio::test(flavor = "current_thread")]
async fn front_door_capacity_overflow_rejects_untracked_and_fails_stop() {
    let _proxy = ProxyRuntimeTestGuard::new();
    let fixture = GatewayFixture::start_with_max_active_for_test(
        route(WireProtocol::Responses),
        UpstreamScenario::Success,
        2,
    )
    .await
    .expect("fixture must start");
    let addr = fixture.endpoint();
    let active_counter = fixture.front_door_active_counter_for_test();

    // 占满 2 个槽位（发未结束的 HTTP 请求头保持连接在 hyper 读侧活跃，避免立即返回 401 关闭）。
    let mut held1 = TcpStream::connect(addr).await.expect("held1");
    let mut held2 = TcpStream::connect(addr).await.expect("held2");
    held1
        .write_all(b"POST /v1/responses HTTP/1.1\r\nHost: 127.0.0.1\r\n")
        .await
        .unwrap();
    held2
        .write_all(b"POST /v1/responses HTTP/1.1\r\nHost: 127.0.0.1\r\n")
        .await
        .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline && active_counter.load(Ordering::SeqCst) < 2 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(active_counter.load(Ordering::SeqCst), 2);

    // 第 3 条连接超限：不得被服务（读到 EOF/重置，绝不返回 HTTP 响应）。
    let mut overflow = TcpStream::connect(addr).await.expect("overflow");
    let _ = overflow
        .write_all(b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
        .await;
    let mut resp = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(2), overflow.read_to_end(&mut resp)).await;
    assert!(
        resp.is_empty(),
        "超限连接不得被未追踪地服务，实收 {} 字节",
        resp.len()
    );
    drop(overflow);
    drop(held1);
    drop(held2);

    assert_eq!(
        fixture.stop().await,
        Err(ProbeError::FixtureStop),
        "锁存 tracking_fault 后 stop() 必须返回 FixtureStop"
    );
    assert_eq!(active_counter.load(Ordering::SeqCst), 0);
}

/// #32：注入 `dup` 失败时不得放行未追踪连接，且 `stop()` 必须返回 `FixtureStop`。
#[tokio::test(flavor = "current_thread")]
async fn front_door_dup_failure_rejects_untracked_and_fails_stop() {
    let _proxy = ProxyRuntimeTestGuard::new();
    let fixture = GatewayFixture::start(route(WireProtocol::Responses), UpstreamScenario::Success)
        .await
        .expect("fixture must start");
    let addr = fixture.endpoint();
    let active_counter = fixture.front_door_active_counter_for_test();
    fixture.inject_next_front_door_dup_failure_for_test();

    let mut stream = TcpStream::connect(addr).await.expect("connect");
    let _ = stream
        .write_all(b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
        .await;
    let mut resp = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(2), stream.read_to_end(&mut resp)).await;
    assert!(
        resp.is_empty(),
        "dup 失败的连接不得被放行服务，实收 {} 字节",
        resp.len()
    );
    drop(stream);

    assert_eq!(fixture.upstream_seen(), (0, 0));
    assert_eq!(
        fixture.stop().await,
        Err(ProbeError::FixtureStop),
        "dup 失败锁存 tracking_fault 后 stop() 必须返回 FixtureStop"
    );
    assert_eq!(active_counter.load(Ordering::SeqCst), 0);
}

/// #32：半写卡住的请求在 `stop()` 阶段二被强关，实际连接任务必须在 `stop()` 返回 `FixtureStop` 前归零退出。
#[tokio::test(flavor = "current_thread")]
async fn front_door_stuck_half_written_request_is_force_closed_to_zero_active_before_stop_returns()
{
    let _proxy = ProxyRuntimeTestGuard::new();
    let fixture = GatewayFixture::start(route(WireProtocol::Responses), UpstreamScenario::Success)
        .await
        .expect("fixture must start");
    let addr = fixture.endpoint();
    let active_counter = fixture.front_door_active_counter_for_test();

    let mut stuck = TcpStream::connect(addr).await.expect("connect stuck");
    stuck
        .write_all(b"POST /v1/responses HTTP/1.1\r\nHost: 127.0.0.1\r\n")
        .await
        .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline && active_counter.load(Ordering::SeqCst) == 0 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(active_counter.load(Ordering::SeqCst), 1);

    // 刻意保持客户端 socket 不释放，验证 stop() 主动强关并等到连接任务实际退出归零。
    let stop_res = fixture.stop().await;
    assert_eq!(stop_res, Err(ProbeError::FixtureStop));
    assert_eq!(
        active_counter.load(Ordering::SeqCst),
        0,
        "stop() 返回前实际连接任务必须全部退出归零"
    );
    drop(stuck);
}

async fn assert_active_reaches_zero(counter: &AtomicUsize, context: &str) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline && counter.load(Ordering::SeqCst) != 0 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        counter.load(Ordering::SeqCst),
        0,
        "active connections must drop to 0 ({context})"
    );
}

async fn assert_client_closed(stream: &mut TcpStream, context: &str) {
    let mut buf = [0u8; 64];
    match tokio::time::timeout(Duration::from_secs(2), stream.read(&mut buf)).await {
        Ok(Ok(0)) | Ok(Err(_)) => {}
        Ok(Ok(n)) => panic!("expected EOF or reset ({context}), got {n} bytes"),
        Err(_) => panic!("client did not observe EOF/reset within timeout ({context})"),
    }
}

async fn assert_port_rebindable(addr: SocketAddr, context: &str) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        if TcpListener::bind(addr).await.is_ok() {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "listener {addr} was not released ({context})"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// #36(a)：`duplicate_handle` 经 `F_DUPFD_CLOEXEC` 原子复制描述符，必须带 `FD_CLOEXEC`。
#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn duplicate_handle_sets_fd_cloexec() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind loopback listener");
    let addr = listener.local_addr().expect("listener local_addr");
    let (client_res, accept_res) = tokio::join!(TcpStream::connect(addr), listener.accept());
    let client = client_res.expect("connect loopback");
    let (_peer, _) = accept_res.expect("accept loopback");

    let dup = duplicate_handle(&client).expect("duplicate_handle must succeed");
    assert_ne!(
        dup.as_raw_fd(),
        client.as_raw_fd(),
        "duplicated handle must allocate a distinct file descriptor"
    );
    // SAFETY: dup 有效存活，F_GETFD 仅读取描述符标志位。
    let flags = unsafe { libc::fcntl(dup.as_raw_fd(), libc::F_GETFD) };
    assert!(
        flags >= 0,
        "F_GETFD on duplicated socket failed: {}",
        std::io::Error::last_os_error()
    );
    assert_ne!(
        flags & libc::FD_CLOEXEC,
        0,
        "duplicated socket fd must have FD_CLOEXEC set"
    );
}

/// #36(b)：真实 exec 继承回归——通过 `duplicate_handle` 复制活 TCP 句柄后派生子进程，
/// 父进程关闭两端句柄时，对端必须立刻观测到 EOF（证明子进程未继承该 FD），且子进程此时仍存活。
#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn duplicate_handle_is_not_inherited_across_exec() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind loopback listener");
    let addr = listener.local_addr().expect("listener local_addr");
    let (client_res, accept_res) = tokio::join!(TcpStream::connect(addr), listener.accept());
    let client = client_res.expect("connect loopback");
    let (mut peer, _) = accept_res.expect("accept loopback");
    let dup = duplicate_handle(&client).expect("duplicate_handle must succeed");

    // `exec sleep 10` 原地替换 /bin/sh，避免 kill 后残留孤儿 sleep 进程。
    let mut child = tokio::process::Command::new("/bin/sh")
        .args(["-c", "echo ready; exec sleep 10"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn child process after duplicate_handle");
    let mut stdout = child.stdout.take().expect("child stdout pipe");
    let mut ready = [0u8; 6];
    tokio::time::timeout(Duration::from_secs(2), stdout.read_exact(&mut ready))
        .await
        .expect("child ready banner timeout")
        .expect("child ready banner read");
    assert_eq!(&ready, b"ready\n");

    drop(dup);
    drop(client);

    let mut buf = [0u8; 16];
    let n = tokio::time::timeout(Duration::from_secs(2), peer.read(&mut buf))
        .await
        .expect("peer must see immediate EOF; child must not inherit duplicated FD")
        .expect("peer read after parent drop");
    assert_eq!(n, 0, "peer must receive EOF once parent closes socket");
    assert!(
        child.try_wait().expect("try_wait child").is_none(),
        "child must still be alive when peer observed EOF"
    );

    let _ = child.kill().await;
}

/// 直接 drop 后，独立清理任务强关半写卡住的请求并确认连接和监听端口释放。
#[tokio::test(flavor = "current_thread")]
async fn dropping_fixture_without_stop_force_closes_stuck_request_and_releases_ports() {
    let _proxy = ProxyRuntimeTestGuard::new();
    let fixture = GatewayFixture::start(route(WireProtocol::Responses), UpstreamScenario::Success)
        .await
        .expect("fixture must start");
    let front_addr = fixture.endpoint();
    let peer_addr = fixture.peer_addr;
    let active_counter = fixture.front_door_active_counter_for_test();
    let mut receipt = fixture.front_server.confirmation();

    let mut stuck = TcpStream::connect(front_addr).await.expect("connect stuck");
    stuck
        .write_all(b"POST /v1/responses HTTP/1.1\r\nHost: 127.0.0.1\r\n")
        .await
        .expect("write half-written request");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline && active_counter.load(Ordering::SeqCst) == 0 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(active_counter.load(Ordering::SeqCst), 1);

    drop(fixture);

    assert_eq!(receipt.wait().await, Err(ProbeError::FixtureStop));
    assert_active_reaches_zero(&active_counter, "drop without stop").await;
    assert_client_closed(&mut stuck, "drop without stop").await;
    drop(stuck);
    for addr in [front_addr, peer_addr] {
        assert_port_rebindable(addr, "drop without stop").await;
    }
}

/// #37(b)：持有 `GatewayFixture` 期间直接 panic（未走 `stop()`），栈展开触发
/// 独立清理任务，最终活跃连接归零且监听端口释放。
#[tokio::test(flavor = "current_thread")]
async fn panic_while_holding_fixture_without_stop_releases_connections_and_ports() {
    let _proxy = ProxyRuntimeTestGuard::new();
    let fixture = GatewayFixture::start(route(WireProtocol::Responses), UpstreamScenario::Success)
        .await
        .expect("fixture must start");
    let front_addr = fixture.endpoint();
    let peer_addr = fixture.peer_addr;
    let active_counter = fixture.front_door_active_counter_for_test();

    let mut stuck = TcpStream::connect(front_addr).await.expect("connect stuck");
    stuck
        .write_all(b"POST /v1/responses HTTP/1.1\r\nHost: 127.0.0.1\r\n")
        .await
        .expect("write half-written request");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline && active_counter.load(Ordering::SeqCst) == 0 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(active_counter.load(Ordering::SeqCst), 1);

    let panicked = AssertUnwindSafe(async move {
        let _held = fixture;
        panic!("simulated panic while holding GatewayFixture");
    })
    .catch_unwind()
    .await;
    assert!(panicked.is_err(), "expected simulated panic");

    assert_active_reaches_zero(&active_counter, "panic unwind").await;
    assert_client_closed(&mut stuck, "panic unwind").await;
    drop(stuck);
    for addr in [front_addr, peer_addr] {
        assert_port_rebindable(addr, "panic unwind").await;
    }
}

/// 用短超时在 `fixture.stop()` 阶段一中途取消时，独立清理任务仍完整
/// 持有两侧 `JoinHandle` 与登记表，取消触发 `Drop` 强关半写卡住的连接、归零并释放端口。
#[tokio::test(flavor = "current_thread")]
async fn interrupting_fixture_stop_mid_phase1_force_closes_and_releases_ports() {
    let _proxy = ProxyRuntimeTestGuard::new();
    let fixture = GatewayFixture::start(route(WireProtocol::Responses), UpstreamScenario::Success)
        .await
        .expect("fixture must start");
    let front_addr = fixture.endpoint();
    let peer_addr = fixture.peer_addr;
    let active_counter = fixture.front_door_active_counter_for_test();
    let mut receipt = fixture.front_server.confirmation();

    let mut stuck = TcpStream::connect(front_addr).await.expect("connect stuck");
    stuck
        .write_all(b"POST /v1/responses HTTP/1.1\r\nHost: 127.0.0.1\r\n")
        .await
        .expect("write half-written request");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline && active_counter.load(Ordering::SeqCst) == 0 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(active_counter.load(Ordering::SeqCst), 1);

    // STOP_WINDOW 为 5s，150ms 超时必然在阶段一中途打断 stop() 并 drop 其 Future。
    let interrupted = tokio::time::timeout(Duration::from_millis(150), fixture.stop()).await;
    assert!(
        interrupted.is_err(),
        "stop() must be interrupted mid-Phase 1 while stuck request is open"
    );

    assert_eq!(receipt.wait().await, Err(ProbeError::FixtureStop));
    assert_active_reaches_zero(&active_counter, "interrupted stop mid-Phase 1").await;
    assert_client_closed(&mut stuck, "interrupted stop mid-Phase 1").await;
    drop(stuck);
    for addr in [front_addr, peer_addr] {
        assert_port_rebindable(addr, "interrupted stop mid-Phase 1").await;
    }
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn failed_connection_shutdown_withholds_receipt_until_real_stream_drops() {
    let _proxy = ProxyRuntimeTestGuard::new();
    let result = cleanup::checked(async {
        let fixture =
            GatewayFixture::start(route(WireProtocol::Responses), UpstreamScenario::Success)
                .await?;
        let registry = Arc::clone(&fixture.front_server.registry);
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (client, accepted) = tokio::join!(TcpStream::connect(addr), listener.accept());
        let mut client = client.unwrap();
        let tracked = registry.register(accepted.unwrap().0).unwrap();
        registry.fail_next_close.store(true, Ordering::SeqCst);
        let mut receipt = fixture.front_server.confirmation();
        drop(fixture);

        assert_eq!(cleanup::fence().await, Err(ProbeError::ReclaimUnconfirmed));
        assert!(registry.has_tracking_fault());
        assert_eq!(registry.active_count(), 1);
        drop(tracked);
        assert_eq!(receipt.wait().await, Err(ProbeError::FixtureStop));
        assert_eq!(registry.active_count(), 0);
        // `cleanup::fence()` above relies on paused time; resume the real clock before awaiting
        // OS loopback TCP FIN delivery so `assert_client_closed` does not auto-advance its timeout
        // on the first `Poll::Pending`.
        tokio::time::resume();
        assert_client_closed(&mut client, "failed force-close with retained connection").await;
        Ok("PASS")
    })
    .await;
    assert_eq!(result, Err(ProbeError::FixtureStop));
}

#[tokio::test(flavor = "current_thread")]
async fn canceled_serve_task_blocks_qualification_evidence() {
    let _proxy = ProxyRuntimeTestGuard::new();
    let result = cleanup::checked(async {
        let fixture =
            GatewayFixture::start(route(WireProtocol::Responses), UpstreamScenario::Success)
                .await?;
        let addresses = [fixture.endpoint(), fixture.peer_addr];
        fixture.peer_server.abort_for_test();
        assert_eq!(fixture.stop().await, Err(ProbeError::FixtureStop));
        for address in addresses {
            assert_port_rebindable(address, "serve task join fault").await;
        }
        Ok("PASS")
    })
    .await;
    assert_eq!(result, Err(ProbeError::FixtureStop));
}
