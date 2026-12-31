//! OpenAI ChatGPT 订阅(Codex)上游的网关集成测试(2026-10-27)。
//!
//! 需求:设计 `docs/superpowers/specs/2026-10-27-openai-chatgpt-oauth-design.md`
//! §四 Agent 协议适配 + §凭据与上游路由;计划 Task 4-6。
//!
//! 锁定四条不变量:
//!   1. **四种入站最终都打到同一个 ChatGPT Responses 端点**
//!      (`/backend-api/codex/responses`)—— Codex 原生 Responses、Kimi Code /
//!      OpenCode 的 Chat 适配、Claude Code 的 Anthropic 适配;
//!   2. 上游 URL **绝不**出现 `/v1`(`/backend-api/codex/v1/responses` 是错形态);
//!   3. 出站带 `Authorization: Bearer …` **加** `chatgpt-account-id`;
//!      入站伪造的 `chatgpt-account-id` 被剥掉(不能冒充别的账号);
//!   4. 缺账号身份的 ChatGPT 路由按「无可用凭据」处理(不装配路由 →
//!      网关 401,绝不用空身份头发上游)。
//!
//! 拓扑与夹具惯例同 `gateway_internal_requests.rs`:reqwest(当真 agent)→
//! 真网关 → 本地 TLS 隧道 → wiremock MockServer(mock ChatGPT 上游);app_log / 审计 / 用量
//! / 隐私明细全关(不落真实 `~/.kaya`)。

use crate::catalog::UpstreamFlavor;
use crate::gateway::pipeline::Protocol;
use crate::gateway::server::{serve, GatewayHandle};
use crate::gateway::state::{AdapterKind, EntryRoute, GatewayState, RouteAuth, RouteSnapshot};
use crate::gateway::tokenize::Tokenizer;
use crate::gateway::upstream::{
    CODEX_GLOBAL_TAKEOVER_HEADER, CODEX_GLOBAL_TAKEOVER_HEADER_DISABLED_VALUE,
    CODEX_GLOBAL_TAKEOVER_HEADER_VALUE,
};
use crate::llm::scrub::ScrubLevel;
use serde_json::Value;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// 占位 token(镜像生产 per-agent 占位符)。
const TOKEN: &str = "kayagw_claude-code_test123";
const CODEX_TOKEN: &str = "kayagw_codex_test123";
/// 绑定别名段。
const ALIAS: &str = "m_1a2b3c4d";
/// 绑定 (provider, model) 的路由 id。
const ROUTE_ID: &str = "p_chatgpt:gpt-6-astra";
/// ChatGPT 账号身份(测试值;生产从 ID token 解析)。
const ACCOUNT_ID: &str = "acct-test-1";
/// ChatGPT 订阅上游路径(Codex 官方契约)。
const CHATGPT_PATH: &str = "/backend-api/codex/responses";

/// 直建 GatewayState:单绑定路由 → mock upstream,指定入站协议与适配形态。
fn test_state(
    mock: &MockServer,
    protocol: Protocol,
    adapter: Option<AdapterKind>,
    account_id: Option<&str>,
) -> GatewayState {
    test_state_with_privacy(mock, protocol, adapter, account_id, None)
}

/// 同上,另可注入隐私目录(请求事件落盘的地方;`None` = 关闭)。
fn test_state_with_privacy(
    mock: &MockServer,
    protocol: Protocol,
    adapter: Option<AdapterKind>,
    account_id: Option<&str>,
    privacy_dir: Option<&std::path::Path>,
) -> GatewayState {
    let st = GatewayState::new(Tokenizer::new([9u8; 32], vec![]));
    st.set_app_log(false);
    st.set_audit(false);
    st.set_usage(false);
    match privacy_dir {
        Some(dir) => {
            st.set_privacy(true);
            st.set_privacy_dir(dir.to_path_buf());
        }
        None => st.set_privacy(false),
    }
    let mut snap = RouteSnapshot::default();
    snap.tokens
        .insert(TOKEN.to_string(), "claude-code".to_string());
    snap.routes.insert(
        "claude-code".to_string(),
        EntryRoute {
            base_url: mock.uri(),
            model: "gpt-6-astra".to_string(),
            api_key: Some("sub-token".to_string()),
            protocol: Some(protocol),
            adapter,
            route_id: ROUTE_ID.to_string(),
            alias: ALIAS.to_string(),
            provider_id: "p_chatgpt".to_string(),
            auth: RouteAuth::Bearer,
            oauth_bearer: true,
            oauth_preset_id: Some("openai-chatgpt".into()),
            extra_headers: Vec::new(),
            session_fallback: None,
            account_id: account_id.map(|v| v.to_string()),
            upstream_flavor: Some(UpstreamFlavor::ChatgptResponses),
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

// cfg(test) 私有测试支架:不向生产暴露信任根/跳过 HTTPS 的入口。
struct TestGateway {
    port: u16,
    inner: Option<GatewayHandle>,
    tls: Option<tokio::task::JoinHandle<()>>,
    _log_root: tempfile::TempDir,
}
impl Drop for TestGateway {
    fn drop(&mut self) {
        if let Some(tls) = &self.tls {
            tls.abort();
        }
    }
}
impl TestGateway {
    async fn stop(mut self) {
        if let Some(inner) = self.inner.take() {
            inner.stop().await;
        }
        if let Some(tls) = self.tls.take() {
            tls.abort();
            let _ = tls.await; // listener 的 JoinSet 随之 drop,中止所有连接。
        }
        let runtime_id = super::current_runtime_id();
        super::GATEWAY_CLIENT.lock().remove_runtime(runtime_id);
        super::LOCAL_GATEWAY_CLIENT
            .lock()
            .remove_runtime(runtime_id);
    }
}

async fn start(state: GatewayState) -> TestGateway {
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
    let log_root = tempfile::tempdir().unwrap();
    state.set_app_log_dir(log_root.path().to_path_buf());
    let certificate = crate::net::proxy_test_support::test_certificate();
    let mut snap = (*state.snapshot()).clone();
    let chatgpt = snap
        .routes
        .values()
        .find(|r| r.upstream_flavor == Some(UpstreamFlavor::ChatgptResponses))
        .map(|route| url::Url::parse(&route.base_url).unwrap());
    let tls = if let Some(upstream) = chatgpt {
        assert_eq!(upstream.host_str(), Some("127.0.0.1"));
        let target_port = upstream.port().unwrap();
        let config = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(
                vec![CertificateDer::from(certificate.cert_der.clone())],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(certificate.key_der.clone())),
            )
            .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(std::sync::Arc::new(config));
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let tls_base_url = format!(
            "https://127.0.0.1:{}",
            listener.local_addr().unwrap().port()
        );
        for route in snap
            .routes
            .values_mut()
            .filter(|route| route.upstream_flavor == Some(UpstreamFlavor::ChatgptResponses))
        {
            route.base_url = tls_base_url.clone();
        }
        state.swap_snapshot(snap);
        let client = crate::net::proxy_reqwest::build_reqwest12(
            reqwest::Client::builder().add_root_certificate(certificate.reqwest12_cert()),
        )
        .unwrap();
        let runtime_id = super::current_runtime_id();
        super::GATEWAY_CLIENT
            .lock()
            .insert(crate::net::proxy::generation(), runtime_id, client);
        let (local_client, local_gen) =
            crate::net::proxy_reqwest::build_reqwest12_verified_local_with_generation(
                crate::net::proxy::ProxyScope::Gateway,
                reqwest::Client::builder().add_root_certificate(certificate.reqwest12_cert()),
                None,
            )
            .unwrap();
        super::LOCAL_GATEWAY_CLIENT
            .lock()
            .insert(local_gen, runtime_id, local_client);
        Some(tokio::spawn(async move {
            let mut connections = tokio::task::JoinSet::new();
            while let Ok((tcp, _)) = listener.accept().await {
                let acceptor = acceptor.clone();
                connections.spawn(async move {
                    let Ok(mut tls) = acceptor.accept(tcp).await else {
                        return;
                    };
                    let Ok(mut target) = tokio::net::TcpStream::connect((
                        std::net::Ipv4Addr::LOCALHOST,
                        target_port,
                    ))
                    .await
                    else {
                        return;
                    };
                    let _ = tokio::io::copy_bidirectional(&mut tls, &mut target).await;
                });
                while connections.try_join_next().is_some() {}
            }
        }))
    } else {
        None
    };
    let inner = serve(state, 0).await.expect("serve 应成功");
    TestGateway {
        port: inner.port,
        inner: Some(inner),
        tls,
        _log_root: log_root,
    }
}

/// mock ChatGPT 上游:回一个最小 Responses 响应体。
async fn mount_chatgpt(server: &MockServer) {
    Mock::given(method("POST"))
        .and(path(CHATGPT_PATH))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "resp_test",
            "status": "completed",
            "output": [{
                "type": "message",
                "role": "assistant",
                "content": [{"type": "output_text", "text": "ok"}],
            }],
            "usage": {"input_tokens": 3, "output_tokens": 1, "total_tokens": 4},
        })))
        .mount(server)
        .await;
}

#[tokio::test]
async fn gpt_6_2_sol_reaches_canonical_responses_for_codex_and_kimi_only_with_account() {
    let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
    let server = MockServer::start().await;
    mount_chatgpt(&server).await;
    for (agent, path, protocol, adapter, account) in [
        (
            "codex",
            "responses",
            Protocol::OpenAiResponses,
            None,
            Some(ACCOUNT_ID),
        ),
        (
            "kimi-code",
            "chat/completions",
            Protocol::OpenAiChat,
            Some(AdapterKind::ChatToResponses),
            Some(ACCOUNT_ID),
        ),
        ("codex", "responses", Protocol::OpenAiResponses, None, None),
    ] {
        let state = test_state(&server, protocol, adapter, account);
        let mut snap = (*state.snapshot()).clone();
        let mut route = snap.routes.remove("claude-code").unwrap();
        route.model = "gpt-6.2-sol".into();
        route.alias = "test-sol".into();
        route.route_id = "p_chatgpt:gpt-6.2-sol".into();
        snap.tokens.clear();
        let token = format!("kayagw_{agent}_synthetic");
        snap.tokens.insert(token.clone(), agent.into());
        snap.routes.insert(agent.into(), route);
        state.swap_snapshot(snap);
        let handle = start(state).await;
        let payload = if adapter.is_some() {
            serde_json::json!({"model":"kaya/test-sol", "messages":[{"role":"user","content":"hi"}]})
        } else {
            serde_json::json!({"model":"kaya/test-sol", "input":"hi"})
        };
        let res = client()
            .post(format!("http://127.0.0.1:{}/v1/{path}", handle.port))
            .bearer_auth(token)
            .json(&payload)
            .send()
            .await
            .unwrap();
        assert_eq!(
            res.status().as_u16(),
            if account.is_some() { 200 } else { 401 }
        );
        handle.stop().await;
    }
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    for req in requests {
        assert_eq!(req.url.path(), CHATGPT_PATH);
        assert_eq!(req.headers["chatgpt-account-id"], ACCOUNT_ID);
        assert_eq!(
            serde_json::from_slice::<Value>(&req.body).unwrap()["model"],
            "gpt-6.2-sol"
        );
    }
}

/// 四种入站(Codex 原生 Responses、Kimi/OpenCode 的 Chat、Claude Code 的
/// Anthropic)最终都打到**同一个** ChatGPT Responses 端点,且请求体形状
/// 都被转成 Responses。
#[tokio::test]
async fn all_inbound_protocols_hit_same_chatgpt_responses_endpoint() {
    let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
    let server = MockServer::start().await;
    mount_chatgpt(&server).await;

    // ① Codex:原生 Responses 入站(无适配)。
    {
        let st = test_state(&server, Protocol::OpenAiResponses, None, Some(ACCOUNT_ID));
        let h = start(st).await;
        let resp = client()
            .post(format!("http://127.0.0.1:{}/v1/responses", h.port))
            .header("authorization", format!("Bearer {TOKEN}"))
            .json(&serde_json::json!({
                "model": format!("kaya/{ALIAS}"),
                "input": "hi",
                "stream": false,
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "Codex 原生 Responses 必须 200");
        h.stop().await;
    }
    // ② Kimi Code / OpenCode:Chat 入站 → Responses 适配。
    {
        let st = test_state(
            &server,
            Protocol::OpenAiChat,
            Some(AdapterKind::ChatToResponses),
            Some(ACCOUNT_ID),
        );
        let h = start(st).await;
        let resp = client()
            .post(format!("http://127.0.0.1:{}/v1/chat/completions", h.port))
            .header("authorization", format!("Bearer {TOKEN}"))
            .json(&serde_json::json!({
                "model": format!("kaya/{ALIAS}"),
                "messages": [{"role": "user", "content": "hi"}],
                "stream": false,
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "Chat 入站必须 200");
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["object"], "chat.completion", "回程必须是 Chat 形状");
        assert_eq!(body["choices"][0]["message"]["content"], "ok");
        h.stop().await;
    }
    // ③ Claude Code:Anthropic 入站 → Responses 适配。
    {
        let st = test_state(
            &server,
            Protocol::Anthropic,
            Some(AdapterKind::AnthropicToResponses),
            Some(ACCOUNT_ID),
        );
        let h = start(st).await;
        let resp = client()
            .post(format!("http://127.0.0.1:{}/v1/messages", h.port))
            .header("x-api-key", TOKEN)
            .json(&serde_json::json!({
                "model": format!("kaya/{ALIAS}"),
                "max_tokens": 64,
                "messages": [{"role": "user", "content": "hi"}],
                "stream": false,
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "Anthropic 入站必须 200");
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["type"], "message", "回程必须是 Anthropic 形状");
        assert_eq!(body["content"][0]["text"], "ok");
        h.stop().await;
    }

    let reqs = server.received_requests().await.unwrap();
    assert_eq!(reqs.len(), 3, "三次入站各一次上游请求: {reqs:?}");
    for req in &reqs {
        // 路径精确:绝不出现 `/v1`。
        assert_eq!(req.url.path(), CHATGPT_PATH);
        assert!(
            !req.url.path().contains("/v1"),
            "ChatGPT 上游路径绝不含 /v1: {}",
            req.url.path()
        );
        // 鉴权:Bearer + 账号身份头。
        assert_eq!(
            req.headers.get("authorization").unwrap(),
            "Bearer sub-token"
        );
        assert_eq!(req.headers.get("chatgpt-account-id").unwrap(), ACCOUNT_ID);
        // 请求体一律是 Responses 形状(带 input)。
        let body: Value = serde_json::from_slice(&req.body).unwrap();
        assert_eq!(body["model"], "gpt-6-astra");
        assert!(body.get("input").is_some(), "请求体必须是 Responses 形状");
    }
    // 适配请求(Chat / Anthropic)额外带 ChatGPT 契约:`store=false` +
    // 加密推理内容。原生 Responses 入站是直通(body 由客户端自己给)。
    for req in &reqs[1..] {
        let body: Value = serde_json::from_slice(&req.body).unwrap();
        assert_eq!(body["store"], serde_json::json!(false));
        assert_eq!(
            body["include"],
            serde_json::json!(["reasoning.encrypted_content"])
        );
    }
    server.verify().await;
}

#[tokio::test(flavor = "current_thread")]
async fn codex_native_history_clears_plain_reasoning_content_only() {
    use crate::gateway::adapters::NATIVE_CHATGPT_BODY_DECODES;

    let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
    let server = MockServer::start().await;
    mount_chatgpt(&server).await;
    let st = test_state(&server, Protocol::OpenAiResponses, None, Some(ACCOUNT_ID));
    let h = start(st).await;
    let mut input = (0..11)
        .map(|index| {
            if index == 3 {
                serde_json::json!({"type": "reasoning", "content": [], "summary": []})
            } else {
                serde_json::json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": format!("message-{index}")}]})
            }
        })
        .collect::<Vec<_>>();
    input.push(serde_json::json!({
        "type": "reasoning",
        "content": [{"type": "reasoning_text", "text": "plain fixture sk-localOnlyTest123456"}],
        "summary": [{"type": "summary_text", "text": "summary"}],
        "encrypted_content": "encrypted"
    }));
    input.push(serde_json::json!({
        "type": "message",
        "role": "assistant",
        "content": [{"type": "output_text", "text": "keep assistant content"}]
    }));
    NATIVE_CHATGPT_BODY_DECODES.with(|count| count.set(0));
    let resp = client()
        .post(format!("http://127.0.0.1:{}/v1/responses", h.port))
        .header("authorization", format!("Bearer {TOKEN}"))
        .json(&serde_json::json!({
            "model": format!("kaya/{ALIAS}"),
            "input": input,
            "stream": false,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.headers().get("x-kaya-scrub").unwrap(), "tokenized=1");
    h.stop().await;

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert_eq!(body["input"][11]["content"], Value::Null);
    assert_eq!(body["input"][11]["summary"][0]["text"], "summary");
    assert_eq!(body["input"][11]["encrypted_content"], "encrypted");
    assert_eq!(body["input"][3]["content"], serde_json::json!([]));
    assert_eq!(
        body["input"][12]["content"][0]["text"],
        "keep assistant content"
    );
    assert_eq!(
        NATIVE_CHATGPT_BODY_DECODES.with(|count| count.replace(0)),
        0
    );
}

#[tokio::test(flavor = "current_thread")]
async fn codex_native_max_reasoning_continuation_restores_distinct_pem_blocks() {
    let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
    const MODEL: &str = "gpt-6.2-sol";
    // 合成文本夹具，不能解析为真实私钥。
    const FIRST_BODY: &str = "MIIBOgIBAAJBAKj34GkxFhD90vcNLYLInFEXVypV8jfk";
    const SECOND_BODY: &str = "MIGbAQEXypV8jfk34GkxFhD90vcNLYLInFEXV8jfkVAJBAK";
    let first =
        format!("-----BEGIN RSA PRIVATE KEY-----\n{FIRST_BODY}\n-----END RSA PRIVATE KEY-----");
    let second =
        format!("-----BEGIN EC PRIVATE KEY-----\n{SECOND_BODY}\n-----END EC PRIVATE KEY-----");

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(CHATGPT_PATH))
        .respond_with(|req: &wiremock::Request| {
            let body: Value = serde_json::from_slice(&req.body).unwrap();
            let content: Vec<_> = body["input"]
                .as_array()
                .unwrap()
                .iter()
                .map(|item| {
                    serde_json::json!({"type": "output_text", "text": item["content"][0]["text"]})
                })
                .collect();
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "resp_fixture",
                "object": "response",
                "status": "completed",
                "output": [{"type": "message", "role": "assistant", "content": content}],
                "usage": {"input_tokens": 3, "output_tokens": 1, "total_tokens": 4},
            }))
        })
        .mount(&server)
        .await;

    let st = test_state(&server, Protocol::OpenAiResponses, None, Some(ACCOUNT_ID));
    let mut snap = (*st.snapshot()).clone();
    let mut route = snap.routes.remove("claude-code").unwrap();
    route.model = MODEL.into();
    route.route_id = format!("p_chatgpt:{MODEL}");
    snap.routes.insert("codex".into(), route);
    snap.tokens.clear();
    snap.tokens.insert(CODEX_TOKEN.into(), "codex".into());
    st.swap_snapshot(snap);
    let h = start(st).await;
    let client = client();
    let endpoint = format!("http://127.0.0.1:{}/v1/responses", h.port);

    // 原生 ChatGPT Responses 在续轮重放本地历史，同一网关 vault 跨轮保留。
    for history in [
        &[first.as_str()][..],
        &[first.as_str(), second.as_str()][..],
    ] {
        let input: Vec<_> = history
            .iter()
            .map(|text| {
                serde_json::json!({
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_text", "text": text}],
                })
            })
            .collect();
        let resp = client
            .post(&endpoint)
            .bearer_auth(CODEX_TOKEN)
            .json(&serde_json::json!({
                "model": format!("kaya/{ALIAS}"),
                "input": input,
                "reasoning": {"effort": "max"},
                "store": false,
                "stream": false,
            }))
            .send()
            .await
            .unwrap();
        let status = resp.status();
        let body: Value = resp.json().await.unwrap();
        assert_eq!(status, 200, "第 {} 轮请求失败: {body}", history.len());
        assert_eq!(body["status"], "completed");
        let restored: Vec<_> = body["output"][0]["content"]
            .as_array()
            .unwrap()
            .iter()
            .map(|part| part["text"].as_str().unwrap())
            .collect();
        assert_eq!(restored, history);
    }
    h.stop().await;

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    let upstream_bodies: Vec<Value> = requests
        .iter()
        .map(|req| {
            assert_eq!(req.url.path(), CHATGPT_PATH);
            let raw = std::str::from_utf8(&req.body).unwrap();
            assert!(!raw.contains(FIRST_BODY) && !raw.contains(SECOND_BODY));
            let body: Value = serde_json::from_str(raw).unwrap();
            assert_eq!(req.headers["chatgpt-account-id"], ACCOUNT_ID);
            assert_eq!(body["model"], MODEL);
            assert_eq!(body["reasoning"]["effort"], "max");
            body
        })
        .collect();
    let first_token = &upstream_bodies[0]["input"][0]["content"][0]["text"];
    let replayed_token = &upstream_bodies[1]["input"][0]["content"][0]["text"];
    let second_token = &upstream_bodies[1]["input"][1]["content"][0]["text"];
    assert_eq!(replayed_token, first_token);
    assert_ne!(second_token, first_token);
}

#[tokio::test]
async fn codex_native_reasoning_binding_survives_privacy_pipeline() {
    let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
    let server = MockServer::start().await;
    mount_chatgpt(&server).await;
    let st = test_state(&server, Protocol::OpenAiResponses, None, Some(ACCOUNT_ID));
    let h = start(st).await;
    let reasoning_id = "rs_13800138000abcdefgh";
    let encrypted = "sk-yEKuO27EB5XXuCbI.aB3xY9zQ2wE8rT6yU5iO4pA7sD9fG";
    let resp = client()
        .post(format!("http://127.0.0.1:{}/v1/responses", h.port))
        .header("authorization", format!("Bearer {TOKEN}"))
        .json(&serde_json::json!({
            "model": format!("kaya/{ALIAS}"),
            "input": [{
                "type": "reasoning",
                "id": reasoning_id,
                "content": [{"type": "reasoning_text", "text": "plain"}],
                "summary": [],
                "encrypted_content": encrypted
            }],
            "stream": false,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    h.stop().await;

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert_eq!(body["input"][0]["id"], reasoning_id);
    assert_eq!(body["input"][0]["encrypted_content"], encrypted);
    assert_eq!(body["input"][0]["content"], Value::Null);
}

#[tokio::test(flavor = "current_thread")]
async fn codex_native_agent_message_preserves_encrypted_content_and_scrubs_text() {
    let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
    // 合成夹具：密文中包含与相邻文本相同的 AWS key 形态，不代表真实凭据。
    const KEY: &str = "AKIArnHTZ1ZDgkxjo4i7";
    const CIPHER: &str = "gAAAAABlU_EAAAECAwQFBgcICQoLDA0OD2AKIArnHTZ1ZDgkxjo4i7ZYdikzD7beuhlJO25kPz5tOmP2dhijfk7zSa9Ims5tvEnb27tsEuD7oUeQdcqcaGH61bhINXaOqEpuMZjgsVX34k8Z8wDxyhPitGr1wJj3-cPuIMTJyofAEGbKab15ZeXUEXqiVh3lITJ8v7Yh_Bk=";

    let server = MockServer::start().await;
    mount_chatgpt_sse(
        &server,
        "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_test\",\"status\":\"completed\",\"output\":[]}}\n\n",
    )
    .await;
    let st = test_state(&server, Protocol::OpenAiResponses, None, Some(ACCOUNT_ID));
    let mut snap = (*st.snapshot()).clone();
    let route = snap.routes.remove("claude-code").unwrap();
    snap.routes.insert("codex".into(), route);
    snap.tokens.clear();
    snap.tokens.insert(CODEX_TOKEN.into(), "codex".into());
    st.swap_snapshot(snap);
    let h = start(st).await;

    let resp = client()
        .post(format!("http://127.0.0.1:{}/v1/responses", h.port))
        .bearer_auth(CODEX_TOKEN)
        .json(&serde_json::json!({
            "model": format!("kaya/{ALIAS}"),
            "input": [{
                "type": "agent_message",
                "author": "parent",
                "recipient": "child",
                "content": [
                    {"type": "input_text", "text": format!("Message payload: {KEY}")},
                    {"type": "encrypted_content", "encrypted_content": CIPHER}
                ]
            }],
            "stream": true,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert!(resp.text().await.unwrap().contains("response.completed"));
    h.stop().await;

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].url.path(), CHATGPT_PATH);
    let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert_eq!(body["stream"], true);
    assert_eq!(
        body["input"][0]["content"][1]["encrypted_content"]
            .as_str()
            .unwrap()
            .as_bytes(),
        CIPHER.as_bytes(),
    );
    assert!(!body["input"][0]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains(KEY));
}

#[tokio::test]
async fn codex_global_takeover_raw_model_is_scoped_and_marker_stays_local() {
    let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
    let server = MockServer::start().await;
    mount_chatgpt(&server).await;
    let dir = tempfile::tempdir().unwrap();
    let st = test_state_with_privacy(
        &server,
        Protocol::OpenAiResponses,
        None,
        Some(ACCOUNT_ID),
        Some(dir.path()),
    );
    let mut snapshot = (*st.snapshot()).clone();
    let route = snapshot.routes.get("claude-code").unwrap().clone();
    snapshot
        .tokens
        .insert(CODEX_TOKEN.to_string(), "codex".to_string());
    snapshot.routes.insert("codex".to_string(), route);
    st.swap_snapshot(snapshot);
    let h = start(st).await;
    let url = format!("http://127.0.0.1:{}/v1/responses", h.port);
    let body = serde_json::json!({"model": "gpt-6.1-terra", "input": "hi", "stream": false});

    let resp = client()
        .post(&url)
        .header("authorization", format!("Bearer {CODEX_TOKEN}"))
        .header(
            CODEX_GLOBAL_TAKEOVER_HEADER,
            CODEX_GLOBAL_TAKEOVER_HEADER_VALUE,
        )
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "全局接管 base 的 ChatGPT 裸模型应放行");

    let resp = client()
        .post(&url)
        .header("authorization", format!("Bearer {CODEX_TOKEN}"))
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400, "普通 Codex profile 仍拒绝裸模型");

    let resp = client()
        .post(&url)
        .header("authorization", format!("Bearer {CODEX_TOKEN}"))
        .header(
            CODEX_GLOBAL_TAKEOVER_HEADER,
            CODEX_GLOBAL_TAKEOVER_HEADER_DISABLED_VALUE,
        )
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        400,
        "普通 profile 合并后的禁用标记仍拒绝裸模型"
    );

    let resp = client()
        .post(&url)
        .header("authorization", format!("Bearer {TOKEN}"))
        .header(
            CODEX_GLOBAL_TAKEOVER_HEADER,
            CODEX_GLOBAL_TAKEOVER_HEADER_VALUE,
        )
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400, "其它 agent 伪造标记也不能放行");
    h.stop().await;

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1, "三次越权请求不得触达上游");
    assert!(
        !requests[0]
            .headers
            .contains_key(CODEX_GLOBAL_TAKEOVER_HEADER),
        "内部来源标记绝不上行"
    );
    let upstream: Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert_eq!(upstream["model"], "gpt-6.1-terra");
    let events = wait_request_events(dir.path(), 1).await;
    assert_eq!(events[0].route_entry, "p_chatgpt:gpt-6.1-terra");
}

#[tokio::test]
async fn kimi_stream_request_preserves_error_in_http_200_json_response() {
    let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(CHATGPT_PATH))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "error": {
                "type": "invalid_request_error",
                "code": "unsupported_parameter",
                "message": "real upstream rejection"
            }
        })))
        .mount(&server)
        .await;
    let st = test_state(
        &server,
        Protocol::OpenAiChat,
        Some(AdapterKind::ChatToResponses),
        Some(ACCOUNT_ID),
    );
    let h = start(st).await;
    let resp = client()
        .post(format!("http://127.0.0.1:{}/v1/chat/completions", h.port))
        .header("authorization", format!("Bearer {TOKEN}"))
        .json(&serde_json::json!({
            "model": format!("kaya/{ALIAS}"),
            "messages": [{"role": "user", "content": "hi"}],
            "stream": true,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 502);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["error"]["code"], "unsupported_parameter");
    assert_eq!(body["error"]["message"], "real upstream rejection");
    assert_ne!(body["error"]["code"], "kaya_gateway_adapter_failed");
    h.stop().await;
}

#[tokio::test]
async fn kimi_stream_request_sets_sse_accept_and_sniffs_mislabeled_sse() {
    let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(CHATGPT_PATH))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(
                "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"status\":\"completed\",\"output\":[],\"usage\":{\"input_tokens\":1,\"output_tokens\":0,\"total_tokens\":1}}}\n\n",
                "application/json",
            ),
        )
        .mount(&server)
        .await;
    let st = test_state(
        &server,
        Protocol::OpenAiChat,
        Some(AdapterKind::ChatToResponses),
        Some(ACCOUNT_ID),
    );
    let mut snapshot = (*st.snapshot()).clone();
    snapshot
        .routes
        .get_mut("claude-code")
        .unwrap()
        .extra_headers
        .push(("accept".to_string(), "application/json".to_string()));
    st.swap_snapshot(snapshot);
    let h = start(st).await;
    let resp = client()
        .post(format!("http://127.0.0.1:{}/v1/chat/completions", h.port))
        .header("authorization", format!("Bearer {TOKEN}"))
        .header("accept", "application/json")
        .json(&serde_json::json!({
            "model": format!("kaya/{ALIAS}"),
            "messages": [{"role": "user", "content": "hi"}],
            "stream": true,
        }))
        .send()
        .await
        .unwrap();
    let status = resp.status();
    let content_type = resp
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let body = resp.text().await.unwrap();
    assert_eq!(status, 200, "content_type={content_type:?} body={body}");
    assert_eq!(content_type.as_deref(), Some("text/event-stream"));
    assert!(body.contains("[DONE]"), "{body}");
    h.stop().await;

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0]
            .headers
            .get("accept")
            .and_then(|value| value.to_str().ok()),
        Some("text/event-stream")
    );
}

#[tokio::test]
async fn kimi_mislabeled_sse_streams_first_delta_before_upstream_eof() {
    let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = upstream.local_addr().unwrap();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let upstream_task = tokio::spawn(async move {
        let (mut socket, _) = upstream.accept().await.unwrap();
        let mut request = vec![0u8; 8192];
        let _ = socket.read(&mut request).await;
        socket
            .write_all(
                b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ntransfer-encoding: chunked\r\n\r\n",
            )
            .await
            .unwrap();
        for part in ["r", "etry: 1000\ni"] {
            socket
                .write_all(format!("{:x}\r\n", part.len()).as_bytes())
                .await
                .unwrap();
            socket.write_all(part.as_bytes()).await.unwrap();
            socket.write_all(b"\r\n").await.unwrap();
        }
        let first = concat!(
            "d: 1\n\n",
            "event: response.output_text.delta\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"early\"}\n\n",
        );
        socket
            .write_all(format!("{:x}\r\n", first.len()).as_bytes())
            .await
            .unwrap();
        socket.write_all(first.as_bytes()).await.unwrap();
        socket.write_all(b"\r\n").await.unwrap();
        socket.flush().await.unwrap();

        release_rx.await.unwrap();
        let last = concat!(
            "event: response.completed\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":3,\"output_tokens\":1,\"total_tokens\":4}}}\n\n",
        );
        socket
            .write_all(format!("{:x}\r\n", last.len()).as_bytes())
            .await
            .unwrap();
        socket.write_all(last.as_bytes()).await.unwrap();
        socket.write_all(b"\r\n0\r\n\r\n").await.unwrap();
    });

    let server = MockServer::start().await;
    let st = test_state(
        &server,
        Protocol::OpenAiChat,
        Some(AdapterKind::ChatToResponses),
        Some(ACCOUNT_ID),
    );
    // 覆盖握手 + 嗅探窗口同时仍远小于 outer 10s 超时，避免 debug 模式 TLS 握手抖动误触发 504。
    st.set_non_stream_timeout(Some(std::time::Duration::from_millis(500)));
    let mut snapshot = (*st.snapshot()).clone();
    snapshot.routes.get_mut("claude-code").unwrap().base_url = format!("http://{upstream_addr}");
    st.swap_snapshot(snapshot);
    let h = start(st).await;
    let mut resp = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        client()
            .post(format!("http://127.0.0.1:{}/v1/chat/completions", h.port))
            .header("authorization", format!("Bearer {TOKEN}"))
            .json(&serde_json::json!({
                "model": format!("kaya/{ALIAS}"),
                "messages": [{"role": "user", "content": "hi"}],
                "stream": true,
            }))
            .send(),
    )
    .await
    .expect("首帧不得等待上游 EOF")
    .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok()),
        Some("text/event-stream")
    );
    let first = tokio::time::timeout(std::time::Duration::from_secs(10), resp.chunk())
        .await
        .expect("上游 EOF 前必须下发首个 delta")
        .unwrap()
        .expect("首个 delta 不得为空");
    assert!(
        String::from_utf8_lossy(&first).contains("early"),
        "{}",
        String::from_utf8_lossy(&first)
    );

    // 超过 non_stream_timeout (500ms) 后再放行尾帧，确认嗅探转流式后不再受非流式总期限约束。
    tokio::time::sleep(std::time::Duration::from_millis(550)).await;
    release_tx.send(()).unwrap();
    let mut body = first.to_vec();
    while let Some(chunk) = tokio::time::timeout(std::time::Duration::from_secs(10), resp.chunk())
        .await
        .expect("完整流必须在有限时间内收尾")
        .unwrap()
    {
        body.extend_from_slice(&chunk);
    }
    let body = String::from_utf8(body).unwrap();
    assert!(body.contains("data: [DONE]"), "{body}");
    h.stop().await;
    upstream_task.await.unwrap();
}

#[tokio::test]
async fn claude_mislabeled_sse_sniff_read_error_uses_anthropic_envelope() {
    let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = upstream.local_addr().unwrap();
    let upstream_task = tokio::spawn(async move {
        let (mut socket, _) = upstream.accept().await.unwrap();
        let mut request = vec![0u8; 8192];
        let _ = socket.read(&mut request).await;
        socket
            .write_all(
                b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ntransfer-encoding: chunked\r\n\r\nnot-a-chunk-size\r\n\r\n",
            )
            .await
            .unwrap();
    });

    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let st = test_state_with_privacy(
        &server,
        Protocol::Anthropic,
        Some(AdapterKind::AnthropicToResponses),
        Some(ACCOUNT_ID),
        Some(dir.path()),
    );
    let mut snapshot = (*st.snapshot()).clone();
    snapshot.routes.get_mut("claude-code").unwrap().base_url = format!("http://{upstream_addr}");
    st.swap_snapshot(snapshot);
    let h = start(st).await;
    let resp = client()
        .post(format!("http://127.0.0.1:{}/v1/messages", h.port))
        .header("x-api-key", TOKEN)
        .json(&serde_json::json!({
            "model": format!("kaya/{ALIAS}"),
            "max_tokens": 64,
            "messages": [{"role": "user", "content": "hi"}],
            "stream": true,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 502);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["type"], "error");
    assert_eq!(body["error"]["type"], "api_error");
    assert_eq!(body["error"]["code"], "kaya_gateway_upstream");
    h.stop().await;
    upstream_task.await.unwrap();
    let events = wait_request_events(dir.path(), 1).await;
    assert_eq!(events[0].outcome, "upstream_error");
}

#[tokio::test]
async fn known_sse_terminals_settle_before_the_upstream_closes() {
    let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for (protocol, adapter, path, content_type, wire, token, outcome) in [
        (
            Protocol::Anthropic,
            Some(AdapterKind::AnthropicToResponses),
            "/v1/messages",
            "application/json",
            "\u{feff}data: {\"type\":\"error\",\"code\":\"server_error\"}\n\n",
            "event: error",
            "upstream_error",
        ),
        (
            Protocol::Anthropic,
            Some(AdapterKind::AnthropicToResponses),
            "/v1/messages",
            "text/event-stream",
            "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":3,\"output_tokens\":1}}}\n\n",
            "event: message_stop",
            "completed",
        ),
        (
            Protocol::OpenAiChat,
            None,
            "/v1/chat/completions",
            "application/json",
            "\r\n\r\ndata: {\"choices\":[{\"finish_reason\":\"stop\"}]}\r\n\r\ndata: {\"choices\":[],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":1}}\r\n\r\ndata: [DONE]\r\n\r\n",
            "data: [DONE]",
            "completed",
        ),
        (
            Protocol::OpenAiResponses,
            None,
            "/v1/responses",
            "text/event-stream",
            "event: response.failed\r\ndata: {\"response\":{\"status\":\"failed\"}}\r\n\r\n",
            "event: response.failed",
            "upstream_error",
        ),
        (
            Protocol::OpenAiResponses,
            None,
            "/v1/responses",
            "text/event-stream",
            "event: response.completed\ndata: {\"type\":\"response.completed\",\ndata: \"response\":{\"usage\":{\"input_tokens\":3,\"output_tokens\":1}}}\n\n",
            "event: response.completed",
            "completed",
        ),
        (
            Protocol::OpenAiResponses,
            Some(AdapterKind::ResponsesToChat),
            "/v1/responses",
            "application/json",
            "\u{feff}data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
            "event: response.completed",
            "completed",
        ),
        (
            Protocol::OpenAiChat,
            Some(AdapterKind::ChatToResponses),
            "/v1/chat/completions",
            "application/json",
            "\u{feff}data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":3,\"output_tokens\":1}}}\n\n",
            "data: [DONE]",
            "completed",
        ),
    ] {
        let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = upstream.local_addr().unwrap();
        let upstream_task = tokio::spawn(async move {
            let (mut socket, _) = upstream.accept().await.unwrap();
            let mut request = vec![0; 8192];
            socket.read(&mut request).await.unwrap();
            socket
                .write_all(
                    format!("HTTP/1.1 200 OK\r\ncontent-type: {content_type}\r\ntransfer-encoding: chunked\r\n\r\n")
                        .as_bytes(),
                )
                .await
                .unwrap();
            for chunk in [&wire[..3], &wire[3..]] {
                socket.write_all(format!("{:x}\r\n{chunk}\r\n", chunk.len()).as_bytes()).await.unwrap();
            }
            // 上游没有发送 HTTP 结束分块，网关必须根据协议终局主动关闭。
            loop {
                match socket.read(&mut request).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
            }
        });
        let mock = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let st = generic_state_with_privacy(&mock, protocol, adapter, dir.path());
        let mut snapshot = (*st.snapshot()).clone();
        snapshot.routes.get_mut("claude-code").unwrap().base_url = format!("http://{address}");
        st.swap_snapshot(snapshot);
        let h = start(st).await;
        let url = format!("http://127.0.0.1:{}{path}", h.port);
        let (content_header, contents) = match protocol {
            Protocol::Anthropic => ("x-api-key", TOKEN.to_string()),
            _ => ("authorization", format!("Bearer {TOKEN}")),
        };
        let body = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            let response = client()
                .post(url)
                .header(content_header, contents)
                .json(&serde_json::json!({
                    "model": format!("kaya/{ALIAS}"),
                    "max_tokens": 64,
                    "input": "hi",
                    "messages": [{"role": "user", "content": "hi"}],
                    "stream": true,
                }))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 200);
            assert_eq!(response.headers()["content-type"], "text/event-stream");
            response.text().await.unwrap()
        })
        .await
        .expect("协议终局后必须结束响应，不等待上游 HTTP EOF");
        assert!(body.contains(token), "{path}: {body}");
        if adapter.is_none() {
            assert_eq!(body, wire, "原生 SSE 字节须保持不变");
        }
        let events = wait_request_events(dir.path(), 1).await;
        assert_eq!(events[0].outcome, outcome);
        assert_eq!(events[0].upstream_status, Some(200));
        if protocol == Protocol::OpenAiChat || (adapter.is_none() && outcome == "completed") {
            let timing = events[0].timing.as_ref().unwrap();
            assert_eq!(timing.input_tokens, Some(3));
            assert_eq!(timing.output_tokens, Some(1));
        }
        tokio::time::timeout(std::time::Duration::from_secs(2), upstream_task)
            .await
            .expect("上游连接仍然打开")
            .unwrap();
        h.stop().await;
    }
}

#[tokio::test]
async fn claude_mislabeled_sse_sniff_idle_timeout_uses_anthropic_envelope() {
    let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = upstream.local_addr().unwrap();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let upstream_task = tokio::spawn(async move {
        let (mut socket, _) = upstream.accept().await.unwrap();
        let mut request = vec![0u8; 8192];
        let _ = socket.read(&mut request).await;
        socket
            .write_all(
                b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ntransfer-encoding: chunked\r\n\r\n",
            )
            .await
            .unwrap();
        release_rx.await.unwrap();
    });

    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let st = test_state_with_privacy(
        &server,
        Protocol::Anthropic,
        Some(AdapterKind::AnthropicToResponses),
        Some(ACCOUNT_ID),
        Some(dir.path()),
    );
    let mut snapshot = (*st.snapshot()).clone();
    snapshot.stream_idle_timeout_secs = 1;
    snapshot.routes.get_mut("claude-code").unwrap().base_url = format!("http://{upstream_addr}");
    st.swap_snapshot(snapshot);
    let h = start(st).await;
    let resp = client()
        .post(format!("http://127.0.0.1:{}/v1/messages", h.port))
        .header("x-api-key", TOKEN)
        .json(&serde_json::json!({
            "model": format!("kaya/{ALIAS}"),
            "max_tokens": 64,
            "messages": [{"role": "user", "content": "hi"}],
            "stream": true,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 504);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["type"], "error");
    assert_eq!(body["error"]["type"], "api_error");
    assert_eq!(body["error"]["code"], "kaya_gateway_upstream");
    h.stop().await;
    release_tx.send(()).unwrap();
    upstream_task.await.unwrap();
    let events = wait_request_events(dir.path(), 1).await;
    assert_eq!(events[0].outcome, "upstream_error");
}

#[tokio::test(flavor = "current_thread")]
async fn kimi_mislabeled_malformed_sse_is_counted_as_upstream_error() {
    let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(CHATGPT_PATH))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw("data: {not-json}\n\n", "application/json"),
        )
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let st = test_state_with_privacy(
        &server,
        Protocol::OpenAiChat,
        Some(AdapterKind::ChatToResponses),
        Some(ACCOUNT_ID),
        Some(dir.path()),
    );
    st.set_app_log(true);
    let h = start(st).await;
    let resp = client()
        .post(format!("http://127.0.0.1:{}/v1/chat/completions", h.port))
        .header("authorization", format!("Bearer {TOKEN}"))
        .json(&serde_json::json!({
            "model": format!("kaya/{ALIAS}"),
            "messages": [{"role": "user", "content": "hi"}],
            "stream": true,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body = resp.text().await.unwrap();
    assert!(body.contains("\"error\""), "{body}");
    assert!(body.contains("data: [DONE]"), "{body}");
    let lines =
        wait_app_log_event(h._log_root.path(), "gateway_chat_responses_stream_failed").await;
    assert_eq!(lines.len(), 1, "解析失败只结算一次: {lines:?}");
    assert_eq!(lines[0]["payload"]["reason"], "invalid_event_json");
    assert!(!lines[0].to_string().contains("not-json"));
    h.stop().await;
    let events = wait_request_events(dir.path(), 1).await;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].outcome, "upstream_error");
}

#[tokio::test(flavor = "current_thread")]
async fn kimi_oversized_sse_event_records_event_limit_reason() {
    let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
    let server = MockServer::start().await;
    let oversized = format!(
        "event: response.output_text.delta\ndata: {{\"type\":\"response.output_text.delta\",\"delta\":\"{}\"}}\n\n",
        "x".repeat(1024 * 1024)
    );
    Mock::given(method("POST"))
        .and(path(CHATGPT_PATH))
        .respond_with(ResponseTemplate::new(200).set_body_raw(oversized, "text/event-stream"))
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let st = test_state_with_privacy(
        &server,
        Protocol::OpenAiChat,
        Some(AdapterKind::ChatToResponses),
        Some(ACCOUNT_ID),
        Some(dir.path()),
    );
    st.set_app_log(true);
    let h = start(st).await;
    let resp = client()
        .post(format!("http://127.0.0.1:{}/v1/chat/completions", h.port))
        .header("authorization", format!("Bearer {TOKEN}"))
        .json(&serde_json::json!({
            "model": format!("kaya/{ALIAS}"),
            "messages": [{"role": "user", "content": "hi"}],
            "stream": true,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body = resp.text().await.unwrap();
    assert!(body.contains("\"error\""), "{body}");
    let lines =
        wait_app_log_event(h._log_root.path(), "gateway_chat_responses_stream_failed").await;
    assert_eq!(lines.len(), 1, "限额失败只结算一次: {lines:?}");
    assert_eq!(lines[0]["payload"]["reason"], "event_limit");
    assert!(!lines[0].to_string().contains("response.output_text.delta"));
    h.stop().await;
    let events = wait_request_events(dir.path(), 1).await;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].outcome, "upstream_error");
}

#[tokio::test]
async fn kimi_mislabeled_sse_without_terminal_event_records_upstream_error() {
    let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(CHATGPT_PATH))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            concat!(
                "event: response.output_text.delta\n",
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"he\"}\n\n",
            ),
            "application/json",
        ))
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let st = test_state_with_privacy(
        &server,
        Protocol::OpenAiChat,
        Some(AdapterKind::ChatToResponses),
        Some(ACCOUNT_ID),
        Some(dir.path()),
    );
    let h = start(st).await;
    let resp = client()
        .post(format!("http://127.0.0.1:{}/v1/chat/completions", h.port))
        .header("authorization", format!("Bearer {TOKEN}"))
        .json(&serde_json::json!({
            "model": format!("kaya/{ALIAS}"),
            "messages": [{"role": "user", "content": "hi"}],
            "stream": true,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body = resp.text().await.unwrap();
    assert!(body.contains("\"error\""), "{body}");
    assert!(!body.contains("\"finish_reason\":\""), "{body}");
    h.stop().await;
    let events = wait_request_events(dir.path(), 1).await;
    assert_eq!(events[0].outcome, "upstream_error");
}

/// 2026-11-22(Task 1):症状复现(上游显式 `event: error` 后悬挂、不 EOF)——
/// Kimi Code 的 Chat 入站流里客户端读到错误帧立即关 body,网关必须在下发
/// 错误尾**之前**完成恢复计数 / 真实 usage / 诊断与 upstream_error(200)
/// 结算,并立即关闭上游读取:等 EOF / idle 会把失败误记成 client_aborted,
/// 还会把客户端拖过生产 idle 周期。
#[tokio::test]
async fn kimi_error_event_hang_settles_upstream_error_before_client_close() {
    let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = upstream.local_addr().unwrap();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let upstream_task = tokio::spawn(async move {
        let (mut socket, _) = upstream.accept().await.unwrap();
        let mut request = vec![0u8; 8192];
        let _ = socket.read(&mut request).await;
        socket
            .write_all(
                b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n",
            )
            .await
            .unwrap();
        let event = concat!(
            "event: error\n",
            "data: {\"type\":\"error\",\"code\":\"invalid_prompt\",",
            "\"message\":\"fixture_message_not_for_logs\",\"param\":\"fixture_param_not_for_logs\"}\n\n",
        );
        socket
            .write_all(format!("{:x}\r\n", event.len()).as_bytes())
            .await
            .unwrap();
        socket.write_all(event.as_bytes()).await.unwrap();
        socket.write_all(b"\r\n").await.unwrap();
        socket.flush().await.unwrap();
        // 悬挂:不发 EOF,等测试收尾释放。
        release_rx.await.unwrap();
    });

    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let st = test_state_with_privacy(
        &server,
        Protocol::OpenAiChat,
        Some(AdapterKind::ChatToResponses),
        Some(ACCOUNT_ID),
        Some(dir.path()),
    );
    st.set_app_log(true);
    let mut snapshot = (*st.snapshot()).clone();
    snapshot
        .tokens
        .insert(KIMI_TOKEN.to_string(), "kimi-code".to_string());
    let route = snapshot.routes.get("claude-code").unwrap().clone();
    snapshot.routes.insert("kimi-code".to_string(), route);
    snapshot.routes.get_mut("claude-code").unwrap().base_url = format!("http://{upstream_addr}");
    snapshot.routes.get_mut("kimi-code").unwrap().base_url = format!("http://{upstream_addr}");
    st.swap_snapshot(snapshot);
    let h = start(st).await;
    let resp = client()
        .post(format!("http://127.0.0.1:{}/v1/chat/completions", h.port))
        .header("authorization", format!("Bearer {KIMI_TOKEN}"))
        .json(&serde_json::json!({
            "model": format!("kaya/{ALIAS}"),
            "messages": [{"role": "user", "content": "hi"}],
            "stream": true,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    // 消费 HTTP body 到 EOF:有界 10s(远小于生产 idle 120s)。
    let body = tokio::time::timeout(std::time::Duration::from_secs(10), resp.text())
        .await
        .expect("显式错误后必须立即下发错误尾并关流,不得等上游 EOF / idle")
        .unwrap();
    let blocks: Vec<&str> = body
        .split("\n\n")
        .filter(|block| !block.trim().is_empty())
        .collect();
    assert_eq!(blocks.len(), 2, "恰好一帧顶层 error + 一个 [DONE]: {body}");
    let payload: Value =
        serde_json::from_str(blocks[0].trim_start_matches("data: ").trim()).unwrap();
    assert_eq!(payload["error"]["type"], "upstream_error");
    assert!(
        payload.get("choices").is_none(),
        "错误帧不得携带 choices / finish_reason: {payload}"
    );
    assert_eq!(blocks[1].trim(), "data: [DONE]");
    assert!(!body.contains("\"finish_reason\":\""), "{body}");
    assert!(
        !body.contains("fixture_message_not_for_logs"),
        "上游 message 原文绝不外露: {body}"
    );
    assert!(
        !body.contains("fixture_param_not_for_logs"),
        "上游 param 原文绝不外露: {body}"
    );

    // 诊断恰一条:固定 reason + 白名单 code,绝不带 message / param 原文。
    let lines =
        wait_app_log_event(h._log_root.path(), "gateway_chat_responses_stream_failed").await;
    assert_eq!(lines.len(), 1, "准确一条诊断事件: {lines:?}");
    assert_eq!(
        lines[0]["payload"]["event"],
        "gateway_chat_responses_stream_failed"
    );
    assert_eq!(lines[0]["payload"]["agent"], "kimi-code");
    assert_eq!(lines[0]["payload"]["route_entry"], ROUTE_ID);
    assert_eq!(lines[0]["payload"]["reason"], "upstream_error_event");
    assert_eq!(lines[0]["payload"]["upstream_code"], "invalid_prompt");
    let line = serde_json::to_string(&lines[0]).unwrap();
    assert!(!line.contains("fixture_message_not_for_logs"), "{line}");
    assert!(!line.contains("fixture_param_not_for_logs"), "{line}");

    h.stop().await;
    release_tx.send(()).unwrap();
    upstream_task.await.unwrap();

    // 请求事件恰好一次:结局 upstream_error + 真实上游状态 200 —— Kimi 消费
    // 错误后立即关 body,不得被 Drop 兜底误记 client_aborted。
    let events = wait_request_events(dir.path(), 1).await;
    assert_eq!(events.len(), 1, "准确一条请求事件: {events:?}");
    assert_eq!(events[0].agent, "kimi-code");
    assert_eq!(events[0].outcome, "upstream_error");
    assert_eq!(events[0].upstream_status, Some(200));
}

/// 2026-11-22(Task 1 fix round 1):真实提前 drop 覆盖 —— Kimi 的行为是读到
/// 首条错误帧**立即关 body**(不读 `[DONE]`、不等 EOF,源流仍悬挂)。断言此刻
/// 结局已交卷为 `upstream_error`(而非被 Drop 兜底误记 `client_aborted`),且
/// 此前正文 delta 里的占位 token 已如实还原、恢复计数入请求事件。上游在
/// 错误事件后保持悬挂,测试收尾才 release —— 不等 EOF 的既有用例保留在旁。
#[tokio::test]
async fn kimi_error_event_first_frame_drop_still_records_upstream_error() {
    let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = upstream.local_addr().unwrap();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let upstream_task = tokio::spawn(async move {
        let (mut socket, _) = upstream.accept().await.unwrap();
        // 读入站请求,取改写后的占位 token(与 server.rs `first_sk_token`
        // 同口径);TCP 分片不确定,循环读到出现 `sk-` 占位为止。
        let mut request = Vec::new();
        let mut buf = [0u8; 4096];
        let token_pattern = regex::Regex::new(r#"sk-[A-Za-z0-9]{8,}""#).unwrap();
        let token = loop {
            let n = socket.read(&mut buf).await.unwrap();
            assert!(n > 0, "入站请求必须可读");
            request.extend_from_slice(&buf[..n]);
            let text = String::from_utf8_lossy(&request);
            if let Some(m) = token_pattern.find(&text) {
                break m.as_str().trim_end_matches('"').to_string();
            }
            assert!(request.len() <= 64 * 1024, "入站请求异常巨大");
        };
        socket
            .write_all(
                b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n",
            )
            .await
            .unwrap();
        // ① 先给一段携带占位 token 的正文 delta(完整 SSE 事件 → 当帧还原)。
        let delta = format!(
            "event: response.output_text.delta\ndata: {{\"type\":\"response.output_text.delta\",\"delta\":\"key {token}\"}}\n\n"
        );
        socket
            .write_all(format!("{:x}\r\n", delta.len()).as_bytes())
            .await
            .unwrap();
        socket.write_all(delta.as_bytes()).await.unwrap();
        socket.write_all(b"\r\n").await.unwrap();
        // ② 显式 error 事件,随后悬挂(不 EOF)。
        let event = concat!(
            "event: error\n",
            "data: {\"type\":\"error\",\"code\":\"invalid_prompt\",",
            "\"message\":\"fixture_message_not_for_logs\",\"param\":\"fixture_param_not_for_logs\"}\n\n",
        );
        socket
            .write_all(format!("{:x}\r\n", event.len()).as_bytes())
            .await
            .unwrap();
        socket.write_all(event.as_bytes()).await.unwrap();
        socket.write_all(b"\r\n").await.unwrap();
        socket.flush().await.unwrap();
        release_rx.await.unwrap();
    });

    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let st = test_state_with_privacy(
        &server,
        Protocol::OpenAiChat,
        Some(AdapterKind::ChatToResponses),
        Some(ACCOUNT_ID),
        Some(dir.path()),
    );
    st.set_app_log(true);
    let mut snapshot = (*st.snapshot()).clone();
    snapshot
        .tokens
        .insert(KIMI_TOKEN.to_string(), "kimi-code".to_string());
    let route = snapshot.routes.get("claude-code").unwrap().clone();
    snapshot.routes.insert("kimi-code".to_string(), route);
    snapshot.routes.get_mut("claude-code").unwrap().base_url = format!("http://{upstream_addr}");
    snapshot.routes.get_mut("kimi-code").unwrap().base_url = format!("http://{upstream_addr}");
    st.swap_snapshot(snapshot);
    let secret = "sk-bQuyfDFYnDrAjjsT";
    let h = start(st).await;
    let mut resp = client()
        .post(format!("http://127.0.0.1:{}/v1/chat/completions", h.port))
        .header("authorization", format!("Bearer {KIMI_TOKEN}"))
        .json(&serde_json::json!({
            "model": format!("kaya/{ALIAS}"),
            "messages": [{"role": "user", "content": format!("key {secret}")}],
            "stream": true,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    // 逐帧消费,读到首条错误帧即 drop(Kimi 行为)—— 不读 `[DONE]`、不等 EOF。
    let mut received = Vec::new();
    loop {
        let chunk = tokio::time::timeout(std::time::Duration::from_secs(10), resp.chunk())
            .await
            .expect("流帧必须有界到达")
            .unwrap()
            .expect("错误帧前不得 EOF");
        received.extend_from_slice(&chunk);
        if String::from_utf8_lossy(&received).contains("\"error\"") {
            break;
        }
    }
    let text = String::from_utf8_lossy(&received);
    assert!(
        text.contains(secret),
        "占位 token 必须还原为真值后再下发: {text}"
    );
    assert!(
        !text.contains("fixture_message_not_for_logs"),
        "上游 message 原文绝不外露: {text}"
    );
    drop(resp); // Kimi 关 body:首条错误帧后不再消费任何字节。

    // 诊断恰一条(先于错误尾落盘)。
    let lines =
        wait_app_log_event(h._log_root.path(), "gateway_chat_responses_stream_failed").await;
    assert_eq!(lines.len(), 1, "准确一条诊断事件: {lines:?}");
    assert_eq!(lines[0]["payload"]["reason"], "upstream_error_event");
    assert_eq!(lines[0]["payload"]["upstream_code"], "invalid_prompt");

    h.stop().await;
    release_tx.send(()).unwrap();
    upstream_task.await.unwrap();

    // 客户端已提前 drop:结局必须已交卷为 upstream_error(非 client_aborted),
    // 带真实上游状态;此前 delta 的恢复计数必须已入请求事件。
    let events = wait_request_events(dir.path(), 1).await;
    assert_eq!(events.len(), 1, "准确一条请求事件: {events:?}");
    assert_eq!(events[0].agent, "kimi-code");
    assert_eq!(events[0].outcome, "upstream_error");
    assert_eq!(events[0].upstream_status, Some(200));
    assert!(
        events[0].restored_exact >= 1,
        "delta 占位 token 必须已还原计数: {events:?}"
    );
    // guard 已交卷,不得再补记:短暂停顿后仍恰好一条。
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    let events = wait_request_events(dir.path(), 1).await;
    assert_eq!(
        events.len(),
        1,
        "已交卷后不得再补记 client_aborted 第二事件: {events:?}"
    );
}

/// 2026-11-22(Task 1):上游 `response.failed`(带 usage 与已知 `error.code`)
/// —— Chat 入站按标准错误契约收口(200 + 一帧错误 + [DONE]),结局
/// upstream_error,诊断 reason = upstream_response_failed + 白名单 code,
/// 失败事件附带的**真实 usage** 照常落账(结算先于错误尾下发)。
#[tokio::test]
async fn kimi_response_failed_event_records_reason_code_and_usage() {
    let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(CHATGPT_PATH))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            concat!(
                "event: response.output_text.delta\n",
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"he\"}\n\n",
                "event: response.failed\n",
                "data: {\"type\":\"response.failed\",\"response\":{\"status\":\"failed\",",
                "\"error\":{\"code\":\"rate_limit_exceeded\",\"message\":\"fixture_message_not_for_logs\"},",
                "\"usage\":{\"input_tokens\":7,\"output_tokens\":2,\"total_tokens\":9}}}\n\n",
            ),
            "text/event-stream",
        ))
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let usage_dir = tempfile::tempdir().unwrap();
    let st = test_state_with_privacy(
        &server,
        Protocol::OpenAiChat,
        Some(AdapterKind::ChatToResponses),
        Some(ACCOUNT_ID),
        Some(dir.path()),
    );
    st.set_app_log(true);
    st.set_usage(true);
    st.set_usage_dir(usage_dir.path().to_path_buf());
    let mut snapshot = (*st.snapshot()).clone();
    snapshot
        .tokens
        .insert(KIMI_TOKEN.to_string(), "kimi-code".to_string());
    let route = snapshot.routes.get("claude-code").unwrap().clone();
    snapshot.routes.insert("kimi-code".to_string(), route);
    st.swap_snapshot(snapshot);
    let h = start(st).await;
    let resp = client()
        .post(format!("http://127.0.0.1:{}/v1/chat/completions", h.port))
        .header("authorization", format!("Bearer {KIMI_TOKEN}"))
        .json(&serde_json::json!({
            "model": format!("kaya/{ALIAS}"),
            "messages": [{"role": "user", "content": "hi"}],
            "stream": true,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body = resp.text().await.unwrap();
    assert!(body.contains("\"error\""), "{body}");
    assert!(body.ends_with("data: [DONE]\n\n"), "{body}");
    assert!(!body.contains("\"finish_reason\":\""), "{body}");
    assert!(!body.contains("fixture_message_not_for_logs"), "{body}");

    let lines =
        wait_app_log_event(h._log_root.path(), "gateway_chat_responses_stream_failed").await;
    assert_eq!(lines.len(), 1, "准确一条诊断事件: {lines:?}");
    assert_eq!(lines[0]["payload"]["reason"], "upstream_response_failed");
    assert_eq!(lines[0]["payload"]["upstream_code"], "rate_limit_exceeded");
    assert_eq!(lines[0]["payload"]["agent"], "kimi-code");

    h.stop().await;

    let events = wait_request_events(dir.path(), 1).await;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].outcome, "upstream_error");
    assert_eq!(events[0].upstream_status, Some(200));

    // 失败事件附带的真实 usage 照常落账(input 7 / output 2 / total 9)。
    let usage = wait_usage_event(usage_dir.path(), "kimi-code").await;
    assert_eq!(usage["source"], "gateway");
    assert_eq!(usage["prompt_tokens"], 7);
    assert_eq!(usage["completion_tokens"], 2);
    assert_eq!(usage["total_tokens"], 9);
    assert_eq!(usage["provider_id"], "p_chatgpt");
    assert_eq!(usage["model_id"], "gpt-6-astra");
}

/// 2026-11-22(Task 1):干净事件边界 EOF、始终未见终局事件 = 截断 —— 诊断
/// reason = missing_terminal,无上游 code,结局 upstream_error。
#[tokio::test]
async fn kimi_clean_eof_without_terminal_records_missing_terminal_reason() {
    let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(CHATGPT_PATH))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            concat!(
                "event: response.output_text.delta\n",
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"he\"}\n\n",
            ),
            "text/event-stream",
        ))
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let st = test_state_with_privacy(
        &server,
        Protocol::OpenAiChat,
        Some(AdapterKind::ChatToResponses),
        Some(ACCOUNT_ID),
        Some(dir.path()),
    );
    st.set_app_log(true);
    let h = start(st).await;
    let resp = client()
        .post(format!("http://127.0.0.1:{}/v1/chat/completions", h.port))
        .header("authorization", format!("Bearer {TOKEN}"))
        .json(&serde_json::json!({
            "model": format!("kaya/{ALIAS}"),
            "messages": [{"role": "user", "content": "hi"}],
            "stream": true,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body = resp.text().await.unwrap();
    assert!(body.contains("\"error\""), "{body}");
    assert!(!body.contains("\"finish_reason\":\""), "{body}");
    let lines =
        wait_app_log_event(h._log_root.path(), "gateway_chat_responses_stream_failed").await;
    assert_eq!(lines.len(), 1, "准确一条诊断事件: {lines:?}");
    assert_eq!(lines[0]["payload"]["reason"], "missing_terminal");
    assert!(
        lines[0]["payload"].get("upstream_code").is_none(),
        "missing_terminal 无上游 code: {}",
        lines[0]["payload"]
    );
    h.stop().await;
    let events = wait_request_events(dir.path(), 1).await;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].outcome, "upstream_error");
}

/// 2026-11-22(Task 1):正常完成(`response.completed`)——不得产生任何
/// `gateway_chat_responses_stream_failed` 诊断,结局 completed。
#[tokio::test]
async fn kimi_normal_stream_records_no_failure_log() {
    let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(CHATGPT_PATH))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            concat!(
                "event: response.output_text.delta\n",
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\n",
                "event: response.completed\n",
                "data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":3,\"output_tokens\":1,\"total_tokens\":4}}}\n\n",
            ),
            "text/event-stream",
        ))
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let st = test_state_with_privacy(
        &server,
        Protocol::OpenAiChat,
        Some(AdapterKind::ChatToResponses),
        Some(ACCOUNT_ID),
        Some(dir.path()),
    );
    st.set_app_log(true);
    let h = start(st).await;
    let resp = client()
        .post(format!("http://127.0.0.1:{}/v1/chat/completions", h.port))
        .header("authorization", format!("Bearer {TOKEN}"))
        .json(&serde_json::json!({
            "model": format!("kaya/{ALIAS}"),
            "messages": [{"role": "user", "content": "hi"}],
            "stream": true,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body = resp.text().await.unwrap();
    assert!(body.contains("\"finish_reason\":\"stop\""), "{body}");
    assert!(body.ends_with("data: [DONE]\n\n"), "{body}");
    // 成功流零失败诊断(fire-and-forget 落盘有界等待后断言缺席)。
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert!(
        app_log_events(h._log_root.path(), "gateway_chat_responses_stream_failed").is_empty(),
        "正常完成不得产生失败诊断"
    );
    h.stop().await;
    let events = wait_request_events(dir.path(), 1).await;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].outcome, "completed");
}

/// 入站伪造的 `chatgpt-account-id` 被剥掉 —— 网关只发**自己**注入的
/// 账号身份(防冒充别的 ChatGPT 账号)。
#[tokio::test]
async fn inbound_forged_account_id_is_stripped() {
    let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
    let server = MockServer::start().await;
    mount_chatgpt(&server).await;
    let st = test_state(&server, Protocol::OpenAiResponses, None, Some(ACCOUNT_ID));
    let h = start(st).await;
    let resp = client()
        .post(format!("http://127.0.0.1:{}/v1/responses", h.port))
        .header("authorization", format!("Bearer {TOKEN}"))
        .header("chatgpt-account-id", "acct-forged")
        .json(&serde_json::json!({
            "model": format!("kaya/{ALIAS}"),
            "input": "hi",
            "stream": false,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    h.stop().await;
    let reqs = server.received_requests().await.unwrap();
    assert_eq!(reqs.len(), 1);
    assert_eq!(
        reqs[0].headers.get("chatgpt-account-id").unwrap(),
        ACCOUNT_ID,
        "入站伪造的身份头必须被剥掉,只发网关注入的那个"
    );
}

/// 缺账号身份的路由:按「无可用凭据」处理 —— **core 硬拒绝**(401),
/// 请求**零上游**(绝不用空身份头发上游,也不把订阅 token 白送一次
/// 注定失败的调用)。
#[tokio::test]
async fn route_without_account_id_has_no_credential() {
    let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
    let server = MockServer::start().await;
    mount_chatgpt(&server).await;
    let st = test_state(&server, Protocol::OpenAiResponses, None, None);
    let h = start(st).await;
    let resp = client()
        .post(format!("http://127.0.0.1:{}/v1/responses", h.port))
        .header("authorization", format!("Bearer {TOKEN}"))
        .json(&serde_json::json!({
            "model": format!("kaya/{ALIAS}"),
            "input": "hi",
            "stream": false,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401, "缺账号身份 = 无凭据 → 401");
    let body: Value = resp.json().await.unwrap();
    assert_eq!(
        body["error"]["type"], "kaya_gateway_no_credential",
        "错误体是固定哨兵,零上游内容"
    );
    h.stop().await;
    let reqs = server.received_requests().await.unwrap();
    assert!(
        reqs.is_empty(),
        "缺账号身份时零上游请求(绝不带空/缺身份头发上游): {reqs:?}"
    );
}

/// 2026-10-28(复审):ChatGPT 专属的 401 按**入站协议**成信封 ——
/// Claude Code(Anthropic 入站)读 `{"type":"error","error":{…}}`,回
/// OpenAI 族的 `{"error":{…}}` 会被当成形状不明;Responses / Chat 入站
/// 保持 OpenAI 信封(既有语义)。
///
/// 2026-10-28(第五轮 review M1):Anthropic 信封的 `error.type` 必须落在
/// **Anthropic 的协议枚举**里(`authentication_error`)—— 写成 kaya 哨兵
/// (`kaya_gateway_no_credential`)会让按 `error.type` 分类的客户端落到未知
/// 分支。哨兵挪到 `error.code`;OpenAI 族信封形状**逐字不变**。
#[tokio::test]
async fn no_credential_envelope_follows_inbound_protocol() {
    let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
    let server = MockServer::start().await;
    mount_chatgpt(&server).await;
    // ① Anthropic 入站 → Anthropic 错误信封(协议枚举 + kaya 哨兵在 code)。
    let st = test_state(
        &server,
        Protocol::Anthropic,
        Some(AdapterKind::AnthropicToResponses),
        None,
    );
    let h = start(st).await;
    let resp = client()
        .post(format!("http://127.0.0.1:{}/v1/messages", h.port))
        .header("x-api-key", TOKEN)
        .json(&serde_json::json!({
            "model": format!("kaya/{ALIAS}"),
            "max_tokens": 16,
            "messages": [{"role": "user", "content": "hi"}],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["type"], "error", "Anthropic 信封: {body}");
    assert_eq!(
        body["error"]["type"], "authentication_error",
        "error.type 必须是 Anthropic 协议枚举值: {body}"
    );
    assert_eq!(
        body["error"]["code"], "kaya_gateway_no_credential",
        "kaya 哨兵保留在 code 字段: {body}"
    );
    h.stop().await;
    assert!(
        server.received_requests().await.unwrap().is_empty(),
        "无凭据必须零上游"
    );

    // ② Responses 入站(Codex)→ 仍是 OpenAI 信封:顶层没有 `type`,
    //    `error.type` 保留既有哨兵形状(零新字段)。
    let st = test_state(&server, Protocol::OpenAiResponses, None, None);
    let h = start(st).await;
    let resp = client()
        .post(format!("http://127.0.0.1:{}/v1/responses", h.port))
        .header("authorization", format!("Bearer {TOKEN}"))
        .json(&serde_json::json!({
            "model": format!("kaya/{ALIAS}"),
            "input": "hi",
            "stream": false,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
    let body: Value = resp.json().await.unwrap();
    assert!(body.get("type").is_none(), "OpenAI 信封无顶层 type: {body}");
    assert_eq!(body["error"]["type"], "kaya_gateway_no_credential");
    assert!(
        body["error"].get("code").is_none(),
        "OpenAI 信封不加 code 字段(形状不变): {body}"
    );
    h.stop().await;
    assert!(server.received_requests().await.unwrap().is_empty());
}

/// 空账号身份(空白串)同样按「无凭据」处理 —— 零上游。
#[tokio::test]
async fn route_with_blank_account_id_has_no_credential() {
    let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
    let server = MockServer::start().await;
    mount_chatgpt(&server).await;
    let st = test_state(&server, Protocol::OpenAiResponses, None, Some("   "));
    let h = start(st).await;
    let resp = client()
        .post(format!("http://127.0.0.1:{}/v1/responses", h.port))
        .header("authorization", format!("Bearer {TOKEN}"))
        .json(&serde_json::json!({
            "model": format!("kaya/{ALIAS}"),
            "input": "hi",
            "stream": false,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401, "空白账号身份 = 无凭据 → 401");
    h.stop().await;
    let reqs = server.received_requests().await.unwrap();
    assert!(reqs.is_empty(), "空白账号身份时零上游请求: {reqs:?}");
}

// ─── 2026-10-28 复审回流:适配形态的流式语义 / 子路径 fail-closed ────────

/// mock ChatGPT 上游:按给定 SSE 片段回 `text/event-stream`。
async fn mount_chatgpt_sse(server: &MockServer, sse: &'static str) {
    Mock::given(method("POST"))
        .and(path(CHATGPT_PATH))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_raw(sse, "text/event-stream"),
        )
        .mount(server)
        .await;
}

/// 上游以 `response.failed` 收尾的两个适配形态(复审 Important #4):错误终帧
/// 是**200 上的**入站协议错误帧,但请求事件结局必须是 `upstream_error` ——
/// 否则「失败请求」在隐私/请求统计里被算成成功。
#[tokio::test]
async fn upstream_response_failed_records_upstream_error_outcome() {
    let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
    use crate::gateway::request_log::{self, RequestEventFilter};

    const FAILED_SSE: &str = concat!(
        "event: response.failed\n",
        "data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"code\":\"server_error\"}}}\n\n",
    );

    for (protocol, adapter, path, body) in [
        (
            Protocol::OpenAiChat,
            AdapterKind::ChatToResponses,
            "/v1/chat/completions",
            serde_json::json!({
                "model": format!("kaya/{ALIAS}"),
                "messages": [{"role": "user", "content": "hi"}],
                "stream": true,
            }),
        ),
        (
            Protocol::Anthropic,
            AdapterKind::AnthropicToResponses,
            "/v1/messages",
            serde_json::json!({
                "model": format!("kaya/{ALIAS}"),
                "max_tokens": 64,
                "messages": [{"role": "user", "content": "hi"}],
                "stream": true,
            }),
        ),
    ] {
        let server = MockServer::start().await;
        mount_chatgpt_sse(&server, FAILED_SSE).await;
        let dir = tempfile::tempdir().unwrap();
        let st = test_state_with_privacy(
            &server,
            protocol,
            Some(adapter),
            Some(ACCOUNT_ID),
            Some(dir.path()),
        );
        let h = start(st).await;
        let resp = client()
            .post(format!("http://127.0.0.1:{}{path}", h.port))
            .header("authorization", format!("Bearer {TOKEN}"))
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "错误终帧仍走 200(协议内建)");
        let text = resp.text().await.unwrap();
        assert!(
            text.contains("error"),
            "{adapter:?} 必须把上游失败如实转成入站错误终帧: {text}"
        );
        // 失败后**绝不**补正常收尾:Anthropic 无 message_stop;Chat 不得出现
        // 正常 finish_reason(2026-10-28 复审后 Chat 以**标准顶层 error 帧**
        // 收口,后面跟 `[DONE]` —— 那只是流结束标记,不是成功语义)。
        assert!(
            !text.contains("message_stop") && !text.contains("finish_reason"),
            "{adapter:?} 失败后不得补正常收尾帧: {text}"
        );
        h.stop().await;

        let events = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let evs = request_log::events(dir.path(), &RequestEventFilter::default()).unwrap();
                if !evs.is_empty() {
                    return evs;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("请求事件必须落盘");
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0].outcome, "upstream_error",
            "{adapter:?}:上游 response.failed 不得记成 completed"
        );
    }
}

/// 2026-10-28(review M1):上游最后残片被 **TCP 截断**(事件没有收尾空行、
/// JSON 也不完整)时,`push` 看不到完整事件**不会报错**,poison 是流尾
/// `finish()` 解析残片才失败才出现的 —— 那一路此前**没有**置 server 侧
/// `poisoned`,于是:客户端收到错误终帧,请求事件却记成 `completed`
/// (失败请求算成功)。
#[tokio::test]
async fn truncated_upstream_tail_records_upstream_error_outcome() {
    let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
    use crate::gateway::request_log::{self, RequestEventFilter};

    const TRUNCATED_SSE: &str = concat!(
        // 一个完整事件(先正常吐一段文本)。
        "event: response.output_text.delta\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"he\"}\n\n",
        // 最后残片:没有收尾空行,JSON 也被截断(等价于上游 TCP 断在半帧上)。
        "event: response.output_text.delta\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"llo",
    );

    for (protocol, adapter, path, body) in [
        (
            Protocol::OpenAiChat,
            AdapterKind::ChatToResponses,
            "/v1/chat/completions",
            serde_json::json!({
                "model": format!("kaya/{ALIAS}"),
                "messages": [{"role": "user", "content": "hi"}],
                "stream": true,
            }),
        ),
        (
            Protocol::Anthropic,
            AdapterKind::AnthropicToResponses,
            "/v1/messages",
            serde_json::json!({
                "model": format!("kaya/{ALIAS}"),
                "max_tokens": 64,
                "messages": [{"role": "user", "content": "hi"}],
                "stream": true,
            }),
        ),
    ] {
        let server = MockServer::start().await;
        mount_chatgpt_sse(&server, TRUNCATED_SSE).await;
        let dir = tempfile::tempdir().unwrap();
        let st = test_state_with_privacy(
            &server,
            protocol,
            Some(adapter),
            Some(ACCOUNT_ID),
            Some(dir.path()),
        );
        let h = start(st).await;
        let resp = client()
            .post(format!("http://127.0.0.1:{}{path}", h.port))
            .header("authorization", format!("Bearer {TOKEN}"))
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "错误终帧仍走 200(协议内建)");
        let text = resp.text().await.unwrap();
        assert!(
            text.contains("\"error\"") || text.contains("event: error"),
            "{adapter:?} 残片 poison 必须回入站协议错误终帧: {text}"
        );
        // 半截流绝不被补成正常收尾(`null` 是增量 chunk 的常值,只禁**非空**
        // 收尾原因;Anthropic 无 message_stop)。
        assert!(
            !text.contains("\"finish_reason\":\"") && !text.contains("message_stop"),
            "{adapter:?} 残片 poison 后不得补正常收尾帧: {text}"
        );
        h.stop().await;

        let events = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let evs = request_log::events(dir.path(), &RequestEventFilter::default()).unwrap();
                if !evs.is_empty() {
                    return evs;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("请求事件必须落盘");
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0].outcome, "upstream_error",
            "{adapter:?}:流尾残片 poison 不得记成 completed"
        );
    }
}

/// Anthropic→Responses 适配形态的 `/v1/messages/*` 子路径(复审 Important
/// #6,代表 = `count_tokens`):上游 Responses 没有对应端点,必须 400
/// fail-closed 且**零上游** —— 放行只会回一个形状错位的 200(客户端读
/// `input_tokens`,拿到的是 Anthropic message)。
#[tokio::test]
async fn anthropic_adapter_rejects_count_tokens_without_upstream() {
    let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
    let server = MockServer::start().await;
    mount_chatgpt(&server).await;
    let st = test_state(
        &server,
        Protocol::Anthropic,
        Some(AdapterKind::AnthropicToResponses),
        Some(ACCOUNT_ID),
    );
    let h = start(st).await;
    let resp = client()
        .post(format!(
            "http://127.0.0.1:{}/v1/messages/count_tokens",
            h.port
        ))
        .header("x-api-key", TOKEN)
        .json(&serde_json::json!({
            "model": format!("kaya/{ALIAS}"),
            "messages": [{"role": "user", "content": "hi"}],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        400,
        "count_tokens 在适配形态必须 fail-closed"
    );
    let body: Value = resp.json().await.unwrap();
    // 2026-10-28(复审):Anthropic 入站的错误体用 Anthropic 信封 ——
    // Claude Code 读的是 `{"type":"error","error":{…}}`。
    assert_eq!(body["type"], "error", "必须是 Anthropic 错误信封: {body}");
    assert_eq!(body["error"]["code"], "kaya_gateway_adapter_unsupported");
    assert!(
        body["error"]["hint"]
            .as_str()
            .unwrap_or("")
            .contains("auto-compact"),
        "{body}"
    );
    h.stop().await;
    let reqs = server.received_requests().await.unwrap();
    assert!(
        reqs.is_empty(),
        "子路径拒绝必须零上游(不得白烧订阅配额): {reqs:?}"
    );
}

/// 对照:原生 Anthropic 路由(adapter = None、**非** ChatGPT 上游形态)的
/// `count_tokens` 照旧直通上游(上游原生支持),不受适配形态的 fail-closed
/// 影响。
#[tokio::test]
async fn native_anthropic_route_still_proxies_count_tokens() {
    let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages/count_tokens"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "input_tokens": 12,
        })))
        .mount(&server)
        .await;
    // 普通 Anthropic provider(api_key,XApiKey 路由,**无** ChatGPT 上游
    // 形态):直通目标就是 mock 的 `/v1/messages/count_tokens`,不做 URL 重拼。
    let st = GatewayState::new(Tokenizer::new([9u8; 32], vec![]));
    st.set_app_log(false);
    st.set_audit(false);
    st.set_usage(false);
    st.set_privacy(false);
    let mut snap = RouteSnapshot::default();
    snap.tokens
        .insert(TOKEN.to_string(), "claude-code".to_string());
    snap.routes.insert(
        "claude-code".to_string(),
        EntryRoute {
            base_url: server.uri(),
            model: "claude-x".to_string(),
            api_key: Some("sk-ant-test".to_string()),
            protocol: Some(Protocol::Anthropic),
            auth: RouteAuth::XApiKey,
            route_id: "p_plain:m_claude".to_string(),
            alias: ALIAS.to_string(),
            provider_id: "p_plain".to_string(),
            ..EntryRoute::default()
        },
    );
    snap.scrub_level = ScrubLevel::Balanced;
    st.swap_snapshot(snap);
    let h = start(st).await;
    let resp = client()
        .post(format!(
            "http://127.0.0.1:{}/v1/messages/count_tokens",
            h.port
        ))
        .header("x-api-key", TOKEN)
        .json(&serde_json::json!({
            "model": format!("kaya/{ALIAS}"),
            "messages": [{"role": "user", "content": "hi"}],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "原生路由的 count_tokens 必须直通");
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["input_tokens"], 12);
    h.stop().await;
    let reqs = server.received_requests().await.unwrap();
    assert_eq!(reqs.len(), 1, "原生路由照常转发一次");
    assert_eq!(reqs[0].url.path(), "/v1/messages/count_tokens");
}

/// `stream` 字段**原样透传**(复审 Important #5):适配器不改写它 ——
/// `stream: true` 上游收到 true、`stream: false` 上游收到 false。四家 Agent
/// 真机形态全是流式,非流式只是协议完整性覆盖(真机未验收,见设计文档)。
#[tokio::test]
async fn stream_flag_is_forwarded_verbatim() {
    let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
    let server = MockServer::start().await;
    mount_chatgpt(&server).await;
    for stream in [true, false] {
        let st = test_state(
            &server,
            Protocol::OpenAiChat,
            Some(AdapterKind::ChatToResponses),
            Some(ACCOUNT_ID),
        );
        let h = start(st).await;
        let resp = client()
            .post(format!("http://127.0.0.1:{}/v1/chat/completions", h.port))
            .header("authorization", format!("Bearer {TOKEN}"))
            .json(&serde_json::json!({
                "model": format!("kaya/{ALIAS}"),
                "messages": [{"role": "user", "content": "hi"}],
                "stream": stream,
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "stream={stream} 非流式 mock 亦须收口");
        h.stop().await;
    }
    let reqs = server.received_requests().await.unwrap();
    assert_eq!(reqs.len(), 2);
    for (req, stream) in reqs.iter().zip([true, false]) {
        let body: Value = serde_json::from_slice(&req.body).unwrap();
        assert_eq!(body["stream"], stream, "`stream` 必须原样透传: {body}");
        assert!(
            body.get("stream_options").is_none(),
            "Chat 专属键不得上行: {body}"
        );
    }
}

/// 三家流式入站形态的终局帧按**各自协议**成型(mock 覆盖;真机另验):
/// Chat → 收尾 chunk + `[DONE]`;Anthropic → `message_stop`;原生 Responses
/// 直通 → 上游 `response.completed` 原样。同时锁住"流式请求都带 usage 语义
/// 不丢"的现状(Chat 入站要求了 include_usage 才补用量块)。
#[tokio::test]
async fn streaming_shapes_match_each_inbound_protocol() {
    let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
    const COMPLETED_SSE: &str = concat!(
        "event: response.output_text.delta\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\n",
        "event: response.completed\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":3,\"output_tokens\":1,\"total_tokens\":4}}}\n\n",
    );
    // ① Chat 入站(要求用量块)→ Chat SSE:收尾 chunk + 用量块 + [DONE]。
    {
        let server = MockServer::start().await;
        mount_chatgpt_sse(&server, COMPLETED_SSE).await;
        let st = test_state(
            &server,
            Protocol::OpenAiChat,
            Some(AdapterKind::ChatToResponses),
            Some(ACCOUNT_ID),
        );
        let h = start(st).await;
        let resp = client()
            .post(format!("http://127.0.0.1:{}/v1/chat/completions", h.port))
            .header("authorization", format!("Bearer {TOKEN}"))
            .json(&serde_json::json!({
                "model": format!("kaya/{ALIAS}"),
                "messages": [{"role": "user", "content": "hi"}],
                "stream": true,
                "stream_options": {"include_usage": true},
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let text = resp.text().await.unwrap();
        assert!(
            text.contains("data: [DONE]"),
            "Chat 流以 [DONE] 收尾: {text}"
        );
        assert!(text.contains("\"usage\""), "要求了用量就必须给: {text}");
        h.stop().await;
        let reqs = server.received_requests().await.unwrap();
        let upstream: Value = serde_json::from_slice(&reqs[0].body).unwrap();
        assert_eq!(upstream["stream"], true, "上游收到 stream=true");
    }
    // ② Anthropic 入站 → Anthropic SSE:message_stop 收尾。
    {
        let server = MockServer::start().await;
        mount_chatgpt_sse(&server, COMPLETED_SSE).await;
        let st = test_state(
            &server,
            Protocol::Anthropic,
            Some(AdapterKind::AnthropicToResponses),
            Some(ACCOUNT_ID),
        );
        let h = start(st).await;
        let resp = client()
            .post(format!("http://127.0.0.1:{}/v1/messages", h.port))
            .header("x-api-key", TOKEN)
            .json(&serde_json::json!({
                "model": format!("kaya/{ALIAS}"),
                "max_tokens": 64,
                "messages": [{"role": "user", "content": "hi"}],
                "stream": true,
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let text = resp.text().await.unwrap();
        assert!(
            text.contains("event: message_stop"),
            "Anthropic 流必须以 message_stop 收尾: {text}"
        );
        h.stop().await;
    }
    // ③ 原生 Responses 直通:上游事件原样透传。
    {
        let server = MockServer::start().await;
        mount_chatgpt_sse(&server, COMPLETED_SSE).await;
        let st = test_state(&server, Protocol::OpenAiResponses, None, Some(ACCOUNT_ID));
        let h = start(st).await;
        let resp = client()
            .post(format!("http://127.0.0.1:{}/v1/responses", h.port))
            .header("authorization", format!("Bearer {TOKEN}"))
            .json(&serde_json::json!({
                "model": format!("kaya/{ALIAS}"),
                "input": "hi",
                "stream": true,
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let text = resp.text().await.unwrap();
        assert!(
            text.contains("event: response.completed"),
            "原生 Responses 流直通: {text}"
        );
        h.stop().await;
    }
}

/// 401 强制刷新后 **bearer 与账号身份保持一致**(复审 Important #1)。
///
/// `chatgpt-account-id` 是签发该 access token 的账号身份:重放跳必须带上
/// **刷新结果里的**账号身份,而不是路由快照里的旧值(重新登录可以换账号)。
/// 快照本身也在同一次 CAS 里换账号身份,后续请求直接用新的一对。
#[tokio::test]
async fn refresh_replay_carries_the_refreshed_account_id() {
    let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct RefreshHook {
        calls: AtomicUsize,
    }
    impl crate::gateway::state::RouteAuthHook for RefreshHook {
        fn force_refresh_for_scope<'a>(
            &'a self,
            _route: &'a EntryRoute,
            _rejected_token: &'a str,
            _scope: crate::net::proxy::ProxyScope,
            _authority: crate::net::proxy::SendGate,
        ) -> futures::future::BoxFuture<'a, Result<crate::gateway::state::RefreshedBearer, String>>
        {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async {
                Ok(crate::gateway::state::RefreshedBearer {
                    token: "refreshed-token".to_string(),
                    account_id: Some("acct-new".to_string()),
                })
            })
        }

        fn mark_expired<'a>(
            &'a self,
            _route: &'a EntryRoute,
            _rejected_token: &'a str,
        ) -> futures::future::BoxFuture<'a, ()> {
            Box::pin(async {})
        }
    }

    let server = MockServer::start().await;
    // 只有「新 token + 新账号身份」这一对才放行:新 token 配旧身份 = 401。
    Mock::given(method("POST"))
        .and(path(CHATGPT_PATH))
        .respond_with(|req: &wiremock::Request| {
            let auth = req
                .headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            let account = req
                .headers
                .get("chatgpt-account-id")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            if auth == "Bearer refreshed-token" && account == "acct-new" {
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "resp_test",
                    "status": "completed",
                    "output": [{
                        "type": "message",
                        "role": "assistant",
                        "content": [{"type": "output_text", "text": "ok"}],
                    }],
                }))
            } else {
                ResponseTemplate::new(401)
            }
        })
        .mount(&server)
        .await;

    let st = test_state(
        &server,
        Protocol::OpenAiChat,
        Some(AdapterKind::ChatToResponses),
        Some("acct-old"),
    );
    let hook = std::sync::Arc::new(RefreshHook {
        calls: AtomicUsize::new(0),
    });
    st.set_auth_hook(hook.clone());
    let h = start(st.clone()).await;
    let resp = client()
        .post(format!("http://127.0.0.1:{}/v1/chat/completions", h.port))
        .header("authorization", format!("Bearer {TOKEN}"))
        .json(&serde_json::json!({
            "model": format!("kaya/{ALIAS}"),
            "messages": [{"role": "user", "content": "hi"}],
            "stream": false,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "刷新后重放必须成功");
    assert_eq!(hook.calls.load(Ordering::SeqCst), 1, "只刷新一次");

    let reqs = server.received_requests().await.unwrap();
    assert_eq!(reqs.len(), 2, "首跳 401 + 重放一次");
    assert_eq!(
        reqs[0].headers.get("chatgpt-account-id").unwrap(),
        "acct-old",
        "首跳用快照里的旧身份"
    );
    assert_eq!(
        reqs[1].headers.get("chatgpt-account-id").unwrap(),
        "acct-new",
        "重放跳必须用**刷新结果**的账号身份(与 bearer 同源)"
    );
    assert_eq!(
        reqs[1].headers.get("authorization").unwrap(),
        "Bearer refreshed-token"
    );
    // 快照也一起换:后续请求直接用新的一对,不再刷新。
    let route = st.route_for("claude-code").unwrap();
    assert_eq!(route.api_key.as_deref(), Some("refreshed-token"));
    assert_eq!(route.account_id.as_deref(), Some("acct-new"));
    h.stop().await;
}

// ─── 2026-10-28 收尾:非流式的「上游 2xx 但 status: failed」边界 ────────────

/// 请求事件落盘轮询(语义条件 + 10s 硬顶,不赌墙钟 —— AGENTS「时序敏感
/// 测试三反模式」第 1/3 条)。
/// Kimi Code 占位 token(2026-11-22 Task 1:失败诊断/事件的 agent 身份面)。
const KIMI_TOKEN: &str = "kayagw_kimi-code_test123";

/// 读取 app_log 根目录下所有 JSONL 行里 `payload.event` 精确匹配的行。
fn app_log_events(root: &std::path::Path, event: &str) -> Vec<Value> {
    let mut hits = Vec::new();
    if let Ok(rd) = std::fs::read_dir(root) {
        for entry in rd.flatten() {
            if let Ok(content) = std::fs::read_to_string(entry.path()) {
                for line in content.lines() {
                    let Ok(v) = serde_json::from_str::<Value>(line) else {
                        continue;
                    };
                    if v["payload"]["event"] == event {
                        hits.push(v);
                    }
                }
            }
        }
    }
    hits
}

/// 轮询 app_log(tempdir)里出现带指定 `payload.event` 的行(硬顶 5s,
/// fire-and-forget 落盘不依赖时序巧合)。
async fn wait_app_log_event(root: &std::path::Path, event: &str) -> Vec<Value> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let hits = app_log_events(root, event);
        if !hits.is_empty() {
            return hits;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "app_log 未出现 {event} 事件"
        );
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
}

/// 轮询用量目录里出现 `agent` 匹配的 gateway 用量事件(硬顶 5s)。
async fn wait_usage_event(root: &std::path::Path, agent: &str) -> Value {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        if let Ok(rd) = std::fs::read_dir(root) {
            for entry in rd.flatten() {
                if let Ok(content) = std::fs::read_to_string(entry.path()) {
                    for line in content.lines() {
                        let Ok(v) = serde_json::from_str::<Value>(line) else {
                            continue;
                        };
                        if v["source"] == "gateway" && v["agent"] == agent {
                            return v;
                        }
                    }
                }
            }
        }
        assert!(
            std::time::Instant::now() < deadline,
            "用量事件未落盘(agent={agent})"
        );
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
}

async fn wait_request_events(
    dir: &std::path::Path,
    n: usize,
) -> Vec<crate::gateway::request_log::RequestEvent> {
    use crate::gateway::request_log::{self, RequestEventFilter};
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let evs = request_log::events(dir, &RequestEventFilter::default()).unwrap();
            if evs.len() >= n {
                return evs;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("请求事件必须落盘")
}

/// mock ChatGPT 上游:HTTP 200 + 给定的 JSON 体(用于 `status` 三态)。
async fn mount_chatgpt_json(server: &MockServer, body: serde_json::Value) {
    Mock::given(method("POST"))
        .and(path(CHATGPT_PATH))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .mount(server)
        .await;
}

/// 2026-10-28(收尾 Important):**非流式**回程里,上游 HTTP 200 但 Responses
/// 体 `status:"failed"` 时,两个 Responses 上游适配形态不得把它转成
/// 「正常完成」——Chat 不得给 `choices`,Anthropic 不得给 `content`;要按
/// **入站协议**交失败语义(非 2xx + 协议错误体),且请求事件记
/// `upstream_error`(只看 HTTP 状态会把失败算成功)。
#[tokio::test]
async fn non_stream_status_failed_maps_to_protocol_error() {
    let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
    let failed_body = || {
        serde_json::json!({
            "id": "resp_failed",
            "status": "failed",
            "output": [],
            "error": {"code": "server_error", "message": "upstream blew up"},
        })
    };

    // ① Chat 入站 → Chat 错误体(`{"error": …}`,无 choices)。
    {
        let server = MockServer::start().await;
        mount_chatgpt_json(&server, failed_body()).await;
        let dir = tempfile::tempdir().unwrap();
        let st = test_state_with_privacy(
            &server,
            Protocol::OpenAiChat,
            Some(AdapterKind::ChatToResponses),
            Some(ACCOUNT_ID),
            Some(dir.path()),
        );
        let h = start(st).await;
        let resp = client()
            .post(format!("http://127.0.0.1:{}/v1/chat/completions", h.port))
            .header("authorization", format!("Bearer {TOKEN}"))
            .json(&serde_json::json!({
                "model": format!("kaya/{ALIAS}"),
                "messages": [{"role": "user", "content": "hi"}],
                "stream": false,
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            502,
            "上游 status=failed 必须是失败状态码,不得 200"
        );
        let body: Value = resp.json().await.unwrap();
        assert!(
            body.get("choices").is_none(),
            "失败不得给正常 completion: {body}"
        );
        assert_eq!(
            body["error"]["message"], "upstream blew up",
            "错误体沿用上游 error 对象: {body}"
        );
        h.stop().await;
        let events = wait_request_events(dir.path(), 1).await;
        assert_eq!(
            events[0].outcome, "upstream_error",
            "Chat 非流式 status=failed 不得记 completed"
        );
    }

    // ② Anthropic 入站 → Anthropic 错误体(`{"type":"error","error":{…}}`)。
    {
        let server = MockServer::start().await;
        mount_chatgpt_json(&server, failed_body()).await;
        let dir = tempfile::tempdir().unwrap();
        let st = test_state_with_privacy(
            &server,
            Protocol::Anthropic,
            Some(AdapterKind::AnthropicToResponses),
            Some(ACCOUNT_ID),
            Some(dir.path()),
        );
        let h = start(st).await;
        let resp = client()
            .post(format!("http://127.0.0.1:{}/v1/messages", h.port))
            .header("x-api-key", TOKEN)
            .json(&serde_json::json!({
                "model": format!("kaya/{ALIAS}"),
                "max_tokens": 64,
                "messages": [{"role": "user", "content": "hi"}],
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 502, "Anthropic 入站同样必须失败状态码");
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["type"], "error", "Anthropic 错误体形状: {body}");
        assert!(
            body.get("content").is_none(),
            "失败不得给正常 message: {body}"
        );
        assert_eq!(body["error"]["message"], "upstream blew up");
        assert_eq!(
            body["error"]["type"], "api_error",
            "Anthropic 错误对象必须有 type(上游只给 code/message 时补缺): {body}"
        );
        h.stop().await;
        let events = wait_request_events(dir.path(), 1).await;
        assert_eq!(
            events[0].outcome, "upstream_error",
            "Anthropic 非流式 status=failed 不得记 completed"
        );
    }
}

/// 对照:`status:"completed"` 的非流式回程**不回归** —— 仍 200 + 正常形状 +
/// 请求事件 completed(Chat 与 Anthropic 两种入站)。
#[tokio::test]
async fn non_stream_status_completed_still_succeeds() {
    let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
    for (protocol, adapter, path, body, assert_ok) in [
        (
            Protocol::OpenAiChat,
            AdapterKind::ChatToResponses,
            "/v1/chat/completions",
            serde_json::json!({
                "model": format!("kaya/{ALIAS}"),
                "messages": [{"role": "user", "content": "hi"}],
                "stream": false,
            }),
            (|v: &Value| {
                assert_eq!(v["object"], "chat.completion", "{v}");
                assert_eq!(v["choices"][0]["message"]["content"], "ok", "{v}");
            }) as fn(&Value),
        ),
        (
            Protocol::Anthropic,
            AdapterKind::AnthropicToResponses,
            "/v1/messages",
            serde_json::json!({
                "model": format!("kaya/{ALIAS}"),
                "max_tokens": 64,
                "messages": [{"role": "user", "content": "hi"}],
            }),
            (|v: &Value| {
                assert_eq!(v["type"], "message", "{v}");
                assert_eq!(v["content"][0]["text"], "ok", "{v}");
            }) as fn(&Value),
        ),
    ] {
        let server = MockServer::start().await;
        // 这个 fixture 的 `status` 就是 "completed"。
        mount_chatgpt(&server).await;
        let dir = tempfile::tempdir().unwrap();
        let st = test_state_with_privacy(
            &server,
            protocol,
            Some(adapter),
            Some(ACCOUNT_ID),
            Some(dir.path()),
        );
        let h = start(st).await;
        let resp = client()
            .post(format!("http://127.0.0.1:{}{path}", h.port))
            .header("authorization", format!("Bearer {TOKEN}"))
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "{adapter:?}:completed 不得变失败");
        let parsed: Value = resp.json().await.unwrap();
        assert_ok(&parsed);
        h.stop().await;
        let events = wait_request_events(dir.path(), 1).await;
        assert_eq!(
            events[0].outcome, "completed",
            "{adapter:?}:正常完成必须记 completed"
        );
    }
}

/// 2026-10-28(收尾):**原生 Responses 直通**(Codex)的统计边界 —— 上游
/// HTTP 200 但 body `status:"failed" | "cancelled"` 时,body 必须**原样
/// 透传**(网关不改客户端协议形状:Codex 自己读 `status` 判失败),但请求
/// 事件结局必须是 `upstream_error` —— 失败不得被算成 `completed`。
#[tokio::test]
async fn native_responses_failed_status_is_passed_through_but_not_counted_as_completed() {
    let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
    for status in ["failed", "cancelled"] {
        let server = MockServer::start().await;
        mount_chatgpt_json(
            &server,
            serde_json::json!({
                "id": "resp_native",
                "status": status,
                "output": [],
                "error": {"code": "server_error", "message": "boom"},
            }),
        )
        .await;
        let dir = tempfile::tempdir().unwrap();
        let st = test_state_with_privacy(
            &server,
            Protocol::OpenAiResponses,
            None,
            Some(ACCOUNT_ID),
            Some(dir.path()),
        );
        let h = start(st).await;
        let resp = client()
            .post(format!("http://127.0.0.1:{}/v1/responses", h.port))
            .header("authorization", format!("Bearer {TOKEN}"))
            .json(&serde_json::json!({
                "model": format!("kaya/{ALIAS}"),
                "input": "hi",
                "stream": false,
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            200,
            "原生直通不得改状态码(status={status};由 Codex 自己读 status)"
        );
        let raw = resp.text().await.unwrap();
        let body: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(
            body["status"], status,
            "body 必须原样透传(不改协议形状): {raw}"
        );
        assert_eq!(body["id"], "resp_native", "不得改写 response 身份: {raw}");
        assert_eq!(body["error"]["message"], "boom", "不得改写错误体: {raw}");
        h.stop().await;
        let events = wait_request_events(dir.path(), 1).await;
        assert_eq!(
            events[0].outcome, "upstream_error",
            "status={status} 的原生直通不得记 completed"
        );
    }
}

#[tokio::test]
async fn native_responses_http_200_error_is_passed_through_but_counted_as_upstream_error() {
    let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
    let server = MockServer::start().await;
    mount_chatgpt_json(
        &server,
        serde_json::json!({
            "error": {"code": "unsupported_parameter", "message": "real upstream rejection"},
        }),
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let st = test_state_with_privacy(
        &server,
        Protocol::OpenAiResponses,
        None,
        Some(ACCOUNT_ID),
        Some(dir.path()),
    );
    let h = start(st).await;
    let resp = client()
        .post(format!("http://127.0.0.1:{}/v1/responses", h.port))
        .header("authorization", format!("Bearer {TOKEN}"))
        .json(&serde_json::json!({
            "model": format!("kaya/{ALIAS}"),
            "input": "hi",
            "stream": false,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "原生直通不得改状态码");
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["error"]["code"], "unsupported_parameter");
    assert_eq!(body["error"]["message"], "real upstream rejection");
    h.stop().await;
    let events = wait_request_events(dir.path(), 1).await;
    assert_eq!(events[0].outcome, "upstream_error");
}

/// 对照:`status:"completed"` 的原生 Responses 直通仍是 `completed`(不回归),
/// body 同样原样透传。
#[tokio::test]
async fn native_responses_completed_status_is_counted_as_completed() {
    let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
    let server = MockServer::start().await;
    mount_chatgpt_json(
        &server,
        serde_json::json!({
            "id": "resp_native",
            "status": "completed",
            "output": [{
                "type": "message",
                "role": "assistant",
                "content": [{"type": "output_text", "text": "ok"}],
            }],
            "usage": {"input_tokens": 3, "output_tokens": 1, "total_tokens": 4},
        }),
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let st = test_state_with_privacy(
        &server,
        Protocol::OpenAiResponses,
        None,
        Some(ACCOUNT_ID),
        Some(dir.path()),
    );
    let h = start(st).await;
    let resp = client()
        .post(format!("http://127.0.0.1:{}/v1/responses", h.port))
        .header("authorization", format!("Bearer {TOKEN}"))
        .json(&serde_json::json!({
            "model": format!("kaya/{ALIAS}"),
            "input": "hi",
            "stream": false,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["status"], "completed");
    assert_eq!(body["output"][0]["content"][0]["text"], "ok");
    h.stop().await;
    let events = wait_request_events(dir.path(), 1).await;
    assert_eq!(events[0].outcome, "completed", "正常完成必须仍记 completed");
}

// ─── 2026-10-28 收尾:流式「上游失败」的统计口径(直通 + ResponsesToChat)──

/// mock 上游:在指定路径回给定 SSE(不绑 ChatGPT 路径 —— 直通 /
/// Responses→Chat 形态的上游是普通 provider)。
async fn mount_sse_at(server: &MockServer, route: &'static str, sse: &'static str) {
    Mock::given(method("POST"))
        .and(path(route))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_raw(sse, "text/event-stream"),
        )
        .mount(server)
        .await;
}

/// 普通 provider(无 ChatGPT 上游形态;base 指向 mock):用于「原生直通」与
/// 「Responses→Chat 适配」两类通用路径的请求事件断言。
fn generic_state_with_privacy(
    mock: &MockServer,
    protocol: Protocol,
    adapter: Option<AdapterKind>,
    privacy_dir: &std::path::Path,
) -> GatewayState {
    let st = GatewayState::new(Tokenizer::new([9u8; 32], vec![]));
    st.set_app_log(false);
    st.set_audit(false);
    st.set_usage(false);
    st.set_privacy(true);
    st.set_privacy_dir(privacy_dir.to_path_buf());
    let mut snap = RouteSnapshot::default();
    snap.tokens
        .insert(TOKEN.to_string(), "claude-code".to_string());
    snap.routes.insert(
        "claude-code".to_string(),
        EntryRoute {
            base_url: mock.uri(),
            model: "m-real".to_string(),
            api_key: Some("sk-test".to_string()),
            protocol: Some(protocol),
            adapter,
            route_id: "p_plain:m_real".to_string(),
            alias: ALIAS.to_string(),
            provider_id: "p_plain".to_string(),
            auth: RouteAuth::Bearer,
            oauth_bearer: false,
            ..EntryRoute::default()
        },
    );
    snap.scrub_level = ScrubLevel::Balanced;
    st.swap_snapshot(snap);
    st
}

/// 2026-10-28(收尾):**原生 Responses 直通**的 200 SSE 里出现
/// `response.failed` 时,字节**原样透传**(Codex 自己读事件判失败),但请求
/// 事件结局必须是 `upstream_error` —— 复用既有的行级 SSE 解析路径
/// (`StreamUsageParser` 的同一份逐 chunk 输入),不额外缓冲整条流。
#[tokio::test]
async fn native_responses_stream_failed_is_passed_through_but_not_counted_as_completed() {
    let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
    const SSE: &str = concat!(
        "event: response.output_text.delta\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\n\n",
        "event: response.failed\n",
        "data: {\"type\":\"response.failed\",\"response\":{\"id\":\"resp_1\",\"status\":\"failed\",\"error\":{\"code\":\"server_error\"}}}\n\n",
    );
    let server = MockServer::start().await;
    mount_sse_at(&server, "/v1/responses", SSE).await;
    let dir = tempfile::tempdir().unwrap();
    let st = generic_state_with_privacy(&server, Protocol::OpenAiResponses, None, dir.path());
    let h = start(st).await;
    let resp = client()
        .post(format!("http://127.0.0.1:{}/v1/responses", h.port))
        .header("authorization", format!("Bearer {TOKEN}"))
        .json(&serde_json::json!({
            "model": format!("kaya/{ALIAS}"),
            "input": "hi",
            "stream": true,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "直通不得改状态码");
    let text = resp.text().await.unwrap();
    assert!(text.contains("partial"), "字节必须原样透传: {text}");
    assert!(
        text.contains("event: response.failed"),
        "失败事件必须原样透传给 Codex: {text}"
    );
    h.stop().await;
    let events = wait_request_events(dir.path(), 1).await;
    assert_eq!(
        events[0].outcome, "upstream_error",
        "原生直通的流内 response.failed 不得记 completed"
    );
}

/// 对照:原生 Responses `response.completed` 正常流仍记 `completed`(不误判)。
#[tokio::test]
async fn native_responses_stream_completed_is_counted_as_completed() {
    let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
    const SSE: &str = concat!(
        "event: response.output_text.delta\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\n",
        "event: response.completed\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":3,\"output_tokens\":1,\"total_tokens\":4}}}\n\n",
    );
    let server = MockServer::start().await;
    mount_sse_at(&server, "/v1/responses", SSE).await;
    let dir = tempfile::tempdir().unwrap();
    let st = generic_state_with_privacy(&server, Protocol::OpenAiResponses, None, dir.path());
    let h = start(st).await;
    let resp = client()
        .post(format!("http://127.0.0.1:{}/v1/responses", h.port))
        .header("authorization", format!("Bearer {TOKEN}"))
        .json(&serde_json::json!({
            "model": format!("kaya/{ALIAS}"),
            "input": "hi",
            "stream": true,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let text = resp.text().await.unwrap();
    assert!(text.contains("event: response.completed"), "{text}");
    h.stop().await;
    let events = wait_request_events(dir.path(), 1).await;
    assert_eq!(events[0].outcome, "completed", "正常流必须记 completed");
}

/// 同类收口:原生** Anthropic / Chat** 直通的流内错误事件(Anthropic
/// `event: error` / Chat `{"error":…}` chunk)同样是「200 上的失败」——
/// 字节透传,但结局记 `upstream_error`。
#[tokio::test]
async fn native_stream_error_events_are_counted_as_upstream_error() {
    let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
    // ① 原生 Anthropic:event: error。
    {
        const SSE: &str = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":3,\"output_tokens\":1}}}\n\n",
            "event: error\n",
            "data: {\"type\":\"error\",\"error\":{\"type\":\"api_error\",\"message\":\"boom\"}}\n\n",
        );
        let server = MockServer::start().await;
        mount_sse_at(&server, "/v1/messages", SSE).await;
        let dir = tempfile::tempdir().unwrap();
        let st = generic_state_with_privacy(&server, Protocol::Anthropic, None, dir.path());
        let h = start(st).await;
        let resp = client()
            .post(format!("http://127.0.0.1:{}/v1/messages", h.port))
            .header("x-api-key", TOKEN)
            .json(&serde_json::json!({
                "model": format!("kaya/{ALIAS}"),
                "max_tokens": 64,
                "messages": [{"role": "user", "content": "hi"}],
                "stream": true,
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let text = resp.text().await.unwrap();
        assert!(text.contains("event: error"), "字节必须原样透传: {text}");
        h.stop().await;
        let events = wait_request_events(dir.path(), 1).await;
        assert_eq!(
            events[0].outcome, "upstream_error",
            "Anthropic 流内 error 不得记 completed"
        );
    }
    // ② 原生 Chat:流内 error chunk(顶层 error 对象)。
    {
        const SSE: &str = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"par\"}}]}\n\n",
            "data: {\"error\":{\"type\":\"server_error\",\"message\":\"boom\"}}\n\n",
        );
        let server = MockServer::start().await;
        mount_sse_at(&server, "/v1/chat/completions", SSE).await;
        let dir = tempfile::tempdir().unwrap();
        let st = generic_state_with_privacy(&server, Protocol::OpenAiChat, None, dir.path());
        let h = start(st).await;
        let resp = client()
            .post(format!("http://127.0.0.1:{}/v1/chat/completions", h.port))
            .header("authorization", format!("Bearer {TOKEN}"))
            .json(&serde_json::json!({
                "model": format!("kaya/{ALIAS}"),
                "messages": [{"role": "user", "content": "hi"}],
                "stream": true,
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let text = resp.text().await.unwrap();
        assert!(text.contains("\"error\""), "字节必须原样透传: {text}");
        h.stop().await;
        let events = wait_request_events(dir.path(), 1).await;
        assert_eq!(
            events[0].outcome, "upstream_error",
            "Chat 流内 error chunk 不得记 completed"
        );
    }
}

/// 2026-10-28(收尾):**Responses→Chat 适配**(上游 Chat)的流内 `error`
/// chunk 已被转成 `response.failed` 给客户端,结局必须同样是
/// `upstream_error`(`ChatSseToResponses::upstream_failed`)。
#[tokio::test]
async fn responses_to_chat_stream_error_is_counted_as_upstream_error() {
    let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
    const SSE: &str = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"par\"}}]}\n\n",
        "data: {\"error\":{\"type\":\"server_error\",\"message\":\"boom\"}}\n\n",
    );
    let server = MockServer::start().await;
    mount_sse_at(&server, "/v1/chat/completions", SSE).await;
    let dir = tempfile::tempdir().unwrap();
    let st = generic_state_with_privacy(
        &server,
        Protocol::OpenAiResponses,
        Some(AdapterKind::ResponsesToChat),
        dir.path(),
    );
    let h = start(st).await;
    let resp = client()
        .post(format!("http://127.0.0.1:{}/v1/responses", h.port))
        .header("authorization", format!("Bearer {TOKEN}"))
        .json(&serde_json::json!({
            "model": format!("kaya/{ALIAS}"),
            "input": "hi",
            "stream": true,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let text = resp.text().await.unwrap();
    assert!(
        text.contains("event: response.failed"),
        "错误必须转成 response.failed: {text}"
    );
    assert!(
        !text.contains("response.completed"),
        "失败后绝不补 completed: {text}"
    );
    h.stop().await;
    let events = wait_request_events(dir.path(), 1).await;
    assert_eq!(
        events[0].outcome, "upstream_error",
        "Responses→Chat 流内错误不得记 completed"
    );
}

/// 对照:Responses→Chat 的正常流(`[DONE]` 收尾)仍记 `completed`。
#[tokio::test]
async fn responses_to_chat_stream_completed_is_counted_as_completed() {
    let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
    const SSE: &str = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n",
    );
    let server = MockServer::start().await;
    mount_sse_at(&server, "/v1/chat/completions", SSE).await;
    let dir = tempfile::tempdir().unwrap();
    let st = generic_state_with_privacy(
        &server,
        Protocol::OpenAiResponses,
        Some(AdapterKind::ResponsesToChat),
        dir.path(),
    );
    let h = start(st).await;
    let resp = client()
        .post(format!("http://127.0.0.1:{}/v1/responses", h.port))
        .header("authorization", format!("Bearer {TOKEN}"))
        .json(&serde_json::json!({
            "model": format!("kaya/{ALIAS}"),
            "input": "hi",
            "stream": true,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let text = resp.text().await.unwrap();
    assert!(text.contains("event: response.completed"), "{text}");
    h.stop().await;
    let events = wait_request_events(dir.path(), 1).await;
    assert_eq!(events[0].outcome, "completed", "正常流必须记 completed");
}

// ─── 2026-10-28(第五轮 review M2):ChatGPT 原生 Responses 只放行精确端点 ──

/// ChatGPT 上游的路径是**固定契约**(出站 URL = origin + `/backend-api/codex/responses`)
/// —— 任何子路径 / query 都会被重拼丢掉。此前原生 Responses 分支不问路径,
/// 于是 `POST /v1/responses/compact`、`/v1/responses/{id}`、`GET /v1/responses`
/// 都会被「成功」转发到同一个固定端点(客户端拿到的是一次语义被偷换的 200)。
/// 现在只放行**精确 `POST /v1/responses`**,其余 400 + **零上游**。
#[tokio::test]
async fn chatgpt_native_responses_rejects_subpaths_without_upstream() {
    let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
    let server = MockServer::start().await;
    mount_chatgpt(&server).await;
    let st = test_state(&server, Protocol::OpenAiResponses, None, Some(ACCOUNT_ID));
    let h = start(st).await;

    for (method, path) in [
        ("POST", "/v1/responses/compact"),
        ("POST", "/v1/responses/resp_abc"),
        ("GET", "/v1/responses"),
        ("GET", "/v1/responses/resp_abc"),
    ] {
        let req = match method {
            "POST" => client().post(format!("http://127.0.0.1:{}{path}", h.port)),
            _ => client().get(format!("http://127.0.0.1:{}{path}", h.port)),
        };
        let resp = req
            .header("authorization", format!("Bearer {TOKEN}"))
            .json(&serde_json::json!({
                "model": format!("kaya/{ALIAS}"),
                "input": "hi",
                "stream": false,
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            400,
            "{method} {path} 在 ChatGPT 契约下必须 fail-closed"
        );
        let body: Value = resp.json().await.unwrap();
        assert_eq!(
            body["error"]["code"], "kaya_gateway_adapter_unsupported",
            "Responses 入站 → OpenAI 信封(无顶层 type): {body}"
        );
        assert!(body.get("type").is_none(), "{body}");
    }
    assert!(
        server.received_requests().await.unwrap().is_empty(),
        "子路径拒绝必须零上游(不得白烧订阅配额)"
    );

    // 对照:精确 `POST /v1/responses` 照常打固定上游端点。
    let resp = client()
        .post(format!("http://127.0.0.1:{}/v1/responses", h.port))
        .header("authorization", format!("Bearer {TOKEN}"))
        .json(&serde_json::json!({
            "model": format!("kaya/{ALIAS}"),
            "input": "hi",
            "stream": false,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    h.stop().await;
    let reqs = server.received_requests().await.unwrap();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].url.path(), CHATGPT_PATH);
}

/// 对照:非 ChatGPT 的原生 Responses 路由,子路径照旧**直通**(路径原样
/// 上行,不重拼、不 400)—— 本次 fail-closed 只针对 ChatGPT 固定契约。
#[tokio::test]
async fn non_chatgpt_native_responses_subpath_still_proxies() {
    let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/responses/resp_abc"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "resp_abc",
            "status": "completed",
            "output": [],
            "usage": {"input_tokens": 1, "output_tokens": 1, "total_tokens": 2},
        })))
        .mount(&server)
        .await;
    let st = GatewayState::new(Tokenizer::new([9u8; 32], vec![]));
    st.set_app_log(false);
    st.set_audit(false);
    st.set_usage(false);
    st.set_privacy(false);
    let mut snap = RouteSnapshot::default();
    snap.tokens.insert(TOKEN.to_string(), "codex".to_string());
    snap.routes.insert(
        "codex".to_string(),
        EntryRoute {
            base_url: server.uri(),
            model: "gpt-x".to_string(),
            api_key: Some("sk-openai-test".to_string()),
            protocol: Some(Protocol::OpenAiResponses),
            auth: RouteAuth::Bearer,
            route_id: "p_plain:gpt-x".to_string(),
            alias: ALIAS.to_string(),
            provider_id: "p_plain".to_string(),
            ..EntryRoute::default()
        },
    );
    snap.scrub_level = ScrubLevel::Balanced;
    st.swap_snapshot(snap);
    let h = start(st).await;
    let resp = client()
        .post(format!("http://127.0.0.1:{}/v1/responses/resp_abc", h.port))
        .header("authorization", format!("Bearer {TOKEN}"))
        .json(&serde_json::json!({
            "model": format!("kaya/{ALIAS}"),
            "input": "hi",
            "stream": false,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "非 ChatGPT 的 Responses 子路径必须直通");
    h.stop().await;
    let reqs = server.received_requests().await.unwrap();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].url.path(), "/v1/responses/resp_abc");
}

// ─── 2026-10-28(第七轮 review M2):ChatGPT 路由未自答路径一律 fail-closed ──

/// ChatGPT 路由的上游 URL 由 origin + 固定路径重拼 —— 除本地自答
/// (`GET|HEAD /v1/models[/{id}]`)与三种**内容协议精确端点**外的任何形态
/// (Metadata 非 GET、Unknown 的 `/v1/embeddings`、其它子路径)放行都会把
/// path / query 静默丢掉(白烧订阅配额、语义被偷换)。`strict_unknown=false`
/// 也不能绕过:那是「未知路径透传」的开关,不是 ChatGPT 契约的豁免。
#[tokio::test]
async fn chatgpt_route_fails_closed_on_metadata_and_unknown_paths() {
    let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
    let server = MockServer::start().await;
    mount_chatgpt(&server).await;
    // test_state 默认 strict_unknown = false —— 正是「未知路径默认透传」的形态。
    let st = test_state(&server, Protocol::OpenAiResponses, None, Some(ACCOUNT_ID));
    let h = start(st).await;

    // 本地自答面不受影响:GET /v1/models 仍 200(list),不打上游。
    let resp = client()
        .get(format!("http://127.0.0.1:{}/v1/models", h.port))
        .header("authorization", format!("Bearer {TOKEN}"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "models 自答必须仍由本地处理");

    for (method, path) in [
        ("POST", "/v1/models"),
        ("POST", "/v1/embeddings"),
        ("GET", "/v1/embeddings"),
        ("POST", "/v1/files"),
        ("DELETE", "/v1/files/file-1"),
    ] {
        let req = match method {
            "POST" => client().post(format!("http://127.0.0.1:{}{path}", h.port)),
            "GET" => client().get(format!("http://127.0.0.1:{}{path}", h.port)),
            _ => client().delete(format!("http://127.0.0.1:{}{path}", h.port)),
        };
        let resp = req
            .header("authorization", format!("Bearer {TOKEN}"))
            .json(&serde_json::json!({
                "model": format!("kaya/{ALIAS}"),
                "input": "hi",
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            400,
            "{method} {path} 在 ChatGPT 契约下必须 fail-closed"
        );
        let body: Value = resp.json().await.unwrap();
        assert_eq!(
            body["error"]["code"], "kaya_gateway_adapter_unsupported",
            "Responses 入站 → OpenAI 信封: {body}"
        );
        assert!(body.get("type").is_none(), "{body}");
        // 2026-10-28(第十轮 review M1):同一闸也拒 Chat / Anthropic 入站的
        // 子路径与 Metadata / Unknown —— 文案必须**协议中性**并列出三种精确
        // 内容端点(不能只说 `/v1/responses`)。
        let message = body["error"]["message"].as_str().unwrap_or_default();
        for endpoint in ["/v1/responses", "/v1/chat/completions", "/v1/messages"] {
            assert!(
                message.contains(endpoint),
                "错误文案必须列出 {endpoint}: {message}"
            );
        }
        let hint = body["error"]["hint"].as_str().unwrap_or_default();
        assert!(!hint.is_empty(), "必须给处置提示: {body}");
    }
    assert!(
        server.received_requests().await.unwrap().is_empty(),
        "未自答路径必须零上游(不得白烧订阅配额)"
    );
    h.stop().await;
}

/// ChatGPT 路径闸拒掉的 Unknown 请求从未透传,不得提前留下
/// `unknown_paths` 计数或 `gateway-scrub` 的 unknown-path 透传审计。
#[tokio::test]
async fn chatgpt_rejected_unknown_path_is_not_recorded_as_passthrough() {
    let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
    let server = MockServer::start().await;
    let temp = tempfile::tempdir().unwrap();
    let st = test_state(&server, Protocol::OpenAiResponses, None, Some(ACCOUNT_ID));
    st.set_audit_dir(temp.path().to_path_buf());
    st.set_audit(true);
    let h = start(st.clone()).await;
    let resp = client()
        .post(format!("http://127.0.0.1:{}/v1/embeddings", h.port))
        .header("authorization", format!("Bearer {TOKEN}"))
        .json(&serde_json::json!({"model": format!("kaya/{ALIAS}"), "input": "hi"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);
    h.stop().await;
    // 审计是 fire-and-forget;给旧实现一个落盘窗口,避免把异步时序误判成修复。
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let mut audit_lines = Vec::new();
    if let Ok(entries) = std::fs::read_dir(temp.path().join("gateway")) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with("events-") && name.ends_with(".jsonl") {
                if let Ok(content) = std::fs::read_to_string(entry.path()) {
                    audit_lines.extend(content.lines().map(str::to_string));
                }
            }
        }
    }
    assert_eq!(st.counters().2, 0, "被拒绝的请求不得计为透传");
    assert!(
        audit_lines.is_empty(),
        "被拒绝的请求不得落透传审计: {audit_lines:?}"
    );
    assert!(server.received_requests().await.unwrap().is_empty());
}

/// 对照:非 ChatGPT 路由的 Unknown 路径维持既有透传(`strict_unknown=false`),
/// 本次 fail-closed 只针对 ChatGPT 固定契约。
#[tokio::test]
async fn non_chatgpt_unknown_path_still_passes_through() {
    let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/embeddings"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "object": "list",
            "data": [],
        })))
        .mount(&server)
        .await;
    let st = GatewayState::new(Tokenizer::new([9u8; 32], vec![]));
    st.set_app_log(false);
    st.set_audit(false);
    st.set_usage(false);
    st.set_privacy(false);
    let mut snap = RouteSnapshot::default();
    snap.tokens.insert(TOKEN.to_string(), "codex".to_string());
    snap.routes.insert(
        "codex".to_string(),
        EntryRoute {
            base_url: server.uri(),
            model: "gpt-x".to_string(),
            api_key: Some("sk-openai-test".to_string()),
            protocol: Some(Protocol::OpenAiResponses),
            auth: RouteAuth::Bearer,
            route_id: "p_plain:gpt-x".to_string(),
            alias: ALIAS.to_string(),
            provider_id: "p_plain".to_string(),
            ..EntryRoute::default()
        },
    );
    snap.scrub_level = ScrubLevel::Balanced;
    st.swap_snapshot(snap);
    let h = start(st).await;
    let resp = client()
        .post(format!("http://127.0.0.1:{}/v1/embeddings", h.port))
        .header("authorization", format!("Bearer {TOKEN}"))
        .json(&serde_json::json!({"model": "text-embedding-3", "input": "hi"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "非 ChatGPT 的 Unknown 路径照旧透传");
    h.stop().await;
    let reqs = server.received_requests().await.unwrap();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].url.path(), "/v1/embeddings");
}

// ─── 2026-10-28(第八轮 review M1):HEAD /v1/models 与 GET 同权(本地自答) ──

/// 文档声明 `GET|HEAD /v1/models`(list)本地自答,实现此前只认 GET ——
/// HEAD 落到 Metadata 直通分支后又被 ChatGPT 路径闸 400(客户端的元数据
/// 探测拿到假失败)。HTTP HEAD 的响应体由框架按语义略去,这里只需让请求
/// 走同一条自答分支:200 + **零上游**。
#[tokio::test]
async fn chatgpt_head_models_list_is_answered_locally() {
    let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
    let server = MockServer::start().await;
    mount_chatgpt(&server).await;
    let st = test_state(&server, Protocol::OpenAiResponses, None, Some(ACCOUNT_ID));
    let h = start(st).await;
    let resp = client()
        .head(format!("http://127.0.0.1:{}/v1/models", h.port))
        .header("authorization", format!("Bearer {TOKEN}"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "HEAD /v1/models 必须本地自答");
    assert_eq!(
        resp.headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("application/json"),
        "自答响应头与 GET 同源"
    );
    assert!(
        server.received_requests().await.unwrap().is_empty(),
        "本地自答必须零上游"
    );
    // 对照:GET 仍自答(行为不变)。
    let resp = client()
        .get(format!("http://127.0.0.1:{}/v1/models", h.port))
        .header("authorization", format!("Bearer {TOKEN}"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    h.stop().await;
    assert!(server.received_requests().await.unwrap().is_empty());
}

// ─── 2026-10-28(第十轮 review M2):EOF 无终局事件 = 截断(失败) ──────────

/// 上游在**干净的事件边界**收尾(每个事件都有完整 `\n\n`)却**从未**发
/// `response.completed` / `incomplete` / `failed` —— 这是截断,不是成功。
/// 两个 Responses 上游适配形态都必须:① 回入站协议错误终帧(不补正常收尾);
/// ② 请求事件结局记 `upstream_error`。
#[tokio::test]
async fn chatgpt_stream_eof_without_terminal_event_records_upstream_error() {
    let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
    use crate::gateway::request_log::{self, RequestEventFilter};

    const NO_TERMINAL_SSE: &str = concat!(
        // 事件边界干净(以 `\n\n` 结束),然后上游 EOF。
        "event: response.output_text.delta\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"he\"}\n\n",
    );

    for (protocol, adapter, path, body) in [
        (
            Protocol::OpenAiChat,
            AdapterKind::ChatToResponses,
            "/v1/chat/completions",
            serde_json::json!({
                "model": format!("kaya/{ALIAS}"),
                "messages": [{"role": "user", "content": "hi"}],
                "stream": true,
            }),
        ),
        (
            Protocol::Anthropic,
            AdapterKind::AnthropicToResponses,
            "/v1/messages",
            serde_json::json!({
                "model": format!("kaya/{ALIAS}"),
                "max_tokens": 64,
                "messages": [{"role": "user", "content": "hi"}],
                "stream": true,
            }),
        ),
    ] {
        let server = MockServer::start().await;
        mount_chatgpt_sse(&server, NO_TERMINAL_SSE).await;
        let dir = tempfile::tempdir().unwrap();
        let st = test_state_with_privacy(
            &server,
            protocol,
            Some(adapter),
            Some(ACCOUNT_ID),
            Some(dir.path()),
        );
        let h = start(st).await;
        let resp = client()
            .post(format!("http://127.0.0.1:{}{path}", h.port))
            .header("authorization", format!("Bearer {TOKEN}"))
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "错误终帧仍走 200(协议内建)");
        let text = resp.text().await.unwrap();
        assert!(
            text.contains("\"error\"") || text.contains("event: error"),
            "{adapter:?} 未见终局事件必须回错误终帧: {text}"
        );
        assert!(
            !text.contains("message_stop") && !text.contains("\"finish_reason\":\""),
            "{adapter:?} 截断不得补正常收尾帧: {text}"
        );
        h.stop().await;

        let events = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let evs = request_log::events(dir.path(), &RequestEventFilter::default()).unwrap();
                if !evs.is_empty() {
                    return evs;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("请求事件必须落盘");
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0].outcome, "upstream_error",
            "{adapter:?}:EOF 无终局事件不得记 completed"
        );
    }
}

// ─── 2026-10-28(第十一轮 review):正向 query 契约 ──────────────────────

/// ChatGPT 路由的 path 闸只收敛**精确 path**;query 不属于该上游契约,随
/// 固定 URL 重拼被**有意忽略**。`POST /v1/messages?beta=true`(Claude Code
/// 的兼容参数)与 `POST /v1/responses?x=1` 必须照常放行,并打到**同一个**
/// 固定上游端点(即 query 不参与判定、零额外拒绝)。
#[tokio::test]
async fn chatgpt_query_params_are_allowed_and_ignored() {
    let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
    let server = MockServer::start().await;
    mount_chatgpt(&server).await;

    // ① Anthropic 入站 + `?beta=true`(Claude Code 形态)。
    let st = test_state(
        &server,
        Protocol::Anthropic,
        Some(AdapterKind::AnthropicToResponses),
        Some(ACCOUNT_ID),
    );
    let h = start(st).await;
    let resp = client()
        .post(format!("http://127.0.0.1:{}/v1/messages?beta=true", h.port))
        .header("x-api-key", TOKEN)
        .json(&serde_json::json!({
            "model": format!("kaya/{ALIAS}"),
            "max_tokens": 64,
            "messages": [{"role": "user", "content": "hi"}],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "?beta=true 必须放行(不得 400)");
    h.stop().await;

    // ② 原生 Responses 入站 + `?x=1`。
    let st = test_state(&server, Protocol::OpenAiResponses, None, Some(ACCOUNT_ID));
    let h = start(st).await;
    let resp = client()
        .post(format!("http://127.0.0.1:{}/v1/responses?x=1", h.port))
        .header("authorization", format!("Bearer {TOKEN}"))
        .json(&serde_json::json!({
            "model": format!("kaya/{ALIAS}"),
            "input": "hi",
            "stream": false,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "精确 path + query 必须放行");
    h.stop().await;

    // 两次请求都打到同一个固定上游端点,且出站**不带 query**(被有意忽略)。
    let reqs = server.received_requests().await.unwrap();
    assert_eq!(reqs.len(), 2);
    for req in &reqs {
        assert_eq!(req.url.path(), CHATGPT_PATH);
        assert!(
            req.url.query().is_none(),
            "query 不得上行(重拼只保留固定路径): {}",
            req.url
        );
    }
}

#[tokio::test(flavor = "current_thread")]
async fn minor_task6_system_only_chatgpt_wire_retains_instruction_content() {
    let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
    let server = MockServer::start().await;
    mount_chatgpt(&server).await;
    let st = test_state(
        &server,
        Protocol::OpenAiResponses,
        Some(AdapterKind::ChatToResponses),
        Some(ACCOUNT_ID),
    );
    let h = start(st).await;
    let response = client()
        .post(format!("http://127.0.0.1:{}/v1/chat/completions", h.port))
        .header("authorization", format!("Bearer {TOKEN}"))
        .json(&serde_json::json!({"model":format!("kaya/{ALIAS}"),
            "messages":[{"role":"system","content":"answer briefly"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    h.stop().await;
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert!(body.get("instructions").is_none());
    assert_eq!(
        body["input"],
        serde_json::json!([{"role":"developer", "content":[{"type":"input_text","text":"answer briefly"}]}])
    );
    assert_eq!(body["store"], false);
    assert_eq!(
        body["include"],
        serde_json::json!(["reasoning.encrypted_content"])
    );
}
