//! 全量模型目录 Task 17:agent 内部 / 辅助请求经网关的 wiremock 集成测试。
//!
//! 需求书:`.superpowers/sdd/2026-10-19-agent-gateway-full-catalog-takeover/task-17-brief.md`
//! Step 3;设计:`docs/superpowers/specs/2026-10-19-agent-gateway-full-catalog-takeover-design.md`
//! §9.3(内部请求全走别名)/ §9.4(`/health` 探活豁免不计数)/ §14.1
//! (「内部/辅助请求经网关成功」与「裸模型名 400」两条路径)。
//!
//! 背景:四家 agent 的托管配置把内部小任务模型(Claude 标题生成的
//! `ANTHROPIC_SMALL_FAST_MODEL` / `ANTHROPIC_DEFAULT_HAIKU_MODEL`、Codex
//! 压缩/摘要、OpenCode 标题)也写成 `kaya/<alias>` 默认别名 —— 这些请求
//! 和主对话一样过网关的别名裁决。任一路径对裸模型名放行 = 重新打开
//! 绕过令牌化管线的后门,所以三条协议路径各自锁定:
//!   - `kaya/<alias>` → 200,上游收到的 model 已重写为真实 model;
//!   - 裸模型名(如 `claude-3-5-haiku` / `gpt-5.5`)→ 400
//!     `kaya_gateway_unmanaged_model`,上游 0 请求。
//! 另按 §9.4 锁定 `GET /health` 探活:200、不要求 token、不转发、且
//! **不计入** `unknown_paths` / `tokenized_requests` 计数(监控请求不得
//! 把命中计数打脏)。
//!
//! 拓扑与夹具惯例同 `gateway_proxy.rs`:reqwest(当真 agent)→ 真网关 →
//! wiremock MockServer(mock upstream);`set_app_log(false)` 避免写真实
//! `~/.kaya/logs`。

use kaya_core::gateway::server::{serve, GatewayHandle};
use kaya_core::gateway::state::{EntryRoute, GatewayState, RouteAuth, RouteSnapshot};
use kaya_core::gateway::tokenize::Tokenizer;
use kaya_core::llm::scrub::ScrubLevel;
use serde_json::Value;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// 占位 token(claude-code 路由标识,镜像生产 per-agent 占位符)。
const TOKEN: &str = "kayagw_claude-code_test123";
/// 绑定别名段(`kaya/<alias>` 全形状的段部分)。
const ALIAS: &str = "m_1a2b3c4d";
/// 绑定 (provider, model) 的路由 id(夹具单路由)。
const ROUTE_ID: &str = "p_1a2b3c4d:m-real";

/// 直建 GatewayState:单绑定路由 → mock upstream,指定协议与认证 scheme;
/// app_log / 审计关(不落盘)。
fn test_state(
    mock: &MockServer,
    protocol: kaya_core::gateway::pipeline::Protocol,
    auth: RouteAuth,
) -> GatewayState {
    let st = GatewayState::new(Tokenizer::new([9u8; 32], vec![]));
    st.set_app_log(false);
    st.set_audit(false);
    st.set_usage(false); // 2026-10-21:默认不写真实 ~/.kaya/usage
    st.set_privacy(false); // 隐私明细同样隔离真实用户目录
    let mut snap = RouteSnapshot::default();
    snap.tokens
        .insert(TOKEN.to_string(), "claude-code".to_string());
    snap.routes.insert(
        "claude-code".to_string(),
        EntryRoute {
            base_url: mock.uri(),
            model: "m-real".to_string(),
            api_key: Some("real-key".to_string()),
            protocol: Some(protocol),
            adapter: None,
            route_id: ROUTE_ID.to_string(),
            alias: ALIAS.to_string(),
            provider_id: "p_1a2b3c4d".to_string(),
            auth,
            oauth_bearer: false,
            oauth_preset_id: None,
            extra_headers: Vec::new(),
            session_fallback: None,
            account_id: None,
            upstream_flavor: None,
        },
    );
    snap.scrub_level = ScrubLevel::Balanced;
    snap.strict_unknown = false;
    st.swap_snapshot(snap);
    st
}

fn client() -> reqwest::Client {
    reqwest::Client::builder().no_proxy().build().unwrap()
}

/// mock upstream 收到的全部请求。
async fn received(server: &MockServer) -> Vec<wiremock::Request> {
    server
        .received_requests()
        .await
        .expect("wiremock 请求录制默认开启")
}

async fn start(state: GatewayState) -> GatewayHandle {
    // 集成测试二进制不像 Tauri / kaya-cli 那样初始化代理运行时;仅首次显式直连,
    // 避免并发测试反复抬升全局代理代次误杀在途请求。
    static INIT_DIRECT: std::sync::Once = std::sync::Once::new();
    INIT_DIRECT.call_once(kaya_core::net::proxy::install_direct_for_cli);
    serve(state, 0).await.expect("serve 应成功")
}

/// 断言 400 自解释错误体(§9.2 形状:code / message / hint / docs_url)。
async fn assert_unmanaged_400(resp: reqwest::Response) {
    assert_eq!(resp.status(), 400);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["error"]["type"], "invalid_request_error");
    assert_eq!(body["error"]["code"], "kaya_gateway_unmanaged_model");
    assert!(
        body["error"]["message"].as_str().unwrap().contains("kaya/"),
        "message 应指引 kaya/<别名> 形态: {body}"
    );
    assert!(
        body["error"]["hint"].is_string() && body["error"]["docs_url"].is_string(),
        "hint + docs_url 必须随 400 回传(第三方客户端只显示 message 的兜底): {body}"
    );
}

/// §9.3 路径一:Claude 标题生成(small-fast / haiku 别名)→ Anthropic
/// `/v1/messages`。别名 200 且上游收到重写后的真实 model;裸 haiku 名
/// 400 fail-closed、上游 0 请求。
#[tokio::test]
async fn claude_title_generation_path_alias_ok_raw_rejected() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": 1})))
        .expect(1)
        .mount(&server)
        .await;
    let st = test_state(
        &server,
        kaya_core::gateway::pipeline::Protocol::Anthropic,
        RouteAuth::XApiKey,
    );
    let h = start(st).await;

    // ① 标题生成走 `kaya/<alias>` → 200;上游 model 重写为真实 model。
    let resp = client()
        .post(format!("http://127.0.0.1:{}/v1/messages", h.port))
        .header("x-api-key", TOKEN)
        .json(&serde_json::json!({
            "model": format!("kaya/{ALIAS}"),
            "max_tokens": 64,
            "messages": [{"role": "user", "content": "为这段对话生成标题"}],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);

    // ② 裸 haiku 名(claude 老版本 haiku 默认模型名)→ 400,绝不转发。
    let resp2 = client()
        .post(format!("http://127.0.0.1:{}/v1/messages", h.port))
        .header("x-api-key", TOKEN)
        .json(&serde_json::json!({
            "model": "claude-3-5-haiku",
            "max_tokens": 64,
            "messages": [{"role": "user", "content": "为这段对话生成标题"}],
        }))
        .send()
        .await
        .unwrap();
    assert_unmanaged_400(resp2).await;
    h.stop().await;

    let reqs = received(&server).await;
    assert_eq!(reqs.len(), 1, "裸模型名 400 不得达上游: {reqs:?}");
    let body: Value = serde_json::from_slice(&reqs[0].body).unwrap();
    assert_eq!(
        body["model"], "m-real",
        "别名必须重写为真实 model(标题请求同主对话口径)"
    );
    let up_text = String::from_utf8_lossy(&reqs[0].body);
    assert!(!up_text.contains("kaya/"), "别名绝不出网关: {up_text}");
    // Anthropic 协议 → x-api-key 注入真实 key。
    assert_eq!(reqs[0].headers.get("x-api-key").unwrap(), "real-key");
    server.verify().await;
}

/// §9.3 路径二:Codex 上下文压缩 / 摘要 → `/v1/responses`。别名 200;
/// 裸 `gpt-5.5` → 400 fail-closed、上游 0 请求。
#[tokio::test]
async fn codex_compaction_path_alias_ok_raw_rejected() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": 1})))
        .expect(1)
        .mount(&server)
        .await;
    let st = test_state(
        &server,
        kaya_core::gateway::pipeline::Protocol::OpenAiResponses,
        RouteAuth::Bearer,
    );
    let h = start(st).await;

    // ① 压缩/摘要走 `kaya/<alias>` → 200。
    let resp = client()
        .post(format!("http://127.0.0.1:{}/v1/responses", h.port))
        .header("authorization", format!("Bearer {TOKEN}"))
        .json(&serde_json::json!({
            "model": format!("kaya/{ALIAS}"),
            "input": "压缩以下上下文:…",
            "stream": false,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);

    // ② 裸 `gpt-5.5` → 400,绝不转发。
    let resp2 = client()
        .post(format!("http://127.0.0.1:{}/v1/responses", h.port))
        .header("authorization", format!("Bearer {TOKEN}"))
        .json(&serde_json::json!({
            "model": "gpt-5.5",
            "input": "压缩以下上下文:…",
            "stream": false,
        }))
        .send()
        .await
        .unwrap();
    assert_unmanaged_400(resp2).await;
    h.stop().await;

    let reqs = received(&server).await;
    assert_eq!(reqs.len(), 1, "裸模型名 400 不得达上游: {reqs:?}");
    let body: Value = serde_json::from_slice(&reqs[0].body).unwrap();
    assert_eq!(body["model"], "m-real", "别名必须重写为真实 model");
    assert_eq!(
        reqs[0].headers.get("authorization").unwrap(),
        "Bearer real-key",
        "Responses 协议 → Bearer 注入"
    );
    server.verify().await;
}

/// §9.3 路径三:OpenCode 标题生成 → `/v1/chat/completions`。别名 200;
/// 裸模型名 → 400 fail-closed、上游 0 请求。
#[tokio::test]
async fn opencode_title_path_alias_ok_raw_rejected() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": 1})))
        .expect(1)
        .mount(&server)
        .await;
    let st = test_state(
        &server,
        kaya_core::gateway::pipeline::Protocol::OpenAiChat,
        RouteAuth::Bearer,
    );
    let h = start(st).await;

    // ① 标题生成走 `kaya/<alias>` → 200。
    let resp = client()
        .post(format!("http://127.0.0.1:{}/v1/chat/completions", h.port))
        .header("x-api-key", TOKEN)
        .json(&serde_json::json!({
            "model": format!("kaya/{ALIAS}"),
            "messages": [{"role": "user", "content": "生成会话标题"}],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);

    // ② 裸模型名 → 400,绝不转发。
    let resp2 = client()
        .post(format!("http://127.0.0.1:{}/v1/chat/completions", h.port))
        .header("x-api-key", TOKEN)
        .json(&serde_json::json!({
            "model": "qwen3-coder",
            "messages": [{"role": "user", "content": "生成会话标题"}],
        }))
        .send()
        .await
        .unwrap();
    assert_unmanaged_400(resp2).await;
    h.stop().await;

    let reqs = received(&server).await;
    assert_eq!(reqs.len(), 1, "裸模型名 400 不得达上游: {reqs:?}");
    let body: Value = serde_json::from_slice(&reqs[0].body).unwrap();
    assert_eq!(body["model"], "m-real", "别名必须重写为真实 model");
    server.verify().await;
}

/// §9.4:`GET /health`(与 `/healthz`、`HEAD /health`)是本机探活豁免 ——
/// 不要求占位 token、本机直接 200、不转发上游,且**不计入**
/// `unknown_paths` / `tokenized_requests` 计数(同测试内先打一次内容
/// 请求确立计数基线,再连打探活,断言计数冻结)。
#[tokio::test]
async fn health_probe_is_not_counted() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": 1})))
        .expect(1)
        .mount(&server)
        .await;
    let st = test_state(
        &server,
        kaya_core::gateway::pipeline::Protocol::OpenAiChat,
        RouteAuth::Bearer,
    );
    let h = start(st.clone()).await;

    // 基线:一次正常内容请求(别名为 Bound → 不计 unknown_paths / warned;
    // 无 secret 命中 → tokenized 也不增)。
    let resp = client()
        .post(format!("http://127.0.0.1:{}/v1/chat/completions", h.port))
        .header("x-api-key", TOKEN)
        .json(&serde_json::json!({
            "model": format!("kaya/{ALIAS}"),
            "messages": [{"role": "user", "content": "hi"}],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let baseline = st.counters();
    assert_eq!(baseline.2, 0, "Bound 内容请求不计 unknown_paths");

    // 探活三连:GET /health、GET /healthz、HEAD /health —— 全部 200,
    // 不要求 token。
    for p in ["/health", "/healthz"] {
        let r = client()
            .get(format!("http://127.0.0.1:{}{p}", h.port))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200, "{p} 应 200");
        let v: Value = r.json().await.unwrap();
        assert_eq!(v["status"], "ok", "{p} 响应体");
        assert_eq!(v["gateway"], true, "{p} 应自标识 gateway");
    }
    let head = client()
        .head(format!("http://127.0.0.1:{}/health", h.port))
        .send()
        .await
        .unwrap();
    assert_eq!(head.status(), 200, "HEAD /health 应 200");

    let after = st.counters();
    assert_eq!(
        after, baseline,
        "探活不得弄脏计数(tokenized / warned / unknown_paths): {after:?} vs {baseline:?}"
    );
    h.stop().await;
    assert_eq!(
        received(&server).await.len(),
        1,
        "探活必须本机自答,不得转发上游"
    );
    server.verify().await;
}
