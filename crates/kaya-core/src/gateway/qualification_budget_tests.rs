use super::tests::{
    push_oauth_route, push_route, test_state, without_test_writes, RecordingHook, BOUND_ENTRY,
    TOKEN,
};
use super::{gateway_handler, serve, AppState, GatewayHandle, Shutdown, GATEWAY_LIMITS};
use crate::gateway::pipeline::Protocol;
use crate::gateway::qualification_budget::{
    AttemptSettlement, AttemptTotals, CloseReason, QualificationBudget, SettlementOutcome,
    SyntheticWire, TerminalKind, TurnKey, TurnRejection, TurnRouteBinding, TURN_HEADER,
};
use crate::gateway::state::{AdapterKind, CatalogEntry, GatewayState};
use crate::gateway::tokenize::Tokenizer;
use crate::net::proxy_test_support::ProxyRuntimeTestGuard;
use axum::body::{Body, Bytes, HttpBody};
use axum::extract::{Request, State};
use axum::handler::Handler;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::middleware::{self, Next};
use axum::response::IntoResponse;
use axum::{Json, Router};
use futures::FutureExt;
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::future::Future;
use std::net::Ipv4Addr;
use std::panic::{resume_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;

const WAIT: Duration = Duration::from_secs(5);
const CHAT: &str = "/v1/chat/completions";
const EXHAUSTED: &str = "kaya_gateway_qualification_budget_exhausted";
const CANCELED: &str = "kaya_gateway_qualification_budget_canceled";
const TARGET: &str = "kaya_gateway_qualification_budget_target";
const UNMETERED: &str = "kaya_gateway_qualification_budget_unmetered";
const MEASUREMENT_UNKNOWN: &str = "kaya_gateway_qualification_budget_measurement_unknown";
const TURN_REQUIRED: &str = "kaya_gateway_qualification_turn_required";
const OLD: &str = "synthetic-old-bearer";
const NEW: &str = "synthetic-new-bearer";

struct Fixture {
    gateway: Option<GatewayHandle>,
    peers: Vec<JoinHandle<()>>,
    stop_peers: watch::Sender<bool>,
}

impl Fixture {
    async fn run<T>(test: impl AsyncFnOnce(&mut Self) -> T) -> T {
        let mut fixture = Self {
            gateway: None,
            peers: Vec::new(),
            stop_peers: watch::channel(false).0,
        };
        let result = AssertUnwindSafe(async { test(&mut fixture).await })
            .catch_unwind()
            .await;
        fixture.stop().await;
        result.unwrap_or_else(|panic| resume_unwind(panic))
    }

    async fn gateway(&mut self, state: GatewayState) -> u16 {
        assert!(self.gateway.is_none());
        let gateway = serve(state, 0).await.unwrap();
        let port = gateway.port;
        self.gateway = Some(gateway);
        port
    }

    async fn http<T: 'static>(&mut self, handler: impl Handler<T, ()>) -> String {
        self.peer(move |listener, stop| async move {
            let cancel = stop.clone();
            // 合成响应都是有限的小 body；显式取消仍在等待响应头的上游 handler。
            let app = Router::new().fallback(handler).layer(middleware::from_fn(
                move |request: Request, next: Next| {
                    let cancel = cancel.clone();
                    async move {
                        tokio::select! {
                            biased;
                            _ = stopped(cancel) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
                            response = next.run(request) => response,
                        }
                    }
                },
            ));
            axum::serve(listener, app)
                .with_graceful_shutdown(stopped(stop))
                .await
                .unwrap();
        })
        .await
    }

    async fn peer<F>(&mut self, run: impl FnOnce(TcpListener, watch::Receiver<bool>) -> F) -> String
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        self.peers
            .push(tokio::spawn(run(listener, self.stop_peers.subscribe())));
        origin
    }

    async fn stop(self) {
        self.stop_with_timeout(WAIT).await;
    }

    async fn stop_with_timeout(mut self, timeout: Duration) {
        self.stop_peers.send_replace(true);
        // 发送端保留到连接任务退出，提前关闭会触发强制回收。
        let _shutdown = self.gateway.map(|GatewayHandle { shutdown, join, .. }| {
            let _ = shutdown.send(Shutdown::Graceful);
            self.peers.push(join);
            shutdown
        });
        // 等待网关与合成上游释放连接。超时是断言，不是脱管许可。
        let abort_handles: Vec<_> = self
            .peers
            .iter()
            .map(|handle| handle.abort_handle())
            .collect();
        let mut drain = std::pin::pin!(futures::future::join_all(self.peers));
        let (joined, on_time) = match tokio::time::timeout(timeout, &mut drain).await {
            Ok(joined) => (joined, true),
            Err(_) => {
                for handle in &abort_handles {
                    handle.abort();
                }
                let joined = tokio::time::timeout(WAIT, drain)
                    .await
                    .expect("fixture drain exceeded post-abort deadline");
                (joined, false)
            }
        };
        assert!(on_time, "fixture drain exceeded its deadline");
        assert!(
            joined.into_iter().all(|result| result.is_ok()),
            "fixture serve task did not exit normally"
        );
    }
}

async fn stopped(mut stop: watch::Receiver<bool>) {
    let _ = stop.wait_for(|stopped| *stopped).await;
}

struct DropReceipt(Option<oneshot::Sender<()>>);

impl Drop for DropReceipt {
    fn drop(&mut self) {
        let _ = self.0.take().unwrap().send(());
    }
}

#[tokio::test(flavor = "current_thread")]
async fn fixture_drains_pending_request_before_propagating_test_panic() {
    let _proxy = ProxyRuntimeTestGuard::new();
    let (entered, wait_for_entry) = oneshot::channel();
    let (dropped, mut wait_for_drop) = oneshot::channel();
    let latch = Arc::new(Mutex::new(Some((entered, DropReceipt(Some(dropped))))));
    let mut ports = None;
    // 让下游连接活得比测试体久，不能靠 panic 时客户端被 drop 解围。
    let mut downstream = None;
    let result = AssertUnwindSafe(Fixture::run(async |fixture| {
        let origin = fixture
            .http(move || {
                let (entered, receipt) = latch.lock().take().unwrap();
                async move {
                    let _receipt = receipt;
                    entered.send(()).unwrap();
                    // 回归重新引入漏取消时，也先排空再报超时；不靠此计时取得 GREEN。
                    let _ = tokio::time::timeout(2 * WAIT, std::future::pending::<()>()).await;
                    StatusCode::OK
                }
            })
            .await;
        let state = budgeted_state(&origin, 1);
        push_route(&state, &origin, false);
        let gateway_port = fixture.gateway(state).await;
        let peer_port = reqwest::Url::parse(&origin).unwrap().port().unwrap();
        ports = Some([gateway_port, peer_port]);
        tokio::time::timeout(WAIT, async {
            let mut socket = TcpStream::connect((Ipv4Addr::LOCALHOST, gateway_port))
                .await
                .unwrap();
            let body = json!({"model": format!("kaya/{BOUND_ENTRY}"), "messages": []}).to_string();
            let request = format!(
                "POST {CHAT} HTTP/1.1\r\nHost: localhost:{gateway_port}\r\nAuthorization: Bearer {TOKEN}\r\n\
                 Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(request.as_bytes()).await.unwrap();
            downstream = Some(socket);
            wait_for_entry.await.unwrap();
        })
        .await
        .expect("synthetic upstream did not enter the handler");
        assert_eq!(
            wait_for_drop.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        );
        panic!("synthetic test body failed");
    }))
    .catch_unwind()
    .await;
    assert_eq!(
        result.unwrap_err().downcast_ref::<&str>(),
        Some(&"synthetic test body failed")
    );
    assert!(
        wait_for_drop.try_recv().is_ok(),
        "fixture returned before the pending handler dropped"
    );
    for port in ports.unwrap() {
        assert!(
            TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await.is_ok(),
            "fixture listener was not released"
        );
    }
    // 监听释放并不足以证明连接退出：仍持客户端 socket，验证对端发送响应并关连接。
    let mut response = Vec::new();
    tokio::time::timeout(
        WAIT,
        downstream.unwrap().take(4096).read_to_end(&mut response),
    )
    .await
    .expect("fixture connection did not reach EOF")
    .unwrap();
    assert!(response.len() < 4096 && response.starts_with(b"HTTP/1.1 503 "));
}

fn inbound() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(WAIT)
        .build()
        .unwrap()
}

async fn chat(client: &reqwest::Client, port: u16, stream: bool) -> reqwest::Response {
    client
        .post(format!("http://127.0.0.1:{port}{CHAT}"))
        .bearer_auth(TOKEN)
        .json(&json!({
            "model": format!("kaya/{BOUND_ENTRY}"), "messages": [], "stream": stream
        }))
        .send()
        .await
        .unwrap_or_else(|_| panic!("synthetic gateway request failed"))
}

fn budgeted_state(origin: &str, limit: usize) -> GatewayState {
    let budget = QualificationBudget::new(origin, limit).unwrap();
    without_test_writes(GatewayState::new_with_qualification_budget(
        Tokenizer::new([9; 32], vec![]),
        budget,
    ))
}

fn reserved(state: &GatewayState) -> usize {
    state.qualification_budget().unwrap().reserved()
}

fn cancel(state: &GatewayState) {
    state.qualification_budget().unwrap().cancel();
}

async fn assert_error(response: reqwest::Response, status: u16, code: &str) {
    assert_eq!(response.status(), status);
    let body: Value = response
        .json()
        .await
        .unwrap_or_else(|_| panic!("synthetic gateway error body unreadable"));
    assert!(body["error"]["type"] == code, "unexpected fixed error code");
    if matches!(
        code,
        EXHAUSTED | CANCELED | TARGET | UNMETERED | MEASUREMENT_UNKNOWN | TURN_REQUIRED
    ) {
        assert!(
            body == json!({"error": {
                "type": code, "message": "qualification model request was not forwarded"
            }})
        );
    }
}

async fn assert_done(response: reqwest::Response) {
    assert_eq!(response.status(), 200);
    let body = response
        .bytes()
        .await
        .unwrap_or_else(|_| panic!("synthetic gateway stream unreadable"));
    assert!(
        body.as_ref() == b"data: [DONE]\n\n",
        "missing synthetic SSE terminator"
    );
}

async fn redirect_peer(fixture: &mut Fixture) -> (String, Arc<Mutex<Vec<bool>>>) {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = requests.clone();
    let origin = fixture
        .http(move |request: Request| {
            let seen = seen.clone();
            async move {
                let first = request.uri().path() == CHAT;
                seen.lock().push(first);
                if first {
                    (
                        StatusCode::TEMPORARY_REDIRECT,
                        [("location", "/redirected")],
                    )
                        .into_response()
                } else if request.uri().path() == "/redirected" {
                    (StatusCode::OK, "{}").into_response()
                } else {
                    StatusCode::NOT_FOUND.into_response()
                }
            }
        })
        .await;
    (origin, requests)
}

#[tokio::test(flavor = "current_thread")]
async fn ordinary_transport_rejects_loopback_307() {
    let _proxy = ProxyRuntimeTestGuard::new();
    Fixture::run(async |fixture| {
        let (origin, seen) = redirect_peer(fixture).await;
        let state = test_state();
        push_route(&state, &origin, false);
        let port = fixture.gateway(state).await;
        let response = chat(&inbound(), port, false).await;
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        assert!(!response.headers().contains_key("location"));
        assert_eq!(*seen.lock(), [true]);
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn budgeted_transport_does_not_follow_loopback_307() {
    let _proxy = ProxyRuntimeTestGuard::new();
    Fixture::run(async |fixture| {
        let (origin, seen) = redirect_peer(fixture).await;
        let state = budgeted_state(&origin, 2);
        push_route(&state, &origin, false);
        let port = fixture.gateway(state.clone()).await;
        let response = chat(&inbound(), port, false).await;
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        assert!(!response.headers().contains_key("location"));
        assert_eq!(*seen.lock(), [true]);
        assert_eq!(reserved(&state), 1);
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn budget_rejects_other_origin_without_debit_and_survives_snapshot_swap() {
    let _proxy = ProxyRuntimeTestGuard::new();
    Fixture::run(async |fixture| {
        // 先分配监听端口，再绑定预算，把同一状态的克隆交给上游观测端。
        let state_at_peer = Arc::new(std::sync::OnceLock::<GatewayState>::new());
        let peer_state = state_at_peer.clone();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_at_peer = seen.clone();
        let origin = fixture
            .http(move || {
                let seen = seen_at_peer.clone();
                let state = peer_state.clone();
                async move {
                    seen.lock().push(reserved(state.get().unwrap()));
                    StatusCode::OK
                }
            })
            .await;
        let other_hits = Arc::new(AtomicUsize::new(0));
        let hits = other_hits.clone();
        let other = fixture
            .http(move || async move {
                hits.fetch_add(1, Ordering::Relaxed);
                StatusCode::OK
            })
            .await;
        let state = budgeted_state(&origin, 1);
        assert!(state_at_peer.set(state.clone()).is_ok());
        push_route(&state, &other, false);
        let port = fixture.gateway(state.clone()).await;
        let client = inbound();
        let wrong_target = chat(&client, port, false).await;
        let after_wrong_target = reserved(&state);
        push_route(&state, &origin, false);
        let first = chat(&client, port, false).await.status();
        push_route(&state, &origin, false);
        let exhausted = chat(&client, port, false).await;

        assert_error(wrong_target, 502, TARGET).await;
        assert_eq!(other_hits.load(Ordering::Relaxed), 0);
        assert_eq!(after_wrong_target, 0);
        assert_eq!(first, 200);
        assert_error(exhausted, 429, EXHAUSTED).await;
        assert_eq!(*seen.lock(), [1]);
        assert_eq!(reserved(&state), 1);
    })
    .await;
}

struct ReplayResult {
    response: reqwest::Response,
    // 只记录旧/新凭据、注入/原体是否匹配，不保留请求内容。
    seen: Vec<(bool, bool, bool, bool)>,
    refreshes: usize,
    reserved: usize,
}

async fn replay_case(limit: usize, oauth: bool, usage: bool) -> ReplayResult {
    Fixture::run(async |fixture| {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let capture = seen.clone();
        let origin = fixture
            .http(move |headers: HeaderMap, Json(body): Json<Value>| {
                let capture = capture.clone();
                async move {
                    let auth = headers
                        .get("authorization")
                        .and_then(|value| value.to_str().ok());
                    let old = auth.is_some_and(|value| value.strip_prefix("Bearer ") == Some(OLD));
                    let new = auth.is_some_and(|value| value.strip_prefix("Bearer ") == Some(NEW));
                    let injected = body["stream_options"]["include_usage"] == true;
                    let original =
                        body == json!({"model": "m-real", "messages": [], "stream": usage});
                    capture.lock().push((old, new, injected, original));
                    if oauth && !new {
                        StatusCode::UNAUTHORIZED.into_response()
                    } else if usage && injected {
                        StatusCode::BAD_REQUEST.into_response()
                    } else if usage {
                        ([("content-type", "text/event-stream")], "data: [DONE]\n\n")
                            .into_response()
                    } else {
                        Json(json!({})).into_response()
                    }
                }
            })
            .await;
        let state = budgeted_state(&origin, limit);
        let hook = Arc::new(RecordingHook::new(Ok(NEW.into())));
        if oauth {
            push_oauth_route(&state, &origin, Some(OLD));
            state.set_auth_hook(hook.clone());
        } else {
            push_route(&state, &origin, false);
        }
        let port = fixture.gateway(state.clone()).await;
        let response = chat(&inbound(), port, usage).await;
        let seen = seen.lock().clone();
        ReplayResult {
            response,
            seen,
            refreshes: hook.refreshes().len(),
            reserved: reserved(&state),
        }
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
async fn oauth_401_refresh_is_free_but_model_replay_needs_a_second_reservation() {
    let _proxy = ProxyRuntimeTestGuard::new();
    let success = replay_case(2, true, false).await;
    let denied = replay_case(1, true, false).await;

    assert_error(denied.response, 429, EXHAUSTED).await;
    assert_eq!(denied.seen, [(true, false, false, true)]);
    assert_eq!((denied.refreshes, denied.reserved), (1, 1));
    assert_eq!(success.response.status(), 200);
    assert_eq!(
        success.seen,
        [(true, false, false, true), (false, true, false, true)]
    );
    assert_eq!((success.refreshes, success.reserved), (1, 2));
}

#[tokio::test(flavor = "current_thread")]
async fn include_usage_400_replays_original_body_only_with_a_second_reservation() {
    let _proxy = ProxyRuntimeTestGuard::new();
    let success = replay_case(2, false, true).await;
    let denied = replay_case(1, false, true).await;

    assert_error(denied.response, 429, EXHAUSTED).await;
    assert_eq!(denied.seen, [(false, false, true, false)]);
    assert_eq!((denied.refreshes, denied.reserved), (0, 1));
    assert_done(success.response).await;
    assert_eq!(
        success.seen,
        [(false, false, true, false), (false, false, false, true)]
    );
    assert_eq!((success.refreshes, success.reserved), (0, 2));
}

#[tokio::test(flavor = "current_thread")]
async fn oauth_401_then_usage_400_reserves_three_model_requests() {
    let _proxy = ProxyRuntimeTestGuard::new();
    let result = replay_case(3, true, true).await;

    assert_done(result.response).await;
    assert_eq!(
        result.seen,
        [
            (true, false, true, false),
            (false, true, true, false),
            (false, true, false, true)
        ]
    );
    assert_eq!((result.refreshes, result.reserved), (1, 3));
}

#[tokio::test(flavor = "current_thread")]
async fn two_concurrent_requests_compete_for_one_reservation() {
    let _proxy = ProxyRuntimeTestGuard::new();
    Fixture::run(async |fixture| {
        let received = Arc::new(AtomicUsize::new(0));
        let count = received.clone();
        let origin = fixture
            .http(move || async move {
                count.fetch_add(1, Ordering::Relaxed);
                StatusCode::OK
            })
            .await;
        let state = budgeted_state(&origin, 1);
        push_route(&state, &origin, false);
        let port = fixture.gateway(state.clone()).await;
        let client = inbound();
        let (a, b) = tokio::join!(chat(&client, port, false), chat(&client, port, false));
        let (success, denied) = if a.status() == 200 { (a, b) } else { (b, a) };

        assert_eq!(success.status(), 200);
        assert_error(denied, 429, EXHAUSTED).await;
        assert_eq!(received.load(Ordering::Relaxed), 1);
        assert_eq!(reserved(&state), 1);
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn cancellation_after_upstream_receipt_denies_replay_and_new_requests_without_refund() {
    let _proxy = ProxyRuntimeTestGuard::new();
    Fixture::run(async |fixture| {
        let received = Arc::new(AtomicUsize::new(0));
        let count = received.clone();
        let (notify, first_seen) = oneshot::channel();
        let (release, wait) = oneshot::channel();
        let latch = Arc::new(Mutex::new(Some((notify, wait))));
        let origin = fixture
            .http(move |Json(_): Json<Value>| {
                let latch = latch.lock().take();
                async move {
                    count.fetch_add(1, Ordering::Relaxed);
                    if let Some((notify, wait)) = latch {
                        notify.send(()).unwrap();
                        tokio::time::timeout(WAIT, wait).await.unwrap().unwrap();
                        StatusCode::BAD_REQUEST
                    } else {
                        StatusCode::OK
                    }
                }
            })
            .await;
        let state = budgeted_state(&origin, 3);
        push_route(&state, &origin, false);
        let port = fixture.gateway(state.clone()).await;
        let client = inbound();
        let first = chat(&client, port, true);
        let cancel_then_release = async {
            tokio::time::timeout(WAIT, first_seen)
                .await
                .unwrap()
                .unwrap();
            cancel(&state);
            release.send(()).unwrap();
        };
        let (first_response, ()) = tokio::join!(first, cancel_then_release);
        let next = chat(&client, port, false).await;

        assert_error(first_response, 503, CANCELED).await;
        assert_error(next, 503, CANCELED).await;
        assert_eq!(received.load(Ordering::Relaxed), 1);
        assert_eq!(reserved(&state), 1);
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn complete_http1_request_then_eof_is_not_replayed_or_refunded() {
    let _proxy = ProxyRuntimeTestGuard::new();
    Fixture::run(async |fixture| {
        let received = Arc::new(AtomicUsize::new(0));
        let count = received.clone();
        let origin = fixture
            .peer(move |listener, stop| async move {
                loop {
                    let socket = tokio::select! {
                        biased;
                        _ = stopped(stop.clone()) => break,
                        accepted = listener.accept() => accepted.unwrap().0,
                    };
                    // 只计数完整的 HTTP 请求，不把 accept 当作模型请求。
                    let read = async {
                        let mut socket = BufReader::new(socket);
                        let mut line = String::new();
                        if socket.read_line(&mut line).await.unwrap() == 0 {
                            return;
                        }
                        assert!(line == "POST /v1/chat/completions HTTP/1.1\r\n");
                        let mut length = None;
                        loop {
                            line.clear();
                            assert_ne!(socket.read_line(&mut line).await.unwrap(), 0);
                            if line == "\r\n" {
                                break;
                            }
                            if let Some((name, value)) = line.split_once(':') {
                                if name.eq_ignore_ascii_case("content-length") {
                                    length = Some(value.trim().parse::<usize>().unwrap());
                                }
                            }
                        }
                        let length = length.unwrap();
                        assert!((1..=1024).contains(&length));
                        let mut body = [0; 1024];
                        socket.read_exact(&mut body[..length]).await.unwrap();
                        count.fetch_add(1, Ordering::Relaxed);
                        // 不发响应头，关闭已收到完整请求的连接。
                    };
                    tokio::select! {
                        biased;
                        _ = stopped(stop.clone()) => break,
                        result = tokio::time::timeout(WAIT, read) => result.unwrap(),
                    }
                }
            })
            .await;
        let state = budgeted_state(&origin, 1);
        push_route(&state, &origin, false);
        let port = fixture.gateway(state.clone()).await;
        let client = inbound();
        let error = chat(&client, port, false).await;
        let next = chat(&client, port, false).await;

        assert_error(error, 502, "kaya_gateway_upstream").await;
        assert_error(next, 429, EXHAUSTED).await;
        assert_eq!(received.load(Ordering::Relaxed), 1);
        assert_eq!(reserved(&state), 1);
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn budget_refusal_preserves_anthropic_error_envelope() {
    let _proxy = ProxyRuntimeTestGuard::new();
    Fixture::run(async |fixture| {
        let origin = fixture.http(|| async { StatusCode::OK }).await;
        let state = budgeted_state(&origin, 1);
        push_route(&state, &origin, false);
        let mut snapshot = (*state.snapshot()).clone();
        snapshot.routes.get_mut("kimi-code").unwrap().protocol =
            Some(crate::gateway::pipeline::Protocol::Anthropic);
        state.swap_snapshot(snapshot);
        let port = fixture.gateway(state.clone()).await;
        cancel(&state);
        let response = inbound()
            .post(format!("http://127.0.0.1:{port}/v1/messages"))
            .header("x-api-key", TOKEN)
            .json(&json!({
                "model": format!("kaya/{BOUND_ENTRY}"), "messages": [], "max_tokens": 16
            }))
            .send()
            .await
            .unwrap_or_else(|_| panic!("synthetic gateway request failed"));

        assert_eq!(response.status(), 503);
        let body: Value = response
            .json()
            .await
            .unwrap_or_else(|_| panic!("synthetic gateway error body unreadable"));
        assert!(
            body == json!({"type": "error", "error": {
                "type": "api_error", "code": CANCELED,
                "message": "qualification model request was not forwarded"
            }})
        );
        assert_eq!(reserved(&state), 0);
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn budgeted_transport_checks_current_proxy_runtime_and_never_falls_back() {
    use crate::net::proxy::{install_direct_for_cli, install_unavailable};

    let _proxy = ProxyRuntimeTestGuard::new();
    Fixture::run(async |fixture| {
        let received = Arc::new(AtomicUsize::new(0));
        let count = received.clone();
        let origin = fixture
            .http(move || async move {
                count.fetch_add(1, Ordering::Relaxed);
                StatusCode::OK
            })
            .await;
        let state = budgeted_state(&origin, 3);
        push_route(&state, &origin, false);
        let port = fixture.gateway(state.clone()).await;
        let client = inbound();
        let first = chat(&client, port, false).await.status();
        install_unavailable("synthetic unavailable".into());
        let unavailable = chat(&client, port, false).await;
        let while_unavailable = (received.load(Ordering::Relaxed), reserved(&state));
        install_direct_for_cli();
        let recovered = chat(&client, port, false).await.status();

        assert_eq!(first, 200);
        assert_error(unavailable, 502, "kaya_gateway_upstream").await;
        assert_eq!(while_unavailable, (1, 1));
        assert_eq!(recovered, 200);
        assert_eq!(received.load(Ordering::Relaxed), 2);
        assert_eq!(reserved(&state), 2);
    })
    .await;
}

const METERED_CAP: u64 = 7;
const METERED_CHAT_LIMITS: AttemptTotals = AttemptTotals {
    requests: 8,
    input_tokens: 10_000,
    output_tokens: 100,
    cost_microusd: 100_000,
};
const METERED_ORIGINAL: &[u8] = br#"{"max_tokens":7,"messages":[],"model":"m-real","stream":true}"#;
const METERED_INJECTED: &[u8] = br#"{"max_tokens":7,"messages":[],"model":"m-real","stream":true,"stream_options":{"include_usage":true}}"#;

fn metered_state(origin: &str, limits: AttemptTotals) -> GatewayState {
    let budget = QualificationBudget::new_synthetic_metered(
        origin,
        limits,
        SyntheticWire::ChatCompletions,
        "m-real",
    )
    .unwrap();
    without_test_writes(GatewayState::new_with_qualification_budget(
        Tokenizer::new([9; 32], vec![]),
        budget,
    ))
}

fn metered_totals(state: &GatewayState) -> AttemptTotals {
    state.qualification_budget().unwrap().totals()
}

async fn metered_request(port: u16, path: &str, payload: Value) -> reqwest::Response {
    inbound()
        .post(format!("http://127.0.0.1:{port}{path}"))
        .bearer_auth(TOKEN)
        .json(&payload)
        .send()
        .await
        .unwrap_or_else(|_| panic!("synthetic gateway request failed"))
}

fn metered_chat_payload(stream: bool) -> Value {
    json!({
        "model": format!("kaya/{BOUND_ENTRY}"), "messages": [],
        "stream": stream, "max_tokens": METERED_CAP
    })
}

#[tokio::test(flavor = "current_thread")]
async fn metered_peer_sees_responses_to_chat_final_bytes_already_reserved() {
    let _proxy = ProxyRuntimeTestGuard::new();
    Fixture::run(async |fixture| {
        let state_at_peer = Arc::new(OnceLock::new());
        let state_for_peer = state_at_peer.clone();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let capture = seen.clone();
        let origin = fixture
            .http(move |method: Method, uri: Uri, body: Bytes| {
                let capture = capture.clone();
                let state = state_for_peer.clone();
                async move {
                    let exact = body.as_ref() == br#"{"max_tokens":7,"messages":[{"content":"hi","role":"user"}],"model":"m-real"}"#;
                    capture.lock().push((
                        method == Method::POST && uri.path_and_query().is_some_and(|p| p.as_str() == CHAT),
                        exact,
                        body.len() as u64,
                        metered_totals(state.get().unwrap()),
                    ));
                    Json(json!({
                        "id": "chat_1", "object": "chat.completion", "created": 1, "model": "m-real",
                        "choices": [{"index": 0, "message": {"role": "assistant", "content": "hi"},
                                     "finish_reason": "stop"}],
                    }))
                }
            })
            .await;
        let state = metered_state(&origin, METERED_CHAT_LIMITS);
        assert!(state_at_peer.set(state.clone()).is_ok());
        push_route(&state, &origin, false);
        let mut snapshot = (*state.snapshot()).clone();
        let route = snapshot.routes.get_mut("kimi-code").unwrap();
        route.protocol = Some(Protocol::OpenAiResponses);
        route.adapter = Some(AdapterKind::ResponsesToChat);
        state.swap_snapshot(snapshot);
        let port = fixture.gateway(state.clone()).await;
        let response = metered_request(port, "/v1/responses", json!({
            "model": format!("kaya/{BOUND_ENTRY}"), "input": "hi", "max_output_tokens": METERED_CAP
        })).await;

        assert_eq!(response.status(), 200);
        let seen = seen.lock();
        assert_eq!(seen.len(), 1);
        let (target, exact, bytes, at_receipt) = seen[0];
        assert!(target && exact, "peer did not receive the exact mapped Chat request");
        let expected = AttemptTotals {
            requests: 1, input_tokens: bytes, output_tokens: 7, cost_microusd: 2 * bytes + 21,
        };
        assert_eq!(at_receipt, expected);
        assert_eq!(metered_totals(&state), expected);
    }).await;
}

#[derive(Clone, Copy, Debug)]
struct MeteredReplayHop {
    old: bool,
    new: bool,
    injected: bool,
    original: bool,
    bytes: u64,
    at_receipt: AttemptTotals,
}

async fn metered_replay_case(
    output_tokens: u64,
) -> (
    reqwest::Response,
    Vec<MeteredReplayHop>,
    usize,
    AttemptTotals,
) {
    Fixture::run(async |fixture| {
        let state_at_peer = Arc::new(OnceLock::new());
        let state_for_peer = state_at_peer.clone();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let capture = seen.clone();
        let origin = fixture
            .http(move |headers: HeaderMap, body: Bytes| {
                let capture = capture.clone();
                let state = state_for_peer.clone();
                async move {
                    let auth = headers
                        .get("authorization")
                        .and_then(|value| value.to_str().ok())
                        .and_then(|value| value.strip_prefix("Bearer "));
                    let hop = MeteredReplayHop {
                        old: auth == Some(OLD),
                        new: auth == Some(NEW),
                        injected: body.as_ref() == METERED_INJECTED,
                        original: body.as_ref() == METERED_ORIGINAL,
                        bytes: body.len() as u64,
                        at_receipt: metered_totals(state.get().unwrap()),
                    };
                    capture.lock().push(hop);
                    if hop.old {
                        StatusCode::UNAUTHORIZED.into_response()
                    } else if hop.new && hop.injected {
                        StatusCode::BAD_REQUEST.into_response()
                    } else if hop.new && hop.original {
                        ([("content-type", "text/event-stream")], "data: [DONE]\n\n")
                            .into_response()
                    } else {
                        StatusCode::UNPROCESSABLE_ENTITY.into_response()
                    }
                }
            })
            .await;
        let state = metered_state(
            &origin,
            AttemptTotals {
                output_tokens,
                ..METERED_CHAT_LIMITS
            },
        );
        assert!(state_at_peer.set(state.clone()).is_ok());
        let hook = Arc::new(RecordingHook::new(Ok(NEW.into())));
        push_oauth_route(&state, &origin, Some(OLD));
        state.set_auth_hook(hook.clone());
        let port = fixture.gateway(state.clone()).await;
        let response = metered_request(port, CHAT, metered_chat_payload(true)).await;
        let hops = seen.lock().clone();
        (
            response,
            hops,
            hook.refreshes().len(),
            metered_totals(&state),
        )
    })
    .await
}

fn assert_metered_replay(
    hops: &[MeteredReplayHop],
    refreshes: usize,
    total: AttemptTotals,
    flags: &[(bool, bool, bool, bool)],
) {
    assert_eq!(refreshes, 1);
    assert_eq!(hops.len(), flags.len());
    let mut bytes = 0;
    for (index, (hop, expected)) in hops.iter().zip(flags).enumerate() {
        assert_eq!((hop.old, hop.new, hop.injected, hop.original), *expected);
        bytes += hop.bytes;
        let requests = index + 1;
        assert_eq!(
            hop.at_receipt,
            AttemptTotals {
                requests,
                input_tokens: bytes,
                output_tokens: 7 * requests as u64,
                cost_microusd: 2 * bytes + 21 * requests as u64,
            }
        );
    }
    assert_eq!(total, hops.last().unwrap().at_receipt);
}

#[tokio::test(flavor = "current_thread")]
async fn metered_output_limit_blocks_third_attempt_after_401_and_400() {
    let _proxy = ProxyRuntimeTestGuard::new();
    let (response, hops, refreshes, total) = metered_replay_case(14).await;
    assert_error(response, 429, EXHAUSTED).await;
    assert_metered_replay(
        &hops,
        refreshes,
        total,
        &[(true, false, true, false), (false, true, true, false)],
    );
}

#[tokio::test(flavor = "current_thread")]
async fn metered_third_attempt_reserves_the_uninjected_bytes() {
    let _proxy = ProxyRuntimeTestGuard::new();
    let (response, hops, refreshes, total) = metered_replay_case(21).await;
    assert_done(response).await;
    assert_metered_replay(
        &hops,
        refreshes,
        total,
        &[
            (true, false, true, false),
            (false, true, true, false),
            (false, true, false, true),
        ],
    );
}

#[tokio::test(flavor = "current_thread")]
async fn metered_concurrent_requests_compete_for_only_the_last_fee() {
    let _proxy = ProxyRuntimeTestGuard::new();
    Fixture::run(async |fixture| {
        let received = Arc::new(Mutex::new(Vec::new()));
        let capture = received.clone();
        let origin = fixture
            .http(move |body: Bytes| {
                let capture = capture.clone();
                async move {
                    capture.lock().push(body.len() as u64);
                    Json(json!({}))
                }
            })
            .await;
        let bytes =
            br#"{"max_tokens":7,"messages":[],"model":"m-real","stream":false}"#.len() as u64;
        let fee = 2 * bytes + 21;
        let state = metered_state(
            &origin,
            AttemptTotals {
                cost_microusd: fee,
                ..METERED_CHAT_LIMITS
            },
        );
        push_route(&state, &origin, false);
        let port = fixture.gateway(state.clone()).await;
        let (a, b) = tokio::join!(
            metered_request(port, CHAT, metered_chat_payload(false)),
            metered_request(port, CHAT, metered_chat_payload(false)),
        );
        let (success, denied) = if a.status() == 200 { (a, b) } else { (b, a) };
        assert_eq!(success.status(), 200);
        assert_error(denied, 429, EXHAUSTED).await;
        assert_eq!(*received.lock(), [bytes]);
        assert_eq!(
            metered_totals(&state),
            AttemptTotals {
                requests: 1,
                input_tokens: bytes,
                output_tokens: 7,
                cost_microusd: fee,
            }
        );
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn metered_missing_cap_gets_fixed_error_and_never_reaches_peer() {
    let _proxy = ProxyRuntimeTestGuard::new();
    Fixture::run(async |fixture| {
        let received = Arc::new(AtomicUsize::new(0));
        let capture = received.clone();
        let origin = fixture
            .http(move || {
                capture.fetch_add(1, Ordering::Relaxed);
                async { StatusCode::OK }
            })
            .await;
        let state = metered_state(&origin, METERED_CHAT_LIMITS);
        push_route(&state, &origin, false);
        let port = fixture.gateway(state.clone()).await;
        let response = metered_request(
            port,
            CHAT,
            json!({
                "model": format!("kaya/{BOUND_ENTRY}"), "messages": []
            }),
        )
        .await;
        assert_error(response, 502, UNMETERED).await;
        assert_eq!(received.load(Ordering::Relaxed), 0);
        assert_eq!(metered_totals(&state), AttemptTotals::default());
    })
    .await;
}

const RESPONSES: &str = "/v1/responses";
const RESPONSES_DELTA: &str =
    "data: {\"type\":\"response.output_text.delta\",\"delta\":\"synthetic\"}\n\n";

fn settled_state(origin: &str, limits: AttemptTotals, wire: SyntheticWire) -> GatewayState {
    let budget =
        QualificationBudget::new_synthetic_settled(origin, limits, wire, "m-real").unwrap();
    without_test_writes(GatewayState::new_with_qualification_budget(
        Tokenizer::new([9; 32], vec![]),
        budget,
    ))
}

fn response_state(origin: &str, wire: SyntheticWire, adapter: Option<AdapterKind>) -> GatewayState {
    let state = settled_state(origin, METERED_CHAT_LIMITS, wire);
    push_route(&state, origin, false);
    let mut snapshot = (*state.snapshot()).clone();
    let route = snapshot.routes.get_mut("kimi-code").unwrap();
    route.protocol = Some(Protocol::OpenAiResponses);
    route.adapter = adapter;
    state.swap_snapshot(snapshot);
    state
}

fn responses_payload(stream: bool) -> Value {
    json!({
        "model": format!("kaya/{BOUND_ENTRY}"), "input": "hi",
        "stream": stream, "max_output_tokens": METERED_CAP
    })
}

fn totals_for(input: u64, output: u64) -> AttemptTotals {
    AttemptTotals {
        requests: 1,
        input_tokens: input,
        output_tokens: output,
        cost_microusd: 2 * input + 3 * output,
    }
}

fn settlements(state: &GatewayState) -> Vec<AttemptSettlement> {
    state.qualification_budget().unwrap().settlements()
}

fn assert_settlement(
    rows: &[AttemptSettlement],
    sequence: usize,
    input: u64,
    outcome: SettlementOutcome,
) {
    let row = rows
        .get(sequence - 1)
        .unwrap_or_else(|| panic!("settlement row {sequence} missing"));
    assert_eq!(row.sequence, sequence);
    assert_eq!(row.turn_sequence, None);
    assert_eq!(row.reserved, totals_for(input, 7));
    assert_eq!(row.outcome, outcome);
    if outcome == SettlementOutcome::Unknown {
        assert!(
            row.diagnostic.is_some(),
            "Unknown must carry a fixed zero-content diagnostic"
        );
    } else {
        assert!(
            row.diagnostic.is_none(),
            "Measured/Failed must not carry an Unknown diagnostic"
        );
    }
}

fn responses_result(input: u64, output: u64) -> Value {
    json!({
        "id": "resp_synthetic", "status": "completed", "model": "m-real", "output": [],
        "usage": {"input_tokens": input, "output_tokens": output, "total_tokens": input + output}
    })
}

fn responses_terminal(input: u64, output: u64, eol: &str) -> String {
    let event = json!({"type": "response.completed", "response": responses_result(input, output)});
    format!("event: response.completed{eol}data: {event}{eol}{eol}")
}

#[tokio::test(flavor = "current_thread")]
async fn turn_r40_binds_the_authenticated_agent_and_effective_catalog_route_over_tcp() {
    const OTHER_TOKEN: &str = "kayagw_other_synthetic";
    let _proxy = ProxyRuntimeTestGuard::new();
    Fixture::run(async |fixture| {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let capture = seen.clone();
        let origin = fixture
            .http(move |uri: Uri, headers: HeaderMap, body: Bytes| {
                let capture = capture.clone();
                async move {
                    let value: Value = serde_json::from_slice(&body).unwrap();
                    assert!(uri.path() == RESPONSES && value["model"] == "m-real");
                    assert!(!headers.contains_key(TURN_HEADER), "private header leaked");
                    let input = body.len() as u64;
                    capture.lock().push(input);
                    Json(responses_result(input, 2))
                }
            })
            .await;
        let budget = QualificationBudget::new_synthetic_turn_scoped(
            &origin,
            METERED_CHAT_LIMITS,
            SyntheticWire::Responses,
            "m-real",
            2,
            TurnRouteBinding {
                agent_id: "kimi-code".into(),
                provider_id: "p_bound01".into(),
                route_id: format!("p_bound01:{BOUND_ENTRY}"),
                inbound_protocol: Protocol::OpenAiResponses,
            },
        )
        .unwrap();
        let state = without_test_writes(GatewayState::new_with_qualification_budget(
            Tokenizer::new([9; 32], vec![]),
            budget,
        ));
        push_route(&state, &origin, false);
        let mut snapshot = (*state.snapshot()).clone();
        let bound = snapshot.routes.get_mut("kimi-code").unwrap();
        bound.protocol = Some(Protocol::OpenAiResponses);
        bound
            .extra_headers
            .push((TURN_HEADER.into(), "synthetic-injection".into()));
        let bound = bound.clone();
        snapshot
            .tokens
            .insert(OTHER_TOKEN.into(), "other-agent".into());
        snapshot.routes.insert("other-agent".into(), bound.clone());
        let alternate = crate::gateway::state::EntryRoute {
            provider_id: "p_other".into(),
            route_id: "p_other:m_alt".into(),
            ..bound
        };
        snapshot.catalog.insert(
            alternate.route_id.clone(),
            CatalogEntry {
                provider_id: alternate.provider_id.clone(),
                model_id: "m_alt".into(),
                slug: Some("alternate".into()),
                routes: [(Protocol::OpenAiResponses, alternate)].into(),
                ..CatalogEntry::default()
            },
        );
        state.swap_snapshot(snapshot);
        let budget = state.qualification_budget().unwrap();
        let turn = budget.begin_turn(TurnKey { thread: 1, turn: 1 }).unwrap();
        let port = fixture.gateway(state.clone()).await;
        let send = async |token: &str, alias: &str| {
            let mut payload = responses_payload(false);
            payload["model"] = json!(format!("kaya/{alias}"));
            inbound()
                .post(format!("http://127.0.0.1:{port}{RESPONSES}"))
                .bearer_auth(token)
                .header(TURN_HEADER, turn.proof().header_value())
                .json(&payload)
                .send()
                .await
                .unwrap_or_else(|_| panic!("synthetic TCP request failed"))
        };
        for (token, alias) in [(OTHER_TOKEN, BOUND_ENTRY), (TOKEN, "alternate")] {
            assert_error(send(token, alias).await, 403, TURN_REQUIRED).await;
            assert!(seen.lock().is_empty());
            assert!(settlements(&state).is_empty());
            assert_eq!(metered_totals(&state), AttemptTotals::default());
        }
        let accepted = send(TOKEN, BOUND_ENTRY).await;
        assert_eq!(accepted.status(), 200);
        assert!(accepted.bytes().await.is_ok());
        let input = seen.lock().clone();
        assert_eq!(input.len(), 1);
        assert_eq!(
            settlements(&state),
            [AttemptSettlement {
                sequence: 1,
                turn_sequence: Some(1),
                reserved: totals_for(input[0], 7),
                outcome: SettlementOutcome::Measured(totals_for(input[0], 2)),
                diagnostic: None,
            }]
        );
        budget.cancel();
        assert_eq!(
            budget.begin_turn(TurnKey { thread: 2, turn: 1 }).err(),
            Some(TurnRejection::Closed)
        );
        assert_error(send(TOKEN, BOUND_ENTRY).await, 503, CANCELED).await;
        assert_eq!(seen.lock().len(), 1);
        assert_eq!(metered_totals(&state), totals_for(input[0], 7));
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn settlement_chat_json_requires_positive_finish() {
    let _proxy = ProxyRuntimeTestGuard::new();
    for (choices, valid) in [
        (
            json!([{"index":0,"message":{"role":"assistant"},"finish_reason":"stop"}]),
            true,
        ),
        (
            json!([{"index":0,"message":{"role":"assistant"},"finish_reason":"length"}]),
            false,
        ),
        (json!([{"index":0,"message":{"role":"assistant"}}]), false),
        (
            json!([{"message":{"role":"assistant"},"finish_reason":"stop"}]),
            false,
        ),
        (
            json!([{"index":"0","message":{"role":"assistant"},"finish_reason":"stop"}]),
            false,
        ),
        (
            json!([{"index":0,"message":{"role":"assistant"},"finish_reason":"stop"},{"index":0,"message":{"role":"assistant"},"finish_reason":"stop"}]),
            false,
        ),
        (json!([]), false),
        (
            json!([{"index":0,"message":{"role":"assistant"},"finish_reason":"stop"},{"index":1,"message":{"role":"assistant"},"finish_reason":"length"}]),
            false,
        ),
        (
            json!([{"index":0,"message":"bad","finish_reason":"stop"}]),
            false,
        ),
    ] {
        Fixture::run(async |fixture| {
            let origin = fixture.http(move |body: Bytes| {
                let choices = choices.clone();
                async move { Json(json!({"object":"chat.completion","model":"m-real","choices":choices,"usage":{"prompt_tokens":body.len(),"completion_tokens":2}})) }
            }).await;
            let state = settled_state(&origin, METERED_CHAT_LIMITS, SyntheticWire::ChatCompletions);
            push_route(&state, &origin, false);
            let port = fixture.gateway(state.clone()).await;
            let response = metered_request(port, CHAT, metered_chat_payload(false)).await;
            assert_eq!(response.status(), 200);
            response.bytes().await.unwrap();
            let rows = settlements(&state);
            assert_eq!(matches!(rows[0].outcome, SettlementOutcome::Measured(_)), valid);
            if !valid {
                assert_eq!(rows[0].outcome, SettlementOutcome::Unknown);
                assert_error(metered_request(port, CHAT, metered_chat_payload(false)).await, 503, MEASUREMENT_UNKNOWN).await;
            }
        }).await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn settlement_json_measures_each_send_without_refunding() {
    let _proxy = ProxyRuntimeTestGuard::new();
    Fixture::run(async |fixture| {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let capture = seen.clone();
        let origin = fixture
            .http(move |body: Bytes| {
                let capture = capture.clone();
                async move {
                    let mut requests = capture.lock();
                    let input = body.len() as u64;
                    requests.push(input);
                    Json(json!({
                        "object": "chat.completion", "model": "m-real",
                        "choices": [{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],
                        "usage": {"prompt_tokens": input, "completion_tokens": requests.len() + 1}
                    }))
                }
            })
            .await;
        let state = settled_state(
            &origin,
            AttemptTotals {
                output_tokens: 14,
                ..METERED_CHAT_LIMITS
            },
            SyntheticWire::ChatCompletions,
        );
        push_route(&state, &origin, false);
        let port = fixture.gateway(state.clone()).await;
        let mut second = metered_chat_payload(false);
        second["messages"] = json!([{"role":"user","content":"a longer synthetic input"}]);
        for payload in [metered_chat_payload(false), second] {
            let response = metered_request(port, CHAT, payload).await;
            assert_eq!(response.status(), 200);
            assert!(response.bytes().await.is_ok());
        }
        assert_error(
            metered_request(port, CHAT, metered_chat_payload(false)).await,
            429,
            EXHAUSTED,
        )
        .await;
        let inputs = seen.lock().clone();
        assert_eq!(inputs.len(), 2);
        assert!(inputs[0] < inputs[1]);
        let rows = settlements(&state);
        assert_eq!(rows.len(), 2, "two sends must have independent rows");
        for (i, input) in inputs.iter().copied().enumerate() {
            assert_settlement(
                &rows,
                i + 1,
                input,
                SettlementOutcome::Measured(totals_for(input, i as u64 + 2)),
            );
        }
        assert_eq!(
            metered_totals(&state),
            AttemptTotals {
                requests: 2,
                output_tokens: 14,
                cost_microusd: 2 * (inputs[0] + inputs[1]) + 42,
                input_tokens: inputs[0] + inputs[1],
            }
        );
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn settlement_native_and_responses_to_chat_sse_use_raw_upstream() {
    let _proxy = ProxyRuntimeTestGuard::new();
    for adapter in [None, Some(AdapterKind::ResponsesToChat)] {
        Fixture::run(async |fixture| {
            let seen = Arc::new(Mutex::new(Vec::new()));
            let capture = seen.clone();
            let origin = fixture
                .http(move |uri: Uri, body: Bytes| {
                    let capture = capture.clone();
                    async move {
                        let input = body.len() as u64;
                        let chat = adapter.is_some();
                        capture.lock().push((input, uri.path() == if chat { CHAT } else { RESPONSES }));
                        let (content_type, body) = if chat {
                            let delta = json!({
                                "id":"chat_synthetic", "object":"chat.completion.chunk",
                                "model":"m-real", "created":1,
                                "choices":[{"index":0,"delta":{"content":"synthetic"},"finish_reason":"stop"}]
                            });
                            let usage = json!({
                                "id":"chat_synthetic", "object":"chat.completion.chunk",
                                "model":"m-real", "created":1, "choices":[],
                                "usage":{"prompt_tokens":input,"completion_tokens":2}
                            });
                            ("text/event-stream", format!("data: {delta}\n\ndata: {usage}\n\ndata: [DONE]\n\n"))
                        } else {
                            // 错标 JSON 强制经过原生 SSE 嗅探，前缀也必须只计一次。
                            ("application/json", format!("{RESPONSES_DELTA}{}", responses_terminal(input, 2, "\r\n")))
                        };
                        ([("content-type", content_type)], body)
                    }
                })
                .await;
            let wire = if adapter.is_some() {
                SyntheticWire::ChatCompletions
            } else {
                SyntheticWire::Responses
            };
            let state = response_state(&origin, wire, adapter);
            let port = fixture.gateway(state.clone()).await;
            let response = metered_request(port, RESPONSES, responses_payload(true)).await;
            assert_eq!(response.status(), 200);
            let body = response.text().await.unwrap();
            assert!(body.contains("response.completed"), "inbound Responses did not finish");
            let seen = seen.lock();
            assert_eq!(seen.len(), 1);
            let (input, exact_path) = seen[0];
            assert!(exact_path);
            let rows = settlements(&state);
            assert_eq!(rows.len(), 1);
            assert_settlement(&rows, 1, input, SettlementOutcome::Measured(totals_for(input, 2)));
            assert_eq!(metered_totals(&state), totals_for(input, 7));
        }).await;
    }
}

#[derive(Clone, Copy, Debug)]
enum Unproven {
    MissingOutput,
    WrongInput,
    ExcessOutput,
    WrongModel,
    InvalidUtf8,
    OverLimitJson,
    SseCleanEof,
    SseUnsubmittedTerminal,
    SseOversizeAfterTerminal,
}

impl Unproven {
    fn reply(self, input: u64) -> (&'static str, Vec<u8>) {
        match self {
            Self::SseCleanEof => ("text/event-stream", RESPONSES_DELTA.as_bytes().to_vec()),
            Self::SseUnsubmittedTerminal => {
                let mut raw = responses_terminal(input, 2, "\n").into_bytes();
                assert_eq!(raw.pop(), Some(b'\n'));
                ("text/event-stream", raw)
            }
            Self::SseOversizeAfterTerminal => {
                let mut raw = responses_terminal(input, 2, "\n").into_bytes();
                raw.resize(65_537, b' ');
                ("text/event-stream", raw)
            }
            _ => {
                let mut result = responses_result(input, 2);
                match self {
                    Self::MissingOutput => {
                        result["usage"]
                            .as_object_mut()
                            .unwrap()
                            .remove("output_tokens");
                        // 即使 total 与 input 一致，也不能替代缺失的 output。
                        result["usage"]["total_tokens"] = json!(input);
                    }
                    Self::WrongInput => result = responses_result(input + 1, 2),
                    Self::ExcessOutput => result = responses_result(input, 8),
                    Self::WrongModel => result["model"] = json!("wrong"),
                    _ => {}
                }
                let mut raw = result.to_string().into_bytes();
                match self {
                    Self::InvalidUtf8 => {
                        raw.pop();
                        raw.extend_from_slice(b",\"ignored\":\"\xff\"}");
                    }
                    Self::OverLimitJson => raw.resize(65_537, b' '),
                    _ => {}
                }
                ("application/json", raw)
            }
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn settlement_unproven_responses_are_not_charged_as_measured_or_sent_again() {
    let _proxy = ProxyRuntimeTestGuard::new();
    for case in [
        Unproven::MissingOutput,
        Unproven::WrongInput,
        Unproven::ExcessOutput,
        Unproven::WrongModel,
        Unproven::InvalidUtf8,
        Unproven::OverLimitJson,
        Unproven::SseCleanEof,
        Unproven::SseUnsubmittedTerminal,
        Unproven::SseOversizeAfterTerminal,
    ] {
        Fixture::run(async |fixture| {
            let seen = Arc::new(Mutex::new(Vec::new()));
            let capture = seen.clone();
            let origin = fixture
                .http(move |body: Bytes| {
                    let capture = capture.clone();
                    async move {
                        let input = body.len() as u64;
                        capture.lock().push(input);
                        let (content_type, raw) = case.reply(input);
                        ([("content-type", content_type)], raw)
                    }
                })
                .await;
            let state = response_state(&origin, SyntheticWire::Responses, None);
            let port = fixture.gateway(state.clone()).await;
            let first = metered_request(port, RESPONSES, responses_payload(true)).await;
            assert_eq!(first.status(), 200);
            assert!(first.bytes().await.is_ok());
            let next = metered_request(port, RESPONSES, responses_payload(true)).await;
            let seen = seen.lock().clone();
            assert_eq!(seen.len(), 1, "{case:?}: unknown must stop the next send");
            assert_settlement(&settlements(&state), 1, seen[0], SettlementOutcome::Unknown);
            assert_eq!(metered_totals(&state), totals_for(seen[0], 7));
            assert_error(next, 503, MEASUREMENT_UNKNOWN).await;
        })
        .await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn settlement_401_and_injected_400_never_retry() {
    let _proxy = ProxyRuntimeTestGuard::new();
    for upstream_status in [StatusCode::UNAUTHORIZED, StatusCode::BAD_REQUEST] {
        Fixture::run(async |fixture| {
            let seen = Arc::new(Mutex::new(Vec::new()));
            let capture = seen.clone();
            let origin = fixture
                .http(move |headers: HeaderMap, body: Bytes| {
                    let capture = capture.clone();
                    async move {
                        capture.lock().push((
                            body.len() as u64,
                            body.as_ref() == METERED_INJECTED,
                            headers
                                .get("authorization")
                                .and_then(|h| h.to_str().ok())
                                .and_then(|h| h.strip_prefix("Bearer "))
                                == Some(OLD),
                        ));
                        (upstream_status, Json(json!({"error": {}})))
                    }
                })
                .await;
            let state = settled_state(&origin, METERED_CHAT_LIMITS, SyntheticWire::ChatCompletions);
            push_oauth_route(&state, &origin, Some(OLD));
            let hook = Arc::new(RecordingHook::new(Ok(NEW.into())));
            state.set_auth_hook(hook.clone());
            let port = fixture.gateway(state.clone()).await;
            let first = metered_request(port, CHAT, metered_chat_payload(true)).await;
            assert_eq!(first.status(), upstream_status);
            assert!(first.bytes().await.is_ok());
            let first_hops = seen.lock().clone();
            let next = metered_request(port, CHAT, metered_chat_payload(true)).await;
            assert_eq!(
                hook.refreshes().len(),
                0,
                "unknown 401 must not start refresh"
            );
            assert_eq!(
                first_hops.len(),
                1,
                "unknown 400 must not remove injection and retry"
            );
            let (input, injected, old) = first_hops[0];
            assert!(injected && old);
            assert_eq!(seen.lock().len(), 1);
            let rows = settlements(&state);
            assert_settlement(&rows, 1, input, SettlementOutcome::Unknown);
            let diagnostic = rows[0].diagnostic.expect("non-2xx must carry a diagnostic");
            assert_eq!(diagnostic.close, CloseReason::HttpNon2xx);
            assert_eq!(diagnostic.http_status, upstream_status.as_u16());
            assert_eq!(diagnostic.terminal, TerminalKind::None);
            assert!(!diagnostic.terminal_has_usage);
            assert_eq!(metered_totals(&state), totals_for(input, 7));
            assert_error(next, 503, MEASUREMENT_UNKNOWN).await;
        })
        .await;
    }
}

async fn keepalive_probe(port: u16) -> BufReader<TcpStream> {
    tokio::time::timeout(WAIT, async {
        let mut socket = BufReader::new(
            TcpStream::connect((Ipv4Addr::LOCALHOST, port))
                .await
                .unwrap(),
        );
        let request = format!("HEAD /health HTTP/1.1\r\nHost: localhost:{port}\r\n\r\n");
        for _ in 0..2 {
            socket
                .get_mut()
                .write_all(request.as_bytes())
                .await
                .unwrap();
            let mut line = String::new();
            socket.read_line(&mut line).await.unwrap();
            assert!(line.starts_with("HTTP/1.1 200 "));
            loop {
                line.clear();
                assert_ne!(socket.read_line(&mut line).await.unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
            }
        }
        socket
    })
    .await
    .expect("gateway keepalive control did not complete")
}

#[tokio::test(flavor = "current_thread")]
async fn settlement_transport_break_and_client_drop_do_not_close_as_measured() {
    let _proxy = ProxyRuntimeTestGuard::new();
    for disconnect_client in [false, true] {
        let keepalive = Fixture::run(async |fixture| {
            let seen = Arc::new(Mutex::new(Vec::new()));
            let capture = seen.clone();
            let (break_transport, wait_for_break) = oneshot::channel();
            let (dropped, wait_for_drop) = oneshot::channel();
            let signal = Arc::new(Mutex::new(Some((
                wait_for_break,
                DropReceipt(Some(dropped)),
            ))));
            let origin = fixture
                .http(move |body: Bytes| {
                    let capture = capture.clone();
                    let signal = signal.lock().take();
                    async move {
                        let input = body.len() as u64;
                        capture.lock().push(input);
                        let Some((gate, receipt)) = signal else {
                            return Json(responses_result(input, 2)).into_response();
                        };
                        let raw = async_stream::stream! {
                            let _receipt = receipt;
                            // 完整终局已到也还不是可信 EOF。
                            yield Ok(Bytes::from(responses_terminal(input, 2, "\n")));
                            if gate.await.is_ok() {
                                yield Err(std::io::Error::other("synthetic broken transport"));
                            }
                        };
                        (
                            [("content-type", "text/event-stream")],
                            axum::body::Body::from_stream(raw),
                        )
                            .into_response()
                    }
                })
                .await;
            let state = response_state(&origin, SyntheticWire::Responses, None);
            let port = fixture.gateway(state.clone()).await;
            let keepalive = keepalive_probe(port).await;
            let mut first = metered_request(port, RESPONSES, responses_payload(true)).await;
            assert_eq!(first.status(), 200);
            let mut upstream_terminal = Vec::new();
            while !upstream_terminal.ends_with(b"\n\n") {
                upstream_terminal.extend_from_slice(&first.chunk().await.unwrap().unwrap());
                assert!(upstream_terminal.len() <= 4096);
            }
            assert!(upstream_terminal
                .windows(b"response.completed".len())
                .any(|w| w == b"response.completed"));
            let before = settlements(&state);
            if disconnect_client {
                drop(first);
                // 不能靠放行 peer、idle 超时或 fixture stop 让 guard 结束。
                tokio::time::timeout(WAIT, wait_for_drop)
                    .await
                    .unwrap()
                    .unwrap();
                assert!(
                    break_transport.is_closed(),
                    "peer body survived downstream Drop"
                );
            } else {
                break_transport.send(()).unwrap();
                let tail = first.text().await.unwrap();
                assert!(tail.contains("kaya_gateway_upstream_idle"));
                tokio::time::timeout(WAIT, wait_for_drop)
                    .await
                    .unwrap()
                    .unwrap();
            }
            let next = metered_request(port, RESPONSES, responses_payload(true)).await;
            let seen = seen.lock().clone();
            assert_eq!(
                seen.len(),
                1,
                "no send after the first attempt lost its transport"
            );
            assert_settlement(&before, 1, seen[0], SettlementOutcome::Pending);
            assert_settlement(&settlements(&state), 1, seen[0], SettlementOutcome::Unknown);
            assert_eq!(metered_totals(&state), totals_for(seen[0], 7));
            assert_error(next, 503, MEASUREMENT_UNKNOWN).await;
            keepalive
        })
        .await;
        let mut keepalive = keepalive;
        assert_eq!(
            tokio::time::timeout(WAIT, keepalive.read(&mut [0]))
                .await
                .unwrap()
                .unwrap(),
            0
        );
    }
}

#[tokio::test(flavor = "current_thread")]
async fn settlement_late_measured_send_cannot_reopen_either_fence() {
    let _proxy = ProxyRuntimeTestGuard::new();
    for canceled in [false, true] {
        Fixture::run(async |fixture| {
            let seen = Arc::new(Mutex::new(Vec::new()));
            let capture = seen.clone();
            let (entered, wait_for_entry) = oneshot::channel();
            let (release, wait_for_release) = oneshot::channel();
            let signal = Arc::new(Mutex::new(Some((entered, wait_for_release))));
            let origin = fixture
                .http(move |body: Bytes| {
                    let capture = capture.clone();
                    let signal = signal.lock().take();
                    async move {
                        let input = body.len() as u64;
                        capture.lock().push(input);
                        if let Some((entered, release)) = signal {
                            entered.send(()).unwrap();
                            release.await.unwrap();
                            Json(responses_result(input, 2))
                        } else {
                            Json(json!({}))
                        }
                    }
                })
                .await;
            let state = response_state(&origin, SyntheticWire::Responses, None);
            let port = fixture.gateway(state.clone()).await;
            let (late, count_at_fence) = tokio::join!(
                metered_request(port, RESPONSES, responses_payload(false)),
                async {
                    tokio::time::timeout(WAIT, wait_for_entry)
                        .await
                        .unwrap()
                        .unwrap();
                    if canceled {
                        cancel(&state);
                    } else {
                        let unknown =
                            metered_request(port, RESPONSES, responses_payload(false)).await;
                        assert_eq!(unknown.status(), 200);
                        assert!(unknown.bytes().await.is_ok());
                    }
                    let count = seen.lock().len();
                    release.send(()).unwrap();
                    count
                }
            );
            assert_eq!(late.status(), 200);
            assert!(late.bytes().await.is_ok());
            let next = metered_request(port, RESPONSES, responses_payload(false)).await;
            let seen = seen.lock().clone();
            assert_eq!(count_at_fence, if canceled { 1 } else { 2 });
            assert_eq!(
                seen.len(),
                count_at_fence,
                "late measurement must not reopen the batch"
            );
            let rows = settlements(&state);
            assert_eq!(rows.len(), seen.len());
            assert_settlement(
                &rows,
                1,
                seen[0],
                SettlementOutcome::Measured(totals_for(seen[0], 2)),
            );
            if !canceled {
                assert_settlement(&rows, 2, seen[1], SettlementOutcome::Unknown);
            }
            assert_error(
                next,
                503,
                if canceled {
                    CANCELED
                } else {
                    MEASUREMENT_UNKNOWN
                },
            )
            .await;
        })
        .await;
    }
}

fn r1_chat_stop_stream(input: u64, usage_type: Option<&str>, done: bool) -> String {
    let stop = json!({
        "id":"chat_synthetic", "object":"chat.completion.chunk", "model":"m-real", "created":1,
        "choices":[{"index":0,"delta":{},"finish_reason":"stop"}]
    });
    let mut usage = json!({
        "id":"chat_synthetic", "object":"chat.completion.chunk", "model":"m-real", "created":1,
        "choices":[], "usage":{"prompt_tokens":input,"completion_tokens":2}
    });
    if let Some(kind) = usage_type {
        usage["type"] = json!(kind);
    }
    let terminal = if done { "data: [DONE]\n\n" } else { "" };
    format!("data: {stop}\n\ndata: {usage}\n\n{terminal}")
}

#[tokio::test(flavor = "current_thread")]
async fn settlement_chat_usage_and_done_without_finish_fences_next_request() {
    let _proxy = ProxyRuntimeTestGuard::new();
    Fixture::run(async |fixture| {
        let origin = fixture.http(move |body: Bytes| async move {
            let usage = json!({"object":"chat.completion.chunk","model":"m-real","choices":[],"usage":{"prompt_tokens":body.len(),"completion_tokens":2}});
            ([ ("content-type", "text/event-stream") ], format!("data: {usage}\n\ndata: [DONE]\n\n"))
        }).await;
        let state = settled_state(&origin, METERED_CHAT_LIMITS, SyntheticWire::ChatCompletions);
        push_route(&state, &origin, false);
        let port = fixture.gateway(state.clone()).await;
        let first = metered_request(port, CHAT, metered_chat_payload(true)).await;
        assert_eq!(first.status(), 200);
        first.bytes().await.unwrap();
        assert_eq!(settlements(&state)[0].outcome, SettlementOutcome::Unknown);
        assert_error(metered_request(port, CHAT, metered_chat_payload(true)).await, 503, MEASUREMENT_UNKNOWN).await;
    }).await;
}

#[tokio::test(flavor = "current_thread")]
async fn settlement_r1_native_chat_error_usage_cannot_measure_or_authorize_next() {
    let _proxy = ProxyRuntimeTestGuard::new();
    Fixture::run(async |fixture| {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let capture = seen.clone();
        let origin = fixture
            .http(move |body: Bytes| {
                let capture = capture.clone();
                async move {
                    let input = body.len() as u64;
                    capture.lock().push(input);
                    (
                        [("content-type", "text/event-stream")],
                        r1_chat_stop_stream(input, Some("error"), true),
                    )
                }
            })
            .await;
        let state = settled_state(&origin, METERED_CHAT_LIMITS, SyntheticWire::ChatCompletions);
        push_route(&state, &origin, false);
        let port = fixture.gateway(state.clone()).await;
        let first = metered_request(port, CHAT, metered_chat_payload(true)).await;
        assert_eq!(first.status(), 200);
        assert!(first.bytes().await.unwrap().ends_with(b"data: [DONE]\n\n"));
        let rows = settlements(&state);
        let next = metered_request(port, CHAT, metered_chat_payload(true)).await;
        let seen = seen.lock().clone();
        assert_eq!(
            (
                rows.first().map(|row| row.outcome),
                next.status().as_u16(),
                seen.len()
            ),
            (Some(SettlementOutcome::Unknown), 503, 1),
            "explicit Chat error must override valid usage and raw [DONE]",
        );
        assert_eq!(rows.len(), 1);
        assert_settlement(&rows, 1, seen[0], SettlementOutcome::Unknown);
        assert_eq!(metered_totals(&state), totals_for(seen[0], 7));
        assert_error(next, 503, MEASUREMENT_UNKNOWN).await;
    })
    .await;
}

async fn check_r1_completion_marker(
    wire: SyntheticWire,
    sse: bool,
    field: &'static str,
    contradictory: Value,
) {
    let _proxy = ProxyRuntimeTestGuard::new();
    for (marker, valid) in [
        (None, true),
        (Some(Value::Null), true),
        (Some(contradictory), false),
    ] {
        Fixture::run(async |fixture| {
            let seen = Arc::new(Mutex::new(Vec::new()));
            let capture = seen.clone();
            let origin = fixture
                .http(move |body: Bytes| {
                    let marker = marker.clone();
                    let capture = capture.clone();
                    async move {
                        let input = body.len() as u64;
                        capture.lock().push(input);
                        let mut result = match wire {
                            SyntheticWire::Responses => responses_result(input, 2),
                            SyntheticWire::ChatCompletions => json!({
                                "object":"chat.completion", "model":"m-real",
                                "choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],
                                "usage":{"prompt_tokens":input,"completion_tokens":2}
                            }),
                        };
                        result["error"] = Value::Null;
                        if let Some(marker) = marker {
                            result[field] = marker;
                        }
                        if sse {
                            let completed = json!({"type":"response.completed","response":result});
                            (
                                [("content-type", "text/event-stream")],
                                format!("event: response.completed\ndata: {completed}\n\n"),
                            )
                                .into_response()
                        } else {
                            Json(result).into_response()
                        }
                    }
                })
                .await;
            let (state, path, payload) = match wire {
                SyntheticWire::Responses => (
                    response_state(&origin, wire, None),
                    RESPONSES,
                    responses_payload(sse),
                ),
                SyntheticWire::ChatCompletions => {
                    let state = settled_state(&origin, METERED_CHAT_LIMITS, wire);
                    push_route(&state, &origin, false);
                    (state, CHAT, metered_chat_payload(false))
                }
            };
            let port = fixture.gateway(state.clone()).await;
            let response = metered_request(port, path, payload).await;
            assert_eq!(response.status(), 200);
            assert!(response.bytes().await.is_ok());
            let seen = seen.lock();
            assert_eq!(seen.len(), 1);
            let outcome = if valid {
                SettlementOutcome::Measured(totals_for(seen[0], 2))
            } else {
                SettlementOutcome::Unknown
            };
            let rows = settlements(&state);
            assert_eq!(rows.len(), 1);
            assert_settlement(&rows, 1, seen[0], outcome);
            if valid {
                assert!(
                    rows[0].diagnostic.is_none(),
                    "Measured must not carry an Unknown diagnostic"
                );
            } else {
                let diagnostic = rows[0]
                    .diagnostic
                    .expect("invalid terminal shape must carry a diagnostic");
                assert_eq!(diagnostic.http_status, 200);
                if sse && matches!(wire, SyntheticWire::Responses) {
                    assert_eq!(diagnostic.close, CloseReason::FeedInvalid);
                    assert_eq!(diagnostic.terminal, TerminalKind::Completed);
                    assert!(diagnostic.terminal_has_usage);
                }
            }
            assert_eq!(metered_totals(&state), totals_for(seen[0], 7));
        })
        .await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn settlement_r1_chat_json_rejects_type_error() {
    check_r1_completion_marker(
        SyntheticWire::ChatCompletions,
        false,
        "type",
        json!("error"),
    )
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn settlement_r1_responses_json_rejects_incomplete_details() {
    check_r1_completion_marker(
        SyntheticWire::Responses,
        false,
        "incomplete_details",
        json!({"reason":"max_output_tokens"}),
    )
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn settlement_r1_responses_sse_rejects_nested_incomplete_details() {
    check_r1_completion_marker(
        SyntheticWire::Responses,
        true,
        "incomplete_details",
        json!({"reason":"max_output_tokens"}),
    )
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn settlement_r1_missing_done_fences_before_adapter_eof_tail_yields() {
    let _proxy = ProxyRuntimeTestGuard::new();
    Fixture::run(async |fixture| {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let capture = seen.clone();
        let origin = fixture
            .http(move |body: Bytes| {
                let capture = capture.clone();
                async move {
                    let input = body.len() as u64;
                    capture.lock().push(input);
                    (
                        [("content-type", "text/event-stream")],
                        r1_chat_stop_stream(input, None, false),
                    )
                }
            })
            .await;
        let state = response_state(
            &origin,
            SyntheticWire::ChatCompletions,
            Some(AdapterKind::ResponsesToChat),
        );
        let port = fixture.gateway(state.clone()).await;
        let request = Request::builder()
            .method(Method::POST)
            .uri(RESPONSES)
            .header("authorization", format!("Bearer {TOKEN}"))
            .header("content-type", "application/json")
            .body(Body::from(responses_payload(true).to_string()))
            .unwrap();
        let response = tokio::time::timeout(
            WAIT,
            gateway_handler(State(AppState::new(state.clone(), GATEWAY_LIMITS)), request),
        )
        .await
        .expect("adapter did not receive loopback headers");
        assert_eq!(response.status(), 200);
        let mut body = response.into_body();
        let eof_tail = b"event: response.completed\n";
        let saw_tail = tokio::time::timeout(WAIT, async {
            for _ in 0..8 {
                let frame = std::future::poll_fn(|cx| std::pin::Pin::new(&mut body).poll_frame(cx))
                    .await
                    .expect("adapter ended before its EOF tail")
                    .expect("adapter body returned an error");
                if frame
                    .data_ref()
                    .is_some_and(|data| data.windows(eof_tail.len()).any(|w| w == eof_tail))
                {
                    return true;
                }
            }
            false
        })
        .await
        .expect("adapter EOF tail did not arrive");
        assert!(saw_tail);

        // 上游没有 [DONE]，此帧只能来自 adapter 的 EOF 尾部；保留 body，不再 poll。
        let rows_at_tail = settlements(&state);
        let totals_at_tail = metered_totals(&state);
        let next = metered_request(port, RESPONSES, responses_payload(true)).await;
        let status_while_held = next.status().as_u16();
        let seen_while_held = seen.lock().clone();
        drop(body);
        assert_eq!(
            (
                rows_at_tail.first().map(|row| row.outcome),
                status_while_held,
                seen_while_held.len()
            ),
            (Some(SettlementOutcome::Unknown), 503, 1),
            "raw EOF must fence the batch before the synthesized tail can suspend the body",
        );
        assert_eq!(rows_at_tail.len(), 1);
        assert_settlement(
            &rows_at_tail,
            1,
            seen_while_held[0],
            SettlementOutcome::Unknown,
        );
        assert_eq!(totals_at_tail, totals_for(seen_while_held[0], 7));
        assert_eq!(metered_totals(&state), totals_at_tail);
        assert_error(next, 503, MEASUREMENT_UNKNOWN).await;
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn fixture_stop_aborts_and_joins_non_exiting_peer_task_on_deadline() {
    let (dropped_tx, mut dropped_rx) = oneshot::channel();
    let (entered_tx, entered_rx) = oneshot::channel();
    let mut fixture = Fixture {
        gateway: None,
        peers: Vec::new(),
        stop_peers: watch::channel(false).0,
    };
    let _origin = fixture
        .peer(move |_listener, _stop| async move {
            let _receipt = DropReceipt(Some(dropped_tx));
            let _ = entered_tx.send(());
            std::future::pending::<()>().await;
        })
        .await;
    entered_rx.await.unwrap();

    let result = tokio::time::timeout(
        WAIT,
        AssertUnwindSafe(fixture.stop_with_timeout(Duration::from_millis(50))).catch_unwind(),
    )
    .await
    .expect("fixture stop must abort and join non-exiting peer under bounded deadline");
    let err = result.expect_err("non-exiting peer must fail the on_time assertion");
    let msg = err
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| err.downcast_ref::<&str>().copied())
        .unwrap_or_default();
    assert!(msg.contains("fixture drain exceeded its deadline"), "{msg}");
    assert!(
        dropped_rx.try_recv().is_ok(),
        "non-exiting peer task must be aborted and dropped before stop returns"
    );
}
