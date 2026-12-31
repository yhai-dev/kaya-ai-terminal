//! 模型网关 Phase 1 Task 8:wiremock 端到端集成测试。
//!
//! 需求书:`.superpowers/sdd/2026-10-13-model-gateway-phase1/task-8-brief.md`;
//! 设计:`docs/superpowers/specs/2026-10-13-model-gateway-design.md`
//! §5(hook 管线)/ §6.3(内容寻址,缓存前缀稳定)/ §12(测试纪律)/
//! §13(占位符绝不出网关)/ §14.2(白名单三档)/ §16(E1 / E3 / model 别名
//! 重写 / 上游错误语义)。
//!
//! 拓扑:reqwest(当真 agent)→ `serve` 起的真网关 → wiremock MockServer
//! (mock upstream)。`set_app_log(false)` 避免写真实 `~/.kaya/logs`。
//!
//! 顺带收口 T7 评审 defer 项:
//! - M1:Strict 档下 `kaya/<entry_id>` model alias 存活 —— 经完整请求后上游
//!   收到的 body 里 model 已被重写为真实 model(alias 不被 Strict 规则
//!   令牌化,否则 `rewrite_model_alias` 找不到 `kaya/` 前缀、上游拿到令牌);
//! - M3:上游连接失败的 502 错误体经 `without_url()` 剥离,不含 base_url
//!   的 userinfo/path/query。
//!
//! 偏离记录(brief vs 实现):
//! - brief 的「SSE 两段 chunk 拆断令牌」场景:wiremock 0.6 的
//!   `ResponseTemplate` 不支持 chunked 流式响应体,无法控制 chunk 边界;
//!   跨 chunk 令牌还原已由 `server.rs` 内联测试
//!   `content_secret_tokenized_upstream_and_restored_downstream_sse`
//!   (axum mock 显式两 chunk)锁定。本文件
//!   `secret_tokenized_upstream_and_restored_downstream` 用 wiremock 自定义
//!   `Respond` 从请求体提取令牌回显 SSE,验证等价的
//!   「上游只见令牌 / 下游还原真值」端到端往返。

use kaya_core::gateway::pipeline::Protocol;
use kaya_core::gateway::server::{serve, GatewayHandle};
use kaya_core::gateway::state::{EntryRoute, GatewayState, RouteSnapshot};
use kaya_core::gateway::tokenize::Tokenizer;
use kaya_core::llm::scrub::ScrubLevel;
use serde_json::Value;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

/// brief 公共夹具的占位 token(kimi-code 路由标识)。
const TOKEN: &str = "kayagw_kimi-code_test123";
const AGENT: &str = "kimi-code";
/// brief 夹具的样例 secret:`sk-` + 16 位 body,命中网关 bare-sk 规则
/// (Balanced 档即替换)。
const SECRET: &str = "sk-realSecret123456";

/// 2026-11-26(复审 M4):URL 凭据夹具 —— 密码含字面 `@`,`password-in-url`
/// 规则以 Generic 形状令牌化。主机段必须逐字保留。
const URL_CRED: &str = "postgres://app:P@ssw0rd!Db9x@db.internal";
const URL_CRED_HOST: &str = "db.internal";

/// 直建 GatewayState(brief 夹具):单路由 kimi-code → mock upstream,
/// scrub_level 可配,strict_unknown 可配;app_log 关(不落盘)。
fn test_state(mock: &MockServer, scrub_level: ScrubLevel, strict_unknown: bool) -> GatewayState {
    let st = GatewayState::new(Tokenizer::new([9u8; 32], vec![]));
    st.set_app_log(false);
    st.set_audit(false); // T12:默认不写真实 ~/.kaya/audit;审计测试显式开 + 注入 tempdir
    st.set_usage(false); // 2026-10-21:默认不写真实 ~/.kaya/usage
    st.set_privacy(false); // 隐私明细同样隔离真实用户目录
    let mut snap = RouteSnapshot::default();
    snap.tokens.insert(TOKEN.to_string(), AGENT.to_string());
    snap.routes.insert(
        AGENT.to_string(),
        EntryRoute {
            base_url: mock.uri(),
            model: "m-real".to_string(),
            api_key: Some("real-key".to_string()),
            // None:认证注入协议退回路径协议,再退 OpenAiChat(Bearer)——
            // brief 夹具断言 authorization == "Bearer real-key" 由此而来。
            protocol: None,
            adapter: None,
            // Phase 1.6(§18.3):未解析 alias fail-closed 400;既有 alias
            // 用例的 `kaya/m_1a2b3c4d` 须等于绑定路由别名才走 Bound 重写
            // (Task 9:alias 段 = 绑定 (provider, model) 的对外别名)。
            route_id: "p_1a2b3c4d:m-real".to_string(),
            alias: "m_1a2b3c4d".to_string(),
            provider_id: "p_1a2b3c4d".to_string(),
            // Task 6:显式 scheme(api_key provider + OpenAiChat → Bearer)。
            auth: kaya_core::gateway::state::RouteAuth::Bearer,
            oauth_bearer: false,
            oauth_preset_id: None,
            // 批次一 Task 2:provider 级自定义头(字面值 + 指纹哨兵 —— body
            // 无可用消息时跳过该头,见 `fingerprint::resolve_extra_header_value`)。
            extra_headers: vec![
                ("x-trace-id".to_string(), "prov-1".to_string()),
                (
                    "x-opencode-session".to_string(),
                    "$KAYA_SESSION_FINGERPRINT".to_string(),
                ),
            ],
            session_fallback: None,
            account_id: None,
            upstream_flavor: None,
        },
    );
    snap.scrub_level = scrub_level;
    snap.strict_unknown = strict_unknown;
    st.swap_snapshot(snap);
    st
}

fn client() -> reqwest::Client {
    reqwest::Client::builder().no_proxy().build().unwrap()
}

/// 路由级会话指纹**兜底值**(body 无可用消息时用)。形态刻意与 body
/// 指纹不同(`kaya-routefb…` vs `kaya-<32 hex>`)—— 断言要能区分二者
/// (2026-10-21 review I5:旧断言「以 kaya- 开头 + 两次相等」恰好也被
/// 兜底值满足,指纹分支坏掉时测试仍绿)。
const FALLBACK_FINGERPRINT: &str = "kaya-routefb0000000000000000000000";

/// 批次一 Task 3 夹具:与 `test_state` 同源,但路由带
/// `$KAYA_SESSION_FINGERPRINT` 哨兵头 **+ 路由级稳定随机兜底值**
/// (`test_state` 的兜底是 None,留 Task 2 断言「未求值哨兵跳过该头」)。
fn test_state_with_fingerprint(mock: &MockServer) -> GatewayState {
    let st = GatewayState::new(Tokenizer::new([9u8; 32], vec![]));
    st.set_app_log(false);
    st.set_audit(false);
    st.set_usage(false); // 2026-10-21:默认不写真实 ~/.kaya/usage
    st.set_privacy(false); // 隐私明细同样隔离真实用户目录
    let mut snap = RouteSnapshot::default();
    snap.tokens.insert(TOKEN.to_string(), AGENT.to_string());
    snap.routes.insert(
        AGENT.to_string(),
        EntryRoute {
            base_url: mock.uri(),
            model: "m-real".to_string(),
            api_key: Some("real-key".to_string()),
            protocol: Some(Protocol::OpenAiChat),
            adapter: None,
            route_id: "p_1a2b3c4d:m-real".to_string(),
            alias: "m_1a2b3c4d".to_string(),
            provider_id: "p_1a2b3c4d".to_string(),
            auth: kaya_core::gateway::state::RouteAuth::Bearer,
            oauth_bearer: false,
            oauth_preset_id: None,
            extra_headers: vec![(
                "x-opencode-session".to_string(),
                "$KAYA_SESSION_FINGERPRINT".to_string(),
            )],
            session_fallback: Some(FALLBACK_FINGERPRINT.to_string()),
            account_id: None,
            upstream_flavor: None,
        },
    );
    snap.strict_unknown = false;
    st.swap_snapshot(snap);
    st
}

/// mock upstream 收到的全部请求(方法, 路径, 头, body 文本)。
async fn received(server: &MockServer) -> Vec<wiremock::Request> {
    server
        .received_requests()
        .await
        .expect("wiremock 请求录制默认开启")
}

/// Base reqwest 不解压上游响应，要求未编码的正文，避免 Agent 收到丢了编码头的字节。
#[tokio::test]
async fn content_response_encoding_is_negotiated_and_checked() {
    const GZIP: &[u8] = b"\x1f\x8b\x08\x00\x00\x00\x00\x00\x02\xff\xabV\xca\xcfV\xb2*)*M\xad\x05\x00\x90_\xd4\xa7\x0b\x00\x00\x00";
    for (ignore_identity, upstream_status, downstream_status) in
        [(false, 200, 200), (true, 200, 502), (true, 429, 429)]
    {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(move |req: &Request| {
                if !ignore_identity
                    && req
                        .headers
                        .get("accept-encoding")
                        .is_some_and(|v| v == "identity")
                {
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true}))
                } else {
                    ResponseTemplate::new(upstream_status)
                        .set_body_raw(GZIP, "application/json")
                        .insert_header("content-encoding", "gzip")
                        .insert_header("retry-after", "1")
                }
            })
            .expect(1)
            .mount(&mock)
            .await;
        let gateway = start(test_state(&mock, ScrubLevel::Minimal, true)).await;
        let response = client()
            .post(format!(
                "http://127.0.0.1:{}/v1/chat/completions",
                gateway.port
            ))
            .bearer_auth(TOKEN)
            .json(&serde_json::json!({"model":"kaya/m_1a2b3c4d", "messages":[]}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), downstream_status);
        if ignore_identity {
            assert_eq!(response.headers().get("retry-after").unwrap(), "1");
            let error: Value = response.json().await.unwrap();
            assert_eq!(error["error"]["type"], "kaya_gateway_upstream");
        } else {
            assert_eq!(response.json::<Value>().await.unwrap()["ok"], true);
        }
        gateway.stop().await;
        mock.verify().await;
    }
}

/// 自定义 Respond:从请求体提取第一个 `sk-` 令牌,塞进 SSE data 行回显。
/// 网关下游应把令牌还原回真值(端到端往返断言点)。
struct SseEchoToken;

impl Respond for SseEchoToken {
    fn respond(&self, req: &Request) -> ResponseTemplate {
        let text = String::from_utf8_lossy(&req.body);
        let re = regex::Regex::new(r"sk-[A-Za-z0-9]{8,}").unwrap();
        let token = re
            .find(&text)
            .unwrap_or_else(|| panic!("上游 body 应含 sk- 令牌: {text}"))
            .as_str()
            .to_string();
        ResponseTemplate::new(200)
            .insert_header("content-type", "text/event-stream")
            .set_body_string(format!("data: {{\"delta\":\"{token} ok\"}}\n\n"))
    }
}

/// 2026-11-26(复审 M4):回显上游 body 里的 URL 凭据令牌(`kaytok_*`),
/// 用于「上行 Generic 令牌 / 回程逐字还原」的端到端证明。
struct SseEchoUrlToken;

impl Respond for SseEchoUrlToken {
    fn respond(&self, req: &Request) -> ResponseTemplate {
        let text = String::from_utf8_lossy(&req.body);
        // URL 凭据的令牌紧邻主机(`...@db.internal`),tokenizer 会把实际产生
        // 的完整标识符登记为恢复单元(`kaytok_..._hash` + `db.internal`),
        // 所以这里必须连同 `._-@` 连接的标识符尾巴一起取,模拟上游把它
        // 原样回显。
        let re = regex::Regex::new(
            r"kaytok_(?:password-in-url|url-credentials)_[A-Za-z0-9]+(?:[._@-][A-Za-z0-9]+)*",
        )
        .unwrap();
        let token = re
            .find(&text)
            .unwrap_or_else(|| panic!("上游 body 应含 URL 凭据令牌: {text}"))
            .as_str()
            .to_string();
        ResponseTemplate::new(200)
            .insert_header("content-type", "text/event-stream")
            .set_body_string(format!("data: {{\"delta\":\"{token} ok\"}}\n\n"))
    }
}

/// 起一个网关(端口 0 = OS 分配,顺延逻辑跳过)。
async fn start(state: GatewayState) -> GatewayHandle {
    // 集成测试二进制不像 Tauri / kaya-cli 那样初始化代理运行时;仅首次显式直连,
    // 避免并发测试反复调用 `install_direct_for_cli()` 抬升全局代理代次误杀在途请求。
    static INIT_DIRECT: std::sync::Once = std::sync::Once::new();
    INIT_DIRECT.call_once(kaya_core::net::proxy::install_direct_for_cli);
    serve(state, 0).await.expect("serve 应成功")
}

// ── brief Step 1 七条 ────────────────────────────────────────────────

#[tokio::test]
async fn passthrough_byte_stable_when_no_hit() {
    // 无命中内容:上游收到的 messages 文本逐字节等于发送值;
    // 真实 key 注入,占位符绝不出网关(§7.1 / §13)。
    // 注:body 整体会经 JSON walk 重序列化(key 排序归一,§16-E3),
    // 逐字节稳定性的承诺对象是每个字符串标量值,不是整个 body。
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": 1})))
        .expect(1)
        .mount(&server)
        .await;
    let st = test_state(&server, ScrubLevel::Balanced, false);
    let h = start(st).await;
    let content = "hello world 你好🌍\n换行 & <tag>";
    let resp = client()
        .post(format!("http://127.0.0.1:{}/v1/chat/completions", h.port))
        .header("x-api-key", TOKEN)
        .json(&serde_json::json!({
            "model": "kaya/m_1a2b3c4d",
            "messages": [{"role": "user", "content": content}],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert!(
        resp.headers().get("x-kaya-scrub").is_none(),
        "无命中不得带命中头"
    );
    h.stop().await;
    let reqs = received(&server).await;
    assert_eq!(reqs.len(), 1);
    let req = &reqs[0];
    assert_eq!(
        req.headers.get("authorization").unwrap(),
        "Bearer real-key",
        "路由 key 注入(OpenAiChat → Bearer)"
    );
    let body: Value = serde_json::from_slice(&req.body).unwrap();
    assert_eq!(
        body["messages"][0]["content"].as_str().unwrap(),
        content,
        "无命中内容必须逐字节等于发送值"
    );
    server.verify().await;
}

#[tokio::test]
async fn secret_tokenized_upstream_and_restored_downstream() {
    // 请求 content 含 SECRET:上游 body 不含真值、含 sk- 前缀令牌;
    // mock 回显 SSE(内含令牌)→ 客户端收到完整真值(§6.5 还原)。
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(SseEchoToken)
        .expect(1)
        .mount(&server)
        .await;
    let st = test_state(&server, ScrubLevel::Balanced, false);
    let h = start(st).await;
    let resp = client()
        .post(format!("http://127.0.0.1:{}/v1/chat/completions", h.port))
        .header("authorization", format!("Bearer {TOKEN}"))
        .json(&serde_json::json!({
            "model": "kaya/m_1a2b3c4d",
            "messages": [{"role": "user", "content": format!("key {SECRET} 用它")}],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers().get("x-kaya-scrub").unwrap(),
        "tokenized=1",
        "命中元数据头(§5)"
    );
    let body = resp.text().await.unwrap();
    h.stop().await;
    // 下游:令牌已还原回完整真值
    assert!(body.contains(SECRET), "下游应还原真值: {body}");
    // 上游:只见 sk- 前缀令牌,不见真值
    let reqs = received(&server).await;
    assert_eq!(reqs.len(), 1);
    let up_text = String::from_utf8_lossy(&reqs[0].body);
    assert!(!up_text.contains(SECRET), "真值不得达上游: {up_text}");
    assert!(
        up_text.contains("sk-"),
        "令牌应保留 sk- 前缀形状: {up_text}"
    );
    server.verify().await;
}

/// 2026-11-26(复审 M4):URL 凭据走完整网关链路 —— 上行 body 里只有
/// `kaytok_` Generic 令牌(无密码、无 userinfo),主机段逐字保留;回程
/// SSE 里的令牌被 `TokenRestorer` 逐字还原成原始连接串。
#[tokio::test]
async fn url_credentials_tokenized_upstream_and_restored_downstream() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(SseEchoUrlToken)
        .expect(1)
        .mount(&server)
        .await;
    let st = test_state(&server, ScrubLevel::Balanced, false);
    let h = start(st).await;
    let resp = client()
        .post(format!("http://127.0.0.1:{}/v1/chat/completions", h.port))
        .header("authorization", format!("Bearer {TOKEN}"))
        .json(&serde_json::json!({
            "model": "kaya/m_1a2b3c4d",
            "messages": [{"role": "user", "content": format!("dsn {URL_CRED} end")}],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers().get("x-kaya-scrub").unwrap(),
        "tokenized=1",
        "URL 凭据命中元数据头"
    );
    let body = resp.text().await.unwrap();
    h.stop().await;

    // 回程:令牌逐字还原成原始 URL(含密码与 userinfo)。
    assert!(body.contains(URL_CRED), "下游应逐字还原 URL 凭据: {body}");
    // 上行:真值不得出现,令牌为 Generic 形状,主机保留。
    let reqs = received(&server).await;
    assert_eq!(reqs.len(), 1);
    let up_text = String::from_utf8_lossy(&reqs[0].body);
    assert!(!up_text.contains("P@ssw0rd"), "密码不得达上游: {up_text}");
    assert!(!up_text.contains("app:"), "用户名不得达上游: {up_text}");
    assert!(up_text.contains(URL_CRED_HOST), "主机段应保留: {up_text}");
    assert!(
        up_text.contains("kaytok_password-in-url_"),
        "应为 Generic 令牌: {up_text}"
    );
    server.verify().await;
}

#[tokio::test]
async fn responses_secret_tokenized_upstream_and_restored_downstream() {
    // 终审 F-4:与 `secret_tokenized_upstream_and_restored_downstream` 同构,
    // 打三协议直通的第三条 `/v1/responses`(OpenAiResponses → Bearer 注入)。
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(SseEchoToken)
        .expect(1)
        .mount(&server)
        .await;
    let st = test_state(&server, ScrubLevel::Balanced, false);
    let h = start(st).await;
    let resp = client()
        .post(format!("http://127.0.0.1:{}/v1/responses", h.port))
        .header("authorization", format!("Bearer {TOKEN}"))
        .json(&serde_json::json!({
            "model": "kaya/m_1a2b3c4d",
            "input": [{"role": "user", "content": [
                {"type": "input_text", "text": format!("key {SECRET} 用它")}
            ]}],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers().get("x-kaya-scrub").unwrap(),
        "tokenized=1",
        "命中元数据头(§5)"
    );
    let body = resp.text().await.unwrap();
    h.stop().await;
    // 下游:令牌已还原回完整真值
    assert!(body.contains(SECRET), "下游应还原真值: {body}");
    // 上游:只见 sk- 前缀令牌,不见真值;Bearer 注入真实 key
    let reqs = received(&server).await;
    assert_eq!(reqs.len(), 1);
    let up_text = String::from_utf8_lossy(&reqs[0].body);
    assert!(!up_text.contains(SECRET), "真值不得达上游: {up_text}");
    assert!(
        up_text.contains("sk-"),
        "令牌应保留 sk- 前缀形状: {up_text}"
    );
    assert_eq!(
        reqs[0].headers.get("authorization").unwrap(),
        "Bearer real-key",
        "OpenAiResponses → Bearer 注入"
    );
    server.verify().await;
}

#[tokio::test]
async fn cache_prefix_stable_across_requests() {
    // §6.3 内容寻址:同一 secret 两个请求,上游 body 逐字节相同
    // (前缀缓存友好;重序列化确定性由 §16-E3 保证)。
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": 1})))
        .expect(2)
        .mount(&server)
        .await;
    let st = test_state(&server, ScrubLevel::Balanced, false);
    let h = start(st).await;
    let payload = serde_json::json!({
        "model": "kaya/m_1a2b3c4d",
        "messages": [{"role": "user", "content": format!("key {SECRET}")}],
    });
    for _ in 0..2 {
        let resp = client()
            .post(format!("http://127.0.0.1:{}/v1/chat/completions", h.port))
            .header("x-api-key", TOKEN)
            .json(&payload)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
    }
    h.stop().await;
    let reqs = received(&server).await;
    assert_eq!(reqs.len(), 2);
    assert_eq!(
        reqs[0].body, reqs[1].body,
        "同一 secret 两请求上游 body 必须逐字节相同"
    );
    server.verify().await;
}

#[tokio::test]
async fn placeholder_never_reaches_upstream() {
    // §13 硬断言的端到端验证:入站占位 token(两种头形态都试)绝不出现
    // 在上游 auth 头里;上游只见注入的真实 key。
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": 1})))
        .expect(2)
        .mount(&server)
        .await;
    let st = test_state(&server, ScrubLevel::Balanced, false);
    let h = start(st).await;
    for (header, value) in [
        ("x-api-key", TOKEN.to_string()),
        ("authorization", format!("Bearer {TOKEN}")),
    ] {
        let resp = client()
            .post(format!("http://127.0.0.1:{}/v1/chat/completions", h.port))
            .header(header, value)
            .json(&serde_json::json!({"model": "kaya/m_1a2b3c4d", "messages": []}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
    }
    h.stop().await;
    let reqs = received(&server).await;
    assert_eq!(reqs.len(), 2);
    for req in &reqs {
        for name in ["authorization", "x-api-key"] {
            let v = req
                .headers
                .get(name)
                .map(|v| v.to_str().unwrap().to_string());
            if let Some(v) = &v {
                assert!(!v.contains("kayagw_"), "占位符不得达上游({name}: {v})");
            }
        }
        assert_eq!(req.headers.get("authorization").unwrap(), "Bearer real-key");
    }
    server.verify().await;
}

#[tokio::test]
async fn count_tokens_also_tokenized() {
    // §14.2:/v1/messages/count_tokens 与 /v1/messages 同族(claude-code
    // auto-compact 依赖),必须过同一令牌化管线,否则是旁路泄露。
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages/count_tokens"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"input_tokens": 42})),
        )
        .expect(1)
        .mount(&server)
        .await;
    let st = test_state(&server, ScrubLevel::Balanced, false);
    // Task 6:认证 scheme 显式随路由携带(不再按路径推断)—— anthropic
    // 路径的 count_tokens 夹具需要 XApiKey 注入形态。
    {
        let mut snap = (*st.snapshot()).clone();
        if let Some(route) = snap.routes.get_mut(AGENT) {
            route.auth = kaya_core::gateway::state::RouteAuth::XApiKey;
            route.protocol = Some(Protocol::Anthropic);
        }
        st.swap_snapshot(snap);
    }
    let h = start(st).await;
    let resp = client()
        .post(format!(
            "http://127.0.0.1:{}/v1/messages/count_tokens",
            h.port
        ))
        .header("x-api-key", TOKEN)
        .json(&serde_json::json!({
            "model": "kaya/m_1a2b3c4d",
            "messages": [{"role": "user", "content": format!("key {SECRET}")}],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.headers().get("x-kaya-scrub").unwrap(), "tokenized=1");
    let v: Value = resp.json().await.unwrap();
    assert_eq!(v["input_tokens"], 42);
    h.stop().await;
    let reqs = received(&server).await;
    assert_eq!(reqs.len(), 1);
    let up_text = String::from_utf8_lossy(&reqs[0].body);
    assert!(
        !up_text.contains(SECRET),
        "count_tokens 真值不得达上游: {up_text}"
    );
    // Anthropic 路径协议 → x-api-key 注入
    assert_eq!(reqs[0].headers.get("x-api-key").unwrap(), "real-key");
    server.verify().await;
}

#[tokio::test]
async fn model_alias_rewritten_upstream() {
    // §16 补充定案:`kaya/<entry_id>` 别名绝不出网关,上游收到真实 model。
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": 1})))
        .expect(1)
        .mount(&server)
        .await;
    let st = test_state(&server, ScrubLevel::Balanced, false);
    let h = start(st).await;
    let resp = client()
        .post(format!("http://127.0.0.1:{}/v1/chat/completions", h.port))
        .header("x-api-key", TOKEN)
        .json(&serde_json::json!({
            "model": "kaya/m_1a2b3c4d",
            "messages": [{"role": "user", "content": "hi"}],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    h.stop().await;
    let reqs = received(&server).await;
    assert_eq!(reqs.len(), 1);
    let body: Value = serde_json::from_slice(&reqs[0].body).unwrap();
    assert_eq!(body["model"], "m-real", "alias 必须重写为真实 model");
    let up_text = String::from_utf8_lossy(&reqs[0].body);
    assert!(!up_text.contains("kaya/"), "alias 绝不出网关: {up_text}");
    server.verify().await;
}

#[tokio::test]
async fn unknown_path_passthrough_with_warn_default() {
    // D8:未知路径默认透传 + 计数(warn 级 app_log 由 handler 发,测试里
    // app_log 已关,断言计数器即可);strict_unknown=true 时 403 拒绝
    // (§16-E1:独立开关,不随 ScrubLevel 联动)。
    // ── 默认:透传 ──
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/foo"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": 1})))
        .expect(1)
        .mount(&server)
        .await;
    let st = test_state(&server, ScrubLevel::Balanced, false);
    let h = start(st.clone()).await;
    let resp = client()
        .post(format!("http://127.0.0.1:{}/v1/foo", h.port))
        .header("x-api-key", TOKEN)
        .json(&serde_json::json!({"x": 1}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(st.counters().2, 1, "unknown_paths 计数");
    h.stop().await;
    assert_eq!(received(&server).await.len(), 1, "透传必须达上游");
    server.verify().await;

    // ── strict:403 拒绝,不达上游 ──
    let server2 = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/foo"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server2)
        .await;
    let st2 = test_state(&server2, ScrubLevel::Balanced, true);
    let h2 = start(st2.clone()).await;
    let resp2 = client()
        .post(format!("http://127.0.0.1:{}/v1/foo", h2.port))
        .header("x-api-key", TOKEN)
        .json(&serde_json::json!({"x": 1}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp2.status(), 403);
    let v: Value = resp2.json().await.unwrap();
    assert_eq!(v["error"]["type"], "kaya_gateway_unknown_path");
    // 终审 F-1:strict 403 也要留痕 —— unknown_paths 计数 +1(审计不落,
    // 未透传无计数对象的口径不变)。
    assert_eq!(st2.counters().2, 1, "strict 403 也计 unknown_paths");
    h2.stop().await;
    server2.verify().await;
}

// ── T7 评审 defer 收口 ───────────────────────────────────────────────

#[tokio::test]
async fn strict_level_model_alias_survives_and_rewritten() {
    // T7 review M1:Strict 档下 alias 不被令牌规则吃掉 —— 若 `kaya/<entry_id>`
    // 被 Strict 高熵规则令牌化,`rewrite_model_alias` 将找不到 `kaya/` 前缀,
    // 上游会拿到令牌形态的 model 直接 400。本条锁定:Strict 快照 + alias
    // model 经完整请求后,上游收到的 model 是真实 model。
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": 1})))
        .expect(1)
        .mount(&server)
        .await;
    let st = test_state(&server, ScrubLevel::Strict, false);
    let h = start(st).await;
    let resp = client()
        .post(format!("http://127.0.0.1:{}/v1/chat/completions", h.port))
        .header("x-api-key", TOKEN)
        .json(&serde_json::json!({
            "model": "kaya/m_1a2b3c4d",
            // 附带一个 Strict 下应被令牌化的高熵串,证明档位确实生效
            "messages": [{"role": "user", "content": "熵 aB3xY9zQ2wE8rT6yU5iO4pA7sD9fG"}],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    h.stop().await;
    let reqs = received(&server).await;
    assert_eq!(reqs.len(), 1);
    let body: Value = serde_json::from_slice(&reqs[0].body).unwrap();
    assert_eq!(
        body["model"], "m-real",
        "Strict 档下 alias 必须存活并被重写为真实 model"
    );
    let content = body["messages"][0]["content"].as_str().unwrap();
    assert!(
        !content.contains("aB3xY9zQ2wE8rT6yU5iO4pA7sD9fG"),
        "Strict 档高熵应被令牌化: {content}"
    );
    server.verify().await;
}

#[tokio::test]
async fn upstream_failure_502_strips_base_url() {
    // T7 review M3:上游连接失败的 502 错误体经 `without_url()` 剥离,
    // 不得回显 base_url 的 userinfo / path / query(防条目敏感参数经
    // 错误体回传 agent / 落日志)。
    let probe = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let dead_port = probe.local_addr().unwrap().port();
    drop(probe);
    let base_url = format!("http://user:s3cretP%40ss@127.0.0.1:{dead_port}/privpath?token=abc123");
    let st = GatewayState::new(Tokenizer::new([9u8; 32], vec![]));
    st.set_app_log(false);
    st.set_audit(false);
    st.set_usage(false); // 2026-10-21:默认不写真实 ~/.kaya/usage
    st.set_privacy(false); // 隐私明细同样隔离真实用户目录
    let mut snap = RouteSnapshot::default();
    snap.tokens.insert(TOKEN.to_string(), AGENT.to_string());
    snap.routes.insert(
        AGENT.to_string(),
        EntryRoute {
            base_url: base_url.clone(),
            model: "m-real".to_string(),
            api_key: Some("real-key".to_string()),
            protocol: Some(Protocol::OpenAiChat),
            // Task 3:裸模型名 fail-closed,Content 请求必须走 kaya/<alias>;
            // alias 取夹具的绑定别名,确保请求裁决为 Bound 并打到死端口。
            alias: "m_1a2b3c4d".to_string(),
            ..EntryRoute::default()
        },
    );
    st.swap_snapshot(snap);
    let h = start(st).await;
    let resp = client()
        .post(format!("http://127.0.0.1:{}/v1/messages", h.port))
        .header("x-api-key", TOKEN)
        .json(&serde_json::json!({"model": "kaya/m_1a2b3c4d", "messages": []}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 502);
    let body = resp.text().await.unwrap();
    h.stop().await;
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["error"]["type"], "kaya_gateway_upstream");
    assert!(!body.contains(&base_url), "错误体不得含 base_url: {body}");
    // 2026-10-15 发版 review round-2 R2-6:原 `"user@"` 断言在编码
    // (user:)与解码(user:s3cretP@ss@)两种形态下都不出现、恒真,已删;
    // 有效形态是下面的密码 / 路径 / query 三条。
    for sensitive in ["s3cretP%40ss", "privpath", "token=abc123"] {
        assert!(
            !body.contains(sensitive),
            "错误体不得含 base_url 片段 {sensitive}: {body}"
        );
    }
}

// ── T12:审计事件(kind gateway-scrub,零内容)─────────────────────────

/// 轮询读 fire-and-forget 审计落盘(写盘在 tokio::spawn 里,落定前目录 /
/// 文件可能尚不存在)。审计 session 固定为 "gateway"。
async fn read_audit_lines(dir: &std::path::Path) -> Vec<String> {
    // 2026-10-15 发版 review round-1 D3:预算 2s → 6s(60×100ms)—— 慢
    // runner 上 fire-and-forget 写盘可能超 2s,空 vec 会让后续计数断言
    // 呈现为「0 条」的假 bug;返回空前打一行日志区分「未落定」与「数量错」。
    for _ in 0..60 {
        let gdir = dir.join("gateway");
        if let Ok(rd) = std::fs::read_dir(&gdir) {
            let mut lines = vec![];
            for f in rd.flatten() {
                let name = f.file_name().to_string_lossy().to_string();
                if name.starts_with("events-") && name.ends_with(".jsonl") {
                    if let Ok(content) = std::fs::read_to_string(f.path()) {
                        lines.extend(content.lines().map(|l| l.to_string()));
                    }
                }
            }
            if !lines.is_empty() {
                return lines;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    eprintln!("read_audit_lines: 6s 轮询未等到审计落盘(返回空)");
    vec![]
}

#[tokio::test]
async fn audit_event_on_scrub_hit_is_zero_content() {
    // T12:命中后 audit 目录出现 gateway/events-*.jsonl,行内**零内容**
    // (tripwire:fixture secret / 真实路由 key / body 片段断言 !contains)。
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": 1})))
        .expect(1)
        .mount(&server)
        .await;
    let temp = tempfile::tempdir().unwrap();
    let st = test_state(&server, ScrubLevel::Balanced, false);
    st.set_audit_dir(temp.path().to_path_buf());
    st.set_audit(true);
    let h = start(st).await;
    let resp = client()
        .post(format!("http://127.0.0.1:{}/v1/chat/completions", h.port))
        .header("x-api-key", TOKEN)
        .json(&serde_json::json!({
            "model": "kaya/m_1a2b3c4d",
            "messages": [{"role": "user", "content": format!("marker-body-fragment key {SECRET} 用它")}],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let lines = read_audit_lines(temp.path()).await;
    h.stop().await;
    assert_eq!(
        lines.len(),
        1,
        "命中一次应恰好一条审计行(空 = 轮询未落定,非计数错误): {lines:?}"
    );
    let line = &lines[0];
    let v: Value = serde_json::from_str(line).unwrap();
    assert_eq!(v["kind"], "gateway-scrub");
    assert_eq!(v["sessionId"], "gateway");
    assert_eq!(v["agent"], AGENT);
    assert_eq!(v["path"], "/v1/chat/completions");
    assert_eq!(v["action"], "tokenized");
    assert!(v["ts"].as_i64().unwrap() > 0);
    assert!(v["bytes"].as_u64().unwrap() > 0);
    let cats = v["categories"].as_array().expect("categories 数组");
    assert!(
        cats.iter()
            .any(|c| c["category"] == "deepseek-key" && c["count"].as_u64().unwrap() >= 1),
        "类别计数应含 deepseek-key: {cats:?}"
    );
    // 零内容硬不变量:真值 / 真实路由 key / body 片段绝不进审计行。
    for forbidden in [SECRET, "real-key", "marker-body-fragment"] {
        assert!(
            !line.contains(forbidden),
            "审计行不得含 {forbidden}: {line}"
        );
    }
    server.verify().await;
}

#[tokio::test]
async fn audit_event_on_unknown_path_passthrough() {
    // D8 + T12:未知路径透传也落审计(action=unknown-path,纯计数语义,
    // categories 为空数组)。
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/foo"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": 1})))
        .expect(1)
        .mount(&server)
        .await;
    let temp = tempfile::tempdir().unwrap();
    let st = test_state(&server, ScrubLevel::Balanced, false);
    st.set_audit_dir(temp.path().to_path_buf());
    st.set_audit(true);
    let h = start(st).await;
    let resp = client()
        .post(format!("http://127.0.0.1:{}/v1/foo", h.port))
        .header("x-api-key", TOKEN)
        .json(&serde_json::json!({"x": 1}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let lines = read_audit_lines(temp.path()).await;
    h.stop().await;
    assert_eq!(
        lines.len(),
        1,
        "透传一次应恰好一条审计行(空 = 轮询未落定,非计数错误): {lines:?}"
    );
    let v: Value = serde_json::from_str(&lines[0]).unwrap();
    assert_eq!(v["kind"], "gateway-scrub");
    assert_eq!(v["sessionId"], "gateway");
    assert_eq!(v["agent"], AGENT);
    assert_eq!(v["path"], "/v1/foo");
    assert_eq!(v["action"], "unknown-path");
    assert_eq!(v["categories"].as_array().unwrap().len(), 0);
    server.verify().await;
}

// ── 2026-10-20 批次一 Task 2:provider 自定义出站头 ──────────────────

/// 批次一 Task 2:provider 自定义头随路由注入到上游;入站自带同名头优先。
#[tokio::test]
async fn extra_headers_reach_upstream_and_inbound_wins() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true})))
        .expect(2)
        .mount(&mock)
        .await;
    let state = test_state(&mock, ScrubLevel::Balanced, false);
    let handle = start(state).await;
    let url = format!("http://127.0.0.1:{}/v1/chat/completions", handle.port);
    let body = serde_json::json!({"model": "kaya/m_1a2b3c4d", "messages": []});
    // 请求 1:不带同名头 → 网关注入 provider 值
    let r1 = client()
        .post(&url)
        .bearer_auth(TOKEN)
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(r1.status(), 200);
    // 请求 2:入站自带 → agent 值优先
    let r2 = client()
        .post(&url)
        .bearer_auth(TOKEN)
        .header("x-trace-id", "agent-9")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(r2.status(), 200);
    let reqs = received(&mock).await;
    assert_eq!(reqs[0].headers.get("x-trace-id").unwrap(), "prov-1");
    assert_eq!(reqs[1].headers.get("x-trace-id").unwrap(), "agent-9");
    mock.verify().await;
}

/// 批次一 Task 2:未求值的 `$KAYA_` 哨兵绝不以字面量发出网关(求值实现
/// 由 Task 3 接入,当前一律跳过该头)。
#[tokio::test]
async fn extra_headers_unknown_sentinel_never_leaks_literal() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true})))
        .expect(1)
        .mount(&mock)
        .await;
    let state = test_state(&mock, ScrubLevel::Balanced, false);
    let handle = start(state).await;
    let url = format!("http://127.0.0.1:{}/v1/chat/completions", handle.port);
    let resp = client()
        .post(&url)
        .bearer_auth(TOKEN)
        .json(&serde_json::json!({"model": "kaya/m_1a2b3c4d", "messages": []}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let reqs = received(&mock).await;
    assert!(
        reqs[0].headers.get("x-opencode-session").is_none(),
        "未求值哨兵不得以字面量出网关"
    );
    mock.verify().await;
}

/// 批次一 Task 3:哨兵请求期求值 —— 同 body 两次请求指纹相同;无哨兵的路由
/// (Task 2 的既有用例)上游永远收不到 x-opencode-session(跨 provider 不串头)。
///
/// 2026-10-21(final fix wave · review I5):断言必须**钉死指纹分支** ——
/// 旧断言只有「同 body 两次相等」+「以 kaya- 开头」,而路由级兜底值
/// (`kaya-routefb0000000000000000000000`)恰好**同时满足**这两条 ⇒
/// body 指纹分支坏掉(所有会话塌缩到同一路由桶,OpenCodeGo 的会话亲
/// 和彻底失效)时整套测试仍然绿。现在补三条硬断言:
/// 1. 值形如 `kaya-<32 位小写 hex>`(兜底值不是这个形态);
/// 2. 明确 `!=` 兜底值(证明走的是 body 指纹分支);
/// 3. 首条 user 消息不同 → 指纹不同(会话分散真的分散)。
#[tokio::test]
async fn session_fingerprint_stable_per_body() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true})))
        .expect(4)
        .mount(&mock)
        .await;
    let state = test_state_with_fingerprint(&mock);
    let handle = start(state).await;
    let url = format!("http://127.0.0.1:{}/v1/chat/completions", handle.port);
    let body = serde_json::json!({
        "model": "kaya/m_1a2b3c4d",
        "messages": [{"role": "user", "content": "hello"}]
    });
    for _ in 0..2 {
        let r = client()
            .post(&url)
            .bearer_auth(TOKEN)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
    }
    // 第三次:首条 user 消息不同 → 指纹必须不同。
    let other_body = serde_json::json!({
        "model": "kaya/m_1a2b3c4d",
        "messages": [{"role": "user", "content": "another session"}]
    });
    let r = client()
        .post(&url)
        .bearer_auth(TOKEN)
        .json(&other_body)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let long_history = serde_json::json!({
        "model": "kaya/m_1a2b3c4d",
        "messages": [
            {"role": "user", "content": "hello"},
            {"role": "assistant", "content": "x".repeat(300 * 1024)},
            {"role": "user", "content": "continue"}
        ]
    });
    let r = client()
        .post(&url)
        .bearer_auth(TOKEN)
        .json(&long_history)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let reqs = received(&mock).await;
    let h1 = reqs[0]
        .headers
        .get("x-opencode-session")
        .expect("指纹头必须注入");
    let h2 = reqs[1].headers.get("x-opencode-session").unwrap();
    let h3 = reqs[2].headers.get("x-opencode-session").unwrap();
    let h4 = reqs[3].headers.get("x-opencode-session").unwrap();
    assert_eq!(h1, h2, "同 body 指纹稳定");
    assert_eq!(h1, h4, "长期续聊保持相同会话指纹");
    let v1 = h1.to_str().unwrap();
    assert!(
        v1.len() == 5 + 32 && v1.starts_with("kaya-"),
        "指纹必须是 kaya-<32 hex> 形态: {v1}"
    );
    assert!(
        v1[5..]
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
        "指纹的 32 位必须是小写 hex: {v1}"
    );
    assert_ne!(
        v1, FALLBACK_FINGERPRINT,
        "必须走 body 指纹分支,不得回落到路由级兜底值(review I5)"
    );
    assert!(!v1.contains("$KAYA_"), "哨兵字面量绝不出网关");
    // 不同会话 → 不同指纹(会话分散必须真的分散;塌缩到同一桶会让
    // 上游按会话亲和要求路由时全落到一条路由上)。
    assert_ne!(h1, h3, "不同首条 user 消息必须得到不同指纹(会话亲和要求)");
}

/// 批次一 Task 3:body 无可用消息(非聊天形态)→ 指纹求值回落路由级稳定
/// 随机值,上游收到的是兜底值(不是哨兵字面量、也不是空)。
#[tokio::test]
async fn session_fingerprint_falls_back_to_route_value_without_messages() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true})))
        .expect(1)
        .mount(&mock)
        .await;
    let handle = start(test_state_with_fingerprint(&mock)).await;
    let url = format!("http://127.0.0.1:{}/v1/chat/completions", handle.port);
    let resp = client()
        .post(&url)
        .bearer_auth(TOKEN)
        .json(&serde_json::json!({"model": "kaya/m_1a2b3c4d", "messages": []}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let reqs = received(&mock).await;
    assert_eq!(
        reqs[0].headers.get("x-opencode-session").unwrap(),
        FALLBACK_FINGERPRINT,
        "无消息 body 必须回落路由级兜底值"
    );
    mock.verify().await;
}

/// 批次一 Task 3:没配 extra_headers 的路由上游永远收不到
/// x-opencode-session —— 头是路由属性,跨 provider 不串(§4.1)。
#[tokio::test]
async fn session_header_absent_on_route_without_extra_headers() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true})))
        .expect(1)
        .mount(&mock)
        .await;
    let st = GatewayState::new(Tokenizer::new([9u8; 32], vec![]));
    st.set_app_log(false);
    st.set_audit(false);
    st.set_usage(false); // 2026-10-21:默认不写真实 ~/.kaya/usage
    st.set_privacy(false); // 隐私明细同样隔离真实用户目录
    let mut snap = RouteSnapshot::default();
    snap.tokens.insert(TOKEN.to_string(), AGENT.to_string());
    snap.routes.insert(
        AGENT.to_string(),
        EntryRoute {
            base_url: mock.uri(),
            model: "m-real".to_string(),
            api_key: Some("real-key".to_string()),
            protocol: Some(Protocol::OpenAiChat),
            route_id: "p_1a2b3c4d:m-real".to_string(),
            alias: "m_1a2b3c4d".to_string(),
            provider_id: "p_1a2b3c4d".to_string(),
            ..EntryRoute::default()
        },
    );
    st.swap_snapshot(snap);
    let handle = start(st).await;
    let url = format!("http://127.0.0.1:{}/v1/chat/completions", handle.port);
    let resp = client()
        .post(&url)
        .bearer_auth(TOKEN)
        .json(&serde_json::json!({
            "model": "kaya/m_1a2b3c4d",
            "messages": [{"role": "user", "content": "hello"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let reqs = received(&mock).await;
    assert!(
        reqs[0].headers.get("x-opencode-session").is_none(),
        "未配 extra_headers 的路由不得收到上一 provider 的头"
    );
    mock.verify().await;
}
