//! Anthropic Messages ↔ Responses 适配(2026-10-27;OpenAI ChatGPT 订阅)。
//!
//! 方向:**入站 Anthropic Messages→ 上游 OpenAI Responses**。服务的
//! agent:Claude Code(入站协议是 Anthropic Messages)。上游是 ChatGPT
//! 订阅的 `https://chatgpt.com/backend-api/codex/responses` —— 只会说
//! Responses,故必须换形状。
//!
//! 三个入口(与 [`super::responses_to_chat`] /
//! [`super::chat_to_responses`] 同款分工):
//! - [`anthropic_request_to_responses`]:入站 Messages 请求体 → Responses 请求体;
//! - [`responses_response_to_anthropic`]:非流式 Responses 响应 → Messages 响应;
//! - [`ResponsesSseToAnthropic`]:流式 Responses SSE → Anthropic SSE。
//!
//! 纪律:纯形状转换 —— 不读 keychain / vault / 网络,不落日志。

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{json, Map, Value};

use super::responses_to_chat::{
    is_remote_image_url, AdapterError, SseFramer, MAX_SSE_EVENT_BYTES, MAX_STREAM_BYTES,
};
use super::{
    completed_response_tool, response_message_parts, response_refusal, ResponsesTextParts,
    TextDelta,
};

// ─── 请求方向 ─────────────────────────────────────────────────────────

/// Anthropic Messages 请求体 → Responses 请求体(调用方已完成别名重写)。
///
/// 映射:
/// - `system`(字符串或 block 数组)→ Responses 顶层 `instructions`;
/// - `messages`:
///   - user 文本 → `{role:"user", content:[{type:"input_text"}]}`;
///   - user 图片(base64 source)→ `{type:"input_image", image_url:"data:..."}`;
///   - assistant 文本 → `{role:"assistant", content:[{type:"output_text"}]}`;
///   - assistant `tool_use` → `{type:"function_call", call_id, name, arguments}`;
///   - user `tool_result` → `{type:"function_call_output", call_id, output}`;
/// - `tools`(`{name, description, input_schema}`)→ Responses function 工具;
/// - `tool_choice`:`auto` → "auto";`any` → "required";`tool` → 函数选择;
/// - `max_tokens` → `max_output_tokens`;
/// - `temperature` / `top_p` / `stream` 同名。
///
/// `stop_sequences` 无 Responses 对应物(Responses 不支持 stop 序列)——
/// 静默丢弃(不猜等价物)。
///
/// **思考配置(2026-10-28 复审 / 第六轮 review 口径)**:入站
/// `output_config.effort`(字符串)**1:1 映射**到 Responses `reasoning.effort`
/// (有才写,不发明默认档位)—— 这是 Claude Code 传档位的新形态,丢掉等于把
/// 用户选的档位静默降级。旧 `thinking:{type,budget_tokens}` **没有等价物**
/// (token 预算 → 档位没有协议依据),继续不映射;Anthropic 侧的思考能力 /
/// 档位仍经壳层写进 agent 配置(`ANTHROPIC_DEFAULT_*_MODEL_SUPPORTED_CAPABILITIES`
/// / 顶层 `effortLevel`),适配器不发明除此之外的映射。
pub fn anthropic_request_to_responses(
    body: &[u8],
    flavor: Option<crate::catalog::UpstreamFlavor>,
) -> Result<Vec<u8>, AdapterError> {
    let parsed: Value = serde_json::from_slice(body)
        .map_err(|e| AdapterError::InvalidRequest(format!("body is not valid JSON: {e}")))?;
    let request = anthropic_request_value_to_responses(&parsed, flavor)?;
    serde_json::to_vec(&request)
        .map_err(|e| AdapterError::InvalidRequest(format!("cannot encode responses body: {e}")))
}

pub(in crate::gateway) fn anthropic_request_value_to_responses(
    parsed: &Value,
    flavor: Option<crate::catalog::UpstreamFlavor>,
) -> Result<Value, AdapterError> {
    let obj = parsed
        .as_object()
        .ok_or_else(|| AdapterError::InvalidRequest("body must be a JSON object".into()))?;

    let mut out = Map::new();
    if let Some(model) = obj.get("model").and_then(Value::as_str) {
        out.insert("model".into(), Value::String(model.to_string()));
    }
    let instructions = extract_system(obj.get("system"));
    if !instructions.is_empty() {
        out.insert("instructions".into(), Value::String(instructions));
    }
    let messages = obj
        .get("messages")
        .and_then(Value::as_array)
        .ok_or_else(|| AdapterError::InvalidRequest("messages must be an array".into()))?;
    let mut input: Vec<Value> = Vec::new();
    for message in messages {
        input.extend(convert_anthropic_message(message)?);
    }
    out.insert("input".into(), Value::Array(input));
    if let Some(value) = obj.get("max_tokens") {
        out.insert("max_output_tokens".into(), value.clone());
    }
    for key in ["temperature", "top_p", "stream"] {
        if let Some(value) = obj.get(key) {
            out.insert(key.into(), value.clone());
        }
    }
    if let Some(choice) = obj.get("tool_choice") {
        out.insert("tool_choice".into(), convert_anthropic_tool_choice(choice));
        if let Some(disabled) = choice
            .get("disable_parallel_tool_use")
            .and_then(Value::as_bool)
        {
            out.insert("parallel_tool_calls".into(), json!(!disabled));
        }
    }
    if let Some(tools) = obj.get("tools") {
        out.insert("tools".into(), convert_anthropic_tools(tools)?);
    }
    // 固定 thinking 预算没有等价物，保留总输出上限及明确档位。
    let output_config = obj.get("output_config").unwrap_or(&Value::Null);
    let effort = output_config
        .get("effort")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|effort| !effort.is_empty());
    let thinking_disabled = obj
        .get("thinking")
        .and_then(|v| v.get("type"))
        .and_then(Value::as_str)
        == Some("disabled");
    if let Some(effort) = if thinking_disabled {
        Some("none")
    } else {
        effort
    } {
        out.insert("reasoning".into(), json!({"effort": effort}));
    }
    if let Some(format) = output_config.get("format").filter(|value| !value.is_null()) {
        if format.get("type").and_then(Value::as_str) != Some("json_schema") {
            return Err(AdapterError::Unsupported(
                "output_config.format.type".into(),
            ));
        }
        let schema = format
            .get("schema")
            .filter(|value| value.is_object())
            .ok_or_else(|| {
                AdapterError::InvalidRequest("output_config.format.schema must be an object".into())
            })?;
        out.insert(
            "text".into(),
            json!({"format":{"type":"json_schema","name":"output","schema":schema,"strict":true}}),
        );
    }
    super::apply_responses_flavor(&mut out, flavor);
    Ok(Value::Object(out))
}

/// Anthropic `system`(字符串或 block 数组)→ instructions 文本。
fn extract_system(system: Option<&Value>) -> String {
    match system {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter_map(|block| block.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n\n"),
        _ => String::new(),
    }
}

/// Anthropic message → Responses input 项(可能产出多项)。
fn convert_anthropic_message(message: &Value) -> Result<Vec<Value>, AdapterError> {
    let role = message
        .get("role")
        .and_then(Value::as_str)
        .unwrap_or("user");
    let content = message.get("content");
    let mut out = Vec::new();
    match content {
        Some(Value::String(text)) => {
            let part_type = if role == "assistant" {
                "output_text"
            } else {
                "input_text"
            };
            out.push(json!({
                "role": role,
                "content": [{"type": part_type, "text": text}],
            }));
        }
        Some(Value::Array(blocks)) => {
            // 2026-10-28(复审 Important #3):**严格保持块顺序** —— 文本 /
            // 图片块聚成一条 role 消息项,但遇到 tool_use / tool_result 之前
            // 必须**先冲刷**已累计的内容。否则「文本在 tool_use 之前」这一
            // 最常见形态(Claude Code 的 assistant 消息几乎总是
            // `[text, tool_use]`)会被倒置成 `[function_call, assistant-text]`:
            // 模型先看到工具调用、后看到引出它的说明,且 assistant 项被插进
            // `function_call` 与它的 `function_call_output` 之间(Responses
            // 按 call_id 配对,顺序错置不是等价形态)。
            let mut pending: Vec<Value> = Vec::new();
            for block in blocks {
                match block.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(text) = block.get("text").and_then(Value::as_str) {
                            pending.push(json!({
                                "type": if role == "assistant" { "output_text" } else { "input_text" },
                                "text": text,
                            }));
                        }
                    }
                    Some("image") => {
                        pending.push(convert_anthropic_image(block)?);
                    }
                    Some("tool_use") => {
                        flush_role_content(role, &mut out, &mut pending);
                        out.push(json!({
                            "type": "function_call",
                            "call_id": block.get("id").and_then(Value::as_str).unwrap_or(""),
                            "name": block.get("name").and_then(Value::as_str).unwrap_or(""),
                            "arguments": block
                                .get("input")
                                .map(|input| input.to_string())
                                .unwrap_or_else(|| "{}".to_string()),
                        }));
                    }
                    Some("tool_result") => {
                        flush_role_content(role, &mut out, &mut pending);
                        out.push(json!({
                            "type": "function_call_output",
                            "call_id": block.get("tool_use_id").and_then(Value::as_str).unwrap_or(""),
                            "output": convert_anthropic_tool_result(block)?,
                        }));
                    }
                    _ => {}
                }
            }
            flush_role_content(role, &mut out, &mut pending);
        }
        _ => {}
    }
    Ok(out)
}

/// 把累计的文本 / 图片块冲成一条 role 消息项(空表不产项)。
///
/// 与 [`convert_anthropic_message`] 的分块循环配合:**顺序即语义** ——
/// 调用方必须在每个 tool 项之前、以及循环结束时冲刷。
fn flush_role_content(role: &str, out: &mut Vec<Value>, pending: &mut Vec<Value>) {
    if pending.is_empty() {
        return;
    }
    let content = std::mem::take(pending);
    out.push(json!({"role": role, "content": content}));
}

/// Anthropic 图片的 URL 与内联内容都用 Responses 的图片部件传递。
fn convert_anthropic_image(block: &Value) -> Result<Value, AdapterError> {
    let source = &block["source"];
    let url = match source["type"].as_str() {
        Some("url") => source["url"]
            .as_str()
            .filter(|url| is_remote_image_url(url))
            .ok_or_else(|| AdapterError::Unsupported("image.source.url".into()))?
            .to_owned(),
        Some("base64") => {
            let invalid = || AdapterError::InvalidRequest("invalid base64 image source".into());
            let media_type = source["media_type"].as_str().ok_or_else(invalid)?;
            let data = source["data"].as_str().ok_or_else(invalid)?;
            format!("data:{media_type};base64,{data}")
        }
        _ => return Err(AdapterError::Unsupported("image.source.type".into())),
    };
    Ok(json!({"type":"input_image","image_url":url,"detail":"auto"}))
}

/// Responses 没有工具错误位。将显式失败标记写入模型可见结果，保留原结果。
fn convert_anthropic_tool_result(block: &Value) -> Result<Value, AdapterError> {
    const ERROR: &str = "Tool execution failed.";
    let failed = block.get("is_error").and_then(Value::as_bool) == Some(true);
    if let Some(Value::Array(blocks)) = block.get("content") {
        let mut output = Vec::with_capacity(blocks.len() + usize::from(failed));
        if failed {
            output.push(json!({"type":"input_text","text":ERROR}));
        }
        for part in blocks {
            match part.get("type").and_then(Value::as_str) {
                Some("text") | None => {
                    if let Some(text) = part.get("text").and_then(Value::as_str) {
                        output.push(json!({"type":"input_text", "text":text}));
                    }
                }
                Some("image") => output.push(convert_anthropic_image(part)?),
                _ => return Err(AdapterError::Unsupported("tool_result.content".into())),
            }
        }
        return Ok(Value::Array(output));
    }
    let text = match block.get("content") {
        Some(Value::String(text)) => text.clone(),
        Some(other) if !other.is_null() => other.to_string(),
        _ => String::new(),
    };
    Ok(if failed {
        json!(format!("{ERROR}\n{text}"))
    } else {
        json!(text)
    })
}

/// Anthropic tools → Responses tools。
fn convert_anthropic_tools(tools: &Value) -> Result<Value, AdapterError> {
    let list = tools
        .as_array()
        .ok_or_else(|| AdapterError::InvalidRequest("tools must be an array".into()))?;
    let mut out = Vec::new();
    for tool in list {
        let mut entry = Map::new();
        entry.insert("type".into(), Value::String("function".into()));
        if let Some(name) = tool.get("name").and_then(Value::as_str) {
            entry.insert("name".into(), Value::String(name.to_string()));
        }
        if let Some(description) = tool.get("description").and_then(Value::as_str) {
            entry.insert("description".into(), Value::String(description.to_string()));
        }
        let schema = tool
            .get("input_schema")
            .or_else(|| tool.get("parameters"))
            .cloned()
            .unwrap_or_else(|| json!({"type": "object"}));
        entry.insert("parameters".into(), schema);
        entry.insert(
            "strict".into(),
            json!(tool.get("strict").and_then(Value::as_bool).unwrap_or(false)),
        );
        out.push(Value::Object(entry));
    }
    Ok(Value::Array(out))
}

/// Anthropic `tool_choice` → Responses `tool_choice`。
fn convert_anthropic_tool_choice(choice: &Value) -> Value {
    match choice.get("type").and_then(Value::as_str) {
        Some("auto") => Value::String("auto".into()),
        Some("any") => Value::String("required".into()),
        Some("none") => Value::String("none".into()),
        Some("tool") => {
            let name = choice.get("name").and_then(Value::as_str).unwrap_or("");
            json!({"type": "function", "name": name})
        }
        _ => choice.clone(),
    }
}

// ─── 非流式回程方向 ───────────────────────────────────────────────────

/// Responses 响应体 → Anthropic Messages 响应体。`model` = 入站别名。
///
/// **失败体不该走到这里**(2026-10-28 收尾):`status: "failed" | "cancelled"`
/// 由转发层先用 [`super::responses_body_failed`] 拦下并交按入站协议成型的
/// 失败语义(502 + `upstream_error` 结局);本函数对失败体只按 `end_turn`
/// 兜底(不构成转发语义)。
pub fn responses_response_to_anthropic(body: &[u8], model: &str) -> Result<Vec<u8>, AdapterError> {
    let responses: Value = serde_json::from_slice(body)
        .map_err(|e| AdapterError::Upstream(format!("upstream body is not valid JSON: {e}")))?;
    let message = responses_value_to_anthropic(&responses, model)?;
    serde_json::to_vec(&message)
        .map_err(|e| AdapterError::Upstream(format!("cannot encode anthropic body: {e}")))
}

pub(in crate::gateway) fn responses_value_to_anthropic(
    responses: &Value,
    model: &str,
) -> Result<Value, AdapterError> {
    let output = responses
        .get("output")
        .and_then(Value::as_array)
        .ok_or_else(|| AdapterError::Upstream("upstream response has no output".into()))?;

    let status = responses
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("completed");
    let refused = output
        .iter()
        .flat_map(response_message_parts)
        .any(|part| response_refusal(part).is_some());
    let mut content: Vec<Value> = Vec::new();
    let mut call_ids = std::collections::HashSet::new();
    let mut has_tool_use = false;
    for item in output {
        match item.get("type").and_then(Value::as_str) {
            Some("message") => {
                for part in response_message_parts(item) {
                    let text = match part.get("type").and_then(Value::as_str) {
                        Some("output_text") => part.get("text").and_then(Value::as_str),
                        _ => response_refusal(part),
                    };
                    if let Some(text) = text {
                        content.push(json!({"type": "text", "text": text}));
                    }
                }
            }
            Some("function_call") if status != "incomplete" && !refused => {
                has_tool_use = true;
                let (call_id, name, arguments) = completed_response_tool(item, &mut call_ids)?;
                let input =
                    serde_json::from_str::<Map<String, Value>>(arguments).map_err(|_| {
                        AdapterError::Upstream(
                            "function_call arguments must be a JSON object".into(),
                        )
                    })?;
                content.push(json!({
                    "type": "tool_use",
                    "id": call_id,
                    "name": name,
                    "input": input,
                }));
            }
            _ => {}
        }
    }
    let stop_reason = match status {
        _ if refused => "refusal",
        "incomplete" => "max_tokens",
        _ if has_tool_use => "tool_use",
        _ => "end_turn",
    };
    let usage = responses.get("usage").cloned().unwrap_or_else(|| json!({}));
    let message = json!({
        "id": responses.get("id").and_then(Value::as_str).unwrap_or("msg_kaya"),
        "type": "message",
        "role": "assistant",
        "model": model,
        "content": content,
        "stop_reason": stop_reason,
        "stop_sequence": Value::Null,
        "usage": {
            "input_tokens": usage.get("input_tokens").and_then(Value::as_i64).unwrap_or(0),
            "output_tokens": usage.get("output_tokens").and_then(Value::as_i64).unwrap_or(0),
        },
    });
    Ok(message)
}

// ─── 流式回程方向 ─────────────────────────────────────────────────────

/// 进程内 message id 序号。
static MESSAGE_SEQ: AtomicU64 = AtomicU64::new(1);

/// Responses SSE → Anthropic SSE 流式转换器。
///
/// Anthropic 的流式协议:`message_start` → 若干
/// `content_block_start` / `content_block_delta` / `content_block_stop` →
/// `message_delta` → `message_stop`。本转换器按上游事件驱动:
///
/// - `response.output_text.delta` → 开一个 text content block 并发
///   `text_delta`;
/// - `response.output_item.added`(function_call)→ 开一个 `tool_use`
///   content block(带 id / name),参数增量走 `input_json_delta`;
/// - `response.completed` → 收尾所有 block + `message_delta` +
///   `message_stop`。
///
/// 多个 output item 各自管理独立的 content block index(Claude Code 按
/// index 归并)。
///
/// 失败纪律:撞上不可解析的上游载荷时 `push` 返回 `Err`,转换器
/// 进入不可信态 —— 此后**只**补一帧 `error`,**永不**补 `message_stop`。
pub struct ResponsesSseToAnthropic {
    model: String,
    message_id: String,
    pending: Vec<u8>,
    framer: SseFramer,
    received_bytes: usize,
    progress: bool,
    block_count: usize,
    text_blocks: HashMap<(Option<u64>, u64), usize>,
    first_text_block: Option<usize>,
    tool_blocks: Vec<usize>,
    tool_calls: super::ResponsesToolCalls,
    text_parts: ResponsesTextParts,
    started: bool,
    usage: Option<Value>,
    terminal: bool,
    poisoned: bool,
    /// 上游以 `response.incomplete` 收尾(输出被截断)—— 收尾原因据此
    /// 报 `max_tokens`,而不是 `tool_use` / `end_turn`。
    incomplete: bool,
    /// 上游以 `response.failed` 收尾(2026-10-28):错误终帧已按入站协议
    /// 发出,转发层据此把请求事件结局记成 `upstream_error`。
    upstream_failed: bool,
}

impl ResponsesSseToAnthropic {
    pub fn new(model: String) -> Self {
        Self {
            model,
            message_id: format!("msg_kaya_{}", MESSAGE_SEQ.fetch_add(1, Ordering::Relaxed)),
            pending: Vec::new(),
            framer: SseFramer::default(),
            received_bytes: 0,
            progress: false,
            block_count: 0,
            text_blocks: HashMap::new(),
            first_text_block: None,
            tool_blocks: Vec::new(),
            tool_calls: super::ResponsesToolCalls::default(),
            text_parts: ResponsesTextParts::default(),
            started: false,
            usage: None,
            terminal: false,
            poisoned: false,
            incomplete: false,
            upstream_failed: false,
        }
    }

    /// 上游是否以 `response.failed` 收尾(错误终帧已按 Anthropic 协议发出)。
    /// 转发层据此把请求事件结局记成 `upstream_error`。
    pub fn upstream_failed(&self) -> bool {
        self.upstream_failed
    }

    pub(super) fn take_progress(&mut self) -> bool {
        std::mem::take(&mut self.progress)
    }

    pub(crate) fn is_terminal(&self) -> bool {
        self.terminal
    }

    /// 投喂一段上游字节,返回可转发的 Anthropic SSE 字节。
    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<u8>, AdapterError> {
        let mut out = Vec::new();
        if self.terminal || self.poisoned {
            return Ok(out);
        }
        if chunk.len() > MAX_STREAM_BYTES.saturating_sub(self.received_bytes) {
            self.poisoned = true;
            self.pending.clear();
            self.text_blocks.clear();
            self.tool_blocks.clear();
            return Err(AdapterError::Upstream("stream size limit exceeded".into()));
        }
        self.received_bytes += chunk.len();
        let mut remaining = chunk;
        while !remaining.is_empty() && !self.terminal {
            let room = MAX_SSE_EVENT_BYTES - self.pending.len();
            if room == 0 {
                self.poisoned = true;
                self.pending.clear();
                self.text_blocks.clear();
                self.tool_blocks.clear();
                return Err(AdapterError::Upstream("stream size limit exceeded".into()));
            }
            let take = room.min(remaining.len());
            self.pending.extend_from_slice(&remaining[..take]);
            remaining = &remaining[take..];
            while !self.terminal {
                let Some(event) = self.framer.take_event(&mut self.pending) else {
                    break;
                };
                if self
                    .framer
                    .over_limit_with_following_lf(&event, &self.pending, remaining)
                {
                    self.poisoned = true;
                    self.pending.clear();
                    self.text_blocks.clear();
                    self.tool_blocks.clear();
                    return Err(AdapterError::Upstream("stream size limit exceeded".into()));
                }
                if let Err(err) = self.handle_event(&event, &mut out) {
                    self.poisoned = true;
                    self.pending.clear();
                    return Err(err);
                }
            }
        }
        if self.terminal {
            self.pending.clear();
        }
        Ok(out)
    }

    /// SSE EOF 不派发未遇空行的事件，即使残片碰巧是完整的 JSON。
    pub fn finish(&mut self) -> Result<Vec<u8>, AdapterError> {
        let mut out = Vec::new();
        if self.terminal {
            return Ok(out);
        }
        self.pending.clear();
        self.emit_error(&mut out);
        Ok(out)
    }

    /// 流式过程中收集到的**上游 Responses** 用量(挂账用)。
    pub fn parsed_usage(&self) -> Option<crate::gateway::usage_parse::ParsedUsage> {
        crate::gateway::usage_parse::parse_usage_object(
            self.usage.as_ref()?,
            crate::gateway::pipeline::Protocol::OpenAiResponses,
        )
    }

    fn handle_event(&mut self, event: &[u8], out: &mut Vec<u8>) -> Result<(), AdapterError> {
        let text = std::str::from_utf8(event)
            .map_err(|_| AdapterError::Upstream("upstream SSE event is not UTF-8".into()))?;
        let mut name = String::new();
        let mut data = String::new();
        for line in text.trim_start_matches('\u{feff}').split(['\r', '\n']) {
            if let Some(rest) = line.strip_prefix("event:") {
                name = rest.trim().to_string();
            } else if let Some(rest) = line.strip_prefix("data:") {
                data.push_str(rest.trim());
            }
        }
        if name == "error" && data.is_empty() {
            self.emit_error(out);
            return Ok(());
        }
        if data.is_empty() || data == "[DONE]" {
            return Ok(());
        }
        let payload: Value = serde_json::from_str(&data)
            .map_err(|_| AdapterError::Upstream("upstream SSE data is not JSON".into()))?;
        use crate::gateway::usage_parse::{advances_stream, sse_keepalive};
        self.progress |= !sse_keepalive(&name) && advances_stream(&payload);
        let kind = super::responses_stream_event(&name, &payload);
        let mut text_deltas = self.text_parts.observe(kind, &payload)?;
        let refused = self.text_parts.refused;
        if !matches!(kind, "response.completed" | "response.incomplete")
            || (refused && !self.tool_calls.is_empty())
        {
            for delta in text_deltas.drain(..) {
                self.push_text_delta(delta, out);
            }
        }
        if refused && !self.tool_calls.is_empty() {
            // 工具 block 已出现时只能以协议错误结束，不能发送工具 block stop。
            self.emit_error(out);
            return Ok(());
        }
        match kind {
            "response.output_item.added" | "response.output_item.done" if !refused => {
                if kind == "response.output_item.added" {
                    self.ensure_started(out);
                }
                if let Some(item) = payload.get("item") {
                    let index = payload.get("output_index").and_then(Value::as_u64);
                    self.push_tool_item(index, item, kind == "response.output_item.done", out)?;
                }
            }
            "response.function_call_arguments.delta" | "response.function_call_arguments.done"
                if !refused =>
            {
                let delta = self
                    .tool_calls
                    .arguments(&payload, kind == "response.function_call_arguments.done")?;
                self.push_tool_delta(delta, out);
            }
            "response.completed" | "response.incomplete" => {
                if let Some(usage) = payload.get("response").and_then(|r| r.get("usage")) {
                    self.usage = Some(usage.clone());
                }
                let output = payload.pointer("/response/output");
                self.incomplete = kind == "response.incomplete";
                let deltas = if refused {
                    Vec::new()
                } else if self.incomplete {
                    // 输出被截断 → 收尾原因 `max_tokens`。
                    // Anthropic 的 block stop 宣告工具输入已结束。残缺输入只发错误，
                    // 避免让客户端把半截参数作为已完成工具交付。
                    self.tool_calls.incomplete(output)?
                } else {
                    self.tool_calls.terminal(output, self.tool_blocks.len())?
                };
                self.finish_content_blocks(text_deltas, deltas, out);
                // Responses 上游以 `response.completed` 收尾(没有 `[DONE]`)
                // —— Anthropic 的收尾帧在这里就补,不等 `finish()`。
                self.flush_terminal(out);
            }
            "error" | "response.failed" | "response.cancelled" => {
                if let Some(usage) = payload.get("response").and_then(|r| r.get("usage")) {
                    self.usage = Some(usage.clone());
                }
                // 2026-10-28(复审 Important #4):上游失败 —— 转发层据此把
                // 请求事件结局记成 upstream_error(错误终帧随本轮发出)。
                self.upstream_failed = true;
                self.emit_error(out);
            }
            _ => {}
        }
        Ok(())
    }

    /// 首帧补 `message_start`(Claude Code 的消费前提)。
    ///
    /// `usage.input_tokens` 恒 0(2026-10-28 复审):Anthropic 语义里它在
    /// 首帧就该有,但 Responses 上游的 usage 要到 `response.completed` 才
    /// 到达 —— 这里**没有真值**,只能给占位 0,绝不估算 token。上游已知的
    /// `input_tokens` 由收尾的 `message_delta.usage` 如实补上(见
    /// [`Self::flush_terminal`])。
    fn ensure_started(&mut self, out: &mut Vec<u8>) {
        if self.started {
            return;
        }
        self.started = true;
        anthropic_event(
            "message_start",
            &json!({
                "type": "message_start",
                "message": {
                    "id": self.message_id,
                    "type": "message",
                    "role": "assistant",
                    "model": self.model,
                    "content": [],
                    "stop_reason": Value::Null,
                    "stop_sequence": Value::Null,
                    "usage": {"input_tokens": 0, "output_tokens": 0},
                },
            }),
            out,
        );
    }

    /// 开一个新的 content block(`content_block_start`)。
    fn open_block(&mut self, block: Value, out: &mut Vec<u8>) -> usize {
        let index = self.block_count;
        self.block_count += 1;
        anthropic_event(
            "content_block_start",
            &json!({"type": "content_block_start", "index": index, "content_block": block}),
            out,
        );
        index
    }

    fn text_block_index(&self, delta: &TextDelta<'_>) -> Option<usize> {
        if delta.output_index.is_none() {
            self.first_text_block
        } else {
            self.text_blocks
                .get(&(delta.output_index, delta.content_index))
                .copied()
        }
    }

    fn push_text_delta(&mut self, delta: TextDelta<'_>, out: &mut Vec<u8>) -> Option<usize> {
        self.ensure_started(out);
        if delta.text.is_empty() {
            return None;
        }
        let index = match self.text_block_index(&delta) {
            Some(index) => index,
            None => {
                let index = self.open_block(json!({"type":"text","text":""}), out);
                self.first_text_block.get_or_insert(index);
                self.text_blocks
                    .insert((delta.output_index, delta.content_index), index);
                index
            }
        };
        anthropic_event(
            "content_block_delta",
            &json!({
                "type": "content_block_delta",
                "index": index,
                "delta": {"type": "text_delta", "text": delta.text},
            }),
            out,
        );
        Some(index)
    }

    fn push_tool_item(
        &mut self,
        output_index: Option<u64>,
        item: &Value,
        completed: bool,
        out: &mut Vec<u8>,
    ) -> Result<(), AdapterError> {
        if let Some(delta) =
            self.tool_calls
                .item(output_index, item, self.tool_blocks.len(), completed)?
        {
            self.push_tool_delta(delta, out);
        }
        Ok(())
    }

    fn push_tool_delta(&mut self, delta: super::ToolCallDelta<'_>, out: &mut Vec<u8>) {
        self.ensure_started(out);
        if let Some((id, name)) = delta.declaration {
            let index = self.open_block(
                json!({"type":"tool_use","id":id,"name":name,"input":{}}),
                out,
            );
            self.tool_blocks.push(index);
        }
        if !delta.arguments.is_empty() {
            let index = self.tool_blocks[delta.index];
            anthropic_event(
                "content_block_delta",
                &json!({
                    "type": "content_block_delta",
                    "index": index,
                    "delta": {"type": "input_json_delta", "partial_json": delta.arguments},
                }),
                out,
            );
        }
    }

    fn finish_content_blocks(
        &mut self,
        text_deltas: Vec<TextDelta<'_>>,
        tool_deltas: Vec<super::ToolCallDelta<'_>>,
        out: &mut Vec<u8>,
    ) {
        // 终局已通过校验。先补齐并关闭已开的块，再逐块发送快照中才出现的内容。
        let (existing_text, new_text): (Vec<_>, Vec<_>) = text_deltas
            .into_iter()
            .partition(|delta| self.text_block_index(delta).is_some());
        let (existing_tools, new_tools): (Vec<_>, Vec<_>) = tool_deltas
            .into_iter()
            .partition(|tool| tool.declaration.is_none());
        for delta in existing_text {
            self.push_text_delta(delta, out);
        }
        for tool in existing_tools {
            self.push_tool_delta(tool, out);
        }
        for index in 0..self.block_count {
            Self::close_block(index, out);
        }

        // SDK 的 contentBlock 回调使用最后开启的块，每块须在开启下一个块前结束。
        let mut new_text = new_text.into_iter().peekable();
        for tool in new_tools {
            while let Some(delta) = new_text.next_if(|text| {
                text.output_index
                    .zip(tool.output_index)
                    .is_some_and(|(text, tool)| text < tool)
            }) {
                if let Some(index) = self.push_text_delta(delta, out) {
                    Self::close_block(index, out);
                }
            }
            let index = self.block_count;
            self.push_tool_delta(tool, out);
            Self::close_block(index, out);
        }
        for delta in new_text {
            if let Some(index) = self.push_text_delta(delta, out) {
                Self::close_block(index, out);
            }
        }
    }

    fn close_block(index: usize, out: &mut Vec<u8>) {
        anthropic_event(
            "content_block_stop",
            &json!({"type": "content_block_stop", "index": index}),
            out,
        );
    }

    /// 文本和工具块结束后补 `message_delta` + `message_stop`。
    fn flush_terminal(&mut self, out: &mut Vec<u8>) {
        if self.terminal {
            return;
        }
        self.terminal = true;
        self.ensure_started(out);
        // Anthropic message_delta.usage.output_tokens 协议必填;缺失上游用量
        // 时 0 只是占位,不是实际用量。Chat 可省略整个 usage,两者不能混用。
        let output_tokens = self
            .usage
            .as_ref()
            .and_then(|u| u.get("output_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        // 用量(2026-10-28 复审):`message_start` 只能给 0 —— Responses 上游
        // 的 usage 要到 `response.completed` 才到,首帧没有真值可给(不估算)。
        // 上游真给了的 `input_tokens` 在这里如实补上(Anthropic 的 usage
        // 对象本就有该字段;缺字段比「精确的 0」诚实,故没有就不发)。
        let mut usage = json!({"output_tokens": output_tokens});
        if let Some(input_tokens) = self
            .usage
            .as_ref()
            .and_then(|u| u.get("input_tokens"))
            .and_then(Value::as_u64)
        {
            usage["input_tokens"] = json!(input_tokens);
        }
        // 收尾原因:截断(incomplete)→ `max_tokens`;有工具调用 → `tool_use`;
        // 否则 `end_turn`(与 Anthropic Messages 的语义一致)。
        let stop_reason = if self.text_parts.refused {
            "refusal"
        } else if self.incomplete {
            "max_tokens"
        } else if !self.tool_blocks.is_empty() {
            "tool_use"
        } else {
            "end_turn"
        };
        anthropic_event(
            "message_delta",
            &json!({
                "type": "message_delta",
                "delta": {"stop_reason": stop_reason, "stop_sequence": Value::Null},
                "usage": usage,
            }),
            out,
        );
        anthropic_event("message_stop", &json!({"type": "message_stop"}), out);
    }

    /// 失败收尾:只发一帧 `error`,**绝不**补 `message_stop`。
    fn emit_error(&mut self, out: &mut Vec<u8>) {
        if self.terminal {
            return;
        }
        self.terminal = true;
        // 失败结局一律如实上报:超限 / 解析失败(poison)收口都经这里 ——
        // 转发层据此把请求事件结局记成 `upstream_error`(失败请求不得算
        // 成功)。
        self.upstream_failed = true;
        anthropic_event(
            "error",
            &json!({
                "type": "error",
                "error": {"type": "api_error", "message": "upstream stream failed"},
            }),
            out,
        );
    }
}

/// 追加一条 Anthropic SSE 事件。
fn anthropic_event(name: &str, data: &Value, out: &mut Vec<u8>) {
    out.extend_from_slice(format!("event: {name}\ndata: {data}\n\n").as_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn responses_refusal_is_explicit_in_anthropic_json() {
        let body = json!({"status":"completed","output":[
            {"type":"message","content":[{"type":"output_text","text":"Note. "},
                {"type":"refusal","refusal":"Unable to help."}]},
            {"type":"function_call","call_id":"fixture","name":"fixture","arguments":"{}"}
        ]});
        let response =
            responses_response_to_anthropic(&serde_json::to_vec(&body).unwrap(), "m").unwrap();
        let response = json_of(&response);
        assert_eq!(
            response["content"],
            json!([
                {"type":"text","text":"Note. "}, {"type":"text","text":"Unable to help."}
            ])
        );
        assert_eq!(response["stop_reason"], "refusal");
    }

    #[test]
    fn responses_refusal_recovers_anthropic_terminal_text_without_duplicates() {
        let mut converter = ResponsesSseToAnthropic::new("m".into());
        let mut output = Vec::new();
        for (name, event) in [
            (
                "response.refusal.delta",
                json!({"output_index":0,"content_index":0,"delta":"Unable"}),
            ),
            (
                "response.completed",
                json!({"response":{"output":[
                    {"type":"message","content":[
                        {"type":"refusal","refusal":"Unable to help."},
                        {"type":"output_text","text":" About the policy."}
                    ]},
                    {"type":"message","content":[{"type":"refusal","refusal":" Another note."}]},
                    {"type":"function_call","call_id":"fixture","name":"fixture","arguments":"{}"}
                ]}}),
            ),
        ] {
            output.extend(converter.push(&responses_sse(name, event)).unwrap());
        }
        let events = anthropic_sse_events(&output);
        let refusal: String = events
            .iter()
            .filter_map(|(_, event)| event.pointer("/delta/text").and_then(Value::as_str))
            .collect();
        assert_eq!(refusal, "Unable to help. About the policy. Another note.");
        let boundaries: Vec<_> = events
            .iter()
            .filter(|(name, _)| {
                matches!(name.as_str(), "content_block_start" | "content_block_stop")
            })
            .map(|(name, event)| (name.as_str(), event["index"].as_u64().unwrap()))
            .collect();
        assert_eq!(
            boundaries,
            [
                ("content_block_start", 0),
                ("content_block_stop", 0),
                ("content_block_start", 1),
                ("content_block_stop", 1),
                ("content_block_start", 2),
                ("content_block_stop", 2),
            ]
        );
        assert!(events
            .iter()
            .all(|(_, event)| event.pointer("/content_block/type") != Some(&json!("tool_use"))));
        assert_eq!(
            events
                .iter()
                .find(|(name, _)| name == "message_delta")
                .unwrap()
                .1["delta"]["stop_reason"],
            "refusal"
        );
        assert_eq!(events.last().unwrap().0, "message_stop");
        assert!(!converter.upstream_failed());
    }

    /// 把一段上游 Responses SSE 按给定字节切片投喂,返回归一化后的
    /// Anthropic SSE(去掉每个实例独立生成的 message id)。
    fn run_anthropic_sse(chunks: Vec<&[u8]>, expect_text: &str) -> String {
        let mut converter = ResponsesSseToAnthropic::new("m".into());
        let mut out = Vec::new();
        for chunk in chunks {
            out.extend(converter.push(chunk).unwrap());
        }
        out.extend(converter.finish().unwrap());
        assert!(!converter.upstream_failed());
        assert!(converter.parsed_usage().is_some());
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains(expect_text), "{text}");
        let normalized: Vec<Value> = text
            .lines()
            .filter_map(|l| l.strip_prefix("data: "))
            .filter(|l| *l != "[DONE]")
            .map(|l| {
                let mut v: Value = serde_json::from_str(l).unwrap();
                if let Some(o) = v.as_object_mut() {
                    o.remove("id");
                    o.remove("created");
                }
                if let Some(o) = v.get_mut("message").and_then(|m| m.as_object_mut()) {
                    o.remove("id");
                }
                v
            })
            .collect();
        serde_json::to_string(&normalized).unwrap()
    }

    /// 每个字节边界切开都必须得到同一份 Anthropic SSE(SSE 事件与多字节
    /// UTF-8 字符都会被上游切在任意 chunk 边界)。
    fn assert_all_byte_boundaries(wire: &[u8], expect_text: &str) {
        let expected = run_anthropic_sse(vec![wire], expect_text);
        assert_eq!(
            run_anthropic_sse(wire.chunks(1).collect(), expect_text),
            expected
        );
        for split in 0..=wire.len() {
            assert_eq!(
                run_anthropic_sse(vec![&wire[..split], &wire[split..]], expect_text),
                expected,
                "split {split}"
            );
        }
    }

    #[test]
    fn minor_task6_utf8_sse_all_byte_boundaries() {
        let wire = concat!(
            "event: response.output_text.delta\r\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"你好🌍\"}\r\n\r\n",
            "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":3,\"output_tokens\":2}}}\n\n"
        ).as_bytes();
        assert_all_byte_boundaries(wire, "你好🌍");
    }

    /// 工具调用参数增量里的多字节字符同样跨 chunk 安全(2026-11-15,台账
    /// #144 后续复审:此前跨 chunk 用例只覆盖正文 delta,工具参数
    /// (`input_json_delta`)的字节切分没有回归)。
    #[test]
    fn tool_argument_multibyte_survives_every_byte_boundary() {
        let wire = concat!(
            "event: response.output_item.added\ndata: {\"type\":\"response.output_item.added\",\"output_index\":1,\"item\":{\"type\":\"function_call\",\"call_id\":\"call_你好\",\"name\":\"run_shell\"}}\n\n",
            "event: response.function_call_arguments.delta\ndata: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":1,\"delta\":\"{\\\"命令\\\":\\\"echo 你好🌍\"}\n\n",
            "event: response.function_call_arguments.delta\ndata: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":1,\"delta\":\" && ls\\\"}\"}\n\n",
            "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":7,\"output_tokens\":5}}}\n\n"
        ).as_bytes();
        assert_all_byte_boundaries(wire, "🌍");

        // 参数增量逐字拼接后仍是完整 JSON,工具块身份与下标不变。
        let mut converter = ResponsesSseToAnthropic::new("m".into());
        let out = converter.push(wire).unwrap();
        let events = anthropic_sse_events(&out);
        let partial: String = events
            .iter()
            .filter(|(_, d)| d["delta"]["type"] == "input_json_delta")
            .filter_map(|(_, d)| d["delta"]["partial_json"].as_str())
            .collect();
        let parsed: Value =
            serde_json::from_str(&partial).expect("partial_json 拼接后必须是完整 JSON");
        assert_eq!(parsed["命令"], "echo 你好🌍 && ls");
        let tool_block = events
            .iter()
            .find(|(n, d)| *n == "content_block_start" && d["content_block"]["type"] == "tool_use")
            .expect("必须有 tool_use 块");
        assert_eq!(tool_block.1["content_block"]["id"], "call_你好");
        assert_eq!(tool_block.1["content_block"]["name"], "run_shell");
    }

    #[test]
    fn minor_task6_generic_request_has_no_chatgpt_fields() {
        let body = serde_json::to_vec(&json!({"model": "m", "messages": [{"role": "user", "content": "hi"}], "stream": false})).unwrap();
        let out = json_of(&anthropic_request_to_responses(&body, None).unwrap());
        assert!(out.get("store").is_none(), "{out}");
        assert!(out.get("include").is_none(), "{out}");
        assert_eq!(out["stream"], false);
        let chatgpt = json_of(
            &anthropic_request_to_responses(
                &body,
                Some(crate::catalog::UpstreamFlavor::ChatgptResponses),
            )
            .unwrap(),
        );
        assert_eq!(chatgpt["store"], false);
        assert_eq!(chatgpt["include"], json!(["reasoning.encrypted_content"]));
        assert_eq!(chatgpt["stream"], false);
    }

    fn json_of(bytes: &[u8]) -> Value {
        serde_json::from_slice(bytes).expect("adapter output must be valid JSON")
    }

    fn anthropic_sse_events(bytes: &[u8]) -> Vec<(String, Value)> {
        std::str::from_utf8(bytes)
            .expect("adapter SSE output must be UTF-8")
            .split("\n\n")
            .filter(|block| !block.trim().is_empty())
            .map(|block| {
                let mut name = String::new();
                let mut data = String::new();
                for line in block.split('\n') {
                    if let Some(rest) = line.strip_prefix("event:") {
                        name = rest.trim().to_string();
                    } else if let Some(rest) = line.strip_prefix("data:") {
                        data = rest.trim().to_string();
                    }
                }
                (
                    name,
                    serde_json::from_str(&data).expect("SSE data must be JSON"),
                )
            })
            .collect()
    }

    fn responses_sse(name: &str, payload: Value) -> Vec<u8> {
        format!("event: {name}\ndata: {payload}\n\n").into_bytes()
    }

    /// 2026-10-28(第六轮 review):Claude Code 的新形态 `output_config.effort`
    /// (字符串)1:1 映射到 Responses `reasoning.effort` —— **有才写**,
    /// 不发明默认档位;Anthropic 键本身不上行。旧 `thinking:{type,
    /// budget_tokens}` 没有 Responses 等价物(预算 → 档位没有协议依据),
    /// 继续不映射。
    #[test]
    fn request_maps_output_config_effort_to_reasoning_effort() {
        let body = serde_json::to_vec(&json!({
            "model": "claude-opus-5",
            "max_tokens": 64,
            "messages": [{"role": "user", "content": "hi"}],
            "output_config": {"effort": "high"},
        }))
        .unwrap();
        let out = json_of(&anthropic_request_to_responses(&body, None).unwrap());
        assert_eq!(
            out["reasoning"]["effort"], "high",
            "output_config.effort 必须 1:1 上行: {out}"
        );
        assert!(
            out.get("output_config").is_none(),
            "Anthropic 键不得上行(上游不认): {out}"
        );

        // 未给 / 空对象 / 空白 / 非字符串 / 旧 thinking 形态 → **不造**
        // `reasoning` 键(不发明默认档位,也不把预算换算成档位)。
        for extra in [
            json!({}),
            json!({"output_config": {}}),
            json!({"output_config": {"effort": "   "}}),
            json!({"output_config": {"effort": 3}}),
            json!({"thinking": {"type": "enabled", "budget_tokens": 2048}}),
        ] {
            let mut base = json!({
                "model": "m",
                "max_tokens": 64,
                "messages": [{"role": "user", "content": "hi"}],
            });
            for (key, value) in extra.as_object().unwrap() {
                base[key] = value.clone();
            }
            let out = json_of(
                &anthropic_request_to_responses(&serde_json::to_vec(&base).unwrap(), None).unwrap(),
            );
            assert!(
                out.get("reasoning").is_none(),
                "{extra} 不得造 reasoning: {out}"
            );
        }
    }

    /// system → instructions;user 文本 → input_text;图片 → input_image。
    #[test]
    fn request_maps_system_text_and_image() {
        let body = serde_json::to_vec(&json!({
            "model": "claude-opus-5",
            "max_tokens": 1024,
            "system": "you are a coding agent",
            "messages": [{
                "role": "user",
                "content": [
                    {"type": "text", "text": "look"},
                    {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AAA"}},
                ],
            }],
        }))
        .unwrap();
        let out = json_of(
            &anthropic_request_to_responses(
                &body,
                Some(crate::catalog::UpstreamFlavor::ChatgptResponses),
            )
            .unwrap(),
        );
        assert_eq!(out["instructions"], "you are a coding agent");
        assert_eq!(out["max_output_tokens"], 1024);
        assert_eq!(out["input"][0]["content"][0]["type"], "input_text");
        assert_eq!(out["input"][0]["content"][0]["text"], "look");
        assert_eq!(out["input"][0]["content"][1]["type"], "input_image");
        assert_eq!(
            out["input"][0]["content"][1]["image_url"],
            "data:image/png;base64,AAA"
        );
        assert_eq!(out["store"], json!(false));
    }

    /// tool_use → function_call;tool_result → function_call_output。
    #[test]
    fn request_maps_tool_use_and_result() {
        let body = serde_json::to_vec(&json!({
            "model": "m",
            "max_tokens": 10,
            "messages": [
                {"role": "assistant", "content": [
                    {"type": "text", "text": "calling"},
                    {"type": "tool_use", "id": "toolu_1", "name": "read", "input": {"path": "a"}},
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_1", "content": "ok"},
                ]},
            ],
            "tools": [{"name": "read", "description": "read a file", "input_schema": {"type": "object"}}],
            "tool_choice": {"type": "tool", "name": "read"},
        }))
        .unwrap();
        let out = json_of(&anthropic_request_to_responses(&body, None).unwrap());
        let input = out["input"].as_array().unwrap();
        let call = input
            .iter()
            .find(|i| i["type"] == "function_call")
            .expect("tool_use 必须映射成 function_call");
        assert_eq!(call["call_id"], "toolu_1");
        assert_eq!(call["name"], "read");
        assert_eq!(call["arguments"], "{\"path\":\"a\"}");
        let result = input
            .iter()
            .find(|i| i["type"] == "function_call_output")
            .expect("tool_result 必须映射成 function_call_output");
        assert_eq!(result["call_id"], "toolu_1");
        assert_eq!(result["output"], "ok");
        assert_eq!(out["tools"][0]["type"], "function");
        assert_eq!(out["tools"][0]["name"], "read");
        assert_eq!(out["tools"][0]["parameters"]["type"], "object");
        assert_eq!(
            out["tool_choice"],
            json!({"type": "function", "name": "read"})
        );
    }

    /// 2026-10-28(复审 Important #3):**块顺序必须原样保持** —— Claude Code
    /// 的 assistant 消息几乎总是 `[text, tool_use]`,转换后文本必须排在
    /// `function_call` **之前**,且 `function_call` 与其 `function_call_output`
    /// 之间不得被 assistant 文本项隔开(Responses 侧按 call_id 配对,顺序错置
    /// 会让模型先看到工具调用、后看到它前面的说明,并可能被上游拒收)。
    #[test]
    fn request_preserves_block_order_within_assistant_message() {
        let body = serde_json::to_vec(&json!({
            "model": "m",
            "max_tokens": 10,
            "messages": [
                {"role": "assistant", "content": [
                    {"type": "text", "text": "calling"},
                    {"type": "tool_use", "id": "toolu_1", "name": "read", "input": {"path": "a"}},
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_1", "content": "ok"},
                ]},
            ],
        }))
        .unwrap();
        let out = json_of(&anthropic_request_to_responses(&body, None).unwrap());
        let input = out["input"].as_array().unwrap();
        // ① 文本项在前(原块顺序)。
        assert_eq!(
            input[0],
            json!({"role": "assistant", "content": [{"type": "output_text", "text": "calling"}]}),
            "assistant 文本必须排在被它引出的 tool_use 之前: {input:?}"
        );
        // ② 紧接 function_call。
        assert_eq!(input[1]["type"], "function_call");
        assert_eq!(input[1]["call_id"], "toolu_1");
        // ③ 再紧接它的 function_call_output(中间不得插 assistant 项)。
        assert_eq!(input[2]["type"], "function_call_output");
        assert_eq!(input[2]["call_id"], "toolu_1");
        assert_eq!(
            input.len(),
            3,
            "三段内容恰好三个 input 项(文本 + 调用 + 结果): {input:?}"
        );
    }

    /// 反向顺序也必须保持:先 tool_use、后文本 → 调用在前、文本在后。
    #[test]
    fn request_preserves_order_when_text_follows_tool_use() {
        let body = serde_json::to_vec(&json!({
            "model": "m",
            "max_tokens": 10,
            "messages": [{
                "role": "assistant",
                "content": [
                    {"type": "tool_use", "id": "toolu_2", "name": "read", "input": {}},
                    {"type": "text", "text": "after"},
                ],
            }],
        }))
        .unwrap();
        let out = json_of(&anthropic_request_to_responses(&body, None).unwrap());
        let input = out["input"].as_array().unwrap();
        assert_eq!(input[0]["type"], "function_call");
        assert_eq!(input[1]["role"], "assistant");
        assert_eq!(input[1]["content"][0]["type"], "output_text");
        assert_eq!(input[1]["content"][0]["text"], "after");
    }

    /// 非流式回程:文本 + tool_use + usage + stop_reason。
    #[test]
    fn response_maps_text_tool_use_and_usage() {
        let upstream = serde_json::to_vec(&json!({
            "id": "resp_1",
            "status": "completed",
            "output": [
                {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "hi"}]},
                {"type": "function_call", "call_id": "call_a", "name": "f1", "arguments": "{\"x\":1}"},
            ],
            "usage": {"input_tokens": 9, "output_tokens": 4},
        }))
        .unwrap();
        let out = json_of(&responses_response_to_anthropic(&upstream, "kaya/x").unwrap());
        assert_eq!(out["type"], "message");
        assert_eq!(out["role"], "assistant");
        assert_eq!(out["model"], "kaya/x");
        assert_eq!(out["content"][0]["type"], "text");
        assert_eq!(out["content"][0]["text"], "hi");
        assert_eq!(out["content"][1]["type"], "tool_use");
        assert_eq!(out["content"][1]["id"], "call_a");
        assert_eq!(out["content"][1]["input"]["x"], 1);
        assert_eq!(out["stop_reason"], "tool_use");
        assert_eq!(out["usage"]["input_tokens"], 9);
        assert_eq!(out["usage"]["output_tokens"], 4);
    }

    /// 流式:message_start → content_block_start/delta/stop → message_delta
    /// → message_stop。
    #[test]
    fn stream_emits_anthropic_lifecycle() {
        let mut adapter = ResponsesSseToAnthropic::new("kaya/x".into());
        let mut out = Vec::new();
        out.extend(
            adapter
                .push(&responses_sse(
                    "response.output_text.delta",
                    json!({"type": "response.output_text.delta", "delta": "he"}),
                ))
                .unwrap(),
        );
        out.extend(
            adapter
                .push(&responses_sse(
                    "response.output_item.added",
                    json!({"type": "response.output_item.added", "output_index": 1,
                           "item": {"type": "function_call", "call_id": "call_a", "name": "f1"}}),
                ))
                .unwrap(),
        );
        out.extend(
            adapter
                .push(&responses_sse(
                    "response.function_call_arguments.delta",
                    json!({"type": "response.function_call_arguments.delta", "output_index": 1,
                           "delta": "{\"x\":1}"}),
                ))
                .unwrap(),
        );
        out.extend(
            adapter
                .push(&responses_sse(
                    "response.completed",
                    json!({"type": "response.completed",
                           "response": {"usage": {"input_tokens": 3, "output_tokens": 2}}}),
                ))
                .unwrap(),
        );
        out.extend(adapter.finish().unwrap());
        let events = anthropic_sse_events(&out);
        let names: Vec<&str> = events.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names[0], "message_start");
        assert!(names.contains(&"content_block_start"));
        assert!(names.contains(&"content_block_delta"));
        assert!(names.contains(&"content_block_stop"));
        assert!(names.contains(&"message_delta"));
        assert_eq!(names[names.len() - 1], "message_stop");
        // 文本 delta 走 text_delta,参数 delta 走 input_json_delta。
        let text_delta = events
            .iter()
            .find(|(_, d)| d["delta"]["type"] == "text_delta")
            .expect("必须有 text_delta");
        assert_eq!(text_delta.1["delta"]["text"], "he");
        let json_delta = events
            .iter()
            .find(|(_, d)| d["delta"]["type"] == "input_json_delta")
            .expect("必须有 input_json_delta");
        assert_eq!(json_delta.1["delta"]["partial_json"], "{\"x\":1}");
        // 两个 output item 各占独立 block index。
        let indices: Vec<u64> = events
            .iter()
            .filter(|(_, d)| d["type"] == "content_block_start")
            .map(|(_, d)| d["index"].as_u64().unwrap())
            .collect();
        assert_eq!(indices, vec![0, 1]);
    }

    /// 2026-10-28(复审):流式用量口径 —— **不估算 token**。
    ///
    /// Anthropic 语义里 `input_tokens` 在 `message_start` 就该给,但 Responses
    /// 上游要到 `response.completed` 才给 usage;适配器首帧不可能知道真值,
    /// 只能给 0(占位,不伪造精确值)。上游真给了的 `input_tokens` 在收尾的
    /// `message_delta.usage` 里如实补上(Anthropic 的 usage 对象同名字段)。
    /// 上游没给时不发该键 —— 缺字段比「精确的 0」诚实。
    #[test]
    fn stream_message_delta_reports_upstream_input_tokens() {
        let mut adapter = ResponsesSseToAnthropic::new("kaya/x".into());
        let mut out = Vec::new();
        out.extend(
            adapter
                .push(&responses_sse(
                    "response.output_text.delta",
                    json!({"type": "response.output_text.delta", "delta": "hi"}),
                ))
                .unwrap(),
        );
        out.extend(
            adapter
                .push(&responses_sse(
                    "response.completed",
                    json!({"type": "response.completed",
                           "response": {"usage": {"input_tokens": 11, "output_tokens": 2}}}),
                ))
                .unwrap(),
        );
        out.extend(adapter.finish().unwrap());
        let events = anthropic_sse_events(&out);
        let start = events
            .iter()
            .find(|(n, _)| n == "message_start")
            .expect("必须有 message_start");
        assert_eq!(
            start.1["message"]["usage"]["input_tokens"], 0,
            "首帧无法知道上游用量,只能是 0(不估算)"
        );
        let delta = events
            .iter()
            .find(|(n, _)| n == "message_delta")
            .expect("必须有 message_delta");
        assert_eq!(
            delta.1["usage"]["input_tokens"], 11,
            "上游已知的 input_tokens 必须在收尾 delta 如实补上"
        );
        assert_eq!(delta.1["usage"]["output_tokens"], 2);

        // 上游完全没给 usage:不发 input_tokens(缺字段 ≠ 精确的 0)。
        let mut bare = ResponsesSseToAnthropic::new("kaya/x".into());
        let mut out = Vec::new();
        out.extend(
            bare.push(&responses_sse(
                "response.output_text.delta",
                json!({"type": "response.output_text.delta", "delta": "hi"}),
            ))
            .unwrap(),
        );
        out.extend(
            bare.push(&responses_sse(
                "response.completed",
                json!({"type": "response.completed", "response": {}}),
            ))
            .unwrap(),
        );
        out.extend(bare.finish().unwrap());
        let events = anthropic_sse_events(&out);
        let delta = events
            .iter()
            .find(|(n, _)| n == "message_delta")
            .expect("必须有 message_delta");
        assert!(
            delta.1["usage"].get("input_tokens").is_none(),
            "上游没给 input_tokens 时不得发 0: {}",
            delta.1
        );
    }

    /// 2026-10-28(第十轮 review M2):上游在**干净的事件边界** EOF、却从未给
    /// 终局事件(`response.completed` / `incomplete` / `failed`)= 截断 ——
    /// 不得补 `message_stop`(那等于谎报「正常答完」),只发一帧 `event: error`。
    #[test]
    fn stream_eof_without_terminal_event_is_a_failure() {
        let mut adapter = ResponsesSseToAnthropic::new("kaya/x".into());
        let mut out = adapter
            .push(&responses_sse(
                "response.output_text.delta",
                json!({"type": "response.output_text.delta", "delta": "hi"}),
            ))
            .unwrap();
        out.extend(adapter.finish().unwrap());
        let events = anthropic_sse_events(&out);
        let names: Vec<&str> = events.iter().map(|(name, _)| name.as_str()).collect();
        assert!(
            adapter.upstream_failed(),
            "未见终局事件必须上报 upstream_error 结局"
        );
        assert!(names.contains(&"error"), "必须补 event: error: {names:?}");
        assert!(
            !names.contains(&"message_stop"),
            "不得补 message_stop: {names:?}"
        );
        assert!(
            !names.contains(&"message_delta"),
            "不得补正常 message_delta: {names:?}"
        );
        assert!(adapter.finish().unwrap().is_empty(), "错误终帧只发一次");
    }

    #[test]
    fn stream_eof_discards_undelimited_tool_snapshot() {
        let mut adapter = ResponsesSseToAnthropic::new("kaya/x".into());
        let mut terminal = responses_sse(
            "response.completed",
            json!({"type":"response.completed", "response":{"output":[
                {"type":"function_call", "id":"fc_1", "call_id":"call_1",
                 "name":"inspect", "arguments":"{}", "status":"completed"}
            ]}}),
        );
        terminal.pop(); // JSON 完整，但缺最后一个 SSE 空行。
        assert!(adapter.push(&terminal).unwrap().is_empty());
        let tail = adapter.finish().unwrap();
        let frames = anthropic_sse_events(&tail);
        assert!(adapter.upstream_failed(), "未派发的上游事件: {frames:?}");
        assert_eq!(frames.len(), 1, "不得发工具调用或正向完成: {frames:?}");
        assert_eq!(frames[0].0, "error");
        assert!(adapter.finish().unwrap().is_empty());
    }

    /// 流中途失败:只发 error,**绝不**补 message_stop。
    #[test]
    fn standalone_error_terminates_anthropic_stream_without_eof() {
        for wire in [
            &b"event: error\ndata: {\"code\":\"server_error\",\"message\":\"upstream private text\"}\r\n\r\n"[..],
            &b"data: {\"type\":\"error\",\"message\":\"upstream private text\"}\n\n"[..],
            &b"event: error\n\n"[..],
        ] {
            let mut adapter = ResponsesSseToAnthropic::new("kaya/m".into());
            let output = adapter.push(wire).unwrap();
            let events = anthropic_sse_events(&output);
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].0, "error");
            assert_eq!(events[0].1["error"]["type"], "api_error");
            assert!(!String::from_utf8_lossy(&output).contains("upstream private text"));
            assert!(adapter.upstream_failed());
            assert!(adapter.finish().unwrap().is_empty());
        }
    }

    #[test]
    fn stream_error_never_emits_message_stop() {
        let mut adapter = ResponsesSseToAnthropic::new("kaya/x".into());
        assert!(adapter.push(b"event: x\ndata: not-json\n\n").is_err());
        let tail = adapter.finish().unwrap();
        let text = String::from_utf8(tail).unwrap();
        assert!(text.contains("error"));
        assert!(!text.contains("message_stop"));
        assert!(adapter.finish().unwrap().is_empty());
    }

    /// 2026-10-28(复审 Important #4):上游 `response.failed` 必须如实上报给
    /// 转发层(结局 = upstream_error;HTTP 仍是 200,只看状态会把失败算成功)。
    #[test]
    fn upstream_failed_is_reported_to_the_forwarder() {
        let mut adapter = ResponsesSseToAnthropic::new("kaya/x".into());
        assert!(!adapter.upstream_failed(), "尚未失败");
        let out = adapter
            .push(&responses_sse(
                "response.failed",
                json!({"type": "response.failed", "response": {"error": {"code": "server_error"}}}),
            ))
            .unwrap();
        assert!(adapter.upstream_failed(), "必须是 upstream_error 结局");
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("event: error"));
        assert!(!text.contains("message_stop"));
    }

    /// 两个并行工具调用:参数增量按 Responses `output_index` 落到**各自**
    /// 的 tool_use block(绝不串块 —— 串块会让 Claude Code 把两个调用的
    /// 参数拼到一起,直接产出错误的工具调用)。
    #[test]
    fn stream_parallel_tool_calls_keep_separate_blocks() {
        let mut adapter = ResponsesSseToAnthropic::new("kaya/x".into());
        let mut out = Vec::new();
        for (output_index, call_id, name) in [(1u64, "call_a", "f1"), (2u64, "call_b", "f2")] {
            out.extend(
                adapter
                    .push(&responses_sse(
                        "response.output_item.added",
                        json!({"type": "response.output_item.added",
                               "output_index": output_index,
                               "item": {"type": "function_call", "call_id": call_id, "name": name}}),
                    ))
                    .unwrap(),
            );
        }
        out.extend(
            adapter
                .push(&responses_sse(
                    "response.function_call_arguments.delta",
                    json!({"type": "response.function_call_arguments.delta",
                           "output_index": 1, "delta": "{\"a\":1}"}),
                ))
                .unwrap(),
        );
        out.extend(
            adapter
                .push(&responses_sse(
                    "response.function_call_arguments.delta",
                    json!({"type": "response.function_call_arguments.delta",
                           "output_index": 2, "delta": "{\"b\":2}"}),
                ))
                .unwrap(),
        );
        out.extend(
            adapter
                .push(&responses_sse(
                    "response.completed",
                    json!({"type": "response.completed",
                           "response": {"usage": {"input_tokens": 3, "output_tokens": 2}}}),
                ))
                .unwrap(),
        );
        out.extend(adapter.finish().unwrap());
        let events = anthropic_sse_events(&out);
        // 两个 tool_use block 各带自己的 id / name。
        let starts: Vec<&Value> = events
            .iter()
            .filter(|(n, d)| n == "content_block_start" && d["content_block"]["type"] == "tool_use")
            .map(|(_, d)| d)
            .collect();
        assert_eq!(starts.len(), 2, "两个工具调用各开一个 block");
        assert_eq!(starts[0]["content_block"]["id"], "call_a");
        assert_eq!(starts[0]["content_block"]["name"], "f1");
        assert_eq!(starts[1]["content_block"]["id"], "call_b");
        assert_eq!(starts[1]["content_block"]["name"], "f2");
        // 参数增量按 block index 归并:两个 block 各得自己的参数片段。
        let mut per_block: std::collections::BTreeMap<u64, String> = Default::default();
        for (_, d) in events.iter().filter(|(n, _)| n == "content_block_delta") {
            if d["delta"]["type"] == "input_json_delta" {
                per_block
                    .entry(d["index"].as_u64().unwrap())
                    .or_default()
                    .push_str(d["delta"]["partial_json"].as_str().unwrap());
            }
        }
        assert_eq!(per_block.len(), 2, "两个 block 各收到参数增量");
        let mut values: Vec<String> = per_block.values().cloned().collect();
        values.sort();
        assert_eq!(
            values,
            vec!["{\"a\":1}".to_string(), "{\"b\":2}".to_string()]
        );
        // 两个 block 的 index 必须不同(否则就是串块)。
        let indices: std::collections::BTreeSet<u64> = per_block.keys().copied().collect();
        assert_eq!(indices.len(), 2, "两个工具调用的 block index 必须不同");
    }

    /// 收尾原因:有工具调用 → `tool_use`;无工具 → `end_turn`;
    /// `response.incomplete`(输出被截断)→ `max_tokens`。
    #[test]
    fn stream_stop_reason_matches_outcome() {
        // ① 有工具调用 → tool_use。
        let mut with_tool = ResponsesSseToAnthropic::new("kaya/x".into());
        let mut out = Vec::new();
        out.extend(
            with_tool
                .push(&responses_sse(
                    "response.output_item.added",
                    json!({"type": "response.output_item.added", "output_index": 1,
                           "item": {"type": "function_call", "call_id": "call_a", "name": "f1",
                                    "arguments": "{}"}}),
                ))
                .unwrap(),
        );
        out.extend(
            with_tool
                .push(&responses_sse(
                    "response.completed",
                    json!({"type": "response.completed",
                           "response": {"usage": {"input_tokens": 1, "output_tokens": 1}}}),
                ))
                .unwrap(),
        );
        out.extend(with_tool.finish().unwrap());
        let events = anthropic_sse_events(&out);
        let delta = events
            .iter()
            .find(|(n, _)| n == "message_delta")
            .expect("必须有 message_delta");
        assert_eq!(delta.1["delta"]["stop_reason"], "tool_use");

        // ② 无工具调用 → end_turn。
        let mut plain = ResponsesSseToAnthropic::new("kaya/x".into());
        let mut out = Vec::new();
        out.extend(
            plain
                .push(&responses_sse(
                    "response.output_text.delta",
                    json!({"type": "response.output_text.delta", "delta": "hi"}),
                ))
                .unwrap(),
        );
        out.extend(
            plain
                .push(&responses_sse(
                    "response.completed",
                    json!({"type": "response.completed",
                           "response": {"usage": {"input_tokens": 1, "output_tokens": 1}}}),
                ))
                .unwrap(),
        );
        out.extend(plain.finish().unwrap());
        let events = anthropic_sse_events(&out);
        let delta = events
            .iter()
            .find(|(n, _)| n == "message_delta")
            .expect("必须有 message_delta");
        assert_eq!(delta.1["delta"]["stop_reason"], "end_turn");

        // ③ response.incomplete → max_tokens。
        let mut truncated = ResponsesSseToAnthropic::new("kaya/x".into());
        let mut out = Vec::new();
        out.extend(
            truncated
                .push(&responses_sse(
                    "response.output_item.done",
                    json!({"type": "response.output_item.done", "output_index": 1,
                           "item": {"type": "function_call", "call_id": "call_a", "name": "f1",
                                    "arguments": "{}"}}),
                ))
                .unwrap(),
        );
        out.extend(
            truncated
                .push(&responses_sse(
                    "response.incomplete",
                    json!({"type": "response.incomplete",
                           "response": {"usage": {"input_tokens": 1, "output_tokens": 1}}}),
                ))
                .unwrap(),
        );
        out.extend(truncated.finish().unwrap());
        let events = anthropic_sse_events(&out);
        let delta = events
            .iter()
            .find(|(n, _)| n == "message_delta")
            .expect("必须有 message_delta");
        assert_eq!(
            delta.1["delta"]["stop_reason"], "max_tokens",
            "输出被截断(incomplete)必须是 max_tokens,不能是 tool_use"
        );
    }

    /// 大完成事件(工具表回显,>256 KiB 且 <1 MiB)必须被**正常接受**:
    /// 按 Anthropic 协议补正常终局帧(`message_delta` + `message_stop`),
    /// 用量如实上报,**不得**误判成上游流失败。
    #[test]
    fn stream_accepts_large_completed_event_with_tool_catalog() {
        let tools: Vec<Value> = (0..240)
            .map(|index| {
                json!({
                    "type": "function",
                    "name": format!("tool_{index}"),
                    "description": "x".repeat(1024),
                    "strict": true,
                    "parameters": {"type": "object", "properties": {}},
                })
            })
            .collect();
        let completed = responses_sse(
            "response.completed",
            json!({
                "type": "response.completed",
                "response": {
                    "id": "resp_1",
                    "object": "response",
                    "created_at": 123,
                    "status": "completed",
                    "model": "gpt-6.1-sol",
                    "output": [],
                    "tools": tools,
                    "usage": {"input_tokens": 7, "output_tokens": 3, "total_tokens": 10},
                }
            }),
        );
        assert!(completed.len() > 256 * 1024);
        assert!(completed.len() < MAX_SSE_EVENT_BYTES);

        let mut adapter = ResponsesSseToAnthropic::new("kaya/x".into());
        let mut out = Vec::new();
        for chunk in completed.chunks(16 * 1024) {
            out.extend(adapter.push(chunk).unwrap());
        }
        out.extend(adapter.finish().unwrap());

        assert!(!adapter.upstream_failed(), "大完成事件不得误判失败");
        assert_eq!(adapter.parsed_usage().unwrap().total_tokens, Some(10));
        let text = String::from_utf8(out).unwrap();
        assert!(
            !text.contains("event: error"),
            "成功流不得夹带错误终帧: {text}"
        );
        let events = anthropic_sse_events(text.as_bytes());
        let names: Vec<&str> = events.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, ["message_start", "message_delta", "message_stop"]);
        let delta = &events[1].1;
        assert_eq!(delta["delta"]["stop_reason"], "end_turn");
        assert_eq!(delta["usage"]["output_tokens"], 3);
        assert_eq!(delta["usage"]["input_tokens"], 7);
    }

    /// 单个 SSE 事件超过 1 MiB 上限:只发一帧 `event: error`,**绝不**补
    /// `message_stop` / `message_delta`(那等于谎报「正常答完」);`finish`
    /// 幂等;结局必须如实上报 `upstream_failed`。
    #[test]
    fn stream_over_1mib_event_only_emits_error_frame() {
        let mut adapter = ResponsesSseToAnthropic::new("kaya/x".into());
        // 一个超过 1 MiB 的**未结束**事件(没有结尾空行)。
        let mut oversized = Vec::with_capacity(MAX_SSE_EVENT_BYTES + 4096);
        oversized.extend_from_slice(
            b"event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"",
        );
        oversized.extend(std::iter::repeat(b'x').take(MAX_SSE_EVENT_BYTES));
        assert!(oversized.len() > MAX_SSE_EVENT_BYTES);

        assert!(adapter.push(&oversized).is_err(), "超限必须报错");

        let tail = adapter.finish().unwrap();
        let text = String::from_utf8(tail).unwrap();
        assert!(text.contains("event: error"), "必须补错误终帧: {text}");
        assert!(
            !text.contains("message_stop"),
            "不得补 message_stop: {text}"
        );
        assert!(
            !text.contains("message_delta"),
            "不得补正常 message_delta: {text}"
        );
        assert!(
            adapter.upstream_failed(),
            "超限失败必须上报 upstream_error 结局"
        );
        assert!(adapter.finish().unwrap().is_empty(), "错误终帧只发一次");
    }
    #[test]
    fn request_keeps_multimodal_tool_failure_data() {
        let request = json!({"model":"m", "messages":[{"role":"user","content":[
            {"type":"tool_result","tool_use_id":"c","is_error":true,"content":[
                {"type":"text","text":"failed description"},
                {"type":"image","source":{"type":"base64","media_type":"image/png","data":"aW1hZ2U="}}
            ]}
        ]}]});
        let out = json_of(
            &anthropic_request_to_responses(&serde_json::to_vec(&request).unwrap(), None).unwrap(),
        );
        assert_eq!(
            out["input"][0],
            json!({"type":"function_call_output","call_id":"c","output":[
                {"type":"input_text","text":"Tool execution failed."},
                {"type":"input_text","text":"failed description"},
                {"type":"input_image","image_url":"data:image/png;base64,aW1hZ2U=","detail":"auto"}
            ]})
        );
    }

    #[test]
    fn typed_anthropic_image_urls_must_be_http_without_credentials() {
        for url in [
            "data:image/png;base64,aW1hZ2U=",
            "file:///tmp/a.png",
            "https://alice:password@example.com/a.png",
        ] {
            let image = json!({"type":"image","source":{"type":"url","url":url}});
            for block in [
                image.clone(),
                json!({"type":"tool_result","tool_use_id":"c","content":[image]}),
            ] {
                let request = json!({"model":"m","messages":[{"role":"user","content":[block]}]});
                assert!(anthropic_request_to_responses(
                    &serde_json::to_vec(&request).unwrap(),
                    None
                )
                .is_err());
            }
        }
        let request = br#"{"messages":[{"role":"user","content":[{"type":"image","source":{"type":"url","url":"https://example.com/?sig=X%2f"}}]}]}"#;
        let out = json_of(&anthropic_request_to_responses(request, None).unwrap());
        assert_eq!(
            out["input"][0]["content"][0]["image_url"],
            "https://example.com/?sig=X%2f"
        );
    }

    #[test]
    fn request_maps_schema_single_tool_control_and_explicit_disabled_thinking() {
        let request = json!({"model":"m", "messages":[],"thinking":{"type":"disabled"},
            "tool_choice":{"type":"auto","disable_parallel_tool_use":true},
            "tools":[{"name":"inspect","input_schema":{"type":"object"},"strict":false}],
            "output_config":{"effort":"high","format":{"type":"json_schema","schema":{"type":"object"}}}});
        let out = json_of(
            &anthropic_request_to_responses(&serde_json::to_vec(&request).unwrap(), None).unwrap(),
        );
        assert_eq!(out["reasoning"]["effort"], "none");
        assert_eq!(out["parallel_tool_calls"], false);
        assert_eq!(out["tool_choice"], "auto");
        assert_eq!(out["tools"][0]["strict"], false);
        assert_eq!(
            out["text"]["format"],
            json!({"type":"json_schema","name":"output","schema":{"type":"object"},"strict":true})
        );
    }

    #[test]
    fn non_stream_invalid_tool_arguments_are_not_returned_as_empty_input() {
        let response = br#"{"status":"completed","output":[
            {"type":"function_call","call_id":"c","name":"inspect","arguments":"{"}
        ]}"#;
        assert!(matches!(
            responses_response_to_anthropic(response, "m"),
            Err(AdapterError::Upstream(_))
        ));
    }
}
