// crates/kaya-core/src/llm/yunhou_chat.rs
//
// YunhouChatProvider — LLMClient implementation that talks to the
// Built-in cloud `POST /chat` proxy endpoint.
//
// The proxy authenticates with the user's yunhou JWT (NOT a personal LLM
// key), checks the subscription entitlement server-side, and relays the
// request to DeepSeek with yunhou's own API key. The upstream SSE stream is
// relayed verbatim, so tool calls (`tools`) and thinking mode survive the
// round-trip: the provider sends `tools`(原样透传)与
// `thinking_enabled`(服务端转换为 DeepSeek `thinking: {"type":"enabled"}`)
// 当 ChatRequest 请求它们时。
//
// Server contract:
//   - POST {base}/chat, `Authorization: Bearer <access_token>`
//   - body: `{ session_id?, messages: [{role, content, reasoning_content?, tool_calls?, tool_call_id?}], tools?, thinking_enabled? }`
//   - limits: 1–20 messages,非 system 每条 ≤4 MiB(服务端)、system 单独
//     ≤24576 bytes、total ≤4 MiB
//     (服务端按 UTF-8 字节 `len()` 计;本文件裁剪也按字节口径。
//     v1.2.3: per-msg 8000 → 32768, total 65536 → 262144;
//     2026-09-30 R6 上下文解锁(cn-staging):per-msg 32768 → 客户端
//     1 MiB(服务端 4 MiB,server ≥ client 不变量,理由见
//     MAX_MESSAGE_BYTES 注释), total 262144 → 4 MiB),
//     tools count ≤16 / total ≤32 KiB
//   - 200 → `text/event-stream`, OpenAI-compatible `data:` chunks + `[DONE]`
//   - non-2xx (before stream) → JSON `{"code", "data": null, "message"}`
//
// Message conversion: the proxy accepts OpenAI-native system/user/assistant/
// tool roles. kaya history's Tool-role messages (tool results) map to
// role=tool with tool_call_id; assistant tool_calls map to the native
// tool_calls field. Both stay structured so the DeepSeek context is faithful
// AND the model never sees a text-formatted `[tool call: ...]` annotation in
// history (which it would mimic on the next turn, breaking tool calling).
// Structured passthrough requires OpenAI pairing invariants, so after
// trim_for_proxy the history goes through repair_tool_pairing (2026-08-05
// review): orphan tool messages (trim cut their assistant; or legacy
// history with tool_call_id=None) are dropped and unanswered tool_calls
// are stripped — both shapes 400 on DeepSeek otherwise.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use async_trait::async_trait;
use futures::{Stream, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

use super::client::{sanitize_upstream_message, ChatRequest, LLMClient, LlmError};
#[cfg(any(test, feature = "test-helpers"))]
use super::provider::PreSendHook;
use super::provider::{aborted_stream, wait_abort_true, PreSendCheck};
use super::types::{FinishReason, Message, Role, StreamEvent, ToolDefinition};

// ─── Provider ──────────────────────────────────────────────────────────────

/// LLMClient for the cloud `/chat` proxy.
///
/// `base_url` is the yunhou origin (e.g. `https://yunhouai.com`); the
/// proxy path `/chat` is appended here. `access_token` is the user's
/// yunhou JWT — the caller (llm_chat) refreshes it before each turn
/// (yunhou access tokens expire after 15 minutes).
pub struct YunhouChatProvider {
    base_url: String,
    endpoint_path: &'static str,
    /// token 来源:固定串(测试/无 AuthState 的调用方)或注入的刷新器。
    /// 2026-08-04 review 修复:不再把 access_token 冻结在构造时 ——
    /// agent 工具循环每轮 stream_chat 都重新取一次 token(刷新器经
    /// chat_access_token 的 10min 内存缓存,冷时一次网络 refresh),彻底
    /// 消除「长多步循环跨越 JWT 15min TTL → 中途 401 → 整轮 abort」。
    token_source: TokenSource,
    /// 内置模型选择器(2026-09-28,model picker):用户显式选择的目录模型
    /// id;None = 「跟随默认」(请求体不出现 model 字段,服务端默认模型
    /// 生效 —— 灰度/运营切换才能穿透,见需求文档 §3.2:不允许把当前默认
    /// 模型的 id 显式钉住)。provider 每回合重建,该值随回合更新。
    model: Option<String>,
    /// 发包前同步末检（第一跳与 401 重放跳的取令牌前后均执行）。
    pre_send_check: Option<PreSendCheck>,
    /// 仅测试 / test-helpers 注入的发包前异步钩子。
    #[cfg(any(test, feature = "test-helpers"))]
    pre_send_hook: Option<PreSendHook>,
}

/// access_token 刷新器(2026-08-04 review):kaya-core 保持 Tauri-free,
/// 刷新逻辑(chat_access_token → /auth/refresh)在 src-tauri,由 llm_commands
/// 注入闭包。返回 Err 文本带 `entitlement:` 前缀时,前端按登录引导处理。
/// W5(2026-08-25)加 force 参数:
/// false = 走 10min 内存缓存(常规路径);true = 绕过缓存强制
/// /auth/refresh(401 重放路径 —— 服务端提前作废 JWT 时缓存 token
/// 已死,必须拿新签发的)。
pub type TokenRefresher =
    Arc<dyn Fn(bool) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send>> + Send + Sync>;

enum TokenSource {
    /// 固定 access_token(测试 / CLI 无 AuthState)。
    Fixed(String),
    /// 每次 stream_chat 前调用刷新器取 fresh token。
    Refreshing(TokenRefresher),
}

impl YunhouChatProvider {
    /// 固定 token 构造(测试 / 无 AuthState 的调用方)。
    pub fn new(base_url: String, access_token: String) -> Self {
        Self {
            base_url,
            endpoint_path: "/chat",
            token_source: TokenSource::Fixed(access_token),
            model: None,
            pre_send_check: None,
            #[cfg(any(test, feature = "test-helpers"))]
            pre_send_hook: None,
        }
    }

    /// 注入刷新器:每次 stream_chat 前取 fresh token(2026-08-04 review)。
    pub fn new_refreshing(base_url: String, refresher: TokenRefresher) -> Self {
        Self {
            base_url,
            endpoint_path: "/chat",
            token_source: TokenSource::Refreshing(refresher),
            model: None,
            pre_send_check: None,
            #[cfg(any(test, feature = "test-helpers"))]
            pre_send_hook: None,
        }
    }

    /// 网关模式构造：指向本地网关的受控内部路由 `/_kaya/builtin/chat`，
    /// 仅携带短期 `kayacp_` 能力凭据；真实 yunhou JWT 注入与 401 刷新重放由本地网关完成。
    pub fn new_gateway(gateway_endpoint: std::net::SocketAddr, capability_token: String) -> Self {
        Self {
            base_url: format!("http://{gateway_endpoint}"),
            endpoint_path: crate::gateway::pipeline::BUILTIN_CHAT_GATEWAY_PATH,
            token_source: TokenSource::Fixed(capability_token),
            model: None,
            pre_send_check: None,
            #[cfg(any(test, feature = "test-helpers"))]
            pre_send_hook: None,
        }
    }

    /// 注入发包前同步末检闭包；默认为 None 保持既有调用方不变。
    pub fn with_pre_send_check(mut self, check: Option<PreSendCheck>) -> Self {
        self.pre_send_check = check;
        self
    }

    /// 仅测试 / test-helpers 注入发包前异步钩子。
    #[cfg(any(test, feature = "test-helpers"))]
    pub fn with_pre_send_hook(mut self, hook: Option<PreSendHook>) -> Self {
        self.pre_send_hook = hook;
        self
    }

    /// 设置用户显式选择的内置模型 id(model picker,2026-09-28)。
    /// 空串 / 纯空白归一为 None(=「跟随默认」)——「跟随默认」的
    /// 不变量收口在这一个地方,调用方传什么都不会把空选择钉到 wire 上。
    pub fn with_model_selection(mut self, model: Option<String>) -> Self {
        self.model = model.and_then(|m| {
            let m = m.trim().to_string();
            (!m.is_empty()).then_some(m)
        });
        self
    }

    fn is_gateway_mode(&self) -> bool {
        self.endpoint_path == crate::gateway::pipeline::BUILTIN_CHAT_GATEWAY_PATH
    }

    fn build_client(&self) -> Result<reqwest::Client, String> {
        // 2026-10-30(应用级代理):交给代理感知构造器统一处理。
        // - 用户未启用代理:构造器显式 `.no_proxy()`,与旧行为逐字节一致
        //   (绝不拾取 HTTP(S)_PROXY 环境变量);
        // - 已启用:全部出口经用户配置的代理;
        // - 运行时状态未就绪 / 配置损坏:Err,由 stream_chat fail closed,
        //   绝不静默退回直连。
        // 内置聊天直连与回环网关模式均归属 ProxyScope::Models，避免 direct_scopes=[Models] 时被 ProxyScope::Gateway 不可用误杀。
        crate::net::proxy_reqwest::build_reqwest12_for(
            crate::net::proxy::ProxyScope::Models,
            reqwest::Client::builder().connect_timeout(std::time::Duration::from_secs(10)),
        )
    }
}

// ─── Upstream wire types ──────────────────────────────────────────────────

#[derive(Serialize, Clone, Debug, PartialEq)]
#[serde(untagged)]
enum UpstreamContent {
    Text(String),
    Parts(Vec<Value>),
}

impl UpstreamContent {
    fn is_empty(&self) -> bool {
        match self {
            Self::Text(s) => s.is_empty(),
            Self::Parts(parts) => parts.is_empty(),
        }
    }

    #[cfg(test)]
    fn contains(&self, pat: &str) -> bool {
        match self {
            Self::Text(s) => s.contains(pat),
            Self::Parts(parts) => parts
                .iter()
                .filter_map(|p| p.get("text").and_then(Value::as_str))
                .any(|t| t.contains(pat)),
        }
    }
}

impl PartialEq<&str> for UpstreamContent {
    fn eq(&self, other: &&str) -> bool {
        matches!(self, Self::Text(s) if s == other)
    }
}

impl PartialEq<String> for UpstreamContent {
    fn eq(&self, other: &String) -> bool {
        matches!(self, Self::Text(s) if s == other)
    }
}

#[derive(Serialize)]
struct UpstreamMessage {
    role: String,
    content: UpstreamContent,
    /// thinking 模式下该 assistant 轮的思考链(DeepSeek `reasoning_content`)。
    /// DeepSeek 规则:thinking 模式的历史里,带 tool_calls 的 assistant
    /// 消息在后续轮次必须回传 reasoning_content,否则 400("The
    /// `reasoning_content` in the thinking mode must be passed back to the
    /// API.")——内置模型路径此前漏传,thinking + 工具调用的多轮对话第二轮
    /// 起必失败(2026-09-09 修复;BYOK 路径 openai_compatible.rs 一直透传,
    /// 见其 convert_message_assistant_with_reasoning_keeps_both)。
    /// 仅 assistant 角色填充;DeepSeek 对无 tool_calls 的 assistant 消息
    /// 上的该字段是容忍/忽略语义(BYOK 生产路径已验证),行为对齐 BYOK。
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_content: Option<String>,
    /// assistant 轮发起的工具调用(OpenAI 原生 `tool_calls`)。代理透传
    /// 上游,DeepSeek 据此维持结构化对话(不再需要文本 `[tool call: ...]`
    /// 注解,后者会被模型模仿输出导致工具调用失败)。
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_calls: Option<Vec<UpstreamToolCall>>,
    /// `role == tool` 时,关联的 assistant tool_call id。OpenAI 协议要求
    /// tool 结果消息必须带 `tool_call_id`,DeepSeek 否则 400。
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_call_id: Option<String>,
}

/// OpenAI Chat Completions 的 assistant tool_call 形状。透传上游,代理不解析。
#[derive(Serialize)]
struct UpstreamToolCall {
    id: String,
    #[serde(rename = "type")]
    kind: &'static str, // 恒 "function"
    function: UpstreamToolFunction,
}

#[derive(Serialize)]
struct UpstreamToolFunction {
    name: String,
    /// OpenAI 流式协议口径:arguments 是 JSON 字符串(非对象),由客户端
    /// 把 kaya 的 `Value` args 序列化得到。
    arguments: String,
}

#[derive(Serialize)]
struct ChatBody<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    session_id: Option<&'a str>,
    /// 内置模型选择(2026-09-28):Some(id) = 用户显式选择;None = 跟随
    /// 服务端默认模型(整键省略,omitempty 语义,旧客户端行为不变)。
    /// 服务端硬校验 id ≤64 字符(ChatMaxModelLen)。
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<&'a str>,
    messages: Vec<UpstreamMessage>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<ToolWire<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking_enabled: Option<bool>,
    /// 用量(2026-10-21):恒注入 `{"include_usage": true}`,与 rig(BYOK)
    /// 路径同口径 —— 上游才会在末 chunk 给 usage。真机验收点:yunhou
    /// 代理当前(ChatRequest 无该字段)忽略未知键不报 400,但也不会
    /// 转发给上游;代理补转发后本字段才实际生效(server-first)。
    /// 代理若 400 拒绝该字段,回退为 skip_serializing_if 的 Option 且
    /// 不注入。
    stream_options: StreamOptions,
}

/// OpenAI Chat 流式请求的 `stream_options`(2026-10-21 用量统计)。
#[derive(Serialize)]
struct StreamOptions {
    include_usage: bool,
}

/// OpenAI Chat Completions `tools` 数组元素。kaya 的 `ToolDefinition` 是
/// 扁平 `{name, description, parameters}`,而协议要求
/// `{"type":"function","function":{name, description, parameters}}`——
/// DeepSeek 会拒绝扁平结构(400 "tools[0].type must be 'function'")。
/// 代理端原样透传 tools,所以这里必须自己包装,不能依赖服务端转换。
#[derive(Serialize)]
struct ToolWire<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    function: ToolFunction<'a>,
}

#[derive(Serialize)]
struct ToolFunction<'a> {
    name: &'a str,
    description: &'a str,
    parameters: &'a Value,
}

impl<'a> From<&'a ToolDefinition> for ToolWire<'a> {
    fn from(t: &'a ToolDefinition) -> Self {
        Self {
            kind: "function",
            function: ToolFunction {
                name: &t.name,
                description: &t.description,
                parameters: &t.parameters,
            },
        }
    }
}

#[derive(Deserialize)]
struct ChatErrorEnvelope {
    #[serde(default)]
    message: String,
    /// 502 rejected 时服务端附带的结构化上游信息(2026-09-14,
    /// server-first 契约)。
    /// 在 `data` 层 —— 对齐云端服务端 envelope「payload 在 data 层」
    /// 惯例(2026-09-14 线上实测另带 `upstream_message`,可能引用请求
    /// 内容,客户端只取 status/code,不上屏)。老服务端无此字段 → None,
    /// `map_http_error` 走原有文案分支,行为逐字节不变。
    #[serde(default)]
    data: Option<ChatErrorUpstream>,
    /// 网关自身产生的结构化错误信封（`{"error":{"type":"...","message":"..."}}`）或
    /// 服务端 401/429 等附带的字符串符号码（如 `"error": "unauthorized"`）；
    /// 用 `Value` 容忍两种形态，避免字符串 `"error"` 导致整条信封反序列化失败而丢掉
    /// `message` 与 `data.upstream_code`。
    #[serde(default)]
    error: Option<Value>,
}

impl ChatErrorEnvelope {
    fn gateway_error_type(&self) -> Option<&str> {
        self.error
            .as_ref()
            .and_then(Value::as_object)
            .and_then(|obj| obj.get("type"))
            .and_then(Value::as_str)
    }

    fn resolved_message(&self) -> String {
        if !self.message.is_empty() {
            self.message.clone()
        } else {
            self.error
                .as_ref()
                .and_then(Value::as_object)
                .and_then(|obj| obj.get("message"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string()
        }
    }
}

#[derive(Deserialize)]
struct ChatErrorUpstream {
    #[serde(default)]
    upstream_status: Option<u16>,
    #[serde(default)]
    upstream_code: Option<String>,
}

// ─── SSE chunk types ──────────────────────────────────────────────────────
//
// `error` 键不做类型化反序列化 —— 字符串/对象两种形态由 handle_event 的
// Value 预解析统一识别(见 handle_event 注释)。

#[derive(Deserialize)]
struct SseChunk {
    // Option 同 tool_calls:显式 null 的 choices 同样会整体失败。
    #[serde(default)]
    choices: Option<Vec<SseChoice>>,
    /// 用量(2026-10-21):仅在请求了 include_usage 且上游支持时出现,
    /// 通常在 choices 为空的末 chunk。
    #[serde(default)]
    usage: Option<SseUsage>,
}

/// OpenAI Chat 流式 `usage` 形状(2026-10-21 用量统计)。逐字段 Option:
/// 上游缺哪个字段就留 None,不补零、不编造。
#[derive(Deserialize, Clone, Copy)]
struct SseUsage {
    #[serde(default)]
    prompt_tokens: Option<u32>,
    #[serde(default)]
    completion_tokens: Option<u32>,
    #[serde(default)]
    total_tokens: Option<u32>,
}

#[derive(Deserialize)]
struct SseChoice {
    #[serde(default)]
    delta: SseDelta,
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Deserialize, Default)]
struct SseDelta {
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    reasoning_content: Option<String>,
    // Option 而非 Vec:`#[serde(default)]` 只覆盖字段缺失,不覆盖显式
    // null —— OpenAI/DeepSeek 流常见 `"tool_calls": null`(字段存在但
    // 为 null),Vec 反序列化会失败导致整个 chunk 被跳过、文本 delta
    // 静默丢失。
    #[serde(default)]
    tool_calls: Option<Vec<SseToolCallDelta>>,
}

#[derive(Deserialize)]
struct SseToolCallDelta {
    #[serde(default)]
    index: Option<usize>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    function: Option<SseFunctionDelta>,
}

#[derive(Deserialize)]
struct SseFunctionDelta {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    arguments: Option<String>,
}

/// 单工具调用 arguments 聚合上限(64 KiB)。上游异常时可能把海量字节
/// 推入同一 tool_call delta —— 截断后 JSON 不完整,emit_tool_calls 的
/// serde 失败会兜底为 Value::String(agent 收到字符串参数而非结构体),
/// 比数 MiB 注入好。
const MAX_TOOL_ARGS_BYTES: usize = 64 << 10;

// ─── LLMClient ────────────────────────────────────────────────────────────

/// 历史遗留工具上限常量（客户端已解除内置模型工具数量硬限制，仅保留供 `tool_registry` 优先级单测引用）。
pub const MAX_BUILTIN_TOOLS: usize = 16;

#[async_trait]
impl LLMClient for YunhouChatProvider {
    async fn stream_chat(
        &self,
        request: ChatRequest,
        abort: tokio::sync::watch::Receiver<bool>,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<StreamEvent, LlmError>> + Send>>, LlmError> {
        let messages = trim_for_proxy(convert_messages(&request.messages));
        // 防御:裁剪后仍为空(理论不可达 —— kaya 历史恒有 system prompt,
        // 且调用方 agent loop 保证至少一条 user 消息)。空 messages 会让
        // 代理端 400,提前返回明确错误。
        if messages.is_empty() {
            return Err(LlmError::Api("empty messages".into()));
        }

        // session_id 恒 None:ChatRequest 无会话标识字段(conversation_id
        // 是 llm_chat 层概念,不在 provider 边界)。服务端审计日志的会话
        // 分组能力未使用 —— 若要按会话聚合,需给 ChatRequest 增加字段。
        let body = ChatBody {
            session_id: None,
            model: self.model.as_deref(),
            messages,
            tools: if request.tools.is_empty() {
                vec![]
            } else {
                request.tools.iter().map(ToolWire::from).collect()
            },
            thinking_enabled: request.thinking_enabled.then_some(true),
            // 2026-10-21 用量统计:恒请求末 chunk 带 usage(与 rig 路径
            // 同口径);旧代理忽略未知键,不改变既有行为。
            stream_options: StreamOptions {
                include_usage: true,
            },
        };

        // 第一跳取令牌前先复核 abort 与 pre_send_check，避免已中止/已撤销时触发刷新或发包。
        if *abort.borrow() {
            return Ok(aborted_stream());
        }
        if let Some(check) = &self.pre_send_check {
            check()?;
        }

        // 流式响应不设总超时(上游上限 5min,由调用方的
        // STREAM_HANDSHAKE_TIMEOUT / STREAM_IDLE_TIMEOUT watchdog 管),
        // client 只带 connect timeout(10s,与 auth refresh 口径一致)。
        //
        // 2026-08-04 review:token 每次 stream_chat 现取,不再用构造时冻结的
        // 值 —— 长多步工具循环(≤12 轮)跨越 JWT 15min TTL 时,中途 401
        // 会整轮 abort。刷新器经 chat_access_token 的 10min 内存缓存
        // (纯内存读零成本,冷时一次网络 /auth/refresh)。
        let mut abort_watch = abort.clone();
        let mut access_token = match &self.token_source {
            TokenSource::Fixed(t) => t.clone(),
            TokenSource::Refreshing(f) => tokio::select! {
                biased;
                _ = wait_abort_true(&mut abort_watch) => {
                    return Ok(aborted_stream());
                }
                res = f(false) => res.map_err(map_refresh_error)?,
            },
        };
        // 取令牌完成后、构建 client / 发包前再次复核 abort 与 pre_send_check。
        if *abort.borrow() {
            return Ok(aborted_stream());
        }
        if let Some(check) = &self.pre_send_check {
            check()?;
        }
        // token获取/刷新可以等待;必须在其后、每次实际发送前取当前代理。
        let url = format!(
            "{}{}",
            self.base_url.trim_end_matches('/'),
            self.endpoint_path
        );
        let client = self
            .build_client()
            .map_err(|_| LlmError::Api(crate::net::proxy::PROXY_UNAVAILABLE_USER_MESSAGE.into()))?;
        #[cfg(any(test, feature = "test-helpers"))]
        if let Some(hook) = &self.pre_send_hook {
            hook().await;
            if *abort.borrow() {
                return Ok(aborted_stream());
            }
            if let Some(check) = &self.pre_send_check {
                check()?;
            }
        }
        let mut abort_watch = abort.clone();
        let mut resp = tokio::select! {
            biased;
            _ = wait_abort_true(&mut abort_watch) => {
                return Ok(aborted_stream());
            }
            res = client
                .post(&url)
                .bearer_auth(&access_token)
                .json(&body)
                .send() => {
                res.map_err(|e| LlmError::Network(format!("yunhou chat request failed: {e}")))?
            }
        };

        // W5(2026-08-25):401 → 强制 refresh(绕过 10min 缓存)重放一次。
        // 服务端黑名单/suspend 提前作废 JWT 时,缓存 token 在 ≤10min 窗口
        // 内每轮 401;此前靠前端 sentinel 清缓存 + 用户手动重试自愈。
        // 再 401 才走 map_http_error(sentinel 文案,前端清缓存兜底不变)。
        if resp.status().as_u16() == 401 {
            if let TokenSource::Refreshing(f) = &self.token_source {
                if *abort.borrow() {
                    return Ok(aborted_stream());
                }
                if let Some(check) = &self.pre_send_check {
                    check()?;
                }
                let mut abort_watch = abort.clone();
                let refresh_res = tokio::select! {
                    biased;
                    _ = wait_abort_true(&mut abort_watch) => {
                        return Ok(aborted_stream());
                    }
                    res = f(true) => res,
                };
                if let Ok(fresh) = refresh_res {
                    access_token = fresh;
                    if *abort.borrow() {
                        return Ok(aborted_stream());
                    }
                    if let Some(check) = &self.pre_send_check {
                        check()?;
                    }
                    let client = self.build_client().map_err(|_| {
                        LlmError::Api(crate::net::proxy::PROXY_UNAVAILABLE_USER_MESSAGE.into())
                    })?;
                    #[cfg(any(test, feature = "test-helpers"))]
                    if let Some(hook) = &self.pre_send_hook {
                        hook().await;
                        if *abort.borrow() {
                            return Ok(aborted_stream());
                        }
                        if let Some(check) = &self.pre_send_check {
                            check()?;
                        }
                    }
                    let mut abort_watch = abort.clone();
                    resp = tokio::select! {
                        biased;
                        _ = wait_abort_true(&mut abort_watch) => {
                            return Ok(aborted_stream());
                        }
                        res = client
                            .post(&url)
                            .bearer_auth(&access_token)
                            .json(&body)
                            .send() => {
                            res.map_err(|e| {
                                LlmError::Network(format!("yunhou chat request failed: {e}"))
                            })?
                        }
                    };
                }
            }
        }

        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            // W1(2026-08-31):读取 Retry-After(秒级整数形态;HTTP-date
            // 形态罕见且不解析,回退固定退避)。须在消耗 body 之前取
            // header。
            let retry_after = parse_retry_after(resp.headers());
            let envelope = resp.json::<ChatErrorEnvelope>().await.ok();
            // 网关模式 401 且 error.type == "kaya_gateway_consumer_auth" 表示本地网关
            // 路由/能力凭据失效（非用户登录态过期），映射为 gateway_route_revoked，
            // 避免前端误清用户登录缓存并打开设置。
            if status == 401
                && self.is_gateway_mode()
                && envelope
                    .as_ref()
                    .and_then(ChatErrorEnvelope::gateway_error_type)
                    == Some("kaya_gateway_consumer_auth")
            {
                return Err(LlmError::Api("gateway_route_revoked".into()));
            }
            let message = envelope
                .as_ref()
                .map(ChatErrorEnvelope::resolved_message)
                .filter(|m| !m.is_empty())
                .unwrap_or_default();
            // 2026-09-14:结构化上游拒绝信息(server-first 契约,在 data 层);
            // 老服务端无字段 → None,下方分类文案与压缩重试策略保持旧行为。
            let upstream = envelope.and_then(|e| {
                e.data.and_then(|d| {
                    d.upstream_code.map(|code| {
                        (
                            d.upstream_status,
                            crate::llm::client::UpstreamRejectKind::from_code(&code),
                        )
                    })
                })
            });
            // model picker(2026-09-28,需求文档 §2.2/§3.3):用户显式选了
            // 模型时,400 = unknown model(模型下线/目录缓存过期)、
            // 403 = model not allowed(套餐降级/授权收回)。这两类打
            // sentinel 前缀让前端走「清选择 / 回退跟随默认 + 刷新目录」
            // 分支而不是通用错误横幅。sentinel 形态与前端
            // llmEventListener 的 `includes(...)` 匹配惯例一致。
            // review round-1(2026-09-28):不能只按状态码映射 —— 服务端
            // 同一状态码还有既存的非模型语义(400:invalid request body /
            // message too long / ErrChatRequestShape「request shape not
            // supported by the model」——文案带 model 但绝不能清选择;
            // 403:ErrChatNoAccess 订阅过期),一刀切会把它们误标成模型
            // 拒绝,前端静默清掉用户选择并掩盖真实错误。改为对服务端
            // 错误文案精确匹配(chatErrorMapping 直出 sentinel error 的
            // Error() 文本,服务端 handler 测试锁死这两个字符串,见
            // 服务端 handler 契约:
            // chat.go::TestChatHandler_UnknownModelMapped)。服务端若
            // 改文案则 fail-open 回落通用映射:保留选择、只显示通用
            // 错误,不向「误清选择」的坏方向倒。
            if self.model.is_some() {
                let kind = match (status, message.as_str()) {
                    (400, "unknown model") => Some("unknown_model"),
                    (403, "model not allowed") => Some("model_not_allowed"),
                    _ => None,
                };
                if let Some(kind) = kind {
                    return Err(LlmError::Api(format!("builtin_model_rejected:{kind}")));
                }
            }
            return Err(map_http_error_with_upstream(
                status,
                &message,
                retry_after,
                upstream,
            ));
        }

        // 200 但响应体不是 SSE:网关/代理可能把业务错误包装成 HTTP 200
        // (JSON `{"error":...}` 或 HTML 错误页)。直接按 SSE 解析会把 body
        // 当无 `data:` 行的健康检查,EOF 时 flush 空 → 前端看到空回复,与
        // 「模型选择了不回答」无法区分。读 body 当错误抛(先 sanitize)。
        let is_sse = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|ct| ct.to_ascii_lowercase().starts_with("text/event-stream"))
            .unwrap_or(false);
        if !is_sse {
            let body = resp.text().await.unwrap_or_default();
            let detail = serde_json::from_str::<ChatErrorEnvelope>(&body)
                .ok()
                .map(|e| e.resolved_message())
                .filter(|m| !m.is_empty())
                .unwrap_or_else(|| body.trim().to_string());
            return Err(LlmError::Api(format!(
                "yunhou chat 返回了非流式响应{}",
                if detail.is_empty() {
                    String::new()
                } else {
                    format!(": {}", sanitize_upstream_message(&detail))
                }
            )));
        }

        let message_id = format!("m_{}", uuid::Uuid::new_v4().simple());
        let (tx, rx) = mpsc::channel::<Result<StreamEvent, LlmError>>(64);
        tokio::spawn(relay_sse(resp, tx, message_id, abort));
        Ok(Box::pin(ReceiverStream::new(rx)))
    }
}

// ─── SSE relay task ───────────────────────────────────────────────────────

/// 带 abort 打断的 channel 发送。channel 满(消费端滞后)时 `send` 会
/// 挂起 —— 若 abort 在此期间到达(用户停止 / 30s idle watchdog),relay
/// 必须退出,否则 tokio 任务与上游连接泄漏(上游继续生成内容并计费)。
/// 返回 false = abort 打断(relay 应立即退出)。
/// 注意:abort 已置位时 `wait_abort_true` 立即返回,select! 两个分支都
/// ready,Finish(Aborted) 可能发不出去 —— 无妨,agent loop 在 abort 路径
/// 自己 emit `chat_finished("aborted")`,不依赖本事件的送达。
async fn send_or_abort(
    tx: &mpsc::Sender<Result<StreamEvent, LlmError>>,
    abort: &mut tokio::sync::watch::Receiver<bool>,
    ev: Result<StreamEvent, LlmError>,
) -> bool {
    tokio::select! {
        r = tx.send(ev) => r.is_ok(),
        _ = wait_abort_true(abort) => false,
    }
}

/// Reads the proxied SSE stream, parses `data:` chunks and emits
/// StreamEvents into the channel. Runs on the provider's own tokio task;
/// the returned stream drains the channel.
/// 注(2026-10-21 用量统计):请求体恒注入 `stream_options.include_usage`,
/// 上游给的 `usage`(通常在 choices 为空的末 chunk)在 handle_event 里
/// 捕获,正常结束(Stop / ToolCalls / Length)携带;abort / 错误路径
/// 保持 None,上游没给也不编造。
async fn relay_sse(
    resp: reqwest::Response,
    tx: mpsc::Sender<Result<StreamEvent, LlmError>>,
    message_id: String,
    mut abort: tokio::sync::watch::Receiver<bool>,
) {
    let mut stream = resp.bytes_stream();
    // 跨 chunk 的行缓冲:SSE 事件行可能被 TCP 分段切开。
    let mut pending: Vec<u8> = Vec::new();
    // 一条 SSE 事件可能由多行 `data:` 组成,空行结束。
    let mut data_lines: Vec<String> = Vec::new();
    // data_lines 累计字节(单事件瞬态,空行清空时归零)。
    let mut data_bytes: usize = 0;
    // 内存防御上限(循环体多次使用,定义在函数顶部)。
    const MAX_PENDING_BYTES: usize = 64 << 10;
    const MAX_DATA_LINES: usize = 64;
    const MAX_DATA_BYTES: usize = 256 << 10;
    // 工具调用按 index 聚合(OpenAI 流式协议:同 index 多片,id/name 首片出现)。
    let mut tool_acc: Vec<PartialToolCall> = Vec::new();
    // 用量(2026-10-21):末 chunk 的 usage 可能在 finish_reason 之后、
    // [DONE] 之前单独到达,先存下,正常结束(Stop / ToolCalls / Length)时携带;
    // Aborted 由 finish_usage 守卫丢弃。
    let mut last_usage: Option<crate::llm::types::Usage> = None;
    // finish_reason 先于 include_usage 末帧。短暂收集 trailer,既保住用量,
    // 又不让缺 [DONE] 且挂住的上游拖到整回合 30s 静默超时。
    const TRAILER_GRACE: std::time::Duration = std::time::Duration::from_secs(1);
    let mut completed_reason: Option<FinishReason> = None;
    let mut trailer_deadline: Option<tokio::time::Instant> = None;

    loop {
        if *abort.borrow() {
            let _ = send_or_abort(
                &tx,
                &mut abort,
                Ok(StreamEvent::Finish {
                    message_id: message_id.clone(),
                    finish_reason: FinishReason::Aborted,
                    usage: None,
                }),
            )
            .await;
            return;
        }

        // abort 竞态:stream.next() 可能在上游静默不发数据也不断连时
        // 长时间阻塞(DeepSeek 思考期)。若 abort 在此窗口到达,relay 必须
        // 退出 —— return 时 stream 自动 drop → bytes_stream 取消 →
        // 上游 TCP 连接关闭(不再计费)。不 select 的话任务与连接会泄漏
        // 直到上游响应(上限 5min)。
        let chunk = tokio::select! {
            c = stream.next() => c,
            _ = wait_abort_true(&mut abort) => {
                let _ = send_or_abort(
                    &tx,
                    &mut abort,
                    Ok(StreamEvent::Finish {
                        message_id: message_id.clone(),
                        finish_reason: FinishReason::Aborted,
                        usage: None,
                    }),
                )
                .await;
                return;
            }
            // 消费端已 drop(前端丢弃流/异常路径,abort 未置位):channel
            // 关闭,relay 立即退出,上游 TCP 连接随之关闭 —— 否则阻塞在
            // stream.next() 直到上游 5min 超时,任务+连接滞留。
            _ = tx.closed() => {
                return;
            }
            _ = async {
                match trailer_deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                if let Some(reason) = completed_reason.take() {
                    let usage = finish_usage(&reason, &mut last_usage);
                    let _ = send_or_abort(&tx, &mut abort, Ok(StreamEvent::Finish {
                        message_id: message_id.clone(), finish_reason: reason, usage,
                    })).await;
                }
                return;
            }
        };

        match chunk {
            Some(Ok(bytes)) => {
                pending.extend_from_slice(&bytes);
                // 内存防御:上游(或中间网关)异常时可能持续发送不含 \n 的
                // 字节流,或单条事件由海量 data: 行组成 —— 无 cap 会让
                // relay 内存随流无限增长直到 5min 上限。SSE 规范行有长度
                // 限制,正常上游不会触碰阈值。
                // 行数上限在 push 点检查(而非 chunk 边界),同一 chunk 内
                // 100+ 行 data: 的事件也无法绕过。
                // 字节上限只针对「未完成行」(最后一个 \n 之后的残余):
                // 大 chunk(网络层合并,含多行完整事件)不应被误杀。
                // (MAX_* 常量定义在函数顶部)
                let residual = pending
                    .iter()
                    .rposition(|&b| b == b'\n')
                    .map(|p| pending.len() - p - 1)
                    .unwrap_or(pending.len());
                if residual > MAX_PENDING_BYTES {
                    let _ = send_or_abort(
                        &tx,
                        &mut abort,
                        Err(LlmError::Network("yunhou chat stream line too long".into())),
                    )
                    .await;
                    return;
                }
                // 取出所有完整行(保留 \n 之前的字节)。
                while let Some(pos) = pending.iter().position(|&b| b == b'\n') {
                    let line: Vec<u8> = pending.drain(..=pos).collect();
                    let line = String::from_utf8_lossy(&line[..line.len().saturating_sub(1)]);
                    let trimmed = line.trim();
                    if let Some(payload) = trimmed.strip_prefix("data:") {
                        let payload = payload.trim().to_string();
                        // data_lines 累计字节上限:MAX_PENDING_BYTES 只约束
                        // 「未完成行」,已换行的完整超长行(单 chunk 内含
                        // 1MB 行)原样进入 data_lines —— 只限行数(64)不限
                        // 字节的话,单事件可累积数十 MB 才被 serde 失败
                        // 跳过,「内存防御」被绕过。事件结束(空行)时
                        // data_lines 会被清空,所以这是单事件瞬态上界。
                        data_bytes += payload.len();
                        data_lines.push(payload);
                        if data_lines.len() > MAX_DATA_LINES || data_bytes > MAX_DATA_BYTES {
                            let _ = send_or_abort(
                                &tx,
                                &mut abort,
                                Err(LlmError::Network(
                                    "yunhou chat stream data lines too large".into(),
                                )),
                            )
                            .await;
                            return;
                        }
                    } else if trimmed.is_empty() && !data_lines.is_empty() {
                        // 空行 = 事件结束。
                        let payload = data_lines.join("\n");
                        data_lines.clear();
                        data_bytes = 0;
                        match handle_event(
                            &tx,
                            &payload,
                            &message_id,
                            &mut tool_acc,
                            &mut last_usage,
                            &mut abort,
                        )
                        .await
                        {
                            EventOutcome::Continue => {}
                            EventOutcome::Finished(reason) => {
                                if payload != "[DONE]" && reason != FinishReason::Aborted {
                                    completed_reason = Some(reason);
                                    trailer_deadline
                                        .get_or_insert(tokio::time::Instant::now() + TRAILER_GRACE);
                                    continue;
                                }
                                let reason = if reason == FinishReason::Aborted {
                                    reason
                                } else {
                                    completed_reason.take().unwrap_or(reason)
                                };
                                // I1:Aborted 恒 None(见 finish_usage);
                                // 先取值再构造,避免 reason move 后借用。
                                let usage = finish_usage(&reason, &mut last_usage);
                                let _ = send_or_abort(
                                    &tx,
                                    &mut abort,
                                    Ok(StreamEvent::Finish {
                                        message_id: message_id.clone(),
                                        finish_reason: reason,
                                        usage,
                                    }),
                                )
                                .await;
                                return;
                            }
                            EventOutcome::Error(e) => {
                                // 完成后的 error 只代表 trailer 失败,不撤销已完成的回答。
                                let event = if let Some(reason) = completed_reason.take() {
                                    let usage = finish_usage(&reason, &mut last_usage);
                                    Ok(StreamEvent::Finish {
                                        message_id: message_id.clone(),
                                        finish_reason: reason,
                                        usage,
                                    })
                                } else {
                                    Err(e)
                                };
                                let _ = send_or_abort(&tx, &mut abort, event).await;
                                return;
                            }
                        }
                    }
                }
            }
            Some(Err(e)) => {
                if let Some(reason) = completed_reason.take() {
                    let usage = finish_usage(&reason, &mut last_usage);
                    let _ = send_or_abort(
                        &tx,
                        &mut abort,
                        Ok(StreamEvent::Finish {
                            message_id: message_id.clone(),
                            finish_reason: reason,
                            usage,
                        }),
                    )
                    .await;
                    return;
                }
                let _ = send_or_abort(
                    &tx,
                    &mut abort,
                    Err(LlmError::Network(format!("yunhou chat stream failed: {e}"))),
                )
                .await;
                return;
            }
            None => {
                // 流结束。若 [DONE] 未达(上游直接关连接 / 提前断开),先
                // flush 残留:
                // 0) pending 里无 \n 收尾的最后一行(尾部 delta 会留在这);
                // 1) 未以空行收尾的 data 事件;
                // 2) 已聚合完整但 finish_reason 未达的 tool_call。
                if !pending.is_empty() {
                    let line = String::from_utf8_lossy(&pending[..]);
                    let trimmed = line.trim();
                    if let Some(payload) = trimmed.strip_prefix("data:") {
                        data_lines.push(payload.trim().to_string());
                    }
                    pending.clear();
                }
                if !data_lines.is_empty() {
                    let payload = data_lines.join("\n");
                    data_lines.clear();
                    match handle_event(
                        &tx,
                        &payload,
                        &message_id,
                        &mut tool_acc,
                        &mut last_usage,
                        &mut abort,
                    )
                    .await
                    {
                        EventOutcome::Continue => {}
                        EventOutcome::Finished(reason) => {
                            let reason = if reason == FinishReason::Aborted {
                                reason
                            } else {
                                completed_reason.take().unwrap_or(reason)
                            };
                            // I1:同上,先取值再构造。
                            let usage = finish_usage(&reason, &mut last_usage);
                            let _ = send_or_abort(
                                &tx,
                                &mut abort,
                                Ok(StreamEvent::Finish {
                                    message_id: message_id.clone(),
                                    finish_reason: reason,
                                    usage,
                                }),
                            )
                            .await;
                            return;
                        }
                        EventOutcome::Error(e) => {
                            // 完成后的 error 只代表 trailer 失败,不撤销已完成的回答。
                            let event = if let Some(reason) = completed_reason.take() {
                                let usage = finish_usage(&reason, &mut last_usage);
                                Ok(StreamEvent::Finish {
                                    message_id: message_id.clone(),
                                    finish_reason: reason,
                                    usage,
                                })
                            } else {
                                Err(e)
                            };
                            let _ = send_or_abort(&tx, &mut abort, event).await;
                            return;
                        }
                    }
                }
                if let Some(reason) = completed_reason.take() {
                    let usage = finish_usage(&reason, &mut last_usage);
                    let _ = send_or_abort(
                        &tx,
                        &mut abort,
                        Ok(StreamEvent::Finish {
                            message_id: message_id.clone(),
                            finish_reason: reason,
                            usage,
                        }),
                    )
                    .await;
                    return;
                }
                // 2) 已聚合完整但 finish_reason 未达的 tool_call。
                if matches!(
                    emit_tool_calls(&tx, &message_id, &mut tool_acc, &mut abort).await,
                    EventOutcome::Finished(FinishReason::Aborted)
                ) {
                    return;
                }
                // 契约(api-integration-guide):缺少 [DONE] 的结束视为失败。
                // 走到这里 = [DONE] / finish_reason / 流内 error 均未达(否则
                // 上面已 return)—— 半截回答不能当完整回答渲染成 Finish(Stop)。
                // 服务端断流时会注入 {"error":...} 事件(走 handle_event 的
                // Error 分支),此兜底覆盖 error 事件一并丢失的情形(网络
                // 切断、未注入 error 的旧版服务端)。abort 时 send_or_abort
                // 压制,不会误报。
                let _ = send_or_abort(
                    &tx,
                    &mut abort,
                    Err(LlmError::Network(
                        "yunhou chat stream ended before [DONE]".into(),
                    )),
                )
                .await;
                return;
            }
        }
    }
}

enum EventOutcome {
    Continue,
    Finished(FinishReason),
    Error(LlmError),
}

/// Finish 的 usage 取值(2026-10-21):正常结束(Stop / ToolCalls / Length)
/// 携带上游已报的用量;Aborted 恒 None —— `handle_event` 的
/// `Finished(Aborted)`(补发工具调用 / delta 发送失败)同样走这里,
/// 中止回合不记账(回归锁见 `finish_usage_guard_table`)。
fn finish_usage(
    reason: &FinishReason,
    last_usage: &mut Option<crate::llm::types::Usage>,
) -> Option<crate::llm::types::Usage> {
    if matches!(reason, FinishReason::Aborted) {
        None
    } else {
        last_usage.take()
    }
}

/// 处理单条 SSE `data:` payload,向 channel 发射对应事件。
/// 工具调用在聚合缓冲里攒,finish_reason 到达时一次性发射完整 ToolCall。
/// `abort` 贯穿所有 send:channel 满 + abort 到达时立即放弃发送退出
/// (防任务泄漏,见 `send_or_abort`)。
async fn handle_event(
    tx: &mpsc::Sender<Result<StreamEvent, LlmError>>,
    payload: &str,
    message_id: &str,
    tool_acc: &mut Vec<PartialToolCall>,
    last_usage: &mut Option<crate::llm::types::Usage>,
    abort: &mut tokio::sync::watch::Receiver<bool>,
) -> EventOutcome {
    if payload == "[DONE]" {
        // 容错:上游可能在 tool_calls delta 后直接发 [DONE] 而漏掉
        // finish_reason="tool_calls"。已聚合完整的调用不能丢 ——
        // 补发 ToolCall 事件再 Stop(agent loop 收到 ToolCall 后仍会
        // 按 finish_reason 决定是否执行;此处补发保证数据不丢)。
        if let EventOutcome::Finished(FinishReason::Aborted) =
            emit_tool_calls(tx, message_id, tool_acc, abort).await
        {
            return EventOutcome::Finished(FinishReason::Aborted);
        }
        return EventOutcome::Finished(FinishReason::Stop);
    }

    // 宽松识别 `error` 键:OpenAI 兼容端点/网关可能发字符串形态
    // (`{"error": "rate limited"}`)而非对象(`{"error": {"message": ...}}`)。
    // 严格 Deserialize 遇到字符串会整体失败,错误会被当成健康检查行跳过
    // —— 真正的上游错误既不转 LlmError 也不中断流,用户只看到输出中途
    // 消失且无任何提示。先按 Value 探测,两种形态都识别。
    let raw: Value = match serde_json::from_str(payload) {
        Ok(v) => v,
        Err(_) => {
            // 非 JSON 的 data 行(健康检查等)跳过,不中断流。
            return EventOutcome::Continue;
        }
    };
    match raw.get("error") {
        Some(Value::String(s)) => {
            // 流中错误同样过 sanitize:上游 error 文本可能回显 JWT 片段。
            return EventOutcome::Error(LlmError::Api(sanitize_upstream_message(s)));
        }
        Some(Value::Object(_)) => {
            let msg = raw["error"]["message"]
                .as_str()
                .unwrap_or("yunhou upstream error");
            return EventOutcome::Error(LlmError::Api(sanitize_upstream_message(msg)));
        }
        // error: null 或缺失 = 无错误,继续解析。
        Some(Value::Null) | None => {}
        Some(_) => {
            return EventOutcome::Error(LlmError::Api("yunhou upstream error".into()));
        }
    }

    let chunk: SseChunk = match serde_json::from_value(raw) {
        Ok(c) => c,
        Err(_) => return EventOutcome::Continue,
    };

    // 用量(2026-10-21):usage 常在 choices 为空的末 chunk,也可能与
    // finish_reason 内联在同一 chunk —— 先于 choices 早退捕获,两种
    // 形态都不丢。上游缺字段留 None,不补零;整对象为空时不覆盖已有值。
    if let Some(u) = chunk.usage {
        let mapped = crate::llm::types::Usage {
            prompt_tokens: u.prompt_tokens,
            completion_tokens: u.completion_tokens,
            total_tokens: u.total_tokens,
        };
        if mapped.prompt_tokens.is_some()
            || mapped.completion_tokens.is_some()
            || mapped.total_tokens.is_some()
        {
            *last_usage = Some(mapped);
        }
    }

    let choice = match chunk.choices.as_ref().and_then(|c| c.first()) {
        Some(c) => c,
        None => return EventOutcome::Continue,
    };

    // 2026-09-16 存储/显示分离:reasoning delta 永远透传(供 agent loop
    // 落盘,后续轮次必须回传 reasoning_content —— 上游默认思考开启,
    // 客户端 thinking=OFF 只意味着前端不显示思考块,丢弃会让带
    // tool_calls 的 assistant 历史在后续请求被上游 400:「The
    // `reasoning_content` in the thinking mode must be passed back to
    // the API.」)。显示闸在 agent.rs 的 ReasoningDelta arm。
    // reasoning 先发再发 text:过渡 chunk 同时含 reasoning 尾部 + content
    // 开头时,UI 思考块保持在回答之前(前端按事件顺序渲染)。
    if let Some(reasoning) = &choice.delta.reasoning_content {
        if !reasoning.is_empty()
            && !send_or_abort(
                tx,
                abort,
                Ok(StreamEvent::ReasoningDelta {
                    message_id: message_id.to_string(),
                    delta: reasoning.clone(),
                }),
            )
            .await
        {
            return EventOutcome::Finished(FinishReason::Aborted);
        }
    }

    if let Some(text) = &choice.delta.content {
        if !text.is_empty()
            && !send_or_abort(
                tx,
                abort,
                Ok(StreamEvent::TextDelta {
                    message_id: message_id.to_string(),
                    delta: text.clone(),
                }),
            )
            .await
        {
            return EventOutcome::Finished(FinishReason::Aborted);
        }
    }

    if let Some(tool_calls) = &choice.delta.tool_calls {
        for tc in tool_calls {
            merge_tool_delta(tool_acc, tc);
        }
    }

    match choice.finish_reason.as_deref() {
        Some("tool_calls") => {
            if let EventOutcome::Finished(FinishReason::Aborted) =
                emit_tool_calls(tx, message_id, tool_acc, abort).await
            {
                return EventOutcome::Finished(FinishReason::Aborted);
            }
            EventOutcome::Finished(FinishReason::ToolCalls)
        }
        Some("length") => {
            // 与 tool_calls / [DONE] 分支同源:上下文耗尽(length)收尾时
            // 已聚合的 tool_call 不能丢 —— 先补发再 Finish(Length)。
            if let EventOutcome::Finished(FinishReason::Aborted) =
                emit_tool_calls(tx, message_id, tool_acc, abort).await
            {
                return EventOutcome::Finished(FinishReason::Aborted);
            }
            EventOutcome::Finished(FinishReason::Length)
        }
        Some("stop") => {
            // review round-1:stop 也是终止信号。正常 DeepSeek 会跟发
            // [DONE](此时流任务已 return,[DONE] 不会被二次处理,无
            // 双重 Finish);但上游网关异常挂住连接、不发 [DONE] 时,已
            // 完成的回答会白等 30s idle watchdog,且 tool_acc 里已聚合
            // 的 tool_call 一并丢失 —— 与 tool_calls/length 分支同构
            // 收尾:先补发再 Finish(Stop)。
            if let EventOutcome::Finished(FinishReason::Aborted) =
                emit_tool_calls(tx, message_id, tool_acc, abort).await
            {
                return EventOutcome::Finished(FinishReason::Aborted);
            }
            EventOutcome::Finished(FinishReason::Stop)
        }
        Some(_) | None => EventOutcome::Continue,
    }
}

/// 把聚合缓冲里的完整 tool_call 逐个发射为 ToolCall 事件。
/// channel 关闭或 abort 到达时返回 Aborted,否则 Continue。
async fn emit_tool_calls(
    tx: &mpsc::Sender<Result<StreamEvent, LlmError>>,
    message_id: &str,
    tool_acc: &mut Vec<PartialToolCall>,
    abort: &mut tokio::sync::watch::Receiver<bool>,
) -> EventOutcome {
    for tc in drain_tool_calls(tool_acc) {
        // 2026-08-04 review P2:空串 args(无参函数 `arguments:""` 或缺失)
        // 是**合法**调用,不能当截断丢弃 —— probe_env 等无参工具会被模型
        // 这样序列化。非空但 JSON 解析失败的才是中途截断的半截调用,跳过。
        let args = if tc.args.trim().is_empty() {
            serde_json::json!({})
        } else {
            let Ok(v) = serde_json::from_str::<Value>(&tc.args) else {
                // 流在 arguments 中途异常终止(无 finish_reason / [DONE] 的
                // EOF 兜底路径):聚合的 args 是半截 JSON,不是真实调用。跳过
                // —— 发出去会让 agent 执行幻影 tool call(emit 到 UI 红卡 +
                // 持久化进 conversation 历史,下一轮再喂回 LLM)。run_shell 虽
                // 会把 String 参数拒在 InvalidArgs(不会到 shell),但历史污染
                // 与幻影卡是真实副作用。正常完整调用的 args 在 emit 时必然
                // 是合法 JSON(OpenAI 流式协议逐片拼接),此分支只在异常截断
                // 时命中。
                continue;
            };
            v
        };
        if !send_or_abort(
            tx,
            abort,
            Ok(StreamEvent::ToolCall {
                message_id: message_id.to_string(),
                tool_call_id: tc.id,
                name: tc.name,
                args,
            }),
        )
        .await
        {
            return EventOutcome::Finished(FinishReason::Aborted);
        }
    }
    EventOutcome::Continue
}

// ─── Tool-call aggregation ────────────────────────────────────────────────

struct PartialToolCall {
    index: usize,
    id: String,
    name: String,
    args: String,
}

/// tool_acc 聚合槽数量上限(与服务端 ChatMaxTools=16 对齐)。`MAX_*_BYTES`
/// 只约束每个槽的内容,不约束**槽数** —— 异常/恶意上游流式发单调递增的
/// index 时(每个事件 ~60 字节)Vec 可无限增长到 5min 流上限的百万级槽
/// (~100MB+)。agent loop 的 12-call 上限只约束消费,聚合先于消费发生。
const MAX_TOOL_ACC_SLOTS: usize = 16;

fn merge_tool_delta(acc: &mut Vec<PartialToolCall>, delta: &SseToolCallDelta) {
    // 规范要求工具调用 delta 恒带 index;缺失时(异常上游)归并到 0,
    // 多工具场景会错误合并进 index 0 —— 接受(上游异常,宁可少丢)。
    let index = delta.index.unwrap_or(0);
    // 找或建对应 index 的聚合槽。
    if let Some(slot) = acc.iter_mut().find(|s| s.index == index) {
        if let Some(id) = &delta.id {
            if slot.id.is_empty() {
                slot.id = id.clone();
            }
        }
        if let Some(name) = delta.function.as_ref().and_then(|f| f.name.as_ref()) {
            if slot.name.is_empty() {
                slot.name = name.clone();
            }
        }
        if let Some(args) = delta.function.as_ref().and_then(|f| f.arguments.as_ref()) {
            if slot.args.len() < MAX_TOOL_ARGS_BYTES {
                let room = MAX_TOOL_ARGS_BYTES - slot.args.len();
                // ⚠️ 必须经 truncate_bytes(字符边界回退):`&args[..room]`
                // 在 room 落在多字节 UTF-8 字符中间时会无条件 panic,
                // 中文工具参数(如 {"cmd":"ls 中文目录"})即可触发。
                slot.args.push_str(truncate_bytes(args, room).as_str());
            }
        }
    } else {
        // 槽数上限(见 MAX_TOOL_ACC_SLOTS):超限的新 index 直接丢弃。
        // 服务端自身最多 16 个工具,>16 个 index 只可能是异常/恶意上游,
        // 静默丢弃(而非报错中断整条流)保住已聚合的合法调用。
        if acc.len() >= MAX_TOOL_ACC_SLOTS {
            return;
        }
        acc.push(PartialToolCall {
            index,
            id: delta.id.clone().unwrap_or_default(),
            name: delta
                .function
                .as_ref()
                .and_then(|f| f.name.clone())
                .unwrap_or_default(),
            // 首片也过字节截断(与已有槽位的追加路径一致):异常/恶意
            // 上游单片超限时巨型参数不能原样到达 agent。
            args: delta
                .function
                .as_ref()
                .and_then(|f| f.arguments.clone())
                .map(|a| truncate_bytes(&a, MAX_TOOL_ARGS_BYTES))
                .unwrap_or_default(),
        });
    }
}

fn drain_tool_calls(acc: &mut Vec<PartialToolCall>) -> Vec<PartialToolCall> {
    std::mem::take(acc)
}

// ─── Message conversion + trimming ────────────────────────────────────────

/// 把 kaya 的 Message 历史转成 OpenAI Chat Completions 兼容消息（无客户端硬限额截断，支持用户多模态图片）。
fn convert_messages(messages: &[Message]) -> Vec<UpstreamMessage> {
    messages
        .iter()
        .map(|m| {
            let role = match m.role {
                Role::System => "system",
                Role::User => "user",
                Role::Assistant => "assistant",
                Role::Tool => "tool",
            };
            let (content, tool_calls, tool_call_id) = match m.role {
                Role::Tool => {
                    let text = m.content.trim();
                    let body = if text.is_empty() {
                        "[empty tool result]".to_string()
                    } else {
                        text.to_string()
                    };
                    (UpstreamContent::Text(body), None, m.tool_call_id.clone())
                }
                Role::System if m.content.trim().is_empty() => (
                    UpstreamContent::Text("[system prompt unavailable]".to_string()),
                    None,
                    None,
                ),
                Role::System => (
                    UpstreamContent::Text(m.content.trim().to_string()),
                    None,
                    None,
                ),
                Role::User if !m.images.is_empty() => {
                    let mut parts = Vec::with_capacity(m.images.len() + 1);
                    let trimmed = m.content.trim();
                    if !trimmed.is_empty() {
                        parts.push(serde_json::json!({"type": "text", "text": trimmed}));
                    }
                    for img in &m.images {
                        if matches!(
                            img.mime.as_str(),
                            "image/png" | "image/jpeg" | "image/webp" | "image/gif"
                        ) {
                            parts.push(serde_json::json!({
                                "type": "image_url",
                                "image_url": {
                                    "url": format!("data:{};base64,{}", img.mime, img.data_base64)
                                }
                            }));
                        }
                    }
                    let content = if parts.is_empty() {
                        UpstreamContent::Text("[empty user message]".to_string())
                    } else {
                        UpstreamContent::Parts(parts)
                    };
                    (content, None, None)
                }
                Role::User if m.content.trim().is_empty() => (
                    UpstreamContent::Text("[empty user message]".to_string()),
                    None,
                    None,
                ),
                Role::User => (
                    UpstreamContent::Text(m.content.trim().to_string()),
                    None,
                    None,
                ),
                Role::Assistant => {
                    let base = m.content.trim();
                    let has_calls = m.tool_calls.as_ref().is_some_and(|c| !c.is_empty());
                    let content = if base.is_empty() && !has_calls {
                        UpstreamContent::Text("[empty response]".to_string())
                    } else {
                        UpstreamContent::Text(base.to_string())
                    };
                    let tool_calls = m.tool_calls.as_ref().map(|calls| {
                        calls
                            .iter()
                            .map(|c| UpstreamToolCall {
                                id: c.id.clone(),
                                kind: "function",
                                function: UpstreamToolFunction {
                                    name: c.name.clone(),
                                    arguments: c.args.to_string(),
                                },
                            })
                            .collect::<Vec<_>>()
                    });
                    (content, tool_calls, None)
                }
            };
            let reasoning_content = if matches!(m.role, Role::Assistant) {
                m.reasoning
                    .as_deref()
                    .map(str::trim)
                    .filter(|r| !r.is_empty())
                    .map(str::to_string)
            } else {
                None
            };
            UpstreamMessage {
                role: role.to_string(),
                content,
                reasoning_content,
                tool_calls,
                tool_call_id,
            }
        })
        .collect()
}

/// 客户端不再对内置模型执行人为条数或字节硬裁剪，仅保留结构性工具配对完整性修复。
fn trim_for_proxy(messages: Vec<UpstreamMessage>) -> Vec<UpstreamMessage> {
    repair_tool_pairing(messages)
}

/// Tool 配对完整性修复(2026-08-05 review)。结构化透传后历史必须满足
/// OpenAI 配对约束,两种残缺都要修:
/// - **孤儿 tool 消息**:tool_call_id 为 None(tool_call_id 字段引入前的
///   旧持久化历史)或窗口内没有对应 assistant 调用(裁剪切开了配对 ——
///   「最老先丢」保证 assistant 比其 tool 结果先被丢,残缺只会是这一种
///   方向)→ 丢弃该 tool 消息。
/// - **无回答的 tool_call**:其 tool 结果被丢后,assistant 残留的
///   tool_call 在 DeepSeek 侧同样 400("must be followed by tool messages
///   responding to each tool_call_id")→ 从 tool_calls 里剥离;剥光后
///   content 为空的 assistant 落中性占位(代理端非空校验),与
///   convert_messages 的 `[empty response]` 约定一致。
fn repair_tool_pairing(mut messages: Vec<UpstreamMessage>) -> Vec<UpstreamMessage> {
    use std::collections::HashSet;
    let call_ids: HashSet<String> = messages
        .iter()
        .filter_map(|m| m.tool_calls.as_ref())
        .flatten()
        .map(|c| c.id.clone())
        .collect();
    messages.retain(|m| {
        m.role != "tool"
            || m.tool_call_id
                .as_deref()
                .is_some_and(|id| call_ids.contains(id))
    });
    let answered: HashSet<String> = messages
        .iter()
        .filter(|m| m.role == "tool")
        .filter_map(|m| m.tool_call_id.clone())
        .collect();
    for m in &mut messages {
        if m.role != "assistant" {
            continue;
        }
        let Some(calls) = &mut m.tool_calls else {
            continue;
        };
        calls.retain(|c| answered.contains(&c.id));
        if calls.is_empty() {
            m.tool_calls = None;
            if m.content.is_empty() {
                m.content = UpstreamContent::Text("[empty response]".to_string());
            }
        }
    }
    messages
}

/// 按 UTF-8 字节边界截断（供流式入站工具参数聚合上限使用，不切裂多字节字符）。
fn truncate_bytes(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

// ─── HTTP error mapping ───────────────────────────────────────────────────

/// W1(2026-08-31):token 刷新器(`/auth/refresh` 链路)错误分类。
///
/// 刷新器在 src-tauri(`chat_access_token`),跨进程只回 String,按
/// 前缀契约分类:
/// - `entitlement:` 前缀是前端 runAgent 的登录引导 grep 契约(401
///   决策文本也走这里)—— 原样透传为 Api(不可重试),sentinel 有
///   跨进程测试锁,文案一字不动。
/// - `refresh rejected` = RefreshError::Fatal(白名单外 4xx;重放同一
///   refresh_token 有 family revoke 风险)—— 不可重试,保留原文供
///   排障。
/// - 其余(reqwest 网络/超时原文、`refresh failed: 5xx/429`、
///   `refresh envelope code=`、keychain 临时故障)语义上都是
///   RefreshError::Network 类(可退避,token 未必死)—— 映射为
///   LlmError::Network(retryable),中文友好文案,不透传 reqwest
///   Display/英文原文(会进用户 banner);原文落 _llm_trace 供排障。
///   归为 Network 后,agent.rs 的握手重试通道(W1)会自动重试一次。
fn map_refresh_error(e: String) -> LlmError {
    // `entitlement:` = 前端登录引导 grep 契约(sentinel,有跨进程测试锁);
    // `refresh rejected` = RefreshError::Fatal(白名单外 4xx,重放同一
    // refresh_token 有 family revoke 风险)。两者都不可重试,原文透传。
    if e.starts_with("entitlement:") || e.starts_with("refresh rejected") {
        LlmError::Api(e)
    } else {
        // 其余(reqwest 网络/超时原文、`refresh failed: 5xx/429`、
        // `refresh envelope code=`、keychain 临时故障)语义上都是
        // RefreshError::Network 类(可退避,token 未必死)—— 映射为
        // LlmError::Network(retryable),中文友好文案,不透传 reqwest
        // Display/英文原文(会进用户 banner);原文落 _llm_trace 供排障。
        // 归为 Network 后,agent.rs 的握手重试通道(W1)会自动重试一次。
        crate::llm::agent::_llm_trace("yunhou_chat.refresh_error", &e);
        LlmError::Network("登录态刷新失败:网络异常,请稍后重试".into())
    }
}

/// W1(2026-08-31):解析 `Retry-After` 响应头(秒级整数形态)。
/// HTTP-date 形态不解析(代理/上游几乎只发秒数;解析失败回退 None,
/// 调用方用固定退避)。超大值不在此截断 —— 上限是消费侧(agent.rs
/// MAX_RETRY_AFTER_DELAY)的职责。
fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> Option<std::time::Duration> {
    let raw = headers
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim();
    let secs: u64 = raw.parse().ok()?;
    Some(std::time::Duration::from_secs(secs))
}

/// 把代理端流开始前的非 2xx 响应映射成用户可读的 LlmError。
/// 保留服务端 message 便于排障(经 `sanitize_upstream_message` 剥离
/// JWT 片段 + 截断),前缀给出行动指引。`retry_after` 来自响应
/// Retry-After 头(W1),透传到 LlmError::Http 供握手重试退避使用。
///
/// 3 参包装:无结构化上游信息(老服务端 / 全部既有测试)时的入口,
/// 等价于 `map_http_error_with_upstream(.., None)`,行为逐字节不变。
/// 生产代码一律走完整版(响应体可能带 upstream_code),本包装仅供测试。
#[cfg(test)]
fn map_http_error(
    status: u16,
    message: &str,
    retry_after: Option<std::time::Duration>,
) -> LlmError {
    map_http_error_with_upstream(status, message, retry_after, None)
}

/// 完整版(2026-09-14):`upstream` 是服务端 502 rejected body 里附带的
/// 结构化上游拒绝信息(`upstream_status` + 分类,契约见
/// 服务端代理错误契约)。`Some` 时 502 rejected 臂
/// 按分类给差异化行动指引,并把分类透传到 `LlmError::Http.upstream_kind`
/// 供 agent.rs 的自动压缩重试决策使用。
fn map_http_error_with_upstream(
    status: u16,
    message: &str,
    retry_after: Option<std::time::Duration>,
    upstream: Option<(Option<u16>, crate::llm::client::UpstreamRejectKind)>,
) -> LlmError {
    let detail = if message.is_empty() {
        String::new()
    } else {
        format!(" ({})", sanitize_upstream_message(message))
    };
    let upstream_kind = upstream.map(|(_, kind)| kind);
    // 排障信息:服务端给了上游真实状态码时拼进 detail(audit 可定位
    // 是上游哪类 4xx),不影响文案前缀契约。
    let detail = match upstream {
        Some((Some(us), _)) => format!("{detail} [upstream {us}]"),
        _ => detail,
    };
    let http = |message: String, retryable: bool| LlmError::Http {
        status,
        message,
        retryable,
        retry_after,
        upstream_kind: None,
    };
    match status {
        // 401 不拼 {detail}:该场景(已带 JWT 但被拒)的登录过期提示足够,
        // 服务端诊断文本可能回显 Authorization 头片段(JWT header + payload,
        // 含用户标识)——截断到 200 字符仍可能泄漏信息,直接剥离。
        // 文案首引导「请重试」:缓存命中 token 中途过期的场景,前端已清
        // 缓存(llmEventListener chat_finished 分支),重试即走 refresh
        // 换新 token,多数情况无需重新登录。「登录已过期」前缀是前端清
        // 缓存的匹配 sentinel,改动须同步 llmEventListener.test.ts。
        401 => LlmError::Api("登录已过期或无效,请重试;若仍失败请重新登录".into()),
        403 => LlmError::Api(format!(
            "订阅已过期或未包含当前应用,请到 yunhouai.com 续费{detail}"
        )),
        404 => http(format!("yunhou chat 服务未启用 (404){detail}"), false),
        429 => http(format!("yunhou 服务繁忙 (429),请稍后再试{detail}"), true),
        // W5(2026-08-25):rejected = 代理收到 DeepSeek 4xx(非 429)——
        // 永久错误,服务端注释明写「重试必败」(云端代理服务
        // README)。此前与可重试的 502 共用「请稍后再试」,误引导。
        //
        // 2026-09-14:服务端附带 upstream_code 时按分类给差异化指引;
        // 无分类(老服务端 / 未识别 code)保持原文案逐字节不变。
        // 无论哪类,agent.rs 握手循环都会先做「自动压缩会话重试一次」
        // (内容审核 / 额度不足类除外,重试必败)——这里文案描述的是
        // 压缩重试仍失败后的终态指引。
        502 if message.contains("rejected by upstream") => {
            let text = match upstream_kind {
                Some(crate::llm::client::UpstreamRejectKind::ContextLengthExceeded) => format!(
                    "yunhou 上游拒绝了本次请求 (502):会话内容超出模型上下文长度;已自动压缩早期消息仍被拒绝,可尝试 /new 开新会话{detail}"
                ),
                Some(crate::llm::client::UpstreamRejectKind::ContentFilter) => format!(
                    // 「内容被上游审核拦截」前缀被前端 llmEventListener 用作
                    // 「不挂开新会话按钮」的匹配 sentinel,改文案需两侧同步。
                    "yunhou 上游拒绝了本次请求 (502):内容被上游审核拦截,请调整提问内容{detail}"
                ),
                Some(crate::llm::client::UpstreamRejectKind::InsufficientBalance) => format!(
                    // 「内置模型额度不足」前缀同上,是前端 sentinel。
                    "yunhou 上游拒绝了本次请求 (502):内置模型额度不足,请到 yunhouai.com 查看额度或续费{detail}"
                ),
                _ => format!(
                    "yunhou 上游拒绝了本次请求 (502)(可能是内容或配额问题),重试可能无效;可尝试 /new 开新会话{detail}"
                ),
            };
            LlmError::Http {
                status,
                message: text,
                retryable: false,
                retry_after,
                upstream_kind,
            }
        }
        502 => http(
            format!("yunhou 上游服务异常 (502),请稍后再试{detail}"),
            true,
        ),
        500 | 503 | 504 => http(
            format!("yunhou 服务暂不可用 ({status}),请稍后再试{detail}"),
            true,
        ),
        _ => http(
            format!("yunhou chat 请求失败 ({status}){detail}"),
            status >= 500,
        ),
    }
}

// ─── Tests ────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(role: Role, content: &str) -> Message {
        Message {
            turn_identity: None,
            images: vec![],
            id: format!("m_{}", uuid::Uuid::new_v4().simple()),
            role,
            content: content.to_string(),
            reasoning: None,
            tool_calls: None,
            tool_call_id: None,
            created_at: 0,
        }
    }

    #[test]
    fn recovery_identity_is_not_sent_to_builtin_provider() {
        let registry = Arc::new(crate::llm::turn_lifecycle::TurnLifecycleRegistry::default());
        let lease = registry.register(
            "conv".into(),
            Some("private-turn".into()),
            "desktop".into(),
            None,
            Some("private-session".into()),
            Some("private-owner".into()),
        );
        let mut message = msg(Role::User, "safe prompt");
        let before = serde_json::to_value(convert_messages(&[message.clone()])).unwrap();
        message.turn_identity = Some(lease.identity());
        assert_eq!(
            before,
            serde_json::to_value(convert_messages(&[message])).unwrap()
        );
    }

    #[test]
    fn converts_tool_role_to_native_tool_with_id() {
        // 结构化改造:Tool 角色保留 role=tool,带原生 tool_call_id 关联
        // assistant 调用(OpenAI 协议要求),content 不再有 `[tool result N]:`
        // 文本前缀。
        let mut m = msg(Role::Tool, "result-1");
        m.tool_call_id = Some("tc_42".into());
        let converted = convert_messages(&[msg(Role::System, "sys"), m]);
        assert_eq!(converted[0].role, "system");
        assert_eq!(converted[1].role, "tool");
        assert_eq!(converted[1].content, "result-1");
        assert_eq!(converted[1].tool_call_id.as_deref(), Some("tc_42"));
        assert!(converted[1].tool_calls.is_none());
    }

    #[test]
    fn converts_empty_tool_result_to_placeholder() {
        // 空结果给占位(无序号前缀),role=tool + tool_call_id 仍带。
        let mut m = msg(Role::Tool, "  ");
        m.tool_call_id = Some("tc_1".into());
        let converted = convert_messages(&[m]);
        assert_eq!(converted[0].role, "tool");
        assert_eq!(converted[0].content, "[empty tool result]");
        assert_eq!(converted[0].tool_call_id.as_deref(), Some("tc_1"));
    }

    #[test]
    fn converts_empty_user_message_to_placeholder() {
        // 防御一致性:异常历史下空 user 消息也需占位(代理端校验非空)。
        let converted = convert_messages(&[msg(Role::User, "  ")]);
        assert_eq!(converted[0].content, "[empty user message]");
    }

    #[test]
    fn converts_empty_assistant_content_to_placeholder() {
        // 空 content 且无 tool_calls(异常/被过滤的回答)→ 中性占位
        // `[empty response]`(不能贴假记忆占位)。
        let converted = convert_messages(&[msg(Role::Assistant, "")]);
        assert_eq!(converted[0].content, "[empty response]");
    }

    #[test]
    fn assistant_tool_calls_mapped_to_native_field() {
        // 空 content + 有 tool_calls(纯工具调用轮):content 空,tool_calls
        // 走原生结构化字段(id/name/arguments),不再有 `[tool call: ...]` 文本。
        let mut m = msg(Role::Assistant, "");
        m.tool_calls = Some(vec![crate::llm::types::ToolCall {
            id: "tc1".into(),
            name: "run_shell".into(),
            args: serde_json::json!({"cmd": "ls"}),
            status: crate::llm::types::ToolCallStatus::Done,
            output: None,
            output_full: None,
            output_truncated: None,
            redactions: None,
            error: None,
            started_at: 0,
            finished_at: None,
        }]);
        let converted = convert_messages(&[m]);
        assert_eq!(converted[0].role, "assistant");
        assert_eq!(converted[0].content, "");
        let calls = converted[0]
            .tool_calls
            .as_ref()
            .expect("tool_calls present");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "tc1");
        assert_eq!(calls[0].kind, "function");
        assert_eq!(calls[0].function.name, "run_shell");
        // arguments 是 JSON 字符串(OpenAI 流式协议口径,非对象)。
        assert_eq!(calls[0].function.arguments, r#"{"cmd":"ls"}"#);
    }

    #[test]
    fn assistant_text_and_tool_calls_coexist() {
        // assistant 既有文本回答又有 tool_calls:content 保留文本,tool_calls
        // 结构化(args 较长时按 500 字节截断)。
        let mut m = msg(Role::Assistant, "I'll list the directory.");
        m.tool_calls = Some(vec![crate::llm::types::ToolCall {
            id: "tc1".into(),
            name: "run_shell".into(),
            args: serde_json::json!({"cmd": "ls -la"}),
            status: crate::llm::types::ToolCallStatus::Done,
            output: None,
            output_full: None,
            output_truncated: None,
            redactions: None,
            error: None,
            started_at: 0,
            finished_at: None,
        }]);
        let converted = convert_messages(&[m]);
        assert_eq!(converted[0].content, "I'll list the directory.");
        let calls = converted[0].tool_calls.as_ref().unwrap();
        assert_eq!(calls[0].function.name, "run_shell");
        assert_eq!(calls[0].function.arguments, r#"{"cmd":"ls -la"}"#);
    }

    #[test]
    fn converts_multi_turn_tool_loop() {
        // 回归锁:多步工具循环的 assistant(tool_calls)→ tool(result) 配对
        // 必须保持结构化(role 序列 + tool_call_id 关联)。防止未来回退到
        // 文本化([tool call: ...] / [tool result N]:)—— 那会让模型模仿
        // 文本输出,导致工具调用失败(本次改造要消除的根因)。
        let mut assistant = msg(Role::Assistant, "");
        assistant.tool_calls = Some(vec![crate::llm::types::ToolCall {
            id: "call_99".into(),
            name: "run_shell".into(),
            args: serde_json::json!({"cmd": "pwd"}),
            status: crate::llm::types::ToolCallStatus::Done,
            output: None,
            output_full: None,
            output_truncated: None,
            redactions: None,
            error: None,
            started_at: 0,
            finished_at: None,
        }]);
        let mut tool_result = msg(Role::Tool, "/Users/u");
        tool_result.tool_call_id = Some("call_99".into());

        let converted = convert_messages(&[assistant, tool_result]);
        assert_eq!(converted[0].role, "assistant");
        assert_eq!(converted[0].content, "");
        assert_eq!(converted[0].tool_calls.as_ref().unwrap()[0].id, "call_99");
        assert_eq!(converted[1].role, "tool");
        assert_eq!(converted[1].content, "/Users/u");
        assert_eq!(converted[1].tool_call_id.as_deref(), Some("call_99"));
    }

    #[test]
    fn assistant_reasoning_serialized_as_reasoning_content() {
        // CRITICAL(2026-09-09):thinking 模式下带 tool_calls 的 assistant
        // 历史,后续轮次必须把 reasoning_content 一起回传,否则 DeepSeek
        // 400("The `reasoning_content` in the thinking mode must be passed
        // back to the API.")→ 代理表现为 502,第二轮起必失败。BYOK 路径
        // 一直透传(openai_compatible.rs 的
        // convert_message_assistant_with_reasoning_keeps_both),内置模型
        // 路径此前漏传 —— 本测试锁死两侧对齐。
        let mut m = msg(Role::Assistant, "");
        m.reasoning = Some("先列目录再读文件".into());
        m.tool_calls = Some(vec![crate::llm::types::ToolCall {
            id: "tc1".into(),
            name: "run_shell".into(),
            args: serde_json::json!({"cmd": "ls"}),
            status: crate::llm::types::ToolCallStatus::Done,
            output: None,
            output_full: None,
            output_truncated: None,
            redactions: None,
            error: None,
            started_at: 0,
            finished_at: None,
        }]);
        let converted = convert_messages(&[m]);
        let v = serde_json::to_value(&converted[0]).expect("serialize");
        assert_eq!(v["reasoning_content"], "先列目录再读文件");
        assert_eq!(v["tool_calls"][0]["id"], "tc1");
    }

    #[test]
    fn reasoning_content_omitted_when_absent_or_empty() {
        // None / 空白 reasoning 不出现在 wire 上(skip_serializing_if)——
        // 非 thinking 历史不带多余字段。
        for reasoning in [None, Some(String::new()), Some("   ".into())] {
            let mut m = msg(Role::Assistant, "hi");
            m.reasoning = reasoning;
            let converted = convert_messages(&[m]);
            let v = serde_json::to_value(&converted[0]).expect("serialize");
            assert!(
                v.get("reasoning_content").is_none(),
                "reasoning_content must be omitted, got {v}"
            );
        }
        // 防御:reasoning 只应出现在 assistant 消息上(agent.rs 只为
        // assistant 写 reasoning)—— 异常数据(非 assistant 角色带
        // reasoning)同样不序列化。
        let mut m = msg(Role::User, "hi");
        m.reasoning = Some("stray reasoning".into());
        let converted = convert_messages(&[m]);
        let v = serde_json::to_value(&converted[0]).expect("serialize");
        assert!(v.get("reasoning_content").is_none());
    }

    #[test]
    fn preserves_long_reasoning_user_and_system_content_without_truncation() {
        let long_reasoning = "r".repeat(128 * 1024);
        let mut assistant = msg(Role::Assistant, "hi");
        assistant.reasoning = Some(long_reasoning.clone());
        let long_user = "a".repeat(256 * 1024);
        let long_system = "系".repeat(12_000); // 36,000 字节 > 旧 24KiB 上限
        let converted = convert_messages(&[
            msg(Role::System, &long_system),
            msg(Role::User, &long_user),
            assistant,
        ]);
        assert_eq!(converted[0].content, long_system);
        assert_eq!(converted[1].content, long_user);
        assert_eq!(
            converted[2].reasoning_content.as_deref(),
            Some(long_reasoning.as_str())
        );
    }

    #[test]
    fn rendered_system_prompt_fits_proxy_system_cap() {
        const PROMPT_SIZE_BUDGET: usize = 24576;
        const FINALIZATION_HEADROOM: usize = 512;
        // 2026-08-16 review fix:原测试只渲染 base 工具集
        // (run_shell/list_dir/probe_env + tavily),漏掉了桌面端无条件注册的
        // terminal_read / task_list / agent_config —— 真实桌面一轮渲染的是
        // 全量 9 工具(llm_commands.rs::llm_chat 每轮无条件注册 7 个 +
        // Tavily 按配置追加 2 个),带 Tavily 时英文 prompt 曾超上限被静默
        // 截断而此测试仍绿。这里改为渲染真实桌面配置 + 现实长度 home。
        // 2026-08-21:agent_manage(第 10 个无条件注册工具)入列。
        // 2026-09-02:schedule_manage(第 11 个,桌面每回合随任务快照注册,
        // 见 llm_commands.rs)入列;zh/en 双侧为腾字节同 PR 各压缩了
        // task_list / agent_config / agent_manage 三行
        // (system_prompt.rs / system_prompt_en.rs)。
        // 2026-09-19:task_queue(第 12 个,桌面每回合随队列快照注册)入列;
        // 为腾字节同 PR 压缩了两连击规则的重复表述等(见 system_prompt*.rs)。
        // 2026-09-23:agent_state(第 13 个,桌面每回合非 slim 分支无条件注册,
        // 见 llm_commands.rs)入列 —— 此前清单漏了它,tripwire 失真(Task 6
        // 实测含 agent_state 的 6 个 locale×flavor 组合全超 cap);为腾字节
        // 同 PR 压缩了 zh/en 两侧的空输出自检节 / 决策流程 / 工具调用预算 /
        // 负向正向 few-shot / 任务交接 / 调度纪律小节等措辞(不动 policy
        // 三张表与 deny 类别语义),见 system_prompt.rs / system_prompt_en.rs。
        // 2026-09-24:agent_report(第 14 个,桌面非 slim 分支无条件注册,
        // llm_commands.rs 与 agent_state 同块)入列 —— Task 9 加 agent_report
        // 工具清单行后,缺它 tripwire 会比生产 prompt 少算一行;双保险守卫
        // system_prompt.rs::full_desktop_tool_list_with_agent_report_fits_proxy_cap
        // 保留不动(共享常量重构留后续)。
        let tools = [
            "run_shell",
            "list_dir",
            "probe_env",
            "terminal_read",
            "terminal_write",
            "task_list",
            "schedule_manage",
            "task_queue",
            "agent_config",
            "agent_manage",
            "tavily_search",
            "tavily_extract",
            "agent_state",
            "agent_report",
        ];
        // Windows CI 修复(2026-08-25):prompt 按 flavor 渲染,此前只测
        // host flavor,Windows runner 上 Windows 文案比 macOS 长 ~340B
        // (zh 24171B / en 24359B),顶穿了 512B headroom。改为逐 flavor
        // 显式渲染断言两层不变量:
        //   1. 硬不变量(全平台):prompt + **真实** finalization 后缀
        //      (agent.rs 的 FINALIZATION_SUFFIX_*,同一 const 无 drift)
        //      必须放得下 cap —— 否则 final 轮后缀被静默截断。
        //   2. 早期预警(unix flavor):保留 512B headroom 断言,prompt
        //      膨胀在真正撞 cap 之前先红。
        //   Windows flavor 只守硬不变量:当前 en 余量仅 ~126B(2026-09-23
        //   v2.4.0 修复轮实测),没有 512B 冗余可让 —— Windows 文案再加内容时
        //   此测试变红即必须先精简 Windows 文案或双侧提额,别想着放松断言。
        // 2026-09-29 复审第三轮(#5):trusted_root 被插值进 prompt 正文
        // ~22 处,而 Windows 真实路径(`C:\Users\<用户名>\.kaya`)比此前
        // 测试用的 21B mac 形态长一截 —— 长用户名用户(企业域账号常见)的
        // 生产 prompt 会在 tripwire 全绿的情况下静默超帽被截。渲染基线改为
        // 39B 的写实长 Windows 路径(TRIPWIRE_HOME),把路径长度风险纳入
        // 硬不变量。实测该基线下 prompt 曾超帽(zh/Windows 满档折算
        // 24787B),同 PR 对 zh/en 各做了 ~500B 同义压缩(锚点不动)。
        // 2026-09-29 复审第四轮:基线常量单一来源化(此前本文件两处 +
        // system_prompt.rs 一处共三份拷贝,名字还不一样),改基线只改
        // system_prompt.rs 模块级那一处。
        use crate::llm::system_prompt::TRIPWIRE_HOME;
        for locale in [
            crate::llm::locale::Locale::ZhCn,
            crate::llm::locale::Locale::En,
        ] {
            let suffix = match locale {
                crate::llm::locale::Locale::ZhCn => crate::llm::agent::FINALIZATION_SUFFIX_ZH,
                crate::llm::locale::Locale::En => crate::llm::agent::FINALIZATION_SUFFIX_EN,
            };
            for os in [
                crate::llm::policy::OsFlavor::Macos,
                crate::llm::policy::OsFlavor::Linux,
                crate::llm::policy::OsFlavor::Windows,
            ] {
                let prompt = match locale {
                    crate::llm::locale::Locale::ZhCn => {
                        crate::llm::system_prompt::system_prompt_for(os, TRIPWIRE_HOME, &tools)
                    }
                    crate::llm::locale::Locale::En => {
                        crate::llm::system_prompt_en::system_prompt_en_for(
                            os,
                            TRIPWIRE_HOME,
                            &tools,
                        )
                    }
                };
                assert!(
                    prompt.len() + suffix.len() <= PROMPT_SIZE_BUDGET,
                    "{locale:?}/{os:?} system prompt {} bytes + finalization suffix {} bytes exceeds budget {PROMPT_SIZE_BUDGET} (超出 {} 字节)",
                    prompt.len(),
                    suffix.len(),
                    prompt.len() + suffix.len() - PROMPT_SIZE_BUDGET
                );
                if !os.is_windows() {
                    assert!(
                        prompt.len() + FINALIZATION_HEADROOM <= PROMPT_SIZE_BUDGET,
                        "{locale:?}/{os:?} system prompt {} bytes + finalization headroom {FINALIZATION_HEADROOM} exceeds budget {PROMPT_SIZE_BUDGET} (超出 {} 字节)",
                        prompt.len(),
                        prompt.len() + FINALIZATION_HEADROOM - PROMPT_SIZE_BUDGET
                    );
                }
            }
        }
    }

    #[test]
    fn rendered_system_prompt_with_full_methodology_fits_proxy_cap() {
        // 满档注入 tripwire(2026-09-25 review round 2):上面的
        // rendered_system_prompt_fits_proxy_system_cap 用无 methodology.md 的
        // trusted_root(走内置兜底),覆盖不到「用户写满规范文件」的形态 ——
        // commander 角色段每回合现读用户文件(methodology.rs),注入字节不在
        // 既有 tripwire 覆盖内。这里 trusted_root 指向含超限 methodology.md
        // 的 tempdir:文件 > MAX_METHODODOLOGY_BYTES,注入的是截断后的
        // 上限 + 15B 尾缀(= 真实最坏注入形态)。
        //
        // 口径修正(实测 2026-09-25):trusted_root 同时被插值进 prompt 正文
        // (~22 处),tempdir 路径(59B)比生产根长,直接断言会把 prompt
        // 撑出假越界。规范注入量与路径插值无关,故分三步折算回生产形态:
        //   生产满档长度 = 生产根内置兜底长度 + (tempdir 满档 − tempdir 内置兜底)
        // 同 locale × flavor 分平台渲染,断言硬不变量(+ finalization 后缀
        // ≤ MAX_SYSTEM_BYTES)—— 实测 en/Windows 是全矩阵最坏形态之一。
        // 2026-09-29 复审第三轮(#5):生产根从 21B 的 "/Users/username/.kaya"
        // 改为 39B 写实长 Windows 路径(`C:\Users\<长用户名>\.kaya`)——
        // 路径插值 ~22 处,长用户名用户的生产 prompt 比旧基线长 ~400B,
        // 旧基线下 CI 全绿而生产静默超帽。新基线纳入硬不变量。
        // 2026-09-29 复审第四轮:PROD_ROOT 与上方 tripwire 的基线是同一
        // 个字面量,单一来源化为 system_prompt::TRIPWIRE_HOME(名字也
        // 统一,改基线只改一处)。
        let tools = [
            "run_shell",
            "list_dir",
            "probe_env",
            "terminal_read",
            "terminal_write",
            "task_list",
            "schedule_manage",
            "task_queue",
            "agent_config",
            "agent_manage",
            "tavily_search",
            "tavily_extract",
            "agent_state",
            "agent_report",
        ];
        let render =
            |locale: crate::llm::locale::Locale, os: crate::llm::policy::OsFlavor, root: &str| {
                match locale {
                    crate::llm::locale::Locale::ZhCn => {
                        crate::llm::system_prompt::system_prompt_for(os, root, &tools)
                    }
                    crate::llm::locale::Locale::En => {
                        crate::llm::system_prompt_en::system_prompt_en_for(os, root, &tools)
                    }
                }
            };
        let dir = tempfile::tempdir().unwrap();
        let tmp_root = dir.path().to_str().unwrap().to_string();
        for locale in [
            crate::llm::locale::Locale::ZhCn,
            crate::llm::locale::Locale::En,
        ] {
            let suffix = match locale {
                crate::llm::locale::Locale::ZhCn => crate::llm::agent::FINALIZATION_SUFFIX_ZH,
                crate::llm::locale::Locale::En => crate::llm::agent::FINALIZATION_SUFFIX_EN,
            };
            for os in [
                crate::llm::policy::OsFlavor::Macos,
                crate::llm::policy::OsFlavor::Linux,
                crate::llm::policy::OsFlavor::Windows,
            ] {
                let prod_builtin =
                    render(locale, os, crate::llm::system_prompt::TRIPWIRE_HOME).len();
                let tmp_builtin = render(locale, os, &tmp_root).len();
                std::fs::write(
                    dir.path().join("methodology.md"),
                    "a".repeat(crate::llm::methodology::MAX_METHODODOLOGY_BYTES + 60),
                )
                .unwrap();
                let tmp_full = render(locale, os, &tmp_root).len();
                std::fs::remove_file(dir.path().join("methodology.md")).unwrap();
                let prod_full = prod_builtin + (tmp_full - tmp_builtin);
                const PROMPT_SIZE_BUDGET: usize = 24576;
                assert!(
                    prod_full + suffix.len() <= PROMPT_SIZE_BUDGET,
                    "{locale:?}/{os:?} system prompt with full-size user methodology {prod_full} bytes (prod-equivalent) + finalization suffix {} bytes exceeds budget {PROMPT_SIZE_BUDGET} (超出 {} 字节)",
                    suffix.len(),
                    prod_full + suffix.len() - PROMPT_SIZE_BUDGET
                );
            }
        }
    }

    #[test]
    fn preserves_full_history_over_20_messages_and_leading_system_prefix() {
        let mut msgs = vec![
            msg(Role::System, "sys"),
            msg(Role::System, "核心记忆(用户确认的长期事实):\n- 偏好 vim\n"),
        ];
        for i in 0..30 {
            msgs.push(msg(Role::User, &format!("m{i}")));
        }
        let kept = trim_for_proxy(convert_messages(&msgs));
        assert_eq!(kept.len(), 32);
        assert_eq!(kept[0].content, "sys");
        assert!(kept[1].content.contains("核心记忆"));
        assert_eq!(kept[2].content, "m0");
        assert_eq!(kept.last().unwrap().content, "m29");
    }

    // ─── Tool 配对完整性(2026-08-05 review 修复)──────────────────────────
    //
    // 结构化透传后历史必须满足 OpenAI 配对约束:tool 消息必须回答窗口内某个
    // assistant 的 tool_call,assistant 的每个 tool_call 必须有 tool 回答。
    // trim_for_proxy 按「最老先丢」裁剪,assistant 比其 tool 结果老,裁边界
    // 会在窗口头部留下孤儿 tool 消息(DeepSeek 400);旧持久化历史还可能有
    // tool_call_id=None 的 tool 消息。修复:裁剪后统一走 repair  Pass。

    /// 构造一个 kaya ToolCall(测试辅助,与文件内既有字面量同构)。
    fn tc(id: &str, name: &str, args: serde_json::Value) -> crate::llm::types::ToolCall {
        crate::llm::types::ToolCall {
            id: id.into(),
            name: name.into(),
            args,
            status: crate::llm::types::ToolCallStatus::Done,
            output: None,
            output_full: None,
            output_truncated: None,
            redactions: None,
            error: None,
            started_at: 0,
            finished_at: None,
        }
    }

    #[test]
    fn repair_drops_tool_with_none_id_and_strips_dangling_call() {
        // 旧持久化历史:tool 消息 tool_call_id=None(字段引入前的数据)。
        // 修复后:该 tool 消息被丢弃;assistant 的 call_1 随之无回答 →
        // tool_calls 剥光置 None,空 content 落中性占位(代理端非空校验)。
        let mut a = msg(Role::Assistant, "");
        a.tool_calls = Some(vec![tc(
            "call_1",
            "run_shell",
            serde_json::json!({"cmd":"ls"}),
        )]);
        let t = msg(Role::Tool, "ancient result"); // tool_call_id 保持 None
        let trimmed = trim_for_proxy(convert_messages(&[a, t]));
        assert_eq!(trimmed.len(), 1, "got {} messages", trimmed.len());
        assert_eq!(trimmed[0].role, "assistant");
        assert!(trimmed[0].tool_calls.is_none());
        assert_eq!(trimmed[0].content, "[empty response]");
    }

    #[test]
    fn repair_drops_tool_message_with_unknown_id() {
        // tool 消息的 id 在窗口内没有任何 assistant 调用与之对应 → 丢弃。
        let mut t = msg(Role::Tool, "ghost result");
        t.tool_call_id = Some("ghost".into());
        let trimmed = trim_for_proxy(convert_messages(&[msg(Role::User, "hi"), t]));
        assert_eq!(trimmed.len(), 1);
        assert_eq!(trimmed[0].role, "user");
    }

    #[test]
    fn repair_preserves_complete_tool_pairs() {
        // 健康配对不得被 repair 误伤:assistant(call_1)+tool(call_1) 原样保留。
        let mut a = msg(Role::Assistant, "");
        a.tool_calls = Some(vec![tc(
            "call_1",
            "run_shell",
            serde_json::json!({"cmd":"pwd"}),
        )]);
        let mut t = msg(Role::Tool, "/Users/u");
        t.tool_call_id = Some("call_1".into());
        let trimmed = trim_for_proxy(convert_messages(&[a, t]));
        assert_eq!(trimmed.len(), 2);
        assert_eq!(trimmed[0].tool_calls.as_ref().unwrap()[0].id, "call_1");
        assert_eq!(trimmed[1].role, "tool");
        assert_eq!(trimmed[1].tool_call_id.as_deref(), Some("call_1"));
    }

    #[test]
    fn convert_large_tool_arguments_pass_through_untruncated() {
        let long_cmd = "x".repeat(20_000);
        let mut a = msg(Role::Assistant, "");
        a.tool_calls = Some(vec![tc(
            "call_1",
            "run_shell",
            serde_json::json!({"cmd": long_cmd}),
        )]);
        let converted = convert_messages(&[a]);
        let args = &converted[0].tool_calls.as_ref().unwrap()[0]
            .function
            .arguments;
        let parsed: serde_json::Value =
            serde_json::from_str(args).expect("arguments must be valid JSON after conversion");
        assert_eq!(parsed["cmd"].as_str(), Some(long_cmd.as_str()));
    }

    #[test]
    fn convert_terminal_write_sized_arguments_pass_through() {
        // 回归锁(2026-08-21):terminal_write 的最大合法调用(text ≤ 4096B)
        // 在历史里必须原样可见。500 字节上限时代码里长文本 terminal_write
        // 全部变成 `{"_truncated":true,...}` 占位符,模型看不到自己发过的
        // text,误判「参数没传进去」反复重发,对方 agent 重复收到同一指令。
        // text 故意做**最坏 JSON 转义**:引号/反斜杠/换行/制表,序列化后
        // 每个字符占 2 字节 —— 4096 字节 ≈ 8.3KB args,16KiB 上限必须放行。
        let mut text = String::new();
        while text.len() < 4096 {
            text.push_str("\"\\\n\t\\\"\n");
        }
        text.truncate(4096);
        assert_eq!(text.len(), 4096);
        let mut a = msg(Role::Assistant, "");
        a.tool_calls = Some(vec![tc(
            "call_1",
            "terminal_write",
            serde_json::json!({"tab_id": "45fc4cc0-5293-46f2-90d8-5b642e70b140", "text": text}),
        )]);
        let converted = convert_messages(&[a]);
        let args = &converted[0].tool_calls.as_ref().unwrap()[0]
            .function
            .arguments;
        assert!(
            args.len() > 8192,
            "worst-case escaping must stress the limit, got {} bytes",
            args.len()
        );
        let parsed: serde_json::Value =
            serde_json::from_str(args).expect("arguments must be valid JSON after conversion");
        assert!(
            parsed.get("_truncated").is_none(),
            "terminal_write args must not degrade to placeholder: {args}"
        );
        assert_eq!(
            parsed["text"].as_str().unwrap(),
            text,
            "full text must survive history conversion byte-for-byte"
        );
    }

    #[test]
    fn parses_text_delta_chunk() {
        let chunk: SseChunk = serde_json::from_str(
            r#"{"id":"x","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"content":"你"},"finish_reason":null}]}"#,
        )
        .unwrap();
        let c = chunk.choices.as_ref().unwrap().first().unwrap();
        assert_eq!(c.delta.content.as_deref(), Some("你"));
        assert_eq!(c.finish_reason.as_deref(), None);
    }

    #[test]
    fn parses_reasoning_content_delta() {
        let chunk: SseChunk = serde_json::from_str(
            r#"{"choices":[{"delta":{"reasoning_content":"思考中"},"finish_reason":null}]}"#,
        )
        .unwrap();
        let c = chunk.choices.as_ref().unwrap().first().unwrap();
        assert_eq!(c.delta.reasoning_content.as_deref(), Some("思考中"));
    }

    #[test]
    fn sse_chunk_parses_usage_when_present() {
        let json = r#"{"choices":[],"usage":{"prompt_tokens":11,"completion_tokens":7,"total_tokens":18}}"#;
        let chunk: SseChunk = serde_json::from_str(json).unwrap();
        let u = chunk.usage.unwrap();
        assert_eq!(u.prompt_tokens, Some(11));
        assert_eq!(u.completion_tokens, Some(7));
        assert_eq!(u.total_tokens, Some(18));
    }

    #[test]
    fn sse_chunk_without_usage_is_none() {
        let json = r#"{"choices":[{"delta":{"content":"hi"}}]}"#;
        let chunk: SseChunk = serde_json::from_str(json).unwrap();
        assert!(chunk.usage.is_none());
    }

    #[test]
    fn merges_tool_call_deltas_by_index() {
        let mut acc: Vec<PartialToolCall> = Vec::new();
        merge_tool_delta(
            &mut acc,
            &serde_json::from_str(
                r##"{"index":0,"id":"call_1","function":{"name":"run_shell","arguments":"{\"cmd\":\""}}"##,
            )
            .unwrap(),
        );
        merge_tool_delta(
            &mut acc,
            &serde_json::from_str(r##"{"index":0,"function":{"arguments":"ls\"}"}}"##).unwrap(),
        );
        assert_eq!(acc.len(), 1);
        assert_eq!(acc[0].id, "call_1");
        assert_eq!(acc[0].name, "run_shell");
        // 第一片 arguments = `{"cmd":"`,第二片 = `ls"}` → 拼接为完整 JSON。
        assert_eq!(acc[0].args, r#"{"cmd":"ls"}"#);
    }

    #[test]
    fn merge_tool_delta_caps_slot_count() {
        // 2026-08-04 review P1:槽数无上限会让恶意/异常上游(单调递增 index,
        // 每片 ~60 字节)把聚合缓冲撑到百万级(~100MB+)。超
        // MAX_TOOL_ACC_SLOTS 的新 index 静默丢弃(服务端自身最多 16 个工具)。
        let mut acc: Vec<PartialToolCall> = Vec::new();
        for i in 0..(MAX_TOOL_ACC_SLOTS + 5) {
            let delta: SseToolCallDelta = serde_json::from_str(&format!(
                r#"{{"index":{i},"id":"c_{i}","function":{{"name":"run_shell","arguments":"{{}}"}}}}"#
            ))
            .unwrap();
            merge_tool_delta(&mut acc, &delta);
        }
        assert_eq!(acc.len(), MAX_TOOL_ACC_SLOTS);
        // 前 MAX 个保留,超限的丢弃。
        assert!(acc.iter().any(|s| s.index == 0));
        assert!(!acc.iter().any(|s| s.index == MAX_TOOL_ACC_SLOTS));
    }

    #[test]
    fn tool_args_aggregation_truncates_at_utf8_boundary() {
        // 回归锁:MAX_TOOL_ARGS_BYTES 截断必须经字符边界回退 ——
        // 预置槽位使剩余空间(room)落在 3 字节中文字符中间,断言
        // 不 panic 且聚合长度 ≤ 上限(此前 `&args[..room]` 会 panic)。
        let mut acc: Vec<PartialToolCall> = Vec::new();
        // 第一片填满到距上限 1 字节处("a" * (MAX_TOOL_ARGS_BYTES - 1))。
        let near_cap = "a".repeat(MAX_TOOL_ARGS_BYTES - 1);
        let first = format!(r#"{{"index":0,"function":{{"arguments":"{near_cap}"}}}}"#);
        merge_tool_delta(&mut acc, &serde_json::from_str(&first).unwrap());
        // 第二片是中文(3 字节/字):room=1,字符边界回退 → 追加 0 字节。
        let second = r##"{"index":0,"function":{"arguments":"中文"}}"##;
        merge_tool_delta(&mut acc, &serde_json::from_str(second).unwrap());
        assert_eq!(acc.len(), 1);
        assert_eq!(acc[0].args.len(), MAX_TOOL_ARGS_BYTES - 1, "截断不超限");
        assert!(
            acc[0].args.is_char_boundary(acc[0].args.len()),
            "结尾在字符边界"
        );
    }

    #[test]
    fn maps_http_errors_to_user_readable_messages() {
        assert!(map_http_error(401, "invalid or expired token", None)
            .to_string()
            .contains("请重新登录"));
        // 401 剥离 detail:服务端 message 可能回显 Authorization 头片段
        // (JWT header + payload),不得拼进用户可见错误。
        let msg401 = map_http_error(
            401,
            "invalid token: eyJhbGciOiJSUzI1NiIsInR5cCI6IkpXVCJ9.xxxxx",
            None,
        )
        .to_string();
        assert!(
            msg401.contains("登录已过期或无效,请重试;若仍失败请重新登录"),
            "401 message: {msg401}"
        );
        assert!(
            !msg401.contains("eyJhbGciOiJSUzI1NiIsInR5cCI6IkpXVCJ9"),
            "401 message must not echo JWT fragment: {msg401}"
        );
        assert!(map_http_error(
            403,
            "active subscription with access to this app is required",
            None
        )
        .to_string()
        .contains("订阅"));
        assert!(map_http_error(404, "chat is not enabled", None)
            .to_string()
            .contains("未启用"));
        assert!(
            map_http_error(429, "chat upstream rate limit exceeded", None)
                .to_string()
                .contains("繁忙")
        );
        assert!(map_http_error(502, "chat upstream error", None)
            .to_string()
            .contains("上游"));
    }

    // ─── relay_sse 端到端测试(mock 上游 TCP 服务器)──────────────────

    use std::io::{Read, Write};

    /// 起一个本地 TCP 服务器模拟 yunhou `/chat` 上游:收到请求后调用
    /// `respond(authorization_header, request_body)` 生成 SSE 响应体,
    /// 写完立即关闭连接(客户端读到 EOF → relay_sse 的 None 分支)。
    /// 返回可用的 base_url。
    fn mock_upstream(respond: impl FnOnce(&str, &str) -> String + Send + 'static) -> String {
        mock_upstream_status(200, respond)
    }

    /// 同 `mock_upstream`,但可指定 HTTP 状态码(非 2xx 错误路径测试用;
    /// 响应 Content-Type 为 JSON,与生产错误 envelope 一致)。
    fn mock_upstream_status(
        status: u16,
        respond: impl FnOnce(&str, &str) -> String + Send + 'static,
    ) -> String {
        // 2026-08-04 review:200 默认 SSE content-type,非 200 默认 JSON。
        let content_type = if status == 200 {
            "text/event-stream"
        } else {
            "application/json"
        };
        mock_upstream_status_with_content_type(status, content_type, respond)
    }

    /// 同 `mock_upstream_status`,但可显式指定 Content-Type —— 覆盖
    /// 200+application/json(网关把业务错误包装成 200 的非流式响应)路径
    /// (2026-08-04 review:原 mock 对 200 硬编码 SSE,该路径无法构造)。
    fn mock_upstream_status_with_content_type(
        status: u16,
        content_type: &'static str,
        respond: impl FnOnce(&str, &str) -> String + Send + 'static,
    ) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            // 读完请求头(headers 结束于 \r\n\r\n)。header 与 body 可能
            // 跨 TCP 分段,不能假设同一次 read 到达。
            loop {
                let n = stream.read(&mut tmp).unwrap();
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
                if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            let req = String::from_utf8_lossy(&buf);
            let (head, body_prefix) = req.split_once("\r\n\r\n").unwrap_or((&req, ""));
            // 按 Content-Length 补齐 body(请求体可能跨分段,read 到的
            // 只是前缀)。
            let content_length = head
                .lines()
                .find_map(|l| {
                    l.to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .and_then(|v| v.trim().parse::<usize>().ok())
                })
                .unwrap_or(0);
            let mut body_bytes: Vec<u8> = body_prefix.as_bytes().to_vec();
            while body_bytes.len() < content_length {
                let n = stream.read(&mut tmp).unwrap();
                if n == 0 {
                    break;
                }
                body_bytes.extend_from_slice(&tmp[..n]);
            }
            // 字节累积后统一解码:分段切割点落在多字节 UTF-8 字符中间时,
            // 逐段 from_utf8_lossy 会把半个字符替换成 U+FFFD(JSON 解析
            // 失败 → 断言误报)。统一解码无此问题。
            let body = String::from_utf8(body_bytes).expect("request body must be valid UTF-8");
            let auth = head
                .lines()
                .find(|l| l.to_ascii_lowercase().starts_with("authorization:"))
                .map(|l| l.to_string())
                .unwrap_or_default();
            let body_text = respond(&auth, &body);
            let reason = match status {
                200 => "OK",
                401 => "Unauthorized",
                403 => "Forbidden",
                404 => "Not Found",
                429 => "Too Many Requests",
                502 => "Bad Gateway",
                _ => "Error",
            };
            let header = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nConnection: close\r\n\r\n"
            );
            stream.write_all(header.as_bytes()).unwrap();
            stream.write_all(body_text.as_bytes()).unwrap();
            stream.flush().unwrap();
            drop(stream); // 关闭连接 → EOF
        });
        format!("http://{addr}")
    }

    fn chat_request(tools: Vec<ToolDefinition>, thinking: bool) -> ChatRequest {
        ChatRequest {
            model: "server-side".into(),
            messages: vec![Message {
                turn_identity: None,
                images: vec![],
                id: "m1".into(),
                role: Role::User,
                content: "hi".into(),
                reasoning: None,
                tool_calls: None,
                tool_call_id: None,
                created_at: 0,
            }],
            tools,
            reasoning_model: None,
            thinking_enabled: thinking,
        }
    }

    async fn collect_events(
        provider: &YunhouChatProvider,
        request: ChatRequest,
    ) -> Vec<(String, String)> {
        let (_, abort_rx) = tokio::sync::watch::channel(false);
        let mut stream = provider
            .stream_chat(request, abort_rx)
            .await
            .expect("stream_chat must succeed");
        let mut out = Vec::new();
        while let Some(ev) = stream.next().await {
            let ev = ev.expect("event must not error");
            match ev {
                StreamEvent::TextDelta { delta, .. } => out.push(("text".into(), delta)),
                StreamEvent::ReasoningDelta { delta, .. } => out.push(("reasoning".into(), delta)),
                StreamEvent::ToolCall { name, args, .. } => {
                    out.push(("tool".into(), format!("{name}:{args}")))
                }
                StreamEvent::Finish { finish_reason, .. } => {
                    out.push(("finish".into(), format!("{finish_reason:?}")))
                }
            }
        }
        out
    }

    /// 与 collect_events 同构,但 Err 事件记录为 ("error", msg) 而非
    /// panic —— 用于断流/异常路径的断言。
    async fn collect_events_lenient(
        provider: &YunhouChatProvider,
        request: ChatRequest,
    ) -> Vec<(String, String)> {
        let (_, abort_rx) = tokio::sync::watch::channel(false);
        let mut stream = provider
            .stream_chat(request, abort_rx)
            .await
            .expect("stream_chat must succeed");
        let mut out = Vec::new();
        while let Some(ev) = stream.next().await {
            match ev {
                Ok(StreamEvent::TextDelta { delta, .. }) => out.push(("text".into(), delta)),
                Ok(StreamEvent::ReasoningDelta { delta, .. }) => {
                    out.push(("reasoning".into(), delta))
                }
                Ok(StreamEvent::ToolCall { name, args, .. }) => {
                    out.push(("tool".into(), format!("{name}:{args}")))
                }
                Ok(StreamEvent::Finish { finish_reason, .. }) => {
                    out.push(("finish".into(), format!("{finish_reason:?}")))
                }
                Err(e) => out.push(("error".into(), e.to_string())),
            }
        }
        out
    }

    /// 握手即失败路径的 Err 收集(非 2xx 在 stream_chat 返回前报错)。
    async fn collect_err(provider: &YunhouChatProvider, request: ChatRequest) -> LlmError {
        let (_, abort_rx) = tokio::sync::watch::channel(false);
        match provider.stream_chat(request, abort_rx).await {
            Err(e) => e,
            Ok(_) => panic!("expected handshake error"),
        }
    }

    #[tokio::test]
    async fn streams_text_deltas_then_stop_from_mock_upstream() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"你\"}}]}\n\n\
                   data: {\"choices\":[{\"delta\":{\"content\":\"好\"}}]}\n\n\
                   data: [DONE]\n\n";
        let base = mock_upstream(move |auth, _body| {
            // HTTP header 名大小写不敏感(reqwest 发小写 authorization)。
            assert!(
                auth.to_ascii_lowercase().contains("bearer tok_test"),
                "unexpected auth header: {auth}"
            );
            sse.to_string()
        });
        let provider = YunhouChatProvider::new(base, "tok_test".into());
        let events = collect_events(&provider, chat_request(vec![], false)).await;
        assert_eq!(
            events,
            vec![
                ("text".into(), "你".into()),
                ("text".into(), "好".into()),
                ("finish".into(), "Stop".into()),
            ]
        );
    }

    #[tokio::test]
    async fn finish_reason_stop_terminates_without_done() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        // review round-1:上游发 finish_reason:"stop" 后挂住连接、不发
        // [DONE](网关异常形态)。stop 必须直接收尾 —— 不能白等 30s
        // idle watchdog。mock 写完 stop chunk 即关连接(EOF),验证
        // Finish(Stop) 到达且 text 不丢。
        let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"答案\"}}]}\n\n\
                   data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n";
        let base = mock_upstream(move |_auth, _body| sse.to_string());
        let provider = YunhouChatProvider::new(base, "tok_test".into());
        let events = collect_events(&provider, chat_request(vec![], false)).await;
        assert_eq!(
            events,
            vec![
                ("text".into(), "答案".into()),
                ("finish".into(), "Stop".into()),
            ]
        );
    }

    /// 收集 Finish 的 finish_reason 与 usage(usage 链路端到端断言用;
    /// collect_events 只留 reason,丢掉 usage)。usage 转 Value 便于逐字段
    /// 断言(Usage 不实现 PartialEq)。
    async fn collect_finish(
        provider: &YunhouChatProvider,
        request: ChatRequest,
    ) -> (FinishReason, Option<serde_json::Value>) {
        let (_, abort_rx) = tokio::sync::watch::channel(false);
        let mut stream = provider
            .stream_chat(request, abort_rx)
            .await
            .expect("stream_chat must succeed");
        let mut finish = None;
        while let Some(ev) = stream.next().await {
            let ev = ev.expect("event must not error");
            if let StreamEvent::Finish {
                finish_reason,
                usage,
                ..
            } = ev
            {
                finish = Some((
                    finish_reason,
                    usage.map(|u| serde_json::to_value(u).expect("usage serializes")),
                ));
            }
        }
        finish.expect("expected a Finish event")
    }

    #[tokio::test]
    async fn stop_finish_carries_usage_from_trailing_usage_chunk() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        // include_usage 的典型形态:usage 出现在 choices 为空的末 chunk
        // (OpenAI / DeepSeek 协议),随后才 [DONE]。Stop Finish 必须携带。
        let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"好\"}}]}\n\n\
                   data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n\
                   data: {\"choices\":[],\"usage\":{\"prompt_tokens\":11,\"completion_tokens\":7,\"total_tokens\":18}}\n\n\
                   data: [DONE]\n\n";
        let base = mock_upstream(move |_auth, _body| sse.to_string());
        let provider = YunhouChatProvider::new(base, "tok_test".into());
        let (reason, usage) = collect_finish(&provider, chat_request(vec![], false)).await;
        assert_eq!(reason, FinishReason::Stop);
        let u = usage.expect("Stop Finish 必须携带上游给的 usage");
        assert_eq!(u["prompt_tokens"], 11);
        assert_eq!(u["completion_tokens"], 7);
        assert_eq!(u["total_tokens"], 18);
    }

    #[tokio::test]
    async fn length_finish_keeps_reason_and_trailing_usage() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let sse = "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"length\"}]}\n\ndata: {\"choices\":[],\"usage\":{\"prompt_tokens\":2,\"completion_tokens\":3,\"total_tokens\":5}}\n\ndata: [DONE]\n\n";
        let base = mock_upstream(move |_, _| sse.into());
        let provider = YunhouChatProvider::new(base, "tok_test".into());
        let (reason, usage) = collect_finish(&provider, chat_request(vec![], false)).await;
        assert_eq!(reason, FinishReason::Length);
        assert_eq!(usage.unwrap()["total_tokens"], 5);
    }

    #[tokio::test]
    async fn finish_reason_bounds_wait_for_a_hung_trailer() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (release, hold) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 8192];
            let _ = socket.read(&mut request).await.unwrap();
            socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n").await.unwrap();
            // 保持 TCP 打开且不再写入,直到客户端自己完成收尾。
            let _ = hold.await;
        });
        let provider = YunhouChatProvider::new(format!("http://{addr}"), "tok_test".into());
        let (reason, usage) = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            collect_finish(&provider, chat_request(vec![], false)),
        )
        .await
        .expect("finish_reason must bound the trailer wait");
        assert_eq!(reason, FinishReason::Stop);
        assert!(usage.is_none());
        let _ = release.send(());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn completed_reason_survives_trailing_error_events() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        for (wire_reason, reason) in [
            ("stop", FinishReason::Stop),
            ("length", FinishReason::Length),
        ] {
            // 完整事件与 EOF 残行分别覆盖正常解析和 flush 分支,均无 [DONE]。
            for ending in ["\n\n", ""] {
                let sse = format!("data: {{\"choices\":[{{\"delta\":{{}},\"finish_reason\":\"{wire_reason}\"}}],\"usage\":{{\"prompt_tokens\":2,\"completion_tokens\":3,\"total_tokens\":5}}}}\n\ndata: {{\"error\":{{\"message\":\"trailer failed\"}}}}{ending}");
                let base = mock_upstream(move |_, _| sse.clone());
                let provider = YunhouChatProvider::new(base, "tok_test".into());
                let (actual, usage) = collect_finish(&provider, chat_request(vec![], false)).await;
                assert_eq!(actual, reason);
                assert_eq!(usage.unwrap()["total_tokens"], 5);
            }
        }
    }

    #[tokio::test]
    async fn broken_chunked_trailer_preserves_completed_reason() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 8192];
            let _ = socket.read(&mut request).await.unwrap();
            let frame = "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"length\"}]}\n\n";
            socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{}\r\n", frame.len(), frame).as_bytes()).await.unwrap();
            // 缺少 0 结尾块,reqwest 在完成帧后读出 body error。
        });
        let provider = YunhouChatProvider::new(format!("http://{addr}"), "tok_test".into());
        let (reason, usage) = collect_finish(&provider, chat_request(vec![], false)).await;
        assert_eq!(reason, FinishReason::Length);
        assert!(usage.is_none());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn finish_chunk_with_inline_usage_is_captured() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        // 部分网关把 usage 与 finish_reason 合并在同一个 chunk 上 ——
        // usage 捕获早于 choices 解析,该形态同样不丢。
        let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"好\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2,\"total_tokens\":5}}\n\n\
                   data: [DONE]\n\n";
        let base = mock_upstream(move |_auth, _body| sse.to_string());
        let provider = YunhouChatProvider::new(base, "tok_test".into());
        let (reason, usage) = collect_finish(&provider, chat_request(vec![], false)).await;
        assert_eq!(reason, FinishReason::Stop);
        let u = usage.expect("finish chunk 内联的 usage 必须被捕获");
        assert_eq!(u["prompt_tokens"], 3);
        assert_eq!(u["total_tokens"], 5);
    }

    #[tokio::test]
    async fn stop_finish_without_usage_stays_none() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        // 上游没给 usage(旧 proxy / 未支持 include_usage):Stop Finish 的
        // usage 保持 None —— 绝不编造数值。
        let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"好\"}}]}\n\n\
                   data: [DONE]\n\n";
        let base = mock_upstream(move |_auth, _body| sse.to_string());
        let provider = YunhouChatProvider::new(base, "tok_test".into());
        let (reason, usage) = collect_finish(&provider, chat_request(vec![], false)).await;
        assert_eq!(reason, FinishReason::Stop);
        assert!(usage.is_none(), "上游没给 usage 时不得编造: {usage:?}");
    }

    #[test]
    fn finish_usage_guard_table() {
        // review I1 回归锁:Finished(Aborted)(补发工具调用 / delta 发送
        // 失败也会产生)不得携带用量;正常结束三种 reason 均携带并清空。
        let usage = || {
            Some(crate::llm::types::Usage {
                prompt_tokens: Some(1),
                completion_tokens: Some(2),
                total_tokens: Some(3),
            })
        };
        for reason in [
            FinishReason::Stop,
            FinishReason::ToolCalls,
            FinishReason::Length,
        ] {
            let mut last = usage();
            assert!(
                finish_usage(&reason, &mut last).is_some(),
                "{reason:?} 应携带 usage"
            );
            assert!(last.is_none(), "{reason:?} take 后应清空");
        }
        let mut last = usage();
        assert!(finish_usage(&FinishReason::Aborted, &mut last).is_none());
        assert!(last.is_some(), "Aborted 不消费 last_usage");
    }

    #[tokio::test]
    async fn parses_multiline_data_and_no_space_data_prefix() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        // SSE 规范:一个事件可有多行 `data:`(以 \n 连接);`data:{...}`
        // 无空格形态合法。两种边界都解析,content 不丢。多行分割点选
        // 在 JSON token 之间(\n 是合法 JSON 空白;落在字符串内则是
        // 非法 JSON,真实上游不会那样发)。
        let sse = "data: {\"choices\":[{\"delta\":\n\
                   data: {\"content\":\"multi\"}}]}\n\n\
                   data:{\"choices\":[{\"delta\":{\"content\":\"nospace\"}}]}\n\n\
                   data: [DONE]\n\n";
        let base = mock_upstream(move |_auth, _body| sse.to_string());
        let provider = YunhouChatProvider::new(base, "tok_test".into());
        let events = collect_events(&provider, chat_request(vec![], false)).await;
        let texts: Vec<&str> = events
            .iter()
            .filter(|(k, _)| k == "text")
            .map(|(_, v)| v.as_str())
            .collect();
        assert_eq!(texts, vec!["multi", "nospace"]);
        assert_eq!(events.last().unwrap().1, "Stop");
    }

    #[tokio::test]
    async fn streams_tool_calls_with_finish_reason_tool_calls() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"function\":{\"name\":\"run_shell\",\"arguments\":\"{\\\"cmd\\\":\\\"ls\\\"}\"}}]},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n",
        );
        let base = mock_upstream(move |_auth, _body| sse.to_string());
        let provider = YunhouChatProvider::new(base, "tok_test".into());
        let events = collect_events(&provider, chat_request(vec![], false)).await;
        assert_eq!(
            events,
            vec![
                ("tool".into(), r#"run_shell:{"cmd":"ls"}"#.into()),
                ("finish".into(), "ToolCalls".into()),
            ]
        );
    }

    #[tokio::test]
    async fn flushes_tool_calls_and_trailing_delta_on_abrupt_stream_end() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        // 上游在 [DONE] 前直接断开:已聚合的 tool_call 与未以空行收尾的
        // 尾部 delta 都必须 flush(流尾 flush 修复的回归锁)。flush 之后
        // 收尾不是 Finish(Stop) 而是 error —— 契约:缺 [DONE] 视为失败
        // (见 stream_end_without_done_surfaces_error_not_stop)。
        let tool_sse = "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"function\":{\"name\":\"run_shell\",\"arguments\":\"{\\\"cmd\\\":\\\"ls\\\"}\"}}]},\"finish_reason\":null}]}\n\n";
        let base = mock_upstream(move |_auth, _body| tool_sse.to_string());
        let provider = YunhouChatProvider::new(base, "tok_test".into());
        let events = collect_events_lenient(&provider, chat_request(vec![], false)).await;
        assert_eq!(
            events,
            vec![
                ("tool".into(), r#"run_shell:{"cmd":"ls"}"#.into()),
                (
                    "error".into(),
                    "network error: yunhou chat stream ended before [DONE]".into()
                ),
            ]
        );

        // 尾部 delta 无空行收尾就断流 → flush 出 TextDelta,随后 error。
        let tail_sse = "data: {\"choices\":[{\"delta\":{\"content\":\"尾\"}}]}";
        let base = mock_upstream(move |_auth, _body| tail_sse.to_string());
        let provider = YunhouChatProvider::new(base, "tok_test".into());
        let events = collect_events_lenient(&provider, chat_request(vec![], false)).await;
        assert_eq!(
            events,
            vec![
                ("text".into(), "尾".into()),
                (
                    "error".into(),
                    "network error: yunhou chat stream ended before [DONE]".into()
                ),
            ]
        );
    }

    #[tokio::test]
    async fn stream_end_without_done_surfaces_error_not_stop() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        // 契约双保险(api-integration-guide:缺 [DONE] 视为失败):[DONE] /
        // finish_reason / 流内 error 均未达的 EOF,半截回答不能渲染成
        // Finish(Stop) —— 必须报错让前端提示重试。覆盖服务端断流注入的
        // error 事件一并丢失的情形(网络切断、未注入 error 的旧版服务端)。
        let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"半截\"}}]}\n\n";
        let base = mock_upstream(move |_auth, _body| sse.to_string());
        let provider = YunhouChatProvider::new(base, "tok_test".into());
        let events = collect_events_lenient(&provider, chat_request(vec![], false)).await;
        assert_eq!(
            events,
            vec![
                ("text".into(), "半截".into()),
                (
                    "error".into(),
                    "network error: yunhou chat stream ended before [DONE]".into()
                ),
            ]
        );
    }

    #[tokio::test]
    async fn abrupt_stream_end_skips_truncated_tool_call() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        // 2026-08-04 review P2:流在 arguments 中途异常终止(无 finish_reason /
        // [DONE] 的 EOF flush 路径)时,聚合的 args 是半截 JSON —— 不能当
        // 真实调用发射(幻影红卡 + conversation 历史污染)。flush 应跳过它;
        // 随后按契约报 error(缺 [DONE] 视为失败)。修复前会 emit 一个
        // args=Value::String 的 ToolCall 并收尾 Stop。
        let partial_sse = "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_x\",\"function\":{\"name\":\"run_shell\",\"arguments\":\"{\\\"cmd\\\":\\\"\"}}]}}]}\n\n";
        let base = mock_upstream(move |_auth, _body| partial_sse.to_string());
        let provider = YunhouChatProvider::new(base, "tok_test".into());
        let events = collect_events_lenient(&provider, chat_request(vec![], false)).await;
        assert_eq!(
            events,
            vec![(
                "error".into(),
                "network error: yunhou chat stream ended before [DONE]".into()
            )]
        );
    }

    #[tokio::test]
    async fn refreshing_source_calls_refresher_and_uses_returned_token() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        // 2026-08-04 review #JWT:Refreshing 模式下每次 stream_chat 调用刷新
        // 器,请求携带刷新器返回的 token(而非构造时冻结值)—— 消除长工具
        // 循环跨 JWT TTL 的中途 401。
        let auths: std::sync::Arc<std::sync::Mutex<Vec<String>>> =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let auths_captured = auths.clone();
        let base = mock_upstream(move |auth, _body| {
            auths_captured.lock().unwrap().push(auth.to_string());
            "data: [DONE]\n\n".to_string()
        });
        let refresh_count: std::sync::Arc<std::sync::Mutex<usize>> =
            std::sync::Arc::new(std::sync::Mutex::new(0));
        let counter = refresh_count.clone();
        let refresher: TokenRefresher = Arc::new(move |_| {
            *counter.lock().unwrap() += 1;
            Box::pin(async move { Ok("fresh_token_1".to_string()) })
        });
        let provider = YunhouChatProvider::new_refreshing(base, refresher);
        let events = collect_events(&provider, chat_request(vec![], false)).await;
        assert!(
            events.iter().any(|e| e.0 == "finish"),
            "expected a finish event, got {events:?}"
        );
        assert_eq!(
            *refresh_count.lock().unwrap(),
            1,
            "refresher must be called once"
        );
        // 2026-08-04 review minor #3(修订):「每次都取」由 `stream_chat` 顶部的
        // `match &self.token_source`(Refreshing 臂在每次 HTTP send 前无条件调
        // 刷新器)结构性保证 —— 无 provider 侧 token 缓存字段。mock_upstream
        // 的 TCP listener 只 accept 一次连接,无法用第二次 stream_chat 断言
        // (连接被拒),故此测试只锁「refreshing 模式会调刷新器 + 请求携带其
        // 返回值」;per-call 语义靠结构与注释锁,不靠 mock 复跑。
        let captured = auths.lock().unwrap();
        assert_eq!(captured.len(), 1);
        assert!(
            captured[0].contains("fresh_token_1"),
            "Authorization must carry the refresher's token, got: {}",
            captured[0]
        );
    }

    // ─── 401 强制 refresh + 重放一次(W5,2026-08-25)────────────────────

    #[tokio::test]
    async fn stream_chat_401_force_refreshes_and_replays_once() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        // wiremock:POST /chat 第一次 401,第二次 200(SSE 流)。闭包形态
        // 响应器顺序应答,并记录每次请求的 Authorization 头。
        let server = MockServer::start().await;
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let auths: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let calls_c = calls.clone();
        let auths_c = auths.clone();
        Mock::given(method("POST"))
            .and(path("/chat"))
            .respond_with(move |request: &wiremock::Request| {
                auths_c.lock().unwrap().push(
                    request
                        .headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string(),
                );
                let n = calls_c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if n == 0 {
                    ResponseTemplate::new(401)
                        .set_body_json(serde_json::json!({"message": "invalid token"}))
                } else {
                    ResponseTemplate::new(200).set_body_raw(
                        "data: {\"choices\":[{\"delta\":{\"content\":\"好\"}}]}\n\n\
                         data: [DONE]\n\n",
                        "text/event-stream",
                    )
                }
            })
            .mount(&server)
            .await;

        // refresher 闭包记录调用时的 force 值,第一次(false)给 "t1",
        // 第二次(true)给 "t2"。
        let forces: Arc<std::sync::Mutex<Vec<bool>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let forces_c = forces.clone();
        let refresher: TokenRefresher = Arc::new(move |force| {
            forces_c.lock().unwrap().push(force);
            Box::pin(async move {
                Ok(if force {
                    "t2".to_string()
                } else {
                    "t1".to_string()
                })
            })
        });
        let provider = YunhouChatProvider::new_refreshing(server.uri(), refresher);
        let events = collect_events(&provider, chat_request(vec![], false)).await;
        // 断言:流正常结束;
        assert_eq!(
            events,
            vec![
                ("text".into(), "好".into()),
                ("finish".into(), "Stop".into()),
            ]
        );
        // refresher 恰好被调 2 次,第二次 force=true;
        assert_eq!(*forces.lock().unwrap(), vec![false, true]);
        // 第二次请求的 Authorization 头是 t2。
        let auths = auths.lock().unwrap();
        assert_eq!(auths.len(), 2, "请求必须恰好重放一次");
        assert!(auths[0].contains("Bearer t1"), "got: {}", auths[0]);
        assert!(auths[1].contains("Bearer t2"), "got: {}", auths[1]);
    }

    #[tokio::test]
    async fn stream_chat_401_twice_returns_sentinel_error() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        // wiremock:/chat 恒 401。
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat"))
            .respond_with(
                ResponseTemplate::new(401)
                    .set_body_json(serde_json::json!({"message": "invalid token"})),
            )
            .mount(&server)
            .await;

        let call_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count_c = call_count.clone();
        let refresher: TokenRefresher = Arc::new(move |_force| {
            count_c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async move { Ok("t".to_string()) })
        });
        let provider = YunhouChatProvider::new_refreshing(server.uri(), refresher);
        let (_, abort_rx) = tokio::sync::watch::channel(false);
        let err = match provider
            .stream_chat(chat_request(vec![], false), abort_rx)
            .await
        {
            Err(e) => e,
            Ok(_) => panic!("恒 401 必须报错"),
        };
        // 断言:Err 文案含「登录已过期或无效」(map_http_error 401 臂,
        // sentinel 文案逐字节不变,前端清缓存兜底逻辑不受影响),
        assert!(err.to_string().contains("登录已过期或无效"), "got: {err}");
        // refresher 恰好 2 次(不无限重放)。
        assert_eq!(
            call_count.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "重放必须恰好一次,不能无限循环"
        );
    }

    #[tokio::test]
    async fn sends_openai_compatible_tools_wire_format() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let tools = vec![ToolDefinition {
            name: "run_shell".into(),
            description: "run a shell command".into(),
            parameters: serde_json::json!({"type": "object", "properties": {"cmd": {"type": "string"}}}),
        }];
        let base = mock_upstream(move |_auth, body| {
            // 断言请求体里的 tools 是 OpenAI 兼容包装,不是扁平结构。
            let parsed: serde_json::Value = serde_json::from_str(body).unwrap();
            let tool = &parsed["tools"][0];
            assert_eq!(tool["type"], "function", "tools[0].type must be 'function'");
            assert_eq!(tool["function"]["name"], "run_shell");
            assert_eq!(tool["function"]["description"], "run a shell command");
            assert_eq!(tool["function"]["parameters"]["type"], "object");
            // 字段必须被**省略**(skip_serializing_if),而非发送 null:
            // 缺失 key 取值返回 Null,用 contains_key 才能锁住省略行为
            // (若未来去掉 skip_serializing_if 此断言会红)。
            assert!(
                parsed.get("thinking_enabled").is_none(),
                "thinking_enabled must be omitted when false, got: {parsed}"
            );
            // 请求体恒注入 stream_options.include_usage(2026-10-21 用量
            // 统计,与 rig 路径同口径)—— 锁真实请求形状,不只锁 ChatBody
            // 序列化(构造点漏字段时此断言会红)。
            assert_eq!(
                parsed["stream_options"]["include_usage"], true,
                "request body must ask upstream for usage, got: {parsed}"
            );
            "data: [DONE]\n\n".to_string()
        });
        let provider = YunhouChatProvider::new(base, "tok_test".into());
        let events = collect_events(&provider, chat_request(tools, false)).await;
        assert_eq!(events, vec![("finish".into(), "Stop".into())]);
    }

    #[test]
    fn chat_body_includes_stream_options() {
        // 请求体恒注入 stream_options.include_usage(与 rig 路径同口径);
        // 序列化断言,锁请求形状。
        let body: ChatBody<'static> = ChatBody {
            session_id: None,
            model: None,
            messages: vec![],
            tools: vec![],
            thinking_enabled: None,
            stream_options: StreamOptions {
                include_usage: true,
            },
        };
        let v = serde_json::to_value(&body).unwrap();
        assert_eq!(v["stream_options"]["include_usage"], true);
    }

    #[tokio::test]
    async fn relays_thinking_enabled_flag() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let base = mock_upstream(move |_auth, body| {
            let parsed: serde_json::Value = serde_json::from_str(body).unwrap();
            assert_eq!(parsed["thinking_enabled"], true);
            "data: [DONE]\n\n".to_string()
        });
        let provider = YunhouChatProvider::new(base, "tok_test".into());
        let events = collect_events(&provider, chat_request(vec![], true)).await;
        assert_eq!(events, vec![("finish".into(), "Stop".into())]);
    }

    // ─── model picker(2026-09-28)─────────────────────────────────────

    /// 「跟随默认」不变量:未显式选择时请求体**没有** model 字段
    /// (skip_serializing_if 省略,不是 null)——服务端默认模型生效,
    /// 灰度/运营切换才能穿透。
    #[tokio::test]
    async fn omits_model_field_when_following_default() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let base = mock_upstream(move |_auth, body| {
            let parsed: serde_json::Value = serde_json::from_str(body).unwrap();
            assert!(
                parsed.get("model").is_none(),
                "model key must be omitted when following default, got: {parsed}"
            );
            "data: [DONE]\n\n".to_string()
        });
        let provider = YunhouChatProvider::new(base, "tok_test".into());
        let events = collect_events(&provider, chat_request(vec![], false)).await;
        assert_eq!(events, vec![("finish".into(), "Stop".into())]);
    }

    /// 显式选择:请求体带 `"model":"<id>"`。
    #[tokio::test]
    async fn sends_selected_model_id() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let base = mock_upstream(move |_auth, body| {
            let parsed: serde_json::Value = serde_json::from_str(body).unwrap();
            assert_eq!(parsed["model"], "kimi-k2");
            "data: [DONE]\n\n".to_string()
        });
        let provider = YunhouChatProvider::new(base, "tok_test".into())
            .with_model_selection(Some("kimi-k2".into()));
        let events = collect_events(&provider, chat_request(vec![], false)).await;
        assert_eq!(events, vec![("finish".into(), "Stop".into())]);
    }

    /// 空串 / 纯空白选择归一为「跟随默认」——不变量收口在
    /// with_model_selection,任何调用方都钉不出空 model。
    #[tokio::test]
    async fn empty_model_selection_normalizes_to_follow_default() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        for empty in ["", "   "] {
            let base = mock_upstream(move |_auth, body| {
                let parsed: serde_json::Value = serde_json::from_str(body).unwrap();
                assert!(parsed.get("model").is_none(), "got: {parsed}");
                "data: [DONE]\n\n".to_string()
            });
            let provider = YunhouChatProvider::new(base, "tok_test".into())
                .with_model_selection(Some(empty.into()));
            let events = collect_events(&provider, chat_request(vec![], false)).await;
            assert_eq!(events, vec![("finish".into(), "Stop".into())]);
        }
    }

    /// 需求文档 §2.2:选了模型后 400 = unknown model(模型下线/缓存
    /// 过期)→ sentinel,前端静默清选择 + 回退默认 + 刷新目录。
    #[tokio::test]
    async fn maps_400_to_unknown_model_sentinel_when_model_selected() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let base = mock_upstream_status(400, |_auth, _body| {
            r#"{"code":400,"message":"unknown model"}"#.to_string()
        });
        let provider = YunhouChatProvider::new(base, "tok_test".into())
            .with_model_selection(Some("retired-model".into()));
        let err = collect_err(&provider, chat_request(vec![], false)).await;
        assert!(
            err.to_string()
                .contains("builtin_model_rejected:unknown_model"),
            "got: {err}"
        );
    }

    /// 需求文档 §2.2:选了模型后 403 = model not allowed(套餐降级/授权
    /// 收回)→ sentinel,前端提示「套餐不包含该模型」+ 回退跟随默认。
    #[tokio::test]
    async fn maps_403_to_model_not_allowed_sentinel_when_model_selected() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let base = mock_upstream_status(403, |_auth, _body| {
            r#"{"code":403,"message":"model not allowed"}"#.to_string()
        });
        let provider = YunhouChatProvider::new(base, "tok_test".into())
            .with_model_selection(Some("vip-model".into()));
        let err = collect_err(&provider, chat_request(vec![], false)).await;
        assert!(
            err.to_string()
                .contains("builtin_model_rejected:model_not_allowed"),
            "got: {err}"
        );
    }

    /// review round-1(2026-09-28):选了模型时,非模型语义的 400 必须
    /// 回落通用映射 —— 消息超长等校验错误与 ErrChatRequestShape
    /// 「request shape not supported by the model」(文案带 model 但
    /// 不是 unknown model)都不能误清用户选择。
    #[tokio::test]
    async fn non_model_400_falls_through_to_generic_mapping_when_model_selected() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        for msg in [
            "message content too long",
            "request shape not supported by the model",
            "invalid request body",
        ] {
            let base = mock_upstream_status(400, move |_auth, _body| {
                format!(r#"{{"code":400,"message":"{msg}"}}"#)
            });
            let provider = YunhouChatProvider::new(base, "tok_test".into())
                .with_model_selection(Some("vip-model".into()));
            let err = collect_err(&provider, chat_request(vec![], false)).await;
            assert!(
                !err.to_string().contains("builtin_model_rejected"),
                "msg={msg} got: {err}"
            );
        }
    }

    /// review round-1(2026-09-28):403 ErrChatNoAccess(订阅过期)同理
    /// —— 选了模型也不是 model_not_allowed,保留旧的订阅文案映射。
    #[tokio::test]
    async fn no_access_403_falls_through_to_generic_mapping_when_model_selected() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let base = mock_upstream_status(403, |_auth, _body| {
            r#"{"code":403,"message":"no access"}"#.to_string()
        });
        let provider = YunhouChatProvider::new(base, "tok_test".into())
            .with_model_selection(Some("vip-model".into()));
        let err = collect_err(&provider, chat_request(vec![], false)).await;
        assert!(err.to_string().contains("订阅已过期"), "got: {err}");
        assert!(
            !err.to_string().contains("builtin_model_rejected"),
            "got: {err}"
        );
    }

    /// 回归锁:未选模型时 400/403 保持旧映射(400 → Http catch-all,
    /// 403 → 订阅文案),不受 picker 分支影响。
    #[tokio::test]
    async fn keeps_generic_error_mapping_when_no_model_selected() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let base = mock_upstream_status(400, |_auth, _body| {
            r#"{"code":400,"message":"bad request"}"#.to_string()
        });
        let provider = YunhouChatProvider::new(base, "tok_test".into());
        let err = collect_err(&provider, chat_request(vec![], false)).await;
        assert!(
            !err.to_string().contains("builtin_model_rejected"),
            "got: {err}"
        );

        let base = mock_upstream_status(403, |_auth, _body| {
            r#"{"code":403,"message":"no access"}"#.to_string()
        });
        let provider = YunhouChatProvider::new(base, "tok_test".into());
        let err = collect_err(&provider, chat_request(vec![], false)).await;
        assert!(err.to_string().contains("订阅已过期"), "got: {err}");
    }

    #[tokio::test]
    async fn flushes_tool_calls_when_done_arrives_without_finish_reason() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        // 容错路径:上游 tool_calls delta 后直接 [DONE](漏 finish_reason)。
        let sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"function\":{\"name\":\"run_shell\",\"arguments\":\"{\\\"cmd\\\":\\\"ls\\\"}\"}}]},\"finish_reason\":null}]}\n\n",
            "data: [DONE]\n\n",
        );
        let base = mock_upstream(move |_auth, _body| sse.to_string());
        let provider = YunhouChatProvider::new(base, "tok_test".into());
        let events = collect_events(&provider, chat_request(vec![], false)).await;
        assert_eq!(
            events,
            vec![
                ("tool".into(), r#"run_shell:{"cmd":"ls"}"#.into()),
                ("finish".into(), "Stop".into()),
            ]
        );
    }

    #[tokio::test]
    async fn reasoning_deltas_pass_through_regardless_of_thinking_toggle() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        // 2026-09-16 存储/显示分离:reasoning delta 在 provider 层不再按
        // thinking 开关丢弃 —— 上游(DeepSeek 默认思考 / Kimi·MiniMax 思考
        // 常开)在 thinking=OFF 时也产出 reasoning_content 并要求后续轮次
        // 回传,丢弃会让 assistant 历史缺 reasoning_content 被 400。显示闸
        // 在 agent loop(thinking=OFF 时 sink 不收 reasoning_delta)。
        let sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"思考中\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"答案\"},\"finish_reason\":null}]}\n\n",
            "data: [DONE]\n\n",
        );
        // thinking=ON:reasoning delta 透传。
        let base = mock_upstream(move |_auth, _body| sse.to_string());
        let provider = YunhouChatProvider::new(base, "tok_test".into());
        let events = collect_events(&provider, chat_request(vec![], true)).await;
        assert_eq!(
            events,
            vec![
                ("reasoning".into(), "思考中".into()),
                ("text".into(), "答案".into()),
                ("finish".into(), "Stop".into()),
            ]
        );

        // thinking=OFF:reasoning delta 同样透传(供落盘回传)。
        let base = mock_upstream(move |_auth, _body| sse.to_string());
        let provider = YunhouChatProvider::new(base, "tok_test".into());
        let events = collect_events(&provider, chat_request(vec![], false)).await;
        assert_eq!(
            events,
            vec![
                ("reasoning".into(), "思考中".into()),
                ("text".into(), "答案".into()),
                ("finish".into(), "Stop".into()),
            ]
        );
    }

    #[tokio::test]
    async fn abort_interrupts_relay_blocked_on_silent_upstream() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        // abort 竞态回归锁:上游写 200 header 后静默(不发 body 也不断连,
        // DeepSeek 思考期形态)—— relay 阻塞在 stream.next();abort 到达后
        // relay 必须退出,任务与 TCP 连接不泄漏。
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut tmp = [0u8; 4096];
            let _ = stream.read(&mut tmp).unwrap();
            // 写 200 header 后保持连接挂起(不写 body、不断连)。
            let header =
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: keep-alive\r\n\r\n";
            stream.write_all(header.as_bytes()).unwrap();
            stream.flush().unwrap();
            // 静默时长必须 > 测试 timeout:若 select! 修复被回退,abort 后
            // relay 挂在 stream.next(),上游线程 drop 连接 → EOF → 流结束,
            // 测试会"通过"(只是多等)—— 静默 10s > timeout 3s 才能让
            // 挂起的 relay 暴露为 timeout 失败。
            std::thread::sleep(std::time::Duration::from_secs(10));
        });
        let provider = YunhouChatProvider::new(format!("http://{addr}"), "tok_test".into());
        let (abort_tx, abort_rx) = tokio::sync::watch::channel(false);
        let mut stream = provider
            .stream_chat(chat_request(vec![], false), abort_rx)
            .await
            .unwrap();
        // 等 relay 进入 stream.next() 阻塞。
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        abort_tx.send(true).unwrap();
        let result = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            let mut n = 0;
            while stream.next().await.is_some() {
                n += 1;
            }
            n
        })
        .await;
        assert!(result.is_ok(), "relay 必须在 abort 后退出,即使上游静默挂起");
    }

    #[tokio::test]
    async fn surfaces_string_form_error_from_mid_stream() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        // OpenAI 兼容端点/网关可能发字符串 error(`{"error": "rate limited"}`)。
        // 必须转 LlmError 并中断流,不能当健康检查行跳过。
        let sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"部分\"},\"finish_reason\":null}]}\n\n",
            "data: {\"error\": \"rate limited\"}\n\n",
            "data: [DONE]\n\n",
        );
        let base = mock_upstream(move |_auth, _body| sse.to_string());
        let provider = YunhouChatProvider::new(base, "tok_test".into());
        let (_, abort_rx) = tokio::sync::watch::channel(false);
        let mut stream = provider
            .stream_chat(chat_request(vec![], false), abort_rx)
            .await
            .unwrap();
        let mut events = Vec::new();
        while let Some(ev) = stream.next().await {
            events.push(ev);
        }
        assert_eq!(events.len(), 2, "text delta + error, 流必须在错误处中断");
        assert!(matches!(&events[0], Ok(StreamEvent::TextDelta { delta, .. }) if delta == "部分"));
        assert!(matches!(&events[1], Err(LlmError::Api(m)) if m == "rate limited"));
    }

    #[tokio::test]
    async fn surfaces_object_form_error_from_mid_stream() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        // 对象形态 error(`{"error": {"message": ...}}`)同样转 LlmError。
        let sse = concat!(
            "data: {\"error\": {\"message\": \"upstream exploded\"}}\n\n",
            "data: [DONE]\n\n",
        );
        let base = mock_upstream(move |_auth, _body| sse.to_string());
        let provider = YunhouChatProvider::new(base, "tok_test".into());
        let (_, abort_rx) = tokio::sync::watch::channel(false);
        let stream = provider
            .stream_chat(chat_request(vec![], false), abort_rx)
            .await
            .unwrap();
        let events: Vec<_> = stream.collect().await;
        assert_eq!(events.len(), 1, "error 后流必须中断");
        assert!(matches!(&events[0], Err(LlmError::Api(m)) if m == "upstream exploded"));
    }

    #[tokio::test]
    async fn abort_releases_relay_when_channel_full() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        // 回归锁:channel 满(64)时 relay 的 send 挂起,abort 到达后 relay
        // 必须退出(send_or_abort 打断),不能泄漏任务/上游连接。用 timeout
        // 断言流在 5s 内结束(不挂起),且事件数有限(不是全部 500 个)。
        let sse = (0..500)
            .map(|i| format!("data: {{\"choices\":[{{\"delta\":{{\"content\":\"c{i}\"}}}}]}}\n\n"))
            .collect::<String>()
            + "data: [DONE]\n\n";
        let base = mock_upstream(move |_auth, _body| sse.to_string());
        let provider = YunhouChatProvider::new(base, "tok_test".into());
        let (abort_tx, abort_rx) = tokio::sync::watch::channel(false);
        let mut stream = provider
            .stream_chat(chat_request(vec![], false), abort_rx)
            .await
            .unwrap();
        // 消费 5 个事件后 abort —— 此时 relay 大概率还在 send 循环里,
        // channel 还有 59 个空位;mock 一次写入 500 事件,relay 处理过程中
        // channel 很快满,send 挂起,abort 打断。
        for _ in 0..5 {
            stream.next().await.unwrap().unwrap();
        }
        abort_tx.send(true).unwrap();
        let counted = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let mut n = 5;
            while stream.next().await.is_some() {
                n += 1;
            }
            n
        })
        .await
        .expect("relay 必须在 abort 后退出,不能挂起");
        assert!(
            counted < 500,
            "abort 后 relay 应停止发送(收到 {counted} 个事件)"
        );
    }

    #[tokio::test]
    async fn maps_non_2xx_errors_end_to_end() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        // 流开始前的非 2xx 错误路径端到端验证(此前只有 map_http_error
        // 纯函数单测,错误 body 解析链路无真实上游覆盖)。

        // 403 + 非 JSON body:json() 失败被 .ok() 吞 → detail 为空,
        // Err 文本仍含「订阅」行动指引。
        let base =
            mock_upstream_status(403, |_auth, _body| "<html>gateway error</html>".to_string());
        let provider = YunhouChatProvider::new(base, "tok_test".into());
        let (_, abort_rx) = tokio::sync::watch::channel(false);
        let err = match provider
            .stream_chat(chat_request(vec![], false), abort_rx)
            .await
        {
            Err(e) => e,
            Ok(_) => panic!("403 must return Err"),
        };
        assert!(err.to_string().contains("订阅"), "got: {err}");

        // 401 + body 回显 JWT 片段:detail 被完全剥离,Err 不含 eyJ。
        let base = mock_upstream_status(401, |_auth, _body| {
            r#"{"message":"invalid token: eyJhbGciOiJSUzI1NiIsInR5cCI6IkpXVCJ9.abc.def"}"#
                .to_string()
        });
        let provider = YunhouChatProvider::new(base, "tok_test".into());
        let (_, abort_rx) = tokio::sync::watch::channel(false);
        let err = match provider
            .stream_chat(chat_request(vec![], false), abort_rx)
            .await
        {
            Err(e) => e,
            Ok(_) => panic!("401 must return Err"),
        };
        assert!(err.to_string().contains("请重新登录"), "got: {err}");
        assert!(
            !err.to_string()
                .contains("eyJhbGciOiJSUzI1NiIsInR5cCI6IkpXVCJ9"),
            "401 error must not echo JWT fragment: {err}"
        );

        // 2026-08-04 review minor:content-type 大小写不敏感(RFC 2045)——
        // 网关归一成 "Text/Event-Stream" 也必须按 SSE 解析(此前
        // `starts_with("text/event-stream")` 大小写敏感会误判非流式)。
        let base =
            mock_upstream_status_with_content_type(200, "Text/Event-Stream", |_auth, _body| {
                "data: [DONE]\n\n".to_string()
            });
        let provider = YunhouChatProvider::new(base, "tok_test".into());
        let events = collect_events(&provider, chat_request(vec![], false)).await;
        assert!(
            events.iter().any(|e| e.0 == "finish"),
            "mixed-case SSE content-type must stream, got {events:?}"
        );

        // 2026-08-04 review:200 但非 SSE content-type(application/json)——
        // 网关把业务错误包装成 HTTP 200。直接按 SSE 解析会 EOF flush 空 →
        // 前端空回复与「模型选择不回答」无法区分。必须读 body 当错误抛。
        let base =
            mock_upstream_status_with_content_type(200, "application/json", |_auth, _body| {
                r#"{"message":"upstream wrapped error"}"#.to_string()
            });
        let provider = YunhouChatProvider::new(base, "tok_test".into());
        let (_, abort_rx) = tokio::sync::watch::channel(false);
        let err = match provider
            .stream_chat(chat_request(vec![], false), abort_rx)
            .await
        {
            Err(e) => e,
            Ok(_) => panic!("200 non-SSE must return Err"),
        };
        assert!(
            err.to_string().contains("非流式响应"),
            "200 non-SSE must surface 非流式响应 error: {err}"
        );

        // 429 → 「繁忙」提示。
        let base = mock_upstream_status(429, |_auth, _body| {
            r#"{"message":"chat upstream rate limit exceeded"}"#.to_string()
        });
        let provider = YunhouChatProvider::new(base, "tok_test".into());
        let (_, abort_rx) = tokio::sync::watch::channel(false);
        let err = match provider
            .stream_chat(chat_request(vec![], false), abort_rx)
            .await
        {
            Err(e) => e,
            Ok(_) => panic!("429 must return Err"),
        };
        assert!(err.to_string().contains("繁忙"), "got: {err}");
    }

    #[test]
    fn preserves_history_without_system_and_no_empty_placeholder() {
        let mut msgs = vec![];
        for i in 0..30 {
            msgs.push(msg(Role::User, &format!("m{i}")));
        }
        let kept = trim_for_proxy(convert_messages(&msgs));
        assert_eq!(kept.len(), 30);
        assert_eq!(kept[0].content, "m0");
        assert!(kept.iter().all(|m| !m.content.is_empty()));
    }

    // ─── map_http_error 重分类 + retryable(W5,2026-08-25)——

    #[test]
    fn map_http_error_502_rejected_is_not_retryable() {
        let e = map_http_error(502, "chat request rejected by upstream", None);
        assert!(!e.retryable(), "上游 4xx 拒绝是永久错误,重试必败");
        let text = e.to_string();
        assert!(
            text.contains("重试可能无效"),
            "rejected 文案应指引勿盲目重试: {text}"
        );
        assert!(
            text.contains("rejected by upstream"),
            "保留服务端诊断: {text}"
        );
        assert!(text.starts_with("API error: "), "Display 前缀契约: {text}");
    }

    #[test]
    fn map_http_error_502_plain_is_retryable() {
        let e = map_http_error(502, "bad gateway", None);
        assert!(e.retryable());
        assert!(e
            .to_string()
            .contains("yunhou 上游服务异常 (502),请稍后再试"));
    }

    // ─── 2026-09-14:upstream_code 结构化分类(server-first 契约)─────

    #[test]
    fn map_http_error_502_rejected_classified_messages() {
        use crate::llm::client::UpstreamRejectKind;
        let rejected = "chat request rejected by upstream";
        let classified = |kind, us: Option<u16>| {
            map_http_error_with_upstream(502, rejected, None, Some((us, kind)))
        };
        // 上下文超长:指引压缩重试失败后的 /new 出路;分类透传到 Http 变体。
        let e = classified(UpstreamRejectKind::ContextLengthExceeded, Some(400));
        let text = e.to_string();
        assert!(text.contains("会话内容超出模型上下文长度"), "{text}");
        assert!(text.contains("[upstream 400]"), "排障信息进 detail: {text}");
        assert!(!e.retryable());
        assert!(e.is_upstream_rejection());
        assert!(e.worth_compaction_retry());
        // 内容审核:不重试、不压缩,指引调整内容。
        let e = classified(UpstreamRejectKind::ContentFilter, Some(400));
        let text = e.to_string();
        assert!(text.contains("内容被上游审核拦截"), "{text}");
        assert!(!e.worth_compaction_retry(), "审核类压缩重试必败");
        // 额度不足:引导续费。
        let e = classified(UpstreamRejectKind::InsufficientBalance, Some(402));
        let text = e.to_string();
        assert!(text.contains("额度不足"), "{text}");
        assert!(!e.worth_compaction_retry());
        // 未识别 code:回退原文案(与无 upstream 逐字节一致),仍值得压缩重试。
        let e = classified(UpstreamRejectKind::Unknown, Some(400));
        assert!(e.to_string().contains("重试可能无效"), "Unknown 回退: {e}");
        assert!(e.worth_compaction_retry());
    }

    #[test]
    fn map_http_error_502_rejected_without_upstream_info_unchanged() {
        // 老服务端契约锁:3 参入口与 4 参 None 逐字节一致,文案与
        // upstream_kind 都与改动前相同。
        let legacy = map_http_error(502, "chat request rejected by upstream", None);
        let full =
            map_http_error_with_upstream(502, "chat request rejected by upstream", None, None);
        assert_eq!(legacy.to_string(), full.to_string());
        let LlmError::Http { upstream_kind, .. } = full else {
            panic!("expected Http variant");
        };
        assert_eq!(upstream_kind, None);
    }

    #[test]
    fn chat_error_envelope_parses_optional_upstream_fields() {
        // 新服务端(2026-09-14 契约,线上实测形态):上游信息在 data 层,
        // 另带 upstream_message(只验证被容忍,客户端不上屏)。
        let env: ChatErrorEnvelope = serde_json::from_str(
            r#"{"code":502,"data":{"upstream_code":"context_length_exceeded","upstream_message":"...","upstream_status":400},"message":"chat request rejected by upstream"}"#,
        )
        .unwrap();
        assert_eq!(env.message, "chat request rejected by upstream");
        let data = env.data.expect("data 层应解析出上游信息");
        assert_eq!(data.upstream_status, Some(400));
        assert_eq!(
            data.upstream_code.as_deref(),
            Some("context_length_exceeded")
        );
        // 老服务端:只有 message —— 反序列化不失败,data 缺省 None。
        let env: ChatErrorEnvelope =
            serde_json::from_str(r#"{"message":"chat request rejected by upstream"}"#).unwrap();
        assert!(env.data.is_none());
        // data: null(非 502 的常规错误)同样容忍。
        let env: ChatErrorEnvelope =
            serde_json::from_str(r#"{"code":400,"data":null,"message":"invalid request body"}"#)
                .unwrap();
        assert!(env.data.is_none());
        // 畸形 body(非 JSON)由调用方 .ok() 容错,这里锁「未知字段被忽略」。
        let env: ChatErrorEnvelope =
            serde_json::from_str(r#"{"message":"x","unexpected":123}"#).unwrap();
        assert_eq!(env.message, "x");
        // 服务端 401/429 等返回字符串 `"error":"unauthorized"` 时不得破坏整条信封解析。
        let env: ChatErrorEnvelope = serde_json::from_str(
            r#"{"code":401,"data":null,"error":"unauthorized","message":"missing or invalid authorization header"}"#,
        )
        .unwrap();
        assert_eq!(
            env.resolved_message(),
            "missing or invalid authorization header"
        );
        assert_eq!(env.gateway_error_type(), None);
        // 服务端若在 502/403 上附带字符串 error，仍须保留 message 与 data.upstream_code。
        let env: ChatErrorEnvelope = serde_json::from_str(
            r#"{"code":502,"error":"upstream_rejected","data":{"upstream_code":"context_length_exceeded","upstream_status":400},"message":"chat request rejected by upstream"}"#,
        )
        .unwrap();
        assert_eq!(env.resolved_message(), "chat request rejected by upstream");
        assert_eq!(
            env.data.as_ref().and_then(|d| d.upstream_code.as_deref()),
            Some("context_length_exceeded")
        );
        // 本地网关对象形态 error 保持识别。
        let env: ChatErrorEnvelope = serde_json::from_str(
            r#"{"error":{"type":"kaya_gateway_consumer_auth","message":"route revoked"}}"#,
        )
        .unwrap();
        assert_eq!(env.gateway_error_type(), Some("kaya_gateway_consumer_auth"));
        assert_eq!(env.resolved_message(), "route revoked");
    }

    #[test]
    fn map_http_error_messages_include_status() {
        // 错误文案带 HTTP status 便于定位(final review 修复波,
        // 2026-08-25):404 / 429 / 502(两种)/ 5xx 各臂都拼入数字
        // status;401 / 403 臂是前端 sentinel 契约,逐字节不动。
        assert!(map_http_error(404, "", None).to_string().contains("(404)"));
        assert!(map_http_error(429, "", None).to_string().contains("(429)"));
        assert!(map_http_error(502, "bad gateway", None)
            .to_string()
            .contains("(502)"));
        assert!(
            map_http_error(502, "chat request rejected by upstream", None)
                .to_string()
                .contains("(502)")
        );
        assert!(map_http_error(503, "", None).to_string().contains("(503)"));
        // 反向锁:401 / 403 臂不拼 status 数字。
        assert!(!map_http_error(401, "", None).to_string().contains("401"));
        assert!(!map_http_error(403, "", None).to_string().contains("403"));
    }

    #[test]
    fn map_http_error_429_and_5xx_retryable_4xx_not() {
        assert!(map_http_error(429, "", None).retryable());
        assert!(map_http_error(500, "", None).retryable());
        assert!(map_http_error(503, "", None).retryable());
        assert!(!map_http_error(404, "", None).retryable());
        assert!(!map_http_error(403, "", None).retryable());
    }

    #[test]
    fn map_http_error_401_sentinel_text_unchanged() {
        // 前端 llmEventListener 的 includes("登录已过期") sentinel 依赖,
        // 逐字节锁定。
        let e = map_http_error(401, "token revoked", None);
        assert_eq!(
            e.to_string(),
            "API error: 登录已过期或无效,请重试;若仍失败请重新登录"
        );
        assert!(!e.retryable());
    }

    // ─── W1(2026-08-31):Retry-After 透传 + 刷新错误分类 ─────────────

    #[test]
    fn map_http_error_carries_retry_after() {
        let ra = Some(std::time::Duration::from_secs(7));
        let e = map_http_error(429, "", ra);
        assert_eq!(e.retry_after(), ra);
        // 401 臂(Api 变体)不携带 retry_after —— 401 不可重试,无消费方。
        assert_eq!(map_http_error(401, "", ra).retry_after(), None);
    }

    #[test]
    fn parse_retry_after_seconds_form() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(reqwest::header::RETRY_AFTER, "5".parse().unwrap());
        assert_eq!(
            parse_retry_after(&headers),
            Some(std::time::Duration::from_secs(5))
        );
        // 无头 / 非整数 / HTTP-date 形态 → None(回退固定退避)。
        assert_eq!(parse_retry_after(&reqwest::header::HeaderMap::new()), None);
        headers.insert(
            reqwest::header::RETRY_AFTER,
            "not-a-number".parse().unwrap(),
        );
        assert_eq!(parse_retry_after(&headers), None);
        headers.insert(
            reqwest::header::RETRY_AFTER,
            "Wed, 21 Oct 2015 07:28:00 GMT".parse().unwrap(),
        );
        assert_eq!(parse_retry_after(&headers), None);
    }

    #[test]
    fn map_refresh_error_network_is_retryable_and_friendly() {
        // reqwest 原文(英文 Display)不透传;映射为可重试 Network,
        // 中文友好文案。
        let e = map_refresh_error(
            "error sending request for url (https://yunhouai.com/auth/refresh): connection closed"
                .into(),
        );
        assert!(e.retryable(), "网络类刷新失败应可重试");
        assert!(matches!(e, LlmError::Network(_)));
        let text = e.to_string();
        assert!(text.contains("登录态刷新失败"), "got: {text}");
        assert!(
            !text.contains("error sending request"),
            "不得透传 reqwest 原文: {text}"
        );
        // 429/5xx 与 envelope 业务错误同属 Network 类。
        assert!(map_refresh_error("refresh failed: 503".into()).retryable());
        assert!(map_refresh_error("refresh envelope code=5001".into()).retryable());
        assert!(map_refresh_error("keychain get refresh (transient): locked".into()).retryable());
    }

    #[test]
    fn map_refresh_error_entitlement_sentinel_passthrough() {
        // `entitlement:` 前缀是前端登录引导 grep 契约:原样透传,不可重试。
        let raw = "entitlement: session expired, please log in again".to_string();
        let e = map_refresh_error(raw.clone());
        assert!(!e.retryable());
        assert_eq!(e.to_string(), format!("API error: {raw}"));
    }

    #[test]
    fn map_refresh_error_fatal_not_retryable() {
        // RefreshError::Fatal(白名单外 4xx):重试 = 重放 refresh_token,
        // 有 family revoke 风险,不可重试;原文保留供排障。
        let e = map_refresh_error("refresh rejected (no retry): 400".into());
        assert!(!e.retryable());
        assert!(e.to_string().contains("refresh rejected"));
    }

    #[test]
    fn network_error_is_retryable() {
        assert!(LlmError::Network("timeout".into()).retryable());
        assert!(!LlmError::InvalidApiKey.retryable());
        assert!(!LlmError::Malformed("x".into()).retryable());
    }

    // ─── 应用级代理(2026-10-30 Task 6)─────────────────────────────────

    #[tokio::test]
    async fn proxy_changes_during_token_refresh_apply_to_401_replay() {
        use crate::net::proxy_test_support::{
            http_proxy_config, spawn_http_proxy, ProxyAuth, ProxyRuntimeTestGuard,
        };
        use wiremock::matchers::{header, method};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let _guard = ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(header("authorization", "Bearer old"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(header("authorization", "Bearer fresh"))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw("data: [DONE]\n\n", "text/event-stream"),
            )
            .mount(&server)
            .await;
        let a = spawn_http_proxy(None, ProxyAuth::None).await;
        let b = spawn_http_proxy(None, ProxyAuth::None).await;
        crate::net::proxy::install(http_proxy_config(a.addr.port()));
        let port = b.addr.port();
        let refresher: TokenRefresher = Arc::new(move |force| {
            Box::pin(async move {
                if force {
                    crate::net::proxy::install(http_proxy_config(port));
                }
                Ok(if force { "fresh" } else { "old" }.into())
            })
        });
        let provider = YunhouChatProvider::new_refreshing(
            format!("http://target.test:{}", server.address().port()),
            refresher,
        );
        let (_, abort_rx) = tokio::sync::watch::channel(false);
        let _stream = provider
            .stream_chat(chat_request(vec![], false), abort_rx)
            .await
            .unwrap();
        assert_eq!(a.hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(
            b.hits.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "重放必须用刷新等待后代理B"
        );
    }

    #[tokio::test]
    async fn proxy_enabled_routes_chat_through_configured_proxy() {
        use crate::net::proxy_test_support::{
            http_proxy_config, spawn_http_proxy, spawn_target, ProxyAuth, ProxyRuntimeTestGuard,
        };

        let _guard = ProxyRuntimeTestGuard::new();
        let target = spawn_target(None).await;
        let mut proxy = spawn_http_proxy(None, ProxyAuth::None).await;
        // provider创建后再切代理:同一个工具循环持有的旧对象也必须生效。
        let base_url = format!("http://target.test:{}", target.addr.port());
        let provider = YunhouChatProvider::new(base_url, "test-token".into());
        crate::net::proxy::install(http_proxy_config(proxy.addr.port()));

        // 非 loopback 主机名:reqwest 的 no_proxy 只强制绕过
        // localhost / 127.0.0.1 / ::1,所以 target.test 必须经代理转发
        // (与 proxy_reqwest 的既有夹具同口径)。
        let (_, abort_rx) = tokio::sync::watch::channel(false);
        // target 回的不是 SSE,stream 内容不重要;这里只锁「请求先到代理」。
        let _ = provider
            .stream_chat(chat_request(vec![], false), abort_rx)
            .await;

        assert_eq!(
            proxy.hits.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "启用代理后 /chat 请求必须先到代理"
        );
        let recorded = proxy.request();
        assert!(
            recorded.starts_with(&format!(
                "POST http://target.test:{}/chat ",
                target.addr.port()
            )),
            "代理应收到 absolute-form 的 /chat 请求: {recorded}"
        );
        assert_eq!(
            target.hits.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "代理应把请求转发给目标"
        );
    }

    #[tokio::test]
    async fn proxy_unavailable_fails_chat_closed_without_direct_fallback() {
        use crate::net::proxy_test_support::{
            authenticated, http_proxy_config, ProxyRuntimeTestGuard, PASSWORD, USERNAME,
        };

        let _guard = ProxyRuntimeTestGuard::new();
        // 配置本身带认证凭据,并构造最坏形态诊断(含用户名 / 密码 / 本机
        // 路径):若错误路径顺手格式化配置,下面的断言会立即抓到。
        let config = authenticated(http_proxy_config(9));
        let leaky = format!(
            "读取代理配置 /Users/{USERNAME}/.kaya/proxy.json 失败: {}:{}",
            config.config().username,
            config.password().unwrap_or_default(),
        );
        crate::net::proxy::install_unavailable(leaky);

        // 若静默回退直连,127.0.0.1:9 会以连接错误形态出现;本测试锁死
        // 构造期 fail closed 的文案与形态。
        let provider = YunhouChatProvider::new("http://127.0.0.1:9".into(), "t".into());
        let (_, abort_rx) = tokio::sync::watch::channel(false);
        let err = match provider
            .stream_chat(chat_request(vec![], false), abort_rx)
            .await
        {
            Ok(_) => panic!("代理不可用必须 fail closed"),
            Err(err) => err,
        };
        assert!(!err.retryable(), "永久性代理配置错误不应重试");
        match err {
            LlmError::Api(message) => {
                assert!(message.contains("proxy unavailable"), "{message}");
                assert!(!message.contains(USERNAME), "不得回显代理用户名: {message}");
                assert!(!message.contains(PASSWORD), "不得回显代理密码: {message}");
                assert!(!message.contains("/Users/"), "不得回显本机路径: {message}");
            }
            other => panic!("期望 Api 错误,实际 {other:?}"),
        }
    }

    #[tokio::test]
    async fn gateway_mode_posts_to_internal_builtin_path_and_preserves_contract() {
        use crate::gateway::pipeline::BUILTIN_CHAT_GATEWAY_PATH;
        use crate::llm::client::UpstreamRejectKind;
        use crate::net::proxy_test_support::ProxyRuntimeTestGuard;
        use futures::StreamExt;
        use std::time::Duration;
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let _guard = ProxyRuntimeTestGuard::new();

        tokio::time::timeout(Duration::from_secs(5), async {
            let server = MockServer::start().await;
            let cap_token = format!("kayacp_{}", "c".repeat(64));
            let endpoint = *server.address();

            // 1. 超过旧 16 工具上限时不再本地拒收，允许发往网关。
            let provider = YunhouChatProvider::new_gateway(endpoint, cap_token.clone());

            // 2. 省略 model 正常打到 /_kaya/builtin/chat，带 kayacp_ Bearer，SSE 正常流式返回。
            Mock::given(method("POST"))
                .and(path(BUILTIN_CHAT_GATEWAY_PATH))
                .and(header("authorization", format!("Bearer {cap_token}").as_str()))
                .respond_with(ResponseTemplate::new(200).set_body_raw(
                    "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n\
                     data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
                    "text/event-stream",
                ))
                .expect(1)
                .mount(&server)
                .await;

            let (_tx, abort) = tokio::sync::watch::channel(false);
            let mut stream = provider
                .stream_chat(chat_request(vec![], false), abort)
                .await
                .unwrap();
            let mut got_text = String::new();
            while let Some(ev) = stream.next().await {
                if let StreamEvent::TextDelta { delta, .. } = ev.unwrap() {
                    got_text.push_str(&delta);
                }
            }
            assert_eq!(got_text, "hi");
            let req0 = &server.received_requests().await.unwrap()[0];
            let body0: Value = serde_json::from_slice(&req0.body).unwrap();
            assert!(body0.get("model").is_none(), "跟随默认不得带 model 字段");

            // 3. 显式模型 + unknown_model / model_not_allowed 映射。
            server.reset().await;
            Mock::given(method("POST"))
                .and(path(BUILTIN_CHAT_GATEWAY_PATH))
                .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
                    "code": 400,
                    "data": null,
                    "message": "unknown model"
                })))
                .mount(&server)
                .await;
            let explicit_provider = YunhouChatProvider::new_gateway(endpoint, cap_token.clone())
                .with_model_selection(Some("deepseek-v4-flash".into()));
            let (_tx, abort) = tokio::sync::watch::channel(false);
            let err_unknown = match explicit_provider
                .stream_chat(chat_request(vec![], false), abort)
                .await
            {
                Ok(_) => panic!("400 unknown model must error"),
                Err(e) => e,
            };
            assert_eq!(
                err_unknown.to_string(),
                "API error: builtin_model_rejected:unknown_model"
            );
            let req1: Value =
                serde_json::from_slice(&server.received_requests().await.unwrap()[0].body).unwrap();
            assert_eq!(req1["model"], "deepseek-v4-flash");

            server.reset().await;
            Mock::given(method("POST"))
                .and(path(BUILTIN_CHAT_GATEWAY_PATH))
                .respond_with(ResponseTemplate::new(403).set_body_json(serde_json::json!({
                    "code": 403,
                    "data": null,
                    "message": "model not allowed"
                })))
                .mount(&server)
                .await;
            let (_tx, abort) = tokio::sync::watch::channel(false);
            let err_not_allowed = match explicit_provider
                .stream_chat(chat_request(vec![], false), abort)
                .await
            {
                Ok(_) => panic!("403 model not allowed must error"),
                Err(e) => e,
            };
            assert_eq!(
                err_not_allowed.to_string(),
                "API error: builtin_model_rejected:model_not_allowed"
            );

            // 4. 502 结构化 upstream_status / upstream_code 与 429 Retry-After 保留。
            server.reset().await;
            Mock::given(method("POST"))
                .and(path(BUILTIN_CHAT_GATEWAY_PATH))
                .respond_with(ResponseTemplate::new(502).set_body_json(serde_json::json!({
                    "code": 502,
                    "data": {
                        "upstream_status": 400,
                        "upstream_code": "context_length_exceeded"
                    },
                    "message": "chat request rejected by upstream"
                })))
                .mount(&server)
                .await;
            let (_tx, abort) = tokio::sync::watch::channel(false);
            let err_502 = match provider
                .stream_chat(chat_request(vec![], false), abort)
                .await
            {
                Ok(_) => panic!("502 must error"),
                Err(e) => e,
            };
            assert!(!err_502.retryable());
            assert!(matches!(
                err_502,
                LlmError::Http {
                    status: 502,
                    upstream_kind: Some(UpstreamRejectKind::ContextLengthExceeded),
                    ..
                }
            ));

            server.reset().await;
            Mock::given(method("POST"))
                .and(path(BUILTIN_CHAT_GATEWAY_PATH))
                .respond_with(
                    ResponseTemplate::new(429)
                        .insert_header("retry-after", "5")
                        .set_body_json(serde_json::json!({
                            "code": 429,
                            "data": null,
                            "message": "too many requests"
                        })),
                )
                .mount(&server)
                .await;
            let (_tx, abort) = tokio::sync::watch::channel(false);
            let err_429 = match provider
                .stream_chat(chat_request(vec![], false), abort)
                .await
            {
                Ok(_) => panic!("429 must error"),
                Err(e) => e,
            };
            assert!(err_429.retryable());
            assert_eq!(err_429.retry_after(), Some(Duration::from_secs(5)));

            // 5. 网关自身产生的 502 结构化错误（error.message 回落）。
            server.reset().await;
            Mock::given(method("POST"))
                .and(path(BUILTIN_CHAT_GATEWAY_PATH))
                .respond_with(ResponseTemplate::new(502).set_body_json(serde_json::json!({
                    "error": {
                        "type": "kaya_gateway_upstream",
                        "message": "代理不可用，请在应用内检查代理设置。"
                    }
                })))
                .mount(&server)
                .await;
            let (_tx, abort) = tokio::sync::watch::channel(false);
            let err_gw = match provider
                .stream_chat(chat_request(vec![], false), abort)
                .await
            {
                Ok(_) => panic!("gateway 502 must error"),
                Err(e) => e,
            };
            assert!(
                err_gw
                    .to_string()
                    .contains("代理不可用，请在应用内检查代理设置。"),
                "网关错误信封 message 必须透出: {err_gw}"
            );
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn gateway_mode_401_consumer_auth_maps_to_gateway_route_revoked() {
        use crate::gateway::pipeline::BUILTIN_CHAT_GATEWAY_PATH;
        use crate::net::proxy_test_support::ProxyRuntimeTestGuard;
        use std::time::Duration;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let _guard = ProxyRuntimeTestGuard::new();

        tokio::time::timeout(Duration::from_secs(5), async {
            let server = MockServer::start().await;
            let cap_token = format!("kayacp_{}", "d".repeat(64));
            let endpoint = *server.address();
            let gateway_provider = YunhouChatProvider::new_gateway(endpoint, cap_token);

            // (a) 网关 401 kaya_gateway_consumer_auth -> gateway_route_revoked（不触发登录清理 sentinel）。
            Mock::given(method("POST"))
                .and(path(BUILTIN_CHAT_GATEWAY_PATH))
                .respond_with(ResponseTemplate::new(401).set_body_json(serde_json::json!({
                    "error": {
                        "type": "kaya_gateway_consumer_auth",
                        "message": "consumer request denied"
                    }
                })))
                .mount(&server)
                .await;

            let (_tx, abort) = tokio::sync::watch::channel(false);
            let err_revoked = match gateway_provider
                .stream_chat(chat_request(vec![], false), abort)
                .await
            {
                Ok(_) => panic!("consumer auth 401 must fail"),
                Err(e) => e,
            };
            assert!(
                matches!(err_revoked, LlmError::Api(ref msg) if msg == "gateway_route_revoked"),
                "expected LlmError::Api(\"gateway_route_revoked\"), got {err_revoked:?}"
            );

            // (b) 网关模式下非 consumer-auth 401（如上游 JWT 过期）保留原有登录过期文案。
            server.reset().await;
            Mock::given(method("POST"))
                .and(path(BUILTIN_CHAT_GATEWAY_PATH))
                .respond_with(ResponseTemplate::new(401).set_body_json(serde_json::json!({
                    "code": 401,
                    "data": null,
                    "message": "invalid or expired token"
                })))
                .mount(&server)
                .await;

            let (_tx, abort) = tokio::sync::watch::channel(false);
            let err_upstream = match gateway_provider
                .stream_chat(chat_request(vec![], false), abort)
                .await
            {
                Ok(_) => panic!("upstream 401 must fail"),
                Err(e) => e,
            };
            assert!(
                matches!(err_upstream, LlmError::Api(ref msg) if msg == "登录已过期或无效,请重试;若仍失败请重新登录"),
                "expected expired login sentinel, got {err_upstream:?}"
            );

            // (c) 直连模式（非 gateway）不受影响，即便收到同结构 body 也不误判 gateway_route_revoked。
            server.reset().await;
            Mock::given(method("POST"))
                .and(path("/chat"))
                .respond_with(ResponseTemplate::new(401).set_body_json(serde_json::json!({
                    "error": {
                        "type": "kaya_gateway_consumer_auth",
                        "message": "consumer request denied"
                    }
                })))
                .mount(&server)
                .await;

            let direct_provider = YunhouChatProvider::new(server.uri(), "jwt-token".into());
            let (_tx, abort) = tokio::sync::watch::channel(false);
            let err_direct = match direct_provider
                .stream_chat(chat_request(vec![], false), abort)
                .await
            {
                Ok(_) => panic!("direct 401 must fail"),
                Err(e) => e,
            };
            assert!(
                matches!(err_direct, LlmError::Api(ref msg) if msg == "登录已过期或无效,请重试;若仍失败请重新登录"),
                "direct mode must preserve expired login sentinel, got {err_direct:?}"
            );
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn gateway_mode_build_client_uses_models_proxy_scope() {
        use crate::net::proxy::{
            install_unavailable_with_direct_scopes, ProxyScope, PROXY_UNAVAILABLE_USER_MESSAGE,
        };
        use crate::net::proxy_test_support::ProxyRuntimeTestGuard;
        use std::net::{IpAddr, Ipv4Addr, SocketAddr};

        let _guard = ProxyRuntimeTestGuard::new();
        let endpoint = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9);
        let gateway_provider =
            YunhouChatProvider::new_gateway(endpoint, format!("kayacp_{}", "e".repeat(64)));
        let direct_provider = YunhouChatProvider::new(format!("http://{endpoint}"), "jwt".into());

        // 当仅 ProxyScope::Models 被标记为 direct_scopes 时（即使 ProxyScope::Gateway 不可用），
        // 网关模式与直连模式均属于 ProxyScope::Models，必须允许构造。
        install_unavailable_with_direct_scopes(
            "proxy unavailable".into(),
            vec![ProxyScope::Models],
        );
        assert!(gateway_provider.build_client().is_ok());
        assert!(direct_provider.build_client().is_ok());

        // 当仅 ProxyScope::Gateway 被标记为 direct_scopes（Models 未直连且代理不可用）时，
        // 网关模式与直连模式均必须 fail closed。
        install_unavailable_with_direct_scopes(
            "proxy unavailable".into(),
            vec![ProxyScope::Gateway],
        );
        assert!(gateway_provider.build_client().is_err());
        assert!(direct_provider.build_client().is_err());

        let (_tx, abort) = tokio::sync::watch::channel(false);
        let err_direct = match direct_provider
            .stream_chat(chat_request(vec![], false), abort)
            .await
        {
            Ok(_) => panic!("direct provider must fail closed when Models scope unavailable"),
            Err(e) => e,
        };
        assert!(
            matches!(err_direct, LlmError::Api(ref msg) if msg == PROXY_UNAVAILABLE_USER_MESSAGE),
            "unexpected error: {err_direct:?}"
        );

        let (_tx, abort) = tokio::sync::watch::channel(false);
        let err_gateway = match gateway_provider
            .stream_chat(chat_request(vec![], false), abort)
            .await
        {
            Ok(_) => panic!("gateway provider must fail closed when Models scope unavailable"),
            Err(e) => e,
        };
        assert!(
            matches!(err_gateway, LlmError::Api(ref msg) if msg == PROXY_UNAVAILABLE_USER_MESSAGE),
            "unexpected error: {err_gateway:?}"
        );
    }

    // ─── Finding #11 回归测试（wiremock + 确定性 barrier） ─────────────

    #[tokio::test]
    async fn first_hop_token_fetch_abort_returns_aborted_with_zero_requests() {
        use std::sync::Mutex;
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let _guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw("data: [DONE]\n\n", "text/event-stream"),
            )
            .mount(&server)
            .await;

        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
        let entered = Arc::new(Mutex::new(Some(entered_tx)));
        let release = Arc::new(tokio::sync::Notify::new());
        let release_for_refresher = release.clone();
        let refresher: TokenRefresher = Arc::new(move |_force| {
            let entered = entered.clone();
            let release = release_for_refresher.clone();
            Box::pin(async move {
                if let Some(tx) = entered.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                release.notified().await;
                Ok("tok-1".into())
            })
        });

        let provider = Arc::new(YunhouChatProvider::new_refreshing(server.uri(), refresher));
        let (abort_tx, abort_rx) = tokio::sync::watch::channel(false);
        let handle = tokio::spawn(async move {
            provider
                .stream_chat(chat_request(vec![], false), abort_rx)
                .await
        });

        tokio::time::timeout(std::time::Duration::from_secs(2), entered_rx)
            .await
            .expect("必须进入第一跳 token refresher")
            .unwrap();
        abort_tx.send(true).unwrap();

        let stream = tokio::time::timeout(std::time::Duration::from_secs(2), handle)
            .await
            .expect("第一跳 token 拉取阻塞期间 abort 必须立刻返回")
            .unwrap()
            .expect("abort 必须返回 Aborted 流");
        let items: Vec<_> = stream.collect().await;
        assert_eq!(items.len(), 1);
        assert!(matches!(
            &items[0],
            Ok(StreamEvent::Finish {
                finish_reason: FinishReason::Aborted,
                usage: None,
                ..
            })
        ));
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            0,
            "第一跳 token 拉取中止后 wiremock 必须收到 0 请求"
        );
    }

    #[tokio::test]
    async fn first_hop_pre_send_check_rejection_after_token_fetch_sends_zero_requests() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let _guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw("data: [DONE]\n\n", "text/event-stream"),
            )
            .mount(&server)
            .await;

        let allowed = Arc::new(AtomicBool::new(true));
        let allowed_for_refresher = allowed.clone();
        let refresher: TokenRefresher = Arc::new(move |_force| {
            let allowed = allowed_for_refresher.clone();
            Box::pin(async move {
                // 令牌刚返回即撤销，测试发包前末检拦截。
                allowed.store(false, Ordering::SeqCst);
                Ok("tok-1".into())
            })
        });
        let allowed_for_check = allowed.clone();
        let check: PreSendCheck = Arc::new(move || {
            if allowed_for_check.load(Ordering::SeqCst) {
                Ok(())
            } else {
                Err(LlmError::Api("remote_spa_revoked".into()))
            }
        });

        let provider = YunhouChatProvider::new_refreshing(server.uri(), refresher)
            .with_pre_send_check(Some(check));
        let (_abort_tx, abort_rx) = tokio::sync::watch::channel(false);
        let err = match provider
            .stream_chat(chat_request(vec![], false), abort_rx)
            .await
        {
            Ok(_) => panic!("pre_send_check 失败必须阻断发包"),
            Err(err) => err,
        };
        assert!(matches!(&err, LlmError::Api(msg) if msg == "remote_spa_revoked"));
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            0,
            "第一跳发包前末检拒绝时 wiremock 必须收到 0 请求"
        );
    }

    #[tokio::test]
    async fn second_hop_401_token_fetch_abort_sends_exactly_one_request() {
        use std::sync::Mutex;
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let _guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;

        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
        let entered = Arc::new(Mutex::new(Some(entered_tx)));
        let release = Arc::new(tokio::sync::Notify::new());
        let release_for_refresher = release.clone();
        let refresher: TokenRefresher = Arc::new(move |force| {
            let entered = entered.clone();
            let release = release_for_refresher.clone();
            Box::pin(async move {
                if !force {
                    return Ok("tok-1".into());
                }
                if let Some(tx) = entered.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                release.notified().await;
                Ok("tok-2".into())
            })
        });

        let provider = Arc::new(YunhouChatProvider::new_refreshing(server.uri(), refresher));
        let (abort_tx, abort_rx) = tokio::sync::watch::channel(false);
        let handle = tokio::spawn(async move {
            provider
                .stream_chat(chat_request(vec![], false), abort_rx)
                .await
        });

        tokio::time::timeout(std::time::Duration::from_secs(2), entered_rx)
            .await
            .expect("401 后必须进入第二跳 force refresh")
            .unwrap();
        abort_tx.send(true).unwrap();

        let stream = tokio::time::timeout(std::time::Duration::from_secs(2), handle)
            .await
            .expect("401 第二跳 token 刷新阻塞期间 abort 必须立刻返回")
            .unwrap()
            .expect("abort 必须返回 Aborted 流");
        let items: Vec<_> = stream.collect().await;
        assert_eq!(items.len(), 1);
        assert!(matches!(
            &items[0],
            Ok(StreamEvent::Finish {
                finish_reason: FinishReason::Aborted,
                usage: None,
                ..
            })
        ));
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            1,
            "401 第二跳 token 刷新中止后 wiremock 必须恰好收到 1 次请求（零重放）"
        );
    }

    #[tokio::test]
    async fn second_hop_401_pre_send_check_rejection_after_token_fetch_sends_exactly_one_request() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let _guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;

        let allowed = Arc::new(AtomicBool::new(true));
        let allowed_for_refresher = allowed.clone();
        let refresher: TokenRefresher = Arc::new(move |force| {
            let allowed = allowed_for_refresher.clone();
            Box::pin(async move {
                if !force {
                    return Ok("tok-1".into());
                }
                // 第二跳刷新刚返回即撤销，测试第二次 .send() 前末检拦截。
                allowed.store(false, Ordering::SeqCst);
                Ok("tok-2".into())
            })
        });
        let allowed_for_check = allowed.clone();
        let check: PreSendCheck = Arc::new(move || {
            if allowed_for_check.load(Ordering::SeqCst) {
                Ok(())
            } else {
                Err(LlmError::Api("remote_spa_revoked".into()))
            }
        });

        let provider = YunhouChatProvider::new_refreshing(server.uri(), refresher)
            .with_pre_send_check(Some(check));
        let (_abort_tx, abort_rx) = tokio::sync::watch::channel(false);
        let err = match provider
            .stream_chat(chat_request(vec![], false), abort_rx)
            .await
        {
            Ok(_) => panic!("401 第二跳 pre_send_check 失败必须阻断重放"),
            Err(err) => err,
        };
        assert!(matches!(&err, LlmError::Api(msg) if msg == "remote_spa_revoked"));
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            1,
            "401 第二跳末检拒绝后 wiremock 必须恰好收到 1 次请求（零重放）"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn yunhou_chat_does_not_trim_messages_system_bytes_or_tools() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let _guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
                "text/event-stream",
            ))
            .mount(&server)
            .await;

        let big_system = "S".repeat(40 * 1024);
        let mut messages = vec![msg(Role::System, &big_system)];
        for i in 0..29 {
            messages.push(msg(
                if i % 2 == 0 {
                    Role::User
                } else {
                    Role::Assistant
                },
                &format!("turn-{i}"),
            ));
        }
        let tools: Vec<ToolDefinition> = (0..24)
            .map(|i| ToolDefinition {
                name: format!("tool_{i}"),
                description: "desc".into(),
                parameters: serde_json::json!({"type": "object"}),
            })
            .collect();

        let provider = YunhouChatProvider::new(server.uri(), "jwt-test".into());
        let (_abort_tx, abort_rx) = tokio::sync::watch::channel(false);
        let req = ChatRequest {
            model: String::new(),
            messages,
            tools,
            reasoning_model: None,
            thinking_enabled: false,
        };
        let mut stream = provider
            .stream_chat(req, abort_rx)
            .await
            .expect("24 tools and 30 messages must not be rejected client-side");
        while stream.next().await.is_some() {}

        let received = server.received_requests().await.unwrap();
        assert_eq!(received.len(), 1);
        let body: serde_json::Value = serde_json::from_slice(&received[0].body).unwrap();
        assert_eq!(body["messages"].as_array().unwrap().len(), 30);
        assert_eq!(
            body["messages"][0]["content"].as_str().unwrap().len(),
            40 * 1024
        );
        assert_eq!(body["tools"].as_array().unwrap().len(), 24);
    }

    #[test]
    fn yunhou_chat_serializes_user_images_as_multimodal_image_url_parts() {
        let mut img_msg = msg(Role::User, "describe screenshot");
        img_msg.images.push(crate::llm::types::ImageAttachment {
            mime: "image/png".into(),
            data_base64: "iVBORw0KGgo=".into(),
        });
        let plain_msg = msg(Role::User, "plain text");
        let converted = trim_for_proxy(convert_messages(&[img_msg, plain_msg]));
        let json = serde_json::to_value(&converted).unwrap();

        let parts = json[0]["content"]
            .as_array()
            .expect("image user message must serialize as parts array");
        assert_eq!(
            parts[0],
            serde_json::json!({"type": "text", "text": "describe screenshot"})
        );
        assert_eq!(
            parts[1],
            serde_json::json!({"type": "image_url", "image_url": {"url": "data:image/png;base64,iVBORw0KGgo="}})
        );
        assert_eq!(json[1]["content"], serde_json::json!("plain text"));
    }
}
