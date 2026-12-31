//! N1 运行时验证：feature（非 cfg(test)）构建形态下的真实计量。
//!
//! 本集成测试目标把 kaya-core 构建为**依赖**形态（不带 cfg(test)、带
//! `qualification` feature）——与 `cargo test -p kaya codex_live_seam
//! -- --ignored` 授权运行的构建形态完全一致。黑盒断言 serving gateway
//! 的硬预算预留 / 真实结算 / Unknown 封批真实生效：
//!   - 预留：upstream_requests=2 时第 3 次请求被预算闸 429 拒绝（零转发）；
//!   - 结算+封批：上游截断（计费未知）后，下一请求被 503
//!     `measurement_unknown` 拒绝 —— 预留保留不归还、批次封闭；
//!   - FailNext（F3）：先真实转发到 provider 再失败 → 转发计数与预留
//!     对账（每次预留都是真实 provider attempt），结算 Unknown 封批。
//! 不触碰 pub(crate) 内部状态，不伪造 provider 响应。

#![cfg(feature = "qualification")]

use std::io::ErrorKind;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::sync::Arc;

use kaya_core::codex_qualification::live::{
    serve_live_gateway, FaultMode, LiveServingArgs, ProbeLimits, LIVE_OUTPUT_CAP,
};
use kaya_core::gateway::pipeline::Protocol;
use kaya_core::gateway::state::{CatalogEntry, EntryRoute, RouteAuth, RouteSnapshot};

const MODEL: &str = "qualification-model";
const ALIAS_SLUG: &str = "qualification-fixture";
const PROVIDER: &str = "qualification-native";

const MODE_NORMAL: u8 = 0;
const MODE_TRUNCATE: u8 = 1;
const MODE_FAIL: u8 = 2;

const SSE_BODY: &str = "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"Synthetic answer\"}\n\nevent: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_feature\",\"object\":\"response\",\"created_at\":1,\"model\":\"qualification-model\",\"status\":\"completed\",\"output\":[],\"usage\":{\"input_tokens\":INPUT_PLACEHOLDER,\"output_tokens\":2,\"total_tokens\":TOTAL_PLACEHOLDER}}}\n\n";

struct Upstream {
    addr: std::net::SocketAddr,
    requests: Arc<AtomicUsize>,
    mode: Arc<AtomicU8>,
}

impl Upstream {
    async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("upstream bind");
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(AtomicUsize::new(0));
        let mode = Arc::new(AtomicU8::new(MODE_NORMAL));
        tokio::spawn({
            let requests = requests.clone();
            let mode = mode.clone();
            async move {
                loop {
                    let Ok((socket, _)) = listener.accept().await else {
                        break;
                    };
                    let requests = requests.clone();
                    let mode = mode.clone();
                    tokio::spawn(async move {
                        serve_one(socket, requests, mode).await;
                    });
                }
            }
        });
        Self {
            addr,
            requests,
            mode,
        }
    }
}

async fn serve_one(
    mut socket: tokio::net::TcpStream,
    requests: Arc<AtomicUsize>,
    mode: Arc<AtomicU8>,
) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    // 读请求头 + 按 content-length 读正文（有界）。
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() > 16 * 1024 {
            return;
        }
        match socket.read(&mut byte).await {
            Ok(0) | Err(_) => return,
            Ok(_) => head.push(byte[0]),
        }
    }
    let head_text = String::from_utf8_lossy(&head).to_string();
    let content_length = head_text
        .lines()
        .find_map(|line| {
            line.to_ascii_lowercase()
                .strip_prefix("content-length:")?
                .trim()
                .parse::<usize>()
                .ok()
        })
        .unwrap_or(0);
    let mut body = vec![0u8; content_length.min(64 * 1024)];
    let mut read = 0;
    while read < body.len() {
        match socket.read(&mut body[read..]).await {
            Ok(0) | Err(_) => return,
            Ok(n) => read += n,
        }
    }
    requests.fetch_add(1, Ordering::SeqCst);
    let input = read as u64;
    let respond = |text: &str| {
        format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
            text.len(),
            text
        )
    };
    match mode.load(Ordering::SeqCst) {
        MODE_FAIL => {
            // F3：请求已完整到达 provider，随后连接直接关闭、零响应字节。
            let _ = socket.shutdown().await;
        }
        MODE_TRUNCATE => {
            // 真实响应已开始（首帧截半，终局事件不可达）后断开。
            let full = SSE_BODY
                .replace("INPUT_PLACEHOLDER", &input.to_string())
                .replace("TOTAL_PLACEHOLDER", &(input + 2).to_string());
            let cut = (full.len() / 2).max(1);
            let chunk = format!("{:x}\r\n{}\r\n", cut, &full[..cut]);
            let _ = socket.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n").await;
            let _ = socket.write_all(chunk.as_bytes()).await;
            let _ = socket.shutdown().await;
        }
        _ => {
            let full = SSE_BODY
                .replace("INPUT_PLACEHOLDER", &input.to_string())
                .replace("TOTAL_PLACEHOLDER", &(input + 2).to_string());
            let _ = socket.write_all(respond(&full).as_bytes()).await;
            let _ = socket.shutdown().await;
        }
    }
}

fn snapshot(upstream_origin: &str, bearer: &str, vault_key: &str) -> RouteSnapshot {
    let route_id = format!("{PROVIDER}:{MODEL}");
    let entry = EntryRoute {
        base_url: upstream_origin.to_string(),
        model: MODEL.into(),
        api_key: Some(bearer.to_string()),
        auth: RouteAuth::Bearer,
        oauth_bearer: true,
        provider_id: PROVIDER.into(),
        protocol: Some(Protocol::OpenAiResponses),
        adapter: None,
        alias: ALIAS_SLUG.into(),
        route_id: route_id.clone(),
        ..EntryRoute::default()
    };
    let catalog = CatalogEntry {
        provider_id: PROVIDER.into(),
        model_id: MODEL.into(),
        slug: Some(ALIAS_SLUG.into()),
        routes: [(Protocol::OpenAiResponses, entry)].into(),
        ..CatalogEntry::default()
    };
    let mut snapshot = RouteSnapshot::default();
    snapshot.catalog = [(route_id, catalog)].into();
    snapshot.strict_unknown = true;
    snapshot.tokens = [(vault_key.to_string(), "qualification-live".to_string())].into();
    snapshot
}

fn limits(requests: u64) -> ProbeLimits {
    ProbeLimits {
        logical_turns: 12,
        upstream_requests: requests,
        input_tokens: 1_000_000,
        output_tokens: 100_000,
        cost_microusd: 50_000_000,
    }
}

async fn post(
    serving: &kaya_core::codex_qualification::live::LiveServing,
    vault_key: &str,
) -> (u16, String) {
    let body = serde_json::json!({
        "model": format!("kaya/{ALIAS_SLUG}"),
        "input": [{"type": "message", "role": "user",
            "content": [{"type": "input_text", "text": "feature shape probe"}]}],
        "stream": true,
        "max_output_tokens": LIVE_OUTPUT_CAP,
    });
    let response = reqwest::Client::builder()
        .no_proxy()
        .http1_only()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap()
        .post(format!("http://{}/v1/responses", serving.front_door))
        .header("x-api-key", vault_key)
        .json(&body)
        .send()
        .await;
    let mut response = match response {
        Ok(response) => response,
        // FailNext：响应可用前 incomplete —— 视为预期的失败形态。
        Err(error) => return (0, format!("transport:{error:?}")),
    };
    let status = response.status().as_u16();
    // 正文读错误（FailNext 的 CL-lie / 截断）同样视为传输失败形态。
    let mut bytes = Vec::new();
    loop {
        use futures_util::StreamExt;
        match response.chunk().await {
            Ok(Some(chunk)) => bytes.extend_from_slice(&chunk),
            Ok(None) => break,
            Err(error) => return (0, format!("transport:{error:?}")),
        }
    }
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

#[tokio::test(flavor = "current_thread")]
async fn feature_shape_reserve_exhausts_and_settlement_closes() {
    // 本进程直路代理形态（与 ProxyRuntimeTestGuard 同一发布入口的 pub 面）。
    kaya_core::net::proxy::install_direct_for_cli();
    let upstream = Upstream::start().await;
    let vault_key = format!("kayagw_{}", uuid::Uuid::new_v4().simple());
    let serving = serve_live_gateway(LiveServingArgs {
        snapshot: snapshot(
            &format!("http://{}", upstream.addr),
            "kayap0_feature_shape_bearer",
            &vault_key,
        ),
        token: "kayap0_consumer_token".into(),
        scope_id: "scope-feature".into(),
        limits: limits(2),
        unit_price: kaya_core::codex_qualification::live::LiveUnitPrice {
            input_microusd: 2,
            output_microusd: 5,
        },
        model: MODEL.into(),
        token_vault_key: vault_key.clone(),
        output_cap: LIVE_OUTPUT_CAP,
    })
    .await
    .expect("live serving must start in feature shape");

    // 预留真实生效：第 1、2 次成功（真实结算），第 3 次被预算闸 429 拒绝。
    let (status, _) = post(&serving, &vault_key).await;
    assert_eq!(status, 200, "first request must be served");
    let (status, _) = post(&serving, &vault_key).await;
    assert_eq!(status, 200, "second request must be served");
    let (status, body) = post(&serving, &vault_key).await;
    assert_eq!(status, 429, "third request must hit the budget gate");
    assert!(
        body.contains("kaya_gateway_qualification_budget_exhausted"),
        "budget rejection code: {body}"
    );
    assert_eq!(
        upstream.requests.load(Ordering::SeqCst),
        2,
        "rejected reservation must be zero upstream"
    );
    serving
        .shutdown()
        .await
        .expect("live serving shutdown must succeed");

    // 结算 + Unknown 封批：截断（计费未知）后下一请求 503 measurement_unknown。
    let upstream = Upstream::start().await;
    upstream.mode.store(MODE_TRUNCATE, Ordering::SeqCst);
    let vault_key = format!("kayagw_{}", uuid::Uuid::new_v4().simple());
    let serving = serve_live_gateway(LiveServingArgs {
        snapshot: snapshot(
            &format!("http://{}", upstream.addr),
            "kayap0_feature_shape_bearer",
            &vault_key,
        ),
        token: "kayap0_consumer_token".into(),
        scope_id: "scope-feature".into(),
        limits: limits(48),
        unit_price: kaya_core::codex_qualification::live::LiveUnitPrice {
            input_microusd: 2,
            output_microusd: 5,
        },
        model: MODEL.into(),
        token_vault_key: vault_key.clone(),
        output_cap: LIVE_OUTPUT_CAP,
    })
    .await
    .expect("live serving must start in feature shape");
    let (status, _) = post(&serving, &vault_key).await;
    assert_eq!(
        status, 200,
        "truncated response still arrives as a response"
    );
    let (status, body) = post(&serving, &vault_key).await;
    assert_eq!(status, 503, "unknown usage must close the batch: {body}");
    assert!(
        body.contains("kaya_gateway_qualification_budget_measurement_unknown"),
        "measurement-unknown code: {body}"
    );
    assert_eq!(
        upstream.requests.load(Ordering::SeqCst),
        1,
        "a closed batch must send zero new upstream"
    );
    serving
        .shutdown()
        .await
        .expect("live serving shutdown must succeed");

    // FailNext（F3）：上游正常应答，故障缝先真实转发、再吞掉真实响应
    // （不回传字节）→ 客户端在响应可用前失败；结算 Unknown 封批，转发与
    // 预留对账。（provider 拒答的形态由截断段同一结算口径覆盖。）
    let upstream = Upstream::start().await;
    let vault_key = format!("kayagw_{}", uuid::Uuid::new_v4().simple());
    let serving = serve_live_gateway(LiveServingArgs {
        snapshot: snapshot(
            &format!("http://{}", upstream.addr),
            "kayap0_feature_shape_bearer",
            &vault_key,
        ),
        token: "kayap0_consumer_token".into(),
        scope_id: "scope-feature".into(),
        limits: limits(48),
        unit_price: kaya_core::codex_qualification::live::LiveUnitPrice {
            input_microusd: 2,
            output_microusd: 5,
        },
        model: MODEL.into(),
        token_vault_key: vault_key.clone(),
        output_cap: LIVE_OUTPUT_CAP,
    })
    .await
    .expect("live serving must start in feature shape");
    serving.fault.arm(FaultMode::FailNext);
    // 下游看到的是网关的结构化 502（§16：绝不挂起）——上游故障已由
    // 网关如实上交，结算走 Unknown（下一步断言封批）。
    let (status, body) = post(&serving, &vault_key).await;
    assert_eq!(
        status, 502,
        "gateway must surface the upstream failure: {body}"
    );
    assert!(
        body.contains("kaya_gateway_upstream"),
        "upstream error code: {body}"
    );
    assert_eq!(
        upstream.requests.load(Ordering::SeqCst),
        1,
        "fail-next must forward to the provider first (F3)"
    );
    assert_eq!(
        serving.fault.forwards(),
        1,
        "fault seam forward accounting must match reservations"
    );
    let (status, body) = post(&serving, &vault_key).await;
    assert_eq!(
        status, 503,
        "post-forward failure must settle unknown and close: {body}"
    );
    assert!(body.contains("kaya_gateway_qualification_budget_measurement_unknown"));
    assert_eq!(
        upstream.requests.load(Ordering::SeqCst),
        1,
        "closed batch must send zero new upstream"
    );
    serving
        .shutdown()
        .await
        .expect("live serving shutdown must succeed");
}
