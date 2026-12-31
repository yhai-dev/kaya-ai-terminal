//! Codex Responses→Chat namespace 展平的**真实网关**集成测试(2026-11-25
//! Task 4 / Task 5)。
//!
//! 单元测试已锁适配器本身的展平与回程恢复;这里锁的是 server 接线:同一份
//! 请求级 [`crate::gateway::adapters::responses_to_chat::CodexToolMap`] 必须
//! 同时贯穿本次请求转换、流式 / 非流式回程。前五条用例是 `reqwest`(模拟
//! Codex 客户端)→ 真 `serve` → 本机 wiremock Chat 上游;最后一条是**真实
//! Codex CLI + 合成 stdio MCP** 的显式门控验收(默认只打印 skip)。所有用例
//! 的 app_log / 审计 / 用量 / 隐私明细全关,不读写真实 `~/.kaya`。
//!
//! 固定别名是**独立测试常量**,不用生产命名函数生成自己的期望值 —— 生产
//! 别名一旦漂移,这里会直接失败。

use crate::gateway::pipeline::Protocol;
use crate::gateway::server::serve;
use crate::gateway::state::{AdapterKind, EntryRoute, GatewayState, RouteAuth, RouteSnapshot};
use crate::gateway::tokenize::Tokenizer;
use reqwest::StatusCode;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const TOKEN: &str = "kayagw_codex_namespacefixture";
const AGENT: &str = "codex";
const ALIAS: &str = "namespace-fixture";
const UPSTREAM_MODEL: &str = "kimi-fixture";
const UPSTREAM_KEY: &str = "fixture-key";
const CUA_NAMESPACE: &str = "mcp__cua_repl";
const FIXTURE_NAMESPACE: &str = "mcp__fixture_tools";
/// `mcp__cua_repl/js` 的固定别名(独立常量,不由生产函数生成)。
const CUA_JS_ALIAS: &str = "js_kns_d9c1e506970f45602cc4e3c923cf86d2";
/// `mcp__fixture_tools/js` 的固定别名。
const FIXTURE_JS_ALIAS: &str = "js_kns_e09552500aabfb0bce5a7855820c4b95";

/// 直建 GatewayState:token → `codex`,绑定路由挂 ResponsesToChat 适配。
fn state(upstream: &MockServer) -> GatewayState {
    let st = GatewayState::new(Tokenizer::new([9u8; 32], vec![]));
    st.set_app_log(false);
    st.set_audit(false);
    st.set_usage(false);
    st.set_privacy(false);
    let mut snap = RouteSnapshot::default();
    snap.tokens.insert(TOKEN.to_string(), AGENT.to_string());
    snap.routes.insert(
        AGENT.to_string(),
        EntryRoute {
            base_url: upstream.uri(),
            model: UPSTREAM_MODEL.to_string(),
            api_key: Some(UPSTREAM_KEY.to_string()),
            protocol: Some(Protocol::OpenAiResponses),
            adapter: Some(AdapterKind::ResponsesToChat),
            route_id: format!("p_namespace:{ALIAS}"),
            alias: ALIAS.to_string(),
            provider_id: "p_namespace".to_string(),
            auth: RouteAuth::Bearer,
            oauth_bearer: false,
            oauth_preset_id: None,
            extra_headers: Vec::new(),
            session_fallback: None,
            account_id: None,
            upstream_flavor: None,
        },
    );
    snap.strict_unknown = false;
    st.swap_snapshot(snap);
    st
}

fn client() -> reqwest::Client {
    reqwest::Client::builder().no_proxy().build().unwrap()
}

fn responses_url(port: u16) -> String {
    format!("http://127.0.0.1:{port}/v1/responses")
}

fn namespace_group(namespace: &str) -> Value {
    json!({
        "type": "namespace",
        "name": namespace,
        "tools": [{"type": "function", "name": "js", "parameters": {"type": "object"}}],
    })
}

fn request_with_namespace(namespace: &str, stream: bool) -> Value {
    json!({
        "model": format!("kaya/{ALIAS}"),
        "stream": stream,
        "input": "hi",
        "tools": [namespace_group(namespace)],
    })
}

/// 本地 SSE 解析器(不引用 `server.rs` 私有测试 helper)。
fn sse_events_of(text: &str) -> Vec<(String, Value)> {
    let normalized = text.replace("\r\n", "\n");
    let mut out = Vec::new();
    for event in normalized.split("\n\n") {
        let mut event_name = None;
        let mut data_lines = Vec::new();
        for line in event.lines() {
            if let Some(value) = line.strip_prefix("event:") {
                event_name = Some(value.trim().to_string());
            } else if let Some(value) = line.strip_prefix("data:") {
                data_lines.push(value.strip_prefix(' ').unwrap_or(value));
            }
        }
        if data_lines.is_empty() {
            continue;
        }
        let data = data_lines.join("\n");
        if data == "[DONE]" {
            continue;
        }
        let payload: Value = serde_json::from_str(&data).expect("待断言 SSE data 必须是 JSON");
        let name = event_name
            .or_else(|| payload["type"].as_str().map(str::to_string))
            .expect("SSE 需要 event 或 payload.type");
        out.push((name, payload));
    }
    out
}

fn chat_sse(chunks: &[Value]) -> Vec<u8> {
    let mut out = String::new();
    for chunk in chunks {
        out.push_str("data: ");
        out.push_str(&serde_json::to_string(chunk).unwrap());
        out.push_str("\n\n");
    }
    out.push_str("data: [DONE]\n\n");
    out.into_bytes()
}

fn tool_call_chunks(alias: &str) -> Vec<u8> {
    chat_sse(&[
        json!({
            "id": "chat_1", "object": "chat.completion.chunk",
            "choices": [{"index": 0, "delta": {"role": "assistant", "tool_calls": [{
                "index": 0, "id": "c1", "type": "function",
                "function": {"name": alias, "arguments": "{\"text\":"}
            }]}}],
        }),
        json!({
            "id": "chat_1", "object": "chat.completion.chunk",
            "choices": [{"index": 0, "delta": {"tool_calls": [
                {"index": 0, "function": {"arguments": "\"fixture\"}"}}
            ]}}],
        }),
        json!({
            "id": "chat_1", "object": "chat.completion.chunk",
            "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}],
            "usage": {"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5},
        }),
    ])
}

fn tool_call_completion(alias: &str) -> Value {
    json!({
        "id": "chat_ns", "object": "chat.completion", "created": 1,
        "model": UPSTREAM_MODEL,
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": null, "tool_calls": [{
                "id": "c1", "type": "function",
                "function": {"name": alias, "arguments": "{\"text\":\"fixture\"}"}
            }]},
            "finish_reason": "tool_calls",
        }],
        "usage": {"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5},
    })
}

fn text_completion(text: &str) -> Value {
    json!({
        "id": "chat_done", "object": "chat.completion", "created": 2,
        "model": UPSTREAM_MODEL,
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": text},
            "finish_reason": "stop",
        }],
        "usage": {"prompt_tokens": 4, "completion_tokens": 1, "total_tokens": 5},
    })
}

fn tool_alias_from_upstream_body(body: &[u8]) -> String {
    let body: Value = serde_json::from_slice(body).expect("上游 body 必须是 JSON");
    body["tools"][0]["function"]["name"]
        .as_str()
        .expect("上游 tools[0].function.name 必须是字符串")
        .to_string()
}

async fn upstream_requests(upstream: &MockServer) -> Vec<wiremock::Request> {
    upstream.received_requests().await.unwrap()
}

// ── 流式 ─────────────────────────────────────────────────────────────

#[tokio::test]
async fn streamed_codex_namespaced_tool_round_trips_through_gateway() {
    let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(tool_call_chunks(CUA_JS_ALIAS), "text/event-stream"),
        )
        .expect(1)
        .mount(&upstream)
        .await;
    let gateway = serve(state(&upstream), 0).await.expect("serve 应成功");

    let resp = client()
        .post(responses_url(gateway.port))
        .header("authorization", format!("Bearer {TOKEN}"))
        .json(&request_with_namespace(CUA_NAMESPACE, true))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let requests = upstream_requests(&upstream).await;
    assert_eq!(requests.len(), 1);
    let upstream_body: Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert_eq!(upstream_body["model"], UPSTREAM_MODEL);
    assert_eq!(upstream_body["tools"][0]["function"]["name"], CUA_JS_ALIAS);
    assert!(upstream_body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .all(|tool| tool["type"] == "function"));

    let text = resp.text().await.unwrap();
    gateway.stop().await;
    let events = sse_events_of(&text);
    let (name, completed) = events.last().unwrap();
    assert_eq!(name, "response.completed", "{text}");
    assert_eq!(completed["response"]["output"][0]["name"], "js");
    assert_eq!(
        completed["response"]["output"][0]["namespace"],
        CUA_NAMESPACE
    );
    assert_eq!(completed["response"]["output"][0]["call_id"], "c1");
    assert!(
        !text.contains(CUA_JS_ALIAS),
        "回程不得泄露 Chat 别名: {text}"
    );
}

// ── 非流式 ───────────────────────────────────────────────────────────

#[tokio::test]
async fn non_streamed_codex_namespaced_tool_round_trips_through_gateway() {
    let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(tool_call_completion(CUA_JS_ALIAS)))
        .expect(1)
        .mount(&upstream)
        .await;
    let gateway = serve(state(&upstream), 0).await.expect("serve 应成功");

    let resp = client()
        .post(responses_url(gateway.port))
        .header("authorization", format!("Bearer {TOKEN}"))
        .json(&request_with_namespace(CUA_NAMESPACE, false))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let requests = upstream_requests(&upstream).await;
    assert_eq!(requests.len(), 1);
    assert_eq!(
        tool_alias_from_upstream_body(&requests[0].body),
        CUA_JS_ALIAS
    );

    let body: Value = resp.json().await.unwrap();
    gateway.stop().await;
    let item = &body["output"][0];
    assert_eq!(item["type"], "function_call");
    assert_eq!(item["name"], "js");
    assert_eq!(item["namespace"], CUA_NAMESPACE);
    assert_eq!(item["call_id"], "c1");
    assert_eq!(item["arguments"], "{\"text\":\"fixture\"}");
    assert!(
        !serde_json::to_string(&body).unwrap().contains(CUA_JS_ALIAS),
        "回程不得泄露 Chat 别名: {body}"
    );
}

// ── 第二轮历史 ───────────────────────────────────────────────────────

#[tokio::test]
async fn second_round_history_uses_alias_and_pairs_tool_result_by_call_id() {
    let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(|req: &wiremock::Request| {
            let body: Value = serde_json::from_slice(&req.body).unwrap();
            let has_tool_result = body["messages"]
                .as_array()
                .is_some_and(|messages| messages.iter().any(|m| m["role"] == "tool"));
            if has_tool_result {
                ResponseTemplate::new(200).set_body_json(text_completion("done"))
            } else {
                ResponseTemplate::new(200).set_body_json(tool_call_completion(CUA_JS_ALIAS))
            }
        })
        .expect(2)
        .mount(&upstream)
        .await;
    let gateway = serve(state(&upstream), 0).await.expect("serve 应成功");

    // 第一轮:声明 namespaced 工具并拿到工具调用。
    let first = client()
        .post(responses_url(gateway.port))
        .header("authorization", format!("Bearer {TOKEN}"))
        .json(&json!({
            "model": format!("kaya/{ALIAS}"),
            "input": "start",
            "tools": [namespace_group(CUA_NAMESPACE)],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(first.status(), StatusCode::OK);
    let first_body: Value = first.json().await.unwrap();
    let first_item = &first_body["output"][0];
    assert_eq!(first_item["name"], "js");
    assert_eq!(first_item["namespace"], CUA_NAMESPACE);
    assert_eq!(first_item["call_id"], "c1");

    // 第二轮:把上一轮的工具调用与结果作为历史送回。
    let second = client()
        .post(responses_url(gateway.port))
        .header("authorization", format!("Bearer {TOKEN}"))
        .json(&json!({
            "model": format!("kaya/{ALIAS}"),
            "tools": [namespace_group(CUA_NAMESPACE)],
            "input": [
                {"role": "user", "content": "continue"},
                {"type": "function_call", "call_id": "c1", "namespace": CUA_NAMESPACE,
                 "name": "js", "arguments": "{\"text\":\"fixture\"}"},
                {"type": "function_call_output", "call_id": "c1",
                 "namespace": CUA_NAMESPACE, "output": "fixture result"},
            ],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(second.status(), StatusCode::OK);
    let second_body: Value = second.json().await.unwrap();
    gateway.stop().await;
    assert_eq!(second_body["status"], "completed");
    assert_eq!(second_body["output"][0]["type"], "message");
    assert_eq!(second_body["output"][0]["content"][0]["text"], "done");

    let requests = upstream_requests(&upstream).await;
    assert_eq!(requests.len(), 2);
    let history: Value = serde_json::from_slice(&requests[1].body).unwrap();
    assert_eq!(history["tools"][0]["function"]["name"], CUA_JS_ALIAS);
    let messages = history["messages"].as_array().unwrap();
    let assistant = messages
        .iter()
        .find(|m| m["role"] == "assistant")
        .expect("历史必须包含带 tool_calls 的 assistant 轮");
    assert_eq!(assistant["tool_calls"][0]["id"], "c1");
    assert_eq!(assistant["tool_calls"][0]["function"]["name"], CUA_JS_ALIAS);
    assert_eq!(
        assistant["tool_calls"][0]["function"]["arguments"],
        "{\"text\":\"fixture\"}"
    );
    let tool = messages
        .iter()
        .find(|m| m["role"] == "tool")
        .expect("历史必须按 call_id 回送工具结果");
    assert_eq!(tool["tool_call_id"], "c1");
    assert_eq!(tool["content"], "fixture result");
    assert!(
        !String::from_utf8_lossy(&requests[1].body).contains("namespace"),
        "上游历史不得残留 namespace 字段"
    );
}

// ── 并发隔离 ─────────────────────────────────────────────────────────

#[tokio::test]
async fn concurrent_codex_requests_do_not_share_namespace_maps() {
    let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(|req: &wiremock::Request| {
            let alias = tool_alias_from_upstream_body(&req.body);
            ResponseTemplate::new(200).set_body_json(tool_call_completion(&alias))
        })
        .expect(2)
        .mount(&upstream)
        .await;
    let gateway = serve(state(&upstream), 0).await.expect("serve 应成功");

    let send = |namespace: &'static str| {
        let client = client();
        let port = gateway.port;
        async move {
            client
                .post(responses_url(port))
                .header("authorization", format!("Bearer {TOKEN}"))
                .json(&request_with_namespace(namespace, false))
                .send()
                .await
                .unwrap()
                .json::<Value>()
                .await
                .unwrap()
        }
    };
    let (cua, fixture) = tokio::join!(send(CUA_NAMESPACE), send(FIXTURE_NAMESPACE));
    gateway.stop().await;

    assert_eq!(cua["output"][0]["name"], "js");
    assert_eq!(cua["output"][0]["namespace"], CUA_NAMESPACE);
    assert_eq!(fixture["output"][0]["name"], "js");
    assert_eq!(fixture["output"][0]["namespace"], FIXTURE_NAMESPACE);

    let requests = upstream_requests(&upstream).await;
    assert_eq!(requests.len(), 2);
    let aliases: Vec<String> = requests
        .iter()
        .map(|request| tool_alias_from_upstream_body(&request.body))
        .collect();
    assert!(aliases.contains(&CUA_JS_ALIAS.to_string()));
    assert!(aliases.contains(&FIXTURE_JS_ALIAS.to_string()));
}

// ── 显式整组选择 / 嵌套 custom / 别名冲突:零上游 ───────────────────

#[tokio::test]
async fn rejected_namespace_shapes_never_reach_upstream() {
    let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
    let upstream = MockServer::start().await;
    let gateway = serve(state(&upstream), 0).await.expect("serve 应成功");
    let cases = [
        (
            "显式整组 namespace 选择",
            json!({
                "model": format!("kaya/{ALIAS}"),
                "input": "hi",
                "tools": [namespace_group(CUA_NAMESPACE)],
                "tool_choice": {"type": "namespace", "name": CUA_NAMESPACE},
            }),
        ),
        (
            "namespace 内嵌套 custom 工具",
            json!({
                "model": format!("kaya/{ALIAS}"),
                "input": "hi",
                "tools": [{
                    "type": "namespace", "name": CUA_NAMESPACE,
                    "tools": [{"type": "custom", "name": "apply_patch"}],
                }],
            }),
        ),
        (
            "默认名与 namespace 别名冲突",
            json!({
                "model": format!("kaya/{ALIAS}"),
                "input": "hi",
                "tools": [
                    {"type": "function", "name": CUA_JS_ALIAS,
                     "parameters": {"type": "object"}},
                    namespace_group(CUA_NAMESPACE),
                ],
            }),
        ),
        (
            "tool_choice 指向未声明的 namespaced 工具",
            json!({
                "model": format!("kaya/{ALIAS}"),
                "input": "hi",
                "tools": [namespace_group(CUA_NAMESPACE)],
                "tool_choice": {
                    "type": "function",
                    "function": {"name": "js", "namespace": "mcp__other"},
                },
            }),
        ),
        (
            "历史 function_call 的 namespace 非字符串",
            json!({
                "model": format!("kaya/{ALIAS}"),
                "tools": [namespace_group(CUA_NAMESPACE)],
                "input": [
                    {"role": "user", "content": "hi"},
                    {"type": "function_call", "call_id": "c1", "namespace": 7,
                     "name": "js", "arguments": "{}"},
                ],
            }),
        ),
    ];

    // 先收齐所有响应、停掉监听器,再统一断言:断言失败不留活监听。
    let mut outcomes = Vec::with_capacity(cases.len());
    for (label, body) in cases {
        let resp = client()
            .post(responses_url(gateway.port))
            .header("authorization", format!("Bearer {TOKEN}"))
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = resp.status();
        let error: Value = resp.json().await.unwrap();
        outcomes.push((label, status, error));
    }
    gateway.stop().await;
    for (label, status, error) in outcomes {
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{label}");
        assert_eq!(
            error["error"]["code"], "kaya_gateway_adapter_failed",
            "{label}: {error}"
        );
    }
    assert!(
        upstream_requests(&upstream).await.is_empty(),
        "所有拒绝 shape 必须零上游"
    );
}

// ── 真实 Codex + 合成 MCP(显式门控) ───────────────────────────────
//
// 真实 `codex exec` 走真 `serve`,上游是本机 wiremock Chat SSE。合成 MCP 的
// 两个服务名精确 `cua_repl` / `fixture_tools`,都暴露同名 `js` —— 同名不同
// namespace 一旦串扰,两个 temp marker 的行内容会立刻对不上。默认只打印
// skip;仅 macOS + `KAYA_LIVE_AGENT_TESTS=1` 启动真实 CLI。

const LIVE_FLAG: &str = "KAYA_LIVE_AGENT_TESTS";
/// 第一轮 Chat SSE 里两个工具调用的 call_id(第二轮按它们配对结果)。
const CALL_CUA: &str = "call_cua_alpha";
const CALL_FIXTURE: &str = "call_fix_beta";

fn live_enabled() -> bool {
    cfg!(target_os = "macos") && std::env::var(LIVE_FLAG).as_deref() == Ok("1")
}

/// 第一轮:两个**不同 namespace 的同名工具**调用,别名是固定测试常量。
fn namespaced_tool_call_chunks() -> Vec<u8> {
    chat_sse(&[
        json!({
            "id": "chat_ns", "object": "chat.completion.chunk",
            "choices": [{"index": 0, "delta": {"role": "assistant", "tool_calls": [{
                "index": 0, "id": CALL_CUA, "type": "function",
                "function": {"name": CUA_JS_ALIAS, "arguments": "{\"text\":"}
            }]}}],
        }),
        json!({
            "id": "chat_ns", "object": "chat.completion.chunk",
            "choices": [{"index": 0, "delta": {"tool_calls": [
                {"index": 0, "function": {"arguments": "\"alpha\"}"}}
            ]}}],
        }),
        json!({
            "id": "chat_ns", "object": "chat.completion.chunk",
            "choices": [{"index": 0, "delta": {"tool_calls": [{
                "index": 1, "id": CALL_FIXTURE, "type": "function",
                "function": {"name": FIXTURE_JS_ALIAS, "arguments": "{\"text\":\"beta\"}"}
            }]}}],
        }),
        json!({
            "id": "chat_ns", "object": "chat.completion.chunk",
            "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}],
            "usage": {"prompt_tokens": 10, "completion_tokens": 4, "total_tokens": 14},
        }),
    ])
}

/// 第二轮:纯文本终局。
fn live_text_chunks(text: &str) -> Vec<u8> {
    chat_sse(&[
        json!({
            "id": "chat_done", "object": "chat.completion.chunk",
            "choices": [{"index": 0, "delta": {"role": "assistant", "content": text}}],
        }),
        json!({
            "id": "chat_done", "object": "chat.completion.chunk",
            "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 20, "completion_tokens": 2, "total_tokens": 22},
        }),
    ])
}

/// 测试显式生成的 codex 配置(严格 TOML 转义;绝不复制真实 `~/.codex`)。
///
/// `tools.js.approval_mode = "approve"` 只对本测试的**合成 fixture 工具**
/// 生效:`codex exec` 的审批策略固定为 `never`,真实 0.169.0 实测不配置时
/// MCP 调用会被 "MCP tool call requires approval, but approval policy is
/// never" 直接拒绝、零 marker。`-s read-only` 与其余配置保持最小面。
fn live_codex_config(
    gateway_port: u16,
    node: &std::path::Path,
    script: &std::path::Path,
    cua_marker: &std::path::Path,
    fixture_marker: &std::path::Path,
) -> String {
    let mut provider = toml::Table::new();
    provider.insert("name".into(), toml::Value::String("fixture".into()));
    provider.insert(
        "base_url".into(),
        toml::Value::String(format!("http://127.0.0.1:{gateway_port}")),
    );
    provider.insert("wire_api".into(), toml::Value::String("responses".into()));
    provider.insert(
        "experimental_bearer_token".into(),
        toml::Value::String(TOKEN.into()),
    );
    let mut providers = toml::Table::new();
    providers.insert("fixture".into(), toml::Value::Table(provider));

    let mut servers = toml::Table::new();
    for (id, marker) in [("cua_repl", cua_marker), ("fixture_tools", fixture_marker)] {
        let mut server = toml::Table::new();
        server.insert(
            "command".into(),
            toml::Value::String(node.to_string_lossy().into()),
        );
        server.insert(
            "args".into(),
            toml::Value::Array(vec![toml::Value::String(script.to_string_lossy().into())]),
        );
        server.insert("startup_timeout_sec".into(), toml::Value::Integer(30));
        let mut env = toml::Table::new();
        env.insert("FIXTURE_MCP_ID".into(), toml::Value::String(id.into()));
        env.insert(
            "FIXTURE_MCP_MARKER".into(),
            toml::Value::String(marker.to_string_lossy().into()),
        );
        server.insert("env".into(), toml::Value::Table(env));
        let mut tool = toml::Table::new();
        tool.insert(
            "approval_mode".into(),
            toml::Value::String("approve".into()),
        );
        let mut tools = toml::Table::new();
        tools.insert("js".into(), toml::Value::Table(tool));
        server.insert("tools".into(), toml::Value::Table(tools));
        servers.insert(id.into(), toml::Value::Table(server));
    }

    let mut top = toml::Table::new();
    top.insert("model".into(), toml::Value::String(format!("kaya/{ALIAS}")));
    top.insert(
        "model_provider".into(),
        toml::Value::String("fixture".into()),
    );
    top.insert("model_context_window".into(), toml::Value::Integer(262144));
    top.insert("model_providers".into(), toml::Value::Table(providers));
    top.insert("mcp_servers".into(), toml::Value::Table(servers));
    toml::to_string_pretty(&top).expect("序列化 codex 配置")
}

/// 任意层级出现 `key` 对象键(不用字符串包含,避免正文误伤)。
fn contains_json_key(value: &Value, key: &str) -> bool {
    match value {
        Value::Object(map) => {
            map.contains_key(key) || map.values().any(|value| contains_json_key(value, key))
        }
        Value::Array(items) => items.iter().any(|value| contains_json_key(value, key)),
        _ => false,
    }
}

fn marker_lines(path: &std::path::Path) -> Vec<String> {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(str::to_string)
        .collect()
}

/// 只按**本次 temp 脚本绝对路径**清理残留 MCP 进程（正常退出时为空操作）。
///
/// `pgrep -f` 只用于取候选（固定脚本名，不含 regex 元字符）；命中后先读该
/// PID 的真实命令行，逐字包含本次脚本绝对路径才允许 `kill -9`，其余一律
/// 跳过并报告。路径不直接作为 pgrep ERE，避免 `.` 等元字符误匹配。
/// macOS 上 `/var` 与 `/private/var` 是同一目录的两种写法，`ps` 可能报告
/// 规范化后的形态，因此额外用 `canonicalize` 的形态参与精确包含比对；
/// 匹配失败仍宁可跳过。
fn cleanup_fixture_processes(script: &std::path::Path) {
    let mut needles = vec![script.to_string_lossy().to_string()];
    if let Ok(canonical) = std::fs::canonicalize(script) {
        let canonical = canonical.to_string_lossy().to_string();
        if !needles.contains(&canonical) {
            needles.push(canonical);
        }
    }
    let Ok(output) = std::process::Command::new("pgrep")
        .args(["-f", "codex_namespace_mcp.mjs"])
        .output()
    else {
        return;
    };
    let mut killed: Vec<String> = Vec::new();
    let mut skipped: Vec<String> = Vec::new();
    for pid in String::from_utf8_lossy(&output.stdout).split_whitespace() {
        let Ok(cmdline) = std::process::Command::new("ps")
            .args(["-p", pid, "-o", "command="])
            .output()
        else {
            skipped.push(format!("{pid}:ps-failed"));
            continue;
        };
        let cmdline = String::from_utf8_lossy(&cmdline.stdout);
        if !needles.iter().any(|needle| cmdline.contains(needle)) {
            skipped.push(format!("{pid}:not-this-fixture"));
            continue;
        }
        let killed_ok = std::process::Command::new("kill")
            .args(["-9", pid])
            .status()
            .is_ok_and(|status| status.success());
        if killed_ok {
            killed.push(pid.to_string());
        } else {
            skipped.push(format!("{pid}:kill-failed"));
        }
    }
    if !killed.is_empty() || !skipped.is_empty() {
        eprintln!("fixture cleanup: killed={killed:?} skipped={skipped:?}");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn codex_namespace_mcp_live_round_trip() {
    if !live_enabled() {
        eprintln!("跳过:仅 macOS 且 KAYA_LIVE_AGENT_TESTS=1 执行真实 Codex namespace 验收");
        return;
    }
    let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();

    let node = crate::agents::detect::find_on_path("node")
        .expect("live 环境要求 node 可用(augmented PATH)");
    let codex = crate::agents::detect::find_on_path("codex")
        .expect("live 环境要求 codex 0.169.0 可用(augmented PATH)");

    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("home");
    let codex_home = dir.path().join("codex-home");
    std::fs::create_dir_all(&home).expect("创建 temp HOME");
    std::fs::create_dir_all(&codex_home).expect("创建 temp CODEX_HOME");
    let script = dir.path().join("codex_namespace_mcp.mjs");
    std::fs::write(&script, include_str!("codex_namespace_mcp.mjs")).expect("写合成 MCP 脚本");
    let cua_marker = dir.path().join("cua.marker");
    let fixture_marker = dir.path().join("fixture.marker");

    let upstream = MockServer::start().await;
    let rounds = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&rounds);
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(move |_request: &wiremock::Request| {
            if counter.fetch_add(1, Ordering::SeqCst) == 0 {
                ResponseTemplate::new(200)
                    .set_body_raw(namespaced_tool_call_chunks(), "text/event-stream")
            } else {
                ResponseTemplate::new(200)
                    .set_body_raw(live_text_chunks("namespace-ok"), "text/event-stream")
            }
        })
        .expect(2)
        .mount(&upstream)
        .await;
    let gateway = serve(state(&upstream), 0).await.expect("serve 应成功");

    let config = live_codex_config(gateway.port, &node, &script, &cua_marker, &fixture_marker);
    std::fs::write(codex_home.join("config.toml"), config).expect("写 temp config.toml");

    // `env_clear` + 最小环境:不继承真实用户的 provider 凭据 / KAYA / codex 状态。
    // 它只是**环境裁剪**,不是网络沙箱 —— 隔离证据另由 temp CODEX_HOME 的
    // 插件落盘断言给出(见下),不宣称阻断一切网络。
    let login = std::env::var("USER").unwrap_or_else(|_| "kaya-live".to_string());
    // 有界记录真实 CLI 版本(只跑 `--version`;超时/失败记为 unknown)。
    let mut version_command = tokio::process::Command::new(&codex);
    version_command
        .arg("--version")
        .env_clear()
        .env("HOME", &home)
        .env("PATH", crate::agents::detect::augmented_path())
        .env("NO_COLOR", "1")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let version = tokio::time::timeout(Duration::from_secs(10), version_command.output())
        .await
        .ok()
        .and_then(Result::ok)
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| "unknown".to_string());
    let mut command = tokio::process::Command::new(&codex);
    command
        .args([
            "exec",
            "--ephemeral",
            "--skip-git-repo-check",
            "-s",
            "read-only",
        ])
        .arg("call the js tool in both servers with text alpha and beta")
        .current_dir(dir.path())
        .env_clear()
        .env("HOME", &home)
        .env("CODEX_HOME", &codex_home)
        .env("PATH", crate::agents::detect::augmented_path())
        .env("TMPDIR", dir.path())
        .env("RUST_LOG", "error")
        .env("NO_COLOR", "1")
        .env("LANG", "en_US.UTF-8")
        .env("SHELL", "/bin/zsh")
        .env("USER", &login)
        .env("LOGNAME", &login)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);

    let outcome = tokio::time::timeout(Duration::from_secs(180), command.output()).await;
    // 超时/失败也先清理:node fixture 以本 tempdir 脚本绝对路径唯一标识。
    cleanup_fixture_processes(&script);
    gateway.stop().await;

    let output = match outcome {
        Ok(result) => result.expect("启动真实 codex 失败"),
        Err(_) => panic!("真实 codex 180s 未退出;已终止并清理本次 MCP 子进程"),
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "codex 退出码 {:?}\nstdout:\n{stdout}\nstderr:\n{stderr}",
        output.status.code()
    );
    assert!(
        stdout.contains("namespace-ok"),
        "codex 最终输出缺 namespace-ok\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );

    // 两个 MCP 各恰好一次,同名 `js` 按各自 namespace 路由,内容不串。
    let cua_calls = marker_lines(&cua_marker);
    let fixture_calls = marker_lines(&fixture_marker);
    assert_eq!(
        cua_calls,
        vec!["cua_repl:alpha".to_string()],
        "cua_repl 必须恰好被调用一次\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert_eq!(
        fixture_calls,
        vec!["fixture_tools:beta".to_string()],
        "fixture_tools 必须恰好被调用一次\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );

    // 隔离证据:合成 fixture 不依赖插件,本次 temp CODEX_HOME 不得留下任何
    // 已落盘插件(目录不存在或为空)。这只是"本 run 无插件落盘证据",
    // `env_clear` 不是网络沙箱,不据此宣称阻断一切网络。
    // 只有 NotFound 才等价于 0;权限 / IO / 枚举中途错误必须 panic,
    // 不能把读失败当成"没有插件"。
    let plugins_dir = codex_home.join("plugins");
    let plugin_entries = match std::fs::read_dir(&plugins_dir) {
        Ok(entries) => entries
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<Result<Vec<_>, _>>()
            .unwrap_or_else(|err| {
                panic!("枚举 temp CODEX_HOME plugins 目录失败: {err}: {plugins_dir:?}")
            })
            .len(),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => 0,
        Err(err) => panic!("读取 temp CODEX_HOME plugins 目录失败: {err}: {plugins_dir:?}"),
    };
    assert_eq!(
        plugin_entries, 0,
        "temp CODEX_HOME 不得落盘插件({plugin_entries} 项): {plugins_dir:?}"
    );

    let requests = upstream_requests(&upstream).await;
    assert_eq!(
        requests.len(),
        2,
        "上游必须恰好两次请求(实际 {})\nstdout:\n{stdout}\nstderr:\n{stderr}",
        requests.len()
    );

    // 第一轮:两个固定别名都已展平,wire 上没有任何 namespace 声明。
    let first: Value = serde_json::from_slice(&requests[0].body).expect("第一轮上游 body 是 JSON");
    let tools = first["tools"].as_array().expect("第一轮 tools 是数组");
    assert!(
        tools.iter().all(|tool| tool["type"] == "function"),
        "上游不得收到 namespace 工具组: {first}"
    );
    let names: Vec<String> = tools
        .iter()
        .filter_map(|tool| tool["function"]["name"].as_str())
        .map(str::to_string)
        .collect();
    assert_eq!(
        names
            .iter()
            .filter(|name| name.as_str() == CUA_JS_ALIAS)
            .count(),
        1,
        "第一轮 tools 必须含一个 cua_repl/js 固定别名: {names:?}"
    );
    assert_eq!(
        names
            .iter()
            .filter(|name| name.as_str() == FIXTURE_JS_ALIAS)
            .count(),
        1,
        "第一轮 tools 必须含一个 fixture_tools/js 固定别名: {names:?}"
    );
    assert!(
        !contains_json_key(&first, "namespace"),
        "上游请求不得残留 namespace 字段: {first}"
    );

    // 第二轮:历史用同一别名 + 原 call_id 配对,并带回各自 fixture 结果。
    let second: Value = serde_json::from_slice(&requests[1].body).expect("第二轮上游 body 是 JSON");
    let messages = second["messages"]
        .as_array()
        .expect("第二轮 messages 是数组");
    let assistant = messages
        .iter()
        .find(|message| message["role"] == "assistant" && message.get("tool_calls").is_some())
        .expect("第二轮历史必须含带 tool_calls 的 assistant 轮");
    let calls = assistant["tool_calls"]
        .as_array()
        .expect("tool_calls 是数组");
    assert_eq!(
        calls.len(),
        2,
        "第二轮 assistant 应携带两个工具调用: {assistant}"
    );
    for (call_id, alias) in [(CALL_CUA, CUA_JS_ALIAS), (CALL_FIXTURE, FIXTURE_JS_ALIAS)] {
        let call = calls
            .iter()
            .find(|call| call["id"] == call_id)
            .unwrap_or_else(|| panic!("assistant 历史缺 {call_id}: {assistant}"));
        assert_eq!(
            call["function"]["name"], alias,
            "{call_id} 必须使用固定别名"
        );
    }
    let tool_messages: Vec<&Value> = messages
        .iter()
        .filter(|message| message["role"] == "tool")
        .collect();
    assert_eq!(
        tool_messages.len(),
        2,
        "两个工具结果必须按 call_id 各回送一次"
    );
    for (call_id, expected) in [
        (CALL_CUA, "fixture:cua_repl:alpha"),
        (CALL_FIXTURE, "fixture:fixture_tools:beta"),
    ] {
        let message = tool_messages
            .iter()
            .find(|message| message["tool_call_id"] == call_id)
            .unwrap_or_else(|| panic!("历史缺 {call_id} 的 tool 结果: {messages:?}"));
        let content = message["content"].as_str().unwrap_or_default();
        assert!(
            content.contains(expected),
            "{call_id} 的工具结果应含 {expected}: {content}"
        );
    }
    assert!(
        !contains_json_key(&second, "namespace"),
        "上游历史不得残留 namespace 字段: {second}"
    );

    eprintln!(
        "真实 Codex namespace 验收:version={version},codex exit={:?},上游轮次={},cua marker={:?},fixture marker={:?},temp plugins={plugin_entries}",
        output.status.code(),
        requests.len(),
        cua_calls,
        fixture_calls
    );
}
