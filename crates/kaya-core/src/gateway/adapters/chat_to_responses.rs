//! Chat Completions ↔ Responses 适配(2026-10-27;OpenAI ChatGPT 订阅)。
//!
//! 方向:**入站 OpenAI Chat(Completions)→ 上游 OpenAI Responses**。
//! 服务的 agent:Kimi Code / OpenCode(它们的入站协议是 Chat)。
//! 上游是 ChatGPT 订阅的 `https://chatgpt.com/backend-api/codex/responses`
//! —— 只会说 Responses,故必须换形状。
//!
//! 三个入口(与 [`super::responses_to_chat`] 同款分工):
//! - [`chat_request_to_responses`]:入站 Chat 请求体 → Responses 请求体;
//! - [`responses_response_to_chat`]:非流式 Responses 响应 → Chat 响应;
//! - [`ResponsesSseToChat`]:流式 Responses SSE → Chat SSE(按**字节**缓冲,
//!   上游把事件或多字节 UTF-8 字符切在任意 chunk 边界都安全)。
//!
//! 纪律:纯形状转换 —— 不读 keychain / vault / 网络,不落日志。
//! ChatGPT 订阅的请求额外带 `store=false` 与
//! `include: ["reasoning.encrypted_content"]`(Codex 官方契约:不落存储 +
//! 回传加密推理内容)。

use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{json, Map, Value};

use super::responses_to_chat::{
    is_tool_image_url, AdapterError, SseFramer, MAX_SSE_EVENT_BYTES, MAX_STREAM_BYTES,
};
use super::{
    completed_response_tool, response_message_parts, response_refusal, ResponsesTextParts,
};

// ─── 请求方向 ─────────────────────────────────────────────────────────

/// Chat 请求体 → Responses 请求体(调用方已完成别名重写,`model` 即上游
/// 模型 id)。
///
/// 映射:
/// - `messages` 里的 system / developer → Responses 顶层 `instructions`
///   (多段按空行拼接);其余角色 → `input` 项;
/// - user 文本 → `{role:"user", content:[{type:"input_text"}]}`;
///   user 图片(`image_url`)→ `{type:"input_image"}`;
///   assistant 文本 → `{role:"assistant", content:[{type:"output_text"}]}`;
///   assistant `tool_calls` → `{type:"function_call", call_id, name, arguments}`;
///   tool 消息 → `{type:"function_call_output", call_id, output}`;
/// - `tools`(Chat function 形态)→ Responses function 工具;
/// - `tool_choice`:字符串原样;Chat 的 `{type:"function",function:{name}}`
///   改写成 Responses 的 `{type:"function",name}`;
/// - `max_tokens` / `max_completion_tokens` → `max_output_tokens`;
/// - `reasoning_effort` → `reasoning.effort`(2026-10-28:Chat 键上游不认,
///   直传等于静默丢档位);
/// - `response_format` → `text.format`;
/// - 仅显式 ChatGPT flavor 补 `store=false` 与加密推理 include。
///
/// 无 Chat 对应的字段(`n` / `logprobs` / `presence_penalty` 等)静默丢弃。
/// `stream_options` **不进上游**(Responses 无此概念),但它的
/// `include_usage` 语义由 [`chat_request_wants_stream_usage`] 回传给回程
/// 转换器保留(见 [`ResponsesSseToChat::set_include_usage`])。
pub fn chat_request_to_responses(
    body: &[u8],
    flavor: Option<crate::catalog::UpstreamFlavor>,
) -> Result<Vec<u8>, AdapterError> {
    let parsed: Value = serde_json::from_slice(body)
        .map_err(|e| AdapterError::InvalidRequest(format!("body is not valid JSON: {e}")))?;
    let request = chat_request_value_to_responses(&parsed, flavor)?;
    serde_json::to_vec(&request)
        .map_err(|e| AdapterError::InvalidRequest(format!("cannot encode responses body: {e}")))
}

pub(in crate::gateway) fn chat_request_value_to_responses(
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
    // system / developer → instructions;其余 → input 项。
    let mut instructions: Vec<String> = Vec::new();
    let mut instruction_input: Vec<Value> = Vec::new();
    let mut input: Vec<Value> = Vec::new();
    let messages = obj
        .get("messages")
        .and_then(Value::as_array)
        .ok_or_else(|| AdapterError::InvalidRequest("messages must be an array".into()))?;
    for message in messages {
        let role = message
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("user");
        match role {
            "system" | "developer" => {
                let first = instructions.len();
                if let Some(text) = message.get("content").and_then(Value::as_str) {
                    instructions.push(text.to_string());
                } else if let Some(parts) = message.get("content").and_then(Value::as_array) {
                    for part in parts {
                        if let Some(text) = part.get("text").and_then(Value::as_str) {
                            instructions.push(text.to_string());
                        }
                    }
                }
                let content: Vec<Value> = instructions[first..]
                    .iter()
                    .map(|text| json!({"type":"input_text", "text":text}))
                    .collect();
                if !content.is_empty() {
                    instruction_input.push(json!({"role":role, "content":content}));
                }
            }
            "assistant" => {
                let text =
                    assistant_text_content(message.get("content")).filter(|text| !text.is_empty());
                if let Some(refusal) = message["refusal"].as_str().filter(|text| !text.is_empty()) {
                    // Responses 的历史拒绝属于模型输出消息，保留专用内容类型。
                    let mut content = Vec::with_capacity(2);
                    if let Some(text) = text {
                        content.push(json!({"type":"output_text", "text":text, "annotations":[]}));
                    }
                    content.push(json!({"type":"refusal", "refusal":refusal}));
                    input.push(json!({
                        "type":"message", "id":format!("msg_kaya_history_{}", input.len()),
                        "role":"assistant", "status":"completed", "content":content,
                    }));
                } else if let Some(text) = text {
                    input.push(json!({
                        "role": "assistant",
                        "content": [{"type": "output_text", "text": text}],
                    }));
                }
                if let Some(calls) = message.get("tool_calls").and_then(Value::as_array) {
                    for call in calls {
                        let function = call.get("function").unwrap_or(&Value::Null);
                        input.push(json!({
                            "type": "function_call",
                            "call_id": call.get("id").and_then(Value::as_str).unwrap_or(""),
                            "name": function.get("name").and_then(Value::as_str).unwrap_or(""),
                            "arguments": json_string(function.get("arguments")),
                        }));
                    }
                }
            }
            "tool" | "function" => {
                input.push(json!({
                    "type": "function_call_output",
                    "call_id": message.get("tool_call_id").and_then(Value::as_str).unwrap_or(""),
                    "output": convert_tool_output(message.get("content"))?,
                }));
            }
            _ => {
                input.push(json!({
                    "role": role,
                    "content": convert_user_content(message.get("content")),
                }));
            }
        }
    }
    if input.is_empty() && !instruction_input.is_empty() {
        // system/developer-only 以合法 input 消息保留原角色和文本,不捏造
        // 用户请求;此时不再重复发送 instructions。普通混合对话沿用既有映射。
        if flavor == Some(crate::catalog::UpstreamFlavor::ChatgptResponses) {
            // ChatGPT plan 仅支持 developer 指令消息;不降为 user。
            for message in &mut instruction_input {
                if message["role"] == "system" {
                    message["role"] = json!("developer");
                }
            }
        }
        input = instruction_input;
    } else if !instructions.is_empty() {
        out.insert(
            "instructions".into(),
            Value::String(instructions.join("\n\n")),
        );
    }
    out.insert("input".into(), Value::Array(input));
    // 输出上限:Chat 两种键名都收。
    for key in ["max_completion_tokens", "max_tokens"] {
        if let Some(value) = obj.get(key) {
            out.insert("max_output_tokens".into(), value.clone());
            break;
        }
    }
    for key in [
        "temperature",
        "top_p",
        "stream",
        "parallel_tool_calls",
        "prompt_cache_key",
        "prompt_cache_retention",
    ] {
        if let Some(value) = obj.get(key) {
            out.insert(key.into(), value.clone());
        }
    }
    if let Some(choice) = obj.get("tool_choice") {
        out.insert("tool_choice".into(), convert_tool_choice(choice));
    }
    // 思考档位(2026-10-28 复审):Chat 的 `reasoning_effort` →
    // Responses 的 `reasoning.effort`。值原样透传(不在这里发明词表) ——
    // 上游若不接受该档位,400 会像客户端直连时一样如实返回。
    let effort = obj
        .get("reasoning_effort")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|effort| !effort.is_empty());
    // DeepSeek 的 Chat dialect 显式 disabled 与 Responses 的 none 等价。
    // enabled 本身没有指定 effort；保留上游默认或已给定的正档位。
    let effort = match obj
        .get("thinking")
        .and_then(|v| v.get("type"))
        .and_then(Value::as_str)
    {
        Some("disabled") => Some("none"),
        Some("enabled") if effort == Some("none") => None,
        _ => effort,
    };
    if let Some(effort) = effort {
        out.insert("reasoning".into(), json!({ "effort": effort }));
    }
    if let Some(tools) = obj.get("tools") {
        out.insert("tools".into(), convert_tools(tools)?);
    }
    if let Some(format) = obj.get("response_format") {
        out.insert(
            "text".into(),
            json!({"format": convert_response_format(format)}),
        );
    }
    super::apply_responses_flavor(&mut out, flavor);
    Ok(Value::Object(out))
}

/// 入站 Chat 请求是否要求流式用量块(`stream_options.include_usage=true`)。
///
/// OpenAI Chat 契约:只有显式要求时,流尾才补一条 `choices: []` + `usage`
/// 的 chunk。适配到 Responses 后 usage 天然在 `response.completed` 里,但
/// **入站语义必须保留** —— 要求了就得给(否则客户端拿不到计费量),没要求
/// 就不许多发(空 `choices` 的用量块不是所有客户端都容忍)。
///
/// 非 JSON / 非流式 / 缺字段一律 false(Chat 的非流式响应本来就带 usage,
/// 不需要这条)。
pub fn chat_request_wants_stream_usage(body: &[u8]) -> bool {
    let Ok(value) = serde_json::from_slice::<Value>(body) else {
        return false;
    };
    value
        .get("stream")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        && value
            .get("stream_options")
            .and_then(|options| options.get("include_usage"))
            .and_then(Value::as_bool)
            .unwrap_or(false)
}

/// Chat user 消息内容 → Responses content 数组(文本 / 图片)。
fn convert_user_content(content: Option<&Value>) -> Value {
    match content {
        Some(Value::String(text)) => json!([{"type": "input_text", "text": text}]),
        Some(Value::Array(parts)) => {
            let mut out = Vec::new();
            for part in parts {
                match part.get("type").and_then(Value::as_str) {
                    Some("text") | Some("input_text") => {
                        if let Some(text) = part.get("text").and_then(Value::as_str) {
                            out.push(json!({"type": "input_text", "text": text}));
                        }
                    }
                    Some("image_url") => out.extend(convert_chat_image(part)),
                    _ => {}
                }
            }
            Value::Array(out)
        }
        _ => json!([]),
    }
}

/// Chat **assistant** 消息内容 → Responses `output_text` 文本。
///
/// 2026-10-28(复审):assistant 的 `content` 除了字符串,还可能是**数组**
/// (多段历史文本;Kimi Code / OpenCode 都会发)。此前只认字符串 —— 数组
/// 形态被整段丢弃,模型在下一轮看不到自己上一轮说过什么。
///
/// 只聚合文本块(`text` / `output_text`);**非文本块一律跳过**,绝不
/// 伪装成文本(把 refusal / 图片 base64 塞进 `output_text` 会污染对话
/// 历史)。`None` = 没有可用文本(调用方据此不发空 assistant 消息)。
fn assistant_text_content(content: Option<&Value>) -> Option<String> {
    match content {
        Some(Value::String(text)) => Some(text.clone()),
        Some(Value::Array(parts)) => {
            let mut out = String::new();
            for part in parts {
                match part.get("type").and_then(Value::as_str) {
                    Some("text") | Some("output_text") => {
                        if let Some(text) = part.get("text").and_then(Value::as_str) {
                            out.push_str(text);
                        }
                    }
                    _ => {}
                }
            }
            Some(out)
        }
        _ => None,
    }
}

fn convert_chat_image(part: &Value) -> Option<Value> {
    let image = part.get("image_url")?;
    let url = image.get("url").unwrap_or(image).as_str()?;
    let detail = image
        .get("detail")
        .and_then(Value::as_str)
        .unwrap_or("auto");
    Some(json!({"type":"input_image", "image_url":url, "detail":detail}))
}

/// 保留工具结果的图片和文本顺序；纯文本保持旧字符串形状。
fn convert_tool_output(content: Option<&Value>) -> Result<Value, AdapterError> {
    match content {
        Some(Value::String(text)) => Ok(json!(text)),
        Some(Value::Array(parts)) => {
            let mut output = Vec::with_capacity(parts.len());
            let mut text = String::new();
            let mut multimodal = false;
            for part in parts {
                match part.get("type").and_then(Value::as_str) {
                    Some("text" | "input_text") | None => {
                        if let Some(value) = part.get("text").and_then(Value::as_str) {
                            text.push_str(value);
                            output.push(json!({"type":"input_text", "text":value}));
                        }
                    }
                    Some("image_url") => {
                        if !part["image_url"].is_object() {
                            return Err(AdapterError::InvalidRequest(
                                "tool message image_url must be an object".into(),
                            ));
                        }
                        let image = convert_chat_image(part)
                            .filter(|image| {
                                image["image_url"].as_str().is_some_and(is_tool_image_url)
                            })
                            .ok_or_else(|| {
                                AdapterError::Unsupported(
                                    "messages[].tool.content.image_url".into(),
                                )
                            })?;
                        multimodal = true;
                        output.push(image);
                    }
                    _ => return Err(AdapterError::Unsupported("messages[].tool.content".into())),
                }
            }
            Ok(if multimodal {
                Value::Array(output)
            } else {
                json!(text)
            })
        }
        Some(other) if !other.is_null() => Ok(json!(other.to_string())),
        _ => Ok(json!("")),
    }
}

/// Chat tools → Responses tools。
fn convert_tools(tools: &Value) -> Result<Value, AdapterError> {
    let list = tools
        .as_array()
        .ok_or_else(|| AdapterError::InvalidRequest("tools must be an array".into()))?;
    let mut out = Vec::new();
    for tool in list {
        if tool.get("type").and_then(Value::as_str) != Some("function") {
            // 非 function 工具(检索 / web_search 等)Responses 侧有对应物,
            // 但本适配不猜 —— 静默丢弃,避免把上游不认识的字段发出去。
            continue;
        }
        let function = tool.get("function").unwrap_or(&Value::Null);
        let mut entry = Map::new();
        entry.insert("type".into(), Value::String("function".into()));
        if let Some(name) = function.get("name").and_then(Value::as_str) {
            entry.insert("name".into(), Value::String(name.to_string()));
        }
        if let Some(description) = function.get("description").and_then(Value::as_str) {
            entry.insert("description".into(), Value::String(description.to_string()));
        }
        if let Some(parameters) = function.get("parameters") {
            entry.insert("parameters".into(), parameters.clone());
        }
        // Chat 缺省为非严格模式，Responses 缺省会尝试规范化工具 schema，
        // 可能把可选参数变为必填。显式保留入站模式。
        entry.insert(
            "strict".into(),
            Value::Bool(
                function
                    .get("strict")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            ),
        );
        out.push(Value::Object(entry));
    }
    Ok(Value::Array(out))
}

/// Chat `tool_choice` → Responses `tool_choice`。
fn convert_tool_choice(choice: &Value) -> Value {
    match choice {
        Value::Object(obj) => {
            let kind = obj.get("type").and_then(Value::as_str).unwrap_or("");
            if kind == "function" {
                let name = obj
                    .get("function")
                    .and_then(|f| f.get("name"))
                    .or_else(|| obj.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                json!({"type": "function", "name": name})
            } else {
                choice.clone()
            }
        }
        other => other.clone(),
    }
}

/// Chat `response_format` → Responses `text.format`。
fn convert_response_format(format: &Value) -> Value {
    let kind = format.get("type").and_then(Value::as_str).unwrap_or("text");
    match kind {
        "json_object" => json!({"type": "json_object"}),
        "json_schema" => {
            let spec = format.get("json_schema");
            let schema = spec
                .and_then(|s| s.get("schema"))
                .cloned()
                .unwrap_or(Value::Null);
            let name = spec
                .and_then(|s| s.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("response");
            let mut out = json!({"type": "json_schema", "name": name, "schema": schema});
            // 2026-10-28(第五轮 review M3):`strict` / `description` 按
            // Responses `text.format` 契约**原样透传** —— 此前丢掉 strict 会
            // 让「严格结构化输出」静默降级成宽松模式,丢掉 description 会让
            // 上游看不到格式说明。**有才写**(显式 false 也写);缺省形状
            // (type / name / schema)逐字不变,**不默认发明** strict。
            if let Some(strict) = spec.and_then(|s| s.get("strict")).and_then(Value::as_bool) {
                out["strict"] = Value::Bool(strict);
            }
            if let Some(description) = spec
                .and_then(|s| s.get("description"))
                .and_then(Value::as_str)
            {
                out["description"] = Value::String(description.to_string());
            }
            out
        }
        _ => json!({"type": "text"}),
    }
}

/// 个别兼容端点把 `arguments` 直接给成对象;Responses 侧要求字符串。
fn json_string(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => text.clone(),
        Some(other) if !other.is_null() => other.to_string(),
        _ => String::new(),
    }
}

// ─── 非流式回程方向 ───────────────────────────────────────────────────

/// Responses 响应体 → Chat 响应体。`model` = 入站别名(回写,让客户端看到
/// 自己请求的名字)。
///
/// **失败体不该走到这里**(2026-10-28 收尾):`status: "failed" | "cancelled"`
/// 由转发层先用 [`super::responses_body_failed`] 拦下并交按入站协议成型的
/// 失败语义(502 + `upstream_error` 结局);下面的 `failed → stop` 只是本函数
/// 被直接调用(测试 / 未来调用方)时的兜底,不构成转发语义。
pub fn responses_response_to_chat(body: &[u8], model: &str) -> Result<Vec<u8>, AdapterError> {
    let responses: Value = serde_json::from_slice(body)
        .map_err(|e| AdapterError::Upstream(format!("upstream body is not valid JSON: {e}")))?;
    let chat = responses_value_to_chat(&responses, model)?;
    serde_json::to_vec(&chat)
        .map_err(|e| AdapterError::Upstream(format!("cannot encode chat body: {e}")))
}

pub(in crate::gateway) fn responses_value_to_chat(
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
    let mut text = String::new();
    let mut refusal = String::new();
    let mut tool_calls: Vec<Value> = Vec::new();
    let mut call_ids = std::collections::HashSet::new();
    for item in output {
        match item.get("type").and_then(Value::as_str) {
            Some("message") => {
                for part in response_message_parts(item) {
                    if let Some(chunk) = response_refusal(part) {
                        refusal.push_str(chunk);
                    } else if part.get("type").and_then(Value::as_str) == Some("output_text") {
                        if let Some(chunk) = part.get("text").and_then(Value::as_str) {
                            text.push_str(chunk);
                        }
                    }
                }
            }
            Some("function_call") if status != "incomplete" && !refused => {
                let (call_id, name, arguments) = completed_response_tool(item, &mut call_ids)?;
                serde_json::from_str::<Map<String, Value>>(arguments)
                    .map_err(|_| super::invalid_tool_arguments())?;
                tool_calls.push(json!({
                    "id": call_id,
                    "type": "function",
                    "function": {"name": name, "arguments": arguments},
                }));
            }
            _ => {}
        }
    }
    let mut message = Map::new();
    message.insert("role".into(), Value::String("assistant".into()));
    if text.is_empty() {
        message.insert("content".into(), Value::Null);
    } else {
        message.insert("content".into(), Value::String(text));
    }
    if refused {
        message.insert("refusal".into(), Value::String(refusal));
    }
    if !tool_calls.is_empty() {
        message.insert("tool_calls".into(), Value::Array(tool_calls));
    }
    // 收尾原因:截断(incomplete)→ `length`;有工具调用 → `tool_calls`;
    // 否则 `stop`(与流式路径同口径)。
    let has_tool_calls = message
        .get("tool_calls")
        .and_then(Value::as_array)
        .is_some_and(|calls| !calls.is_empty());
    let finish_reason = match status {
        "incomplete" => chat_incomplete_reason(responses),
        "failed" | "cancelled" => "stop",
        _ if !has_tool_calls => "stop",
        _ => "tool_calls",
    };
    // 用量(2026-10-28 复审):上游**没给** usage(缺键 / null / 非对象)时
    // Chat 体里干脆不带 `usage` —— 造一份全 0 假用量比缺字段更糟(agent
    // 会把它当真实读数:上下文百分比 / 计费)。有部分字段时按既有规则补齐。
    let mut chat = json!({
        "id": responses.get("id").and_then(Value::as_str).unwrap_or("chatcmpl_kaya"),
        "object": "chat.completion",
        "created": responses.get("created_at").and_then(Value::as_i64).unwrap_or(0),
        "model": model,
        "choices": [{
            "index": 0,
            "message": Value::Object(message),
            "finish_reason": finish_reason,
        }],
    });
    if let Some(usage) = responses.get("usage").filter(|usage| usage.is_object()) {
        chat["usage"] = usage_to_chat(usage);
    }
    Ok(chat)
}

fn chat_incomplete_reason(response: &Value) -> &'static str {
    match response
        .pointer("/incomplete_details/reason")
        .and_then(Value::as_str)
    {
        Some("content_filter") => "content_filter",
        _ => "length",
    }
}

/// Responses `usage` → Chat `usage`(缺字段按 0;细节字段有才给)。
fn usage_to_chat(usage: &Value) -> Value {
    let input = usage
        .get("input_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let output = usage
        .get("output_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let total = usage
        .get("total_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(input + output);
    let mut out = json!({
        "prompt_tokens": input,
        "completion_tokens": output,
        "total_tokens": total,
    });
    if let Some(cached) = usage
        .get("input_tokens_details")
        .and_then(|details| details.get("cached_tokens"))
        .and_then(Value::as_i64)
    {
        out["prompt_tokens_details"] = json!({"cached_tokens": cached});
    }
    if let Some(reasoning) = usage
        .get("output_tokens_details")
        .and_then(|details| details.get("reasoning_tokens"))
        .and_then(Value::as_i64)
    {
        out["completion_tokens_details"] = json!({"reasoning_tokens": reasoning});
    }
    out
}

// ─── 流式回程方向 ─────────────────────────────────────────────────────

/// Chat 入站流失败的固定类别(2026-11-22 Task 1;诊断 reason 的单一来源,
/// 防分支漂移)。转换器内部记录(第一次失败原因获胜),转发层据此在下发
/// 错误终帧之前完成恢复计数 / usage / 诊断 / 结局结算。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChatStreamFailure {
    /// 上游显式 `event: error`(data-only 形态同属此类;症状是错误后上游可
    /// 悬挂不 EOF)。
    UpstreamErrorEvent,
    /// 上游 `response.failed` 终局事件。
    UpstreamResponseFailed,
    /// 干净事件边界 EOF、始终未见终局事件(截断)。
    MissingTerminal,
    /// SSE 事件非 UTF-8。
    InvalidEventUtf8,
    /// SSE 事件 `data` 非 JSON。
    InvalidEventJson,
    /// 工具参数增量与调用标识或完整参数矛盾。
    InvalidToolCall,
    /// 文本增量与终局快照矛盾或超出文本块数量预算。
    InvalidTextSnapshot,
    /// 单个 SSE 事件超过 1 MiB。
    EventLimit,
    /// 流累计超过 64 MiB。
    StreamLimit,
}

impl ChatStreamFailure {
    /// 固定 reason 词汇(诊断事件与测试断言共用)。
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::UpstreamErrorEvent => "upstream_error_event",
            Self::UpstreamResponseFailed => "upstream_response_failed",
            Self::MissingTerminal => "missing_terminal",
            Self::InvalidEventUtf8 => "invalid_event_utf8",
            Self::InvalidEventJson => "invalid_event_json",
            Self::InvalidToolCall => "invalid_tool_call",
            Self::InvalidTextSnapshot => "invalid_text_snapshot",
            Self::EventLimit => "event_limit",
            Self::StreamLimit => "stream_limit",
        }
    }
}

/// 只读上游 `response.error.code` / `error.code` / 规范顶层 `code` 三处
/// (2026-11-22 Task 1)。已知码经 `match` 映射为**静态字符串**;未知码一律
/// 省略(None)—— 绝不让任意 code 字符串进诊断 / 日志,`message` / `param`
/// 更不读。
fn known_upstream_code(payload: &Value) -> Option<&'static str> {
    let raw = payload
        .get("response")
        .and_then(|r| r.get("error"))
        .and_then(|e| e.get("code"))
        .and_then(Value::as_str)
        .or_else(|| {
            payload
                .get("error")
                .and_then(|e| e.get("code"))
                .and_then(Value::as_str)
        })
        .or_else(|| payload.get("code").and_then(Value::as_str));
    raw.and_then(|code| {
        Some(match code {
            "server_error" => "server_error",
            "invalid_request_error" => "invalid_request_error",
            "rate_limit_exceeded" => "rate_limit_exceeded",
            "context_length_exceeded" => "context_length_exceeded",
            "invalid_prompt" => "invalid_prompt",
            _ => return None,
        })
    })
}

/// 进程内 chat chunk id 序号(chunk id 只需唯一)。
static CHAT_SEQ: AtomicU64 = AtomicU64::new(1);

/// Responses SSE → Chat SSE 流式转换器。
///
/// 上游按 TCP 分块投喂,可以任意切开 SSE 事件与多字节 UTF-8 字符,所以
/// `push` 只做字节级累积，凑齐空行才转换一个事件；`finish` 在未见终局时
/// 丢弃残片并发送错误 chunk + `[DONE]`。
///
/// 事件映射:
/// - `response.output_text.delta` → `choices[0].delta.content`;
/// - `response.output_item.added`(function_call)→ `delta.tool_calls[]`
///   的首个片段(带 id / name);
/// - `response.function_call_arguments.delta` → `delta.tool_calls[].function.arguments`;
/// - `response.completed` → 收尾 chunk(`finish_reason`)+ `[DONE]`。
///
/// 失败纪律:撞上不可解析的上游载荷时 `push` 返回 `Err`,转换器
/// 进入不可信态 —— 此后**只**补一帧错误收尾,**永不**产出正常收尾。
pub struct ResponsesSseToChat {
    model: String,
    chat_id: String,
    created_at: u64,
    pending: Vec<u8>,
    framer: SseFramer,
    received_bytes: usize,
    progress: bool,
    tool_calls: super::ResponsesToolCalls,
    text_parts: ResponsesTextParts,
    usage: Option<Value>,
    terminal: bool,
    role_sent: bool,
    poisoned: bool,
    /// 上游报告输出截断时，保留 Chat 可表达的截断原因。
    incomplete_reason: Option<&'static str>,
    /// 入站要求流式用量块(`stream_options.include_usage=true`,2026-10-28):
    /// 收尾在 `finish_reason` chunk 之后、`[DONE]` 之前补一条 `choices: []`
    /// + `usage` 的 chunk(OpenAI Chat 契约)。默认 false —— 没要求就不发。
    include_usage: bool,
    /// 上游以 `response.failed` 收尾(2026-10-28):流已按入站协议发了
    /// 错误终帧,转发层据此把请求事件结局记成 `upstream_error`(不是
    /// `completed` —— 失败请求不得算成功)。
    upstream_failed: bool,
    /// 流失败类别(2026-11-22 Task 1;第一次失败原因获胜,`finish()` 的
    /// missing_terminal 不得覆盖先到的具体原因)。无失败 = None。
    failure: Option<ChatStreamFailure>,
    /// 失败事件的白名单上游 code(静态串;未知码 / 无 code = None)。
    upstream_code: Option<&'static str>,
}

impl ResponsesSseToChat {
    pub fn new(model: String) -> Self {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        Self {
            model,
            chat_id: format!(
                "chatcmpl_kaya_{}_{}",
                now.as_secs(),
                CHAT_SEQ.fetch_add(1, Ordering::Relaxed)
            ),
            created_at: now.as_secs(),
            pending: Vec::new(),
            framer: SseFramer::default(),
            received_bytes: 0,
            progress: false,
            tool_calls: super::ResponsesToolCalls::default(),
            text_parts: ResponsesTextParts::default(),
            usage: None,
            terminal: false,
            role_sent: false,
            poisoned: false,
            incomplete_reason: None,
            include_usage: false,
            upstream_failed: false,
            failure: None,
            upstream_code: None,
        }
    }

    /// 流失败类别 + 白名单上游 code(2026-11-22 Task 1;转发层诊断 / 早结算
    /// 观察接口)。无失败 → None。`upstream_code` 只有上游显式错误事件 /
    /// `response.failed` 且 code 命中白名单时才有值。
    pub(crate) fn stream_failure(&self) -> Option<(ChatStreamFailure, Option<&'static str>)> {
        self.failure.map(|failure| (failure, self.upstream_code))
    }

    /// 记录流失败类别(第一次失败原因获胜);`code` 只随首次失败落账。
    fn record_failure(&mut self, failure: ChatStreamFailure, code: Option<&'static str>) {
        if self.failure.is_none() {
            self.failure = Some(failure);
            self.upstream_code = code;
        }
    }

    /// 是否按入站要求补流式用量块(见 [`chat_request_wants_stream_usage`])。
    /// 转发层在构造转换器后立即调用(请求期决定,流式期间不变)。
    pub fn set_include_usage(&mut self, on: bool) {
        self.include_usage = on;
    }

    /// 上游是否以 `response.failed` 收尾(错误终帧已按入站协议发出)。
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

    /// 投喂一段上游字节,返回可转发的 Chat SSE 字节。
    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<u8>, AdapterError> {
        let mut out = Vec::new();
        if self.terminal || self.poisoned {
            return Ok(out);
        }
        if chunk.len() > MAX_STREAM_BYTES.saturating_sub(self.received_bytes) {
            self.record_failure(ChatStreamFailure::StreamLimit, None);
            self.poisoned = true;
            self.pending.clear();
            self.tool_calls = super::ResponsesToolCalls::default();
            return Err(AdapterError::Upstream("stream size limit exceeded".into()));
        }
        self.received_bytes += chunk.len();
        let mut remaining = chunk;
        while !remaining.is_empty() && !self.terminal {
            let room = MAX_SSE_EVENT_BYTES - self.pending.len();
            if room == 0 {
                self.record_failure(ChatStreamFailure::EventLimit, None);
                self.poisoned = true;
                self.pending.clear();
                self.tool_calls = super::ResponsesToolCalls::default();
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
                    self.record_failure(ChatStreamFailure::EventLimit, None);
                    self.poisoned = true;
                    self.pending.clear();
                    self.tool_calls = super::ResponsesToolCalls::default();
                    return Err(AdapterError::Upstream("stream size limit exceeded".into()));
                }
                if let Err(err) = self.handle_event(&event, &mut out) {
                    self.record_failure(ChatStreamFailure::InvalidToolCall, None);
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
        if !self.poisoned {
            self.record_failure(ChatStreamFailure::MissingTerminal, None);
        }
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

    /// 处理一个 Responses SSE 事件(原始字节,含 `event:` / `data:` 行)。
    fn handle_event(&mut self, event: &[u8], out: &mut Vec<u8>) -> Result<(), AdapterError> {
        let text = match std::str::from_utf8(event) {
            Ok(text) => text,
            Err(_) => {
                self.record_failure(ChatStreamFailure::InvalidEventUtf8, None);
                return Err(AdapterError::Upstream(
                    "upstream SSE event is not UTF-8".into(),
                ));
            }
        };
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
            self.record_failure(ChatStreamFailure::UpstreamErrorEvent, None);
            self.emit_error(out);
            return Ok(());
        }
        if data.is_empty() || data == "[DONE]" {
            return Ok(());
        }
        let payload: Value = match serde_json::from_str(&data) {
            Ok(payload) => payload,
            Err(_) => {
                self.record_failure(ChatStreamFailure::InvalidEventJson, None);
                return Err(AdapterError::Upstream(
                    "upstream SSE data is not JSON".into(),
                ));
            }
        };
        // 事件名缺省时从 payload 的 `type` 取(两种上游都会给)。
        use crate::gateway::usage_parse::{advances_stream, sse_keepalive};
        self.progress |= !sse_keepalive(&name) && advances_stream(&payload);
        let kind = super::responses_stream_event(&name, &payload);
        let text_deltas = self.text_parts.observe(kind, &payload).map_err(|err| {
            self.record_failure(ChatStreamFailure::InvalidTextSnapshot, None);
            err
        })?;
        for delta in text_deltas {
            let field = if delta.refusal { "refusal" } else { "content" };
            let chunk = self.chunk(json!({field: delta.text}), Value::Null);
            chat_data(&chunk, out);
        }
        let refused = self.text_parts.refused;
        if refused && !self.tool_calls.is_empty() {
            // 已发送的工具片段无法撤回；以协议错误收尾，避免确认任何工具调用。
            self.record_failure(ChatStreamFailure::InvalidToolCall, None);
            self.emit_error(out);
            return Ok(());
        }
        match kind {
            "response.output_item.added" | "response.output_item.done" if !refused => {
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
                if kind == "response.completed" && !refused {
                    let deltas = self.tool_calls.terminal(
                        payload.pointer("/response/output"),
                        self.tool_calls.calls.len(),
                    )?;
                    for delta in deltas {
                        self.push_tool_delta(delta, out);
                    }
                }
                if kind == "response.incomplete" {
                    self.incomplete_reason = Some(chat_incomplete_reason(
                        payload.get("response").unwrap_or(&Value::Null),
                    ));
                }
                // Responses 上游以 `response.completed` 收尾(没有 `[DONE]`)
                // —— 收尾帧在这里就补,不等 `finish()`。
                self.flush_terminal(out);
            }
            "response.failed" | "response.cancelled" => {
                if let Some(usage) = payload.get("response").and_then(|r| r.get("usage")) {
                    self.usage = Some(usage.clone());
                }
                // 2026-10-28(复审 Important #4):失败是**上游**失败 —— 转发层
                // 据此把请求事件结局记成 upstream_error(错误终帧随本轮发出)。
                self.record_failure(
                    ChatStreamFailure::UpstreamResponseFailed,
                    known_upstream_code(&payload),
                );
                self.emit_error(out);
            }
            // 2026-11-22(Task 1):上游显式 `event: error`(及 data-only
            // `type:"error"` 变体;症状是错误后上游可悬挂)—— 绝不得静默
            // 忽略(否则失败被当成「还在生成」,客户端空等直到 idle,失败还
            // 被误记 completed / client_aborted)。立即按入站协议收口:一帧
            // 错误终帧 + `[DONE]`,只读白名单 code,`message` / `param` 原文
            // 绝不外露。
            "error" => {
                self.record_failure(
                    ChatStreamFailure::UpstreamErrorEvent,
                    known_upstream_code(&payload),
                );
                self.emit_error(out);
            }
            _ => {}
        }
        Ok(())
    }

    fn push_tool_item(
        &mut self,
        output_index: Option<u64>,
        item: &Value,
        completed: bool,
        out: &mut Vec<u8>,
    ) -> Result<(), AdapterError> {
        let index = self.tool_calls.calls.len();
        if let Some(delta) = self.tool_calls.item(output_index, item, index, completed)? {
            self.push_tool_delta(delta, out);
        }
        Ok(())
    }

    fn push_tool_delta(&mut self, delta: super::ToolCallDelta<'_>, out: &mut Vec<u8>) {
        let mut call = json!({"index": delta.index, "function": {"arguments": delta.arguments}});
        if let Some((id, name)) = delta.declaration {
            call["id"] = json!(id);
            call["type"] = json!("function");
            call["function"]["name"] = json!(name);
        } else if delta.arguments.is_empty() {
            return;
        }
        let chunk = self.chunk(json!({"tool_calls": [call]}), Value::Null);
        chat_data(&chunk, out);
    }

    fn chunk(&mut self, mut delta: Value, finish_reason: Value) -> Value {
        if !self.role_sent {
            delta["role"] = json!("assistant");
            self.role_sent = true;
        }
        json!({
            "id": self.chat_id,
            "object": "chat.completion.chunk",
            "created": self.created_at,
            "model": self.model,
            "choices": [{
                "index": 0,
                "delta": delta,
                "finish_reason": finish_reason,
            }],
        })
    }

    /// 收尾:补一条带 `finish_reason` 的 chunk(+ 入站要求时补用量块)+
    /// `[DONE]`。
    ///
    /// `finish_reason`:截断沿用相应原因；有工具调用 → `tool_calls`
    /// (恒 `stop` 会让 agent 以为模型答完了,直接忽略工具调用);否则 `stop`。
    fn flush_terminal(&mut self, out: &mut Vec<u8>) {
        if self.terminal {
            return;
        }
        self.terminal = true;
        let finish_reason = if let Some(reason) = self.incomplete_reason {
            reason
        } else if !self.tool_calls.is_empty() {
            "tool_calls"
        } else {
            "stop"
        };
        let chunk = self.chunk(json!({}), Value::String(finish_reason.into()));
        chat_data(&chunk, out);
        // 入站显式要求 `stream_options.include_usage` 时,按 OpenAI Chat 契约
        // 在收尾 chunk 之后补一条 `choices: []` + `usage` 的 chunk(顺序:
        // finish_reason chunk → usage chunk → `[DONE]`)。上游没给 usage 就
        // 不造数(不发空用量块)。
        if self.include_usage {
            if let Some(usage) = self.usage.as_ref() {
                let chunk = self.chunk_with_usage(usage);
                chat_data(&chunk, out);
            }
        }
        out.extend_from_slice(b"data: [DONE]\n\n");
    }

    /// 流式用量块(OpenAI Chat 契约:`choices` 为空数组,`usage` 在顶层)。
    fn chunk_with_usage(&self, usage: &Value) -> Value {
        json!({
            "id": self.chat_id,
            "object": "chat.completion.chunk",
            "created": self.created_at,
            "model": self.model,
            "choices": [],
            "usage": usage_to_chat(usage),
        })
    }

    /// 失败收尾(2026-10-28 复审):按 OpenAI Chat 的**标准错误终帧**收口
    /// —— 顶层 `error` 对象 + `[DONE]`。
    ///
    /// 此前发的是 `choices[0].finish_reason:"error"` 且没有 `[DONE]`:
    /// `"error"` 不是 Chat 协议里的 finish_reason 取值(客户端按未知值处理,
    /// 有的当成「正常收尾」继续下一轮),缺 `[DONE]` 也让部分 SSE 读取器
    /// 一直等流结束。**绝不**补正常收尾的 `finish_reason`(那等于谎报成功)。
    fn emit_error(&mut self, out: &mut Vec<u8>) {
        if self.terminal {
            return;
        }
        self.terminal = true;
        // 失败结局一律如实上报:超限 / 解析失败(poison)收口都经这里 ——
        // 转发层据此把请求事件结局记成 `upstream_error`(失败请求不得算
        // 成功)。
        self.upstream_failed = true;
        chat_data(
            &json!({
                "error": {"message": "upstream stream failed", "type": "upstream_error"},
            }),
            out,
        );
        out.extend_from_slice(b"data: [DONE]\n\n");
    }
}

/// 追加一条 Chat SSE `data:` 帧。
fn chat_data(payload: &Value, out: &mut Vec<u8>) {
    out.extend_from_slice(format!("data: {payload}\n\n").as_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn responses_refusal_is_explicit_in_chat_json() {
        let body = json!({"status":"completed","output":[
            {"type":"message","content":[{"type":"output_text","text":"Note. "},
                {"type":"refusal","refusal":"Unable to help."}]},
            {"type":"function_call","call_id":"fixture","name":"fixture","arguments":"{}"}
        ]});
        let response =
            responses_response_to_chat(&serde_json::to_vec(&body).unwrap(), "m").unwrap();
        let response = json_of(&response);
        assert_eq!(response["choices"][0]["message"]["content"], "Note. ");
        assert_eq!(
            response["choices"][0]["message"]["refusal"],
            "Unable to help."
        );
        assert!(response["choices"][0]["message"]
            .get("tool_calls")
            .is_none());
        assert_eq!(response["choices"][0]["finish_reason"], "stop");
    }

    #[test]
    fn responses_refusal_deduplicates_chat_stream_snapshots() {
        let mut converter = ResponsesSseToChat::new("m".into());
        let mut output = Vec::new();
        for event in [
            json!({"type":"response.output_text.delta","delta":"Note. "}),
            json!({"type":"response.refusal.delta","output_index":0,"content_index":1,"delta":"Unable"}),
            json!({"type":"response.refusal.done","output_index":0,"content_index":1,"refusal":"Unable to help."}),
            json!({"type":"response.completed","response":{"output":[
                {"type":"message","content":[{"type":"output_text","text":"Note. "},
                    {"type":"refusal","refusal":"Unable to help."}]},
                {"type":"function_call","call_id":"fixture","name":"fixture","arguments":"{}"}
            ]}}),
        ] {
            output.extend(
                converter
                    .push(format!("data: {event}\n\n").as_bytes())
                    .unwrap(),
            );
        }
        let chunks = chat_sse_events(&output);
        let refusal: String = chunks
            .iter()
            .filter_map(|chunk| {
                chunk
                    .pointer("/choices/0/delta/refusal")
                    .and_then(Value::as_str)
            })
            .collect();
        assert_eq!(refusal, "Unable to help.");
        assert_eq!(chunks[0]["choices"][0]["delta"]["content"], "Note. ");
        assert!(chunks
            .iter()
            .all(|chunk| chunk.pointer("/choices/0/delta/tool_calls").is_none()));
        assert_eq!(
            chunks.last().unwrap()["choices"][0]["finish_reason"],
            "stop"
        );
        assert!(!converter.upstream_failed());
    }

    #[test]
    fn incomplete_content_filter_is_preserved_in_both_chat_wires() {
        let response = json!({
            "status": "incomplete",
            "incomplete_details": {"reason": "content_filter"},
            "output": [],
        });
        let body =
            responses_response_to_chat(&serde_json::to_vec(&response).unwrap(), "kaya/m").unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["choices"][0]["finish_reason"], "content_filter");

        let mut converter = ResponsesSseToChat::new("kaya/m".into());
        let terminal = json!({"type":"response.incomplete","response":response});
        let body = converter
            .push(format!("data: {terminal}\n\n").as_bytes())
            .unwrap();
        let body = chat_sse_events(&body);
        assert_eq!(body[0]["choices"][0]["finish_reason"], "content_filter");
    }

    /// 把一段上游 Responses SSE 按给定字节切片投喂,返回归一化后的 Chat
    /// SSE(去掉每个实例独立生成的 id / created)。
    fn run_chat_sse(chunks: Vec<&[u8]>, expect_text: &str) -> String {
        let mut converter = ResponsesSseToChat::new("m".into());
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

    /// 每个字节边界切开都必须得到同一份 Chat SSE(SSE 事件 + 多字节 UTF-8
    /// 字符都会被上游切在任意 chunk 边界)。
    fn assert_all_byte_boundaries(wire: &[u8], expect_text: &str) {
        let expected = run_chat_sse(vec![wire], expect_text);
        assert_eq!(
            run_chat_sse(wire.chunks(1).collect(), expect_text),
            expected
        );
        for split in 0..=wire.len() {
            assert_eq!(
                run_chat_sse(vec![&wire[..split], &wire[split..]], expect_text),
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
    /// #144 后续复审:此前跨 chunk 用例只覆盖正文 delta,`function_call_
    /// arguments.delta` 的字节切分没有回归)。
    ///
    /// 参数按 **byte** 切分不能丢字符、不能改下标/顺序:工具 delta 的
    /// `index` / `id` / `name` 首帧语义与 `function.arguments` 拼接结果必须
    /// 与整串投喂逐字一致。
    #[test]
    fn tool_argument_multibyte_survives_every_byte_boundary() {
        let wire = concat!(
            "event: response.output_item.added\ndata: {\"type\":\"response.output_item.added\",\"output_index\":2,\"item\":{\"type\":\"function_call\",\"call_id\":\"call_你好\",\"name\":\"run_shell\"}}\n\n",
            "event: response.function_call_arguments.delta\ndata: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":2,\"delta\":\"{\\\"命令\\\":\\\"echo 你好🌍\"}\n\n",
            "event: response.function_call_arguments.delta\ndata: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":2,\"delta\":\" && ls\\\"}\"}\n\n",
            "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":7,\"output_tokens\":5}}}\n\n"
        ).as_bytes();
        assert_all_byte_boundaries(wire, "🌍");

        // 拼出来的工具参数必须是完整 JSON(逐字回放,不丢前缀)。
        let mut converter = ResponsesSseToChat::new("m".into());
        let out = converter.push(wire).unwrap();
        let text = String::from_utf8(out).unwrap();
        let events: Vec<Value> = text
            .lines()
            .filter_map(|l| l.strip_prefix("data: "))
            .filter(|l| *l != "[DONE]")
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let arguments: String = events
            .iter()
            .filter_map(|e| {
                e["choices"][0]["delta"]["tool_calls"][0]["function"]["arguments"].as_str()
            })
            .collect();
        let parsed: Value =
            serde_json::from_str(&arguments).expect("arguments must stay valid JSON");
        assert_eq!(parsed["命令"], "echo 你好🌍 && ls");
        assert_eq!(
            events[0]["choices"][0]["delta"]["tool_calls"][0]["function"]["name"],
            "run_shell"
        );
        assert_eq!(
            events[0]["choices"][0]["delta"]["tool_calls"][0]["id"],
            "call_你好"
        );
        assert_eq!(
            events[0]["choices"][0]["delta"]["role"], "assistant",
            "首帧带 role(工具 delta 也不例外)"
        );
    }

    #[test]
    fn minor_task6_generic_request_has_no_chatgpt_fields() {
        let body = serde_json::to_vec(&json!({"model": "m", "messages": [{"role": "user", "content": "hi"}], "stream": false})).unwrap();
        let out = json_of(&chat_request_to_responses(&body, None).unwrap());
        assert!(out.get("store").is_none(), "{out}");
        assert!(out.get("include").is_none(), "{out}");
        assert_eq!(out["stream"], false);
        let chatgpt = json_of(
            &chat_request_to_responses(
                &body,
                Some(crate::catalog::UpstreamFlavor::ChatgptResponses),
            )
            .unwrap(),
        );
        assert_eq!(chatgpt["store"], false);
        assert_eq!(chatgpt["include"], json!(["reasoning.encrypted_content"]));
        assert_eq!(chatgpt["stream"], false);
    }

    #[test]
    fn minor_task6_system_only_retains_instruction_roles() {
        let body = br#"{"messages":[{"role":"system","content":"answer briefly"},{"role":"developer","content":[{"type":"text","text":"keep roles"}]}]}"#;
        let out = json_of(&chat_request_to_responses(body, None).unwrap());
        assert!(out.get("instructions").is_none());
        assert_eq!(
            out["input"],
            json!([
                {"role":"system", "content":[{"type":"input_text","text":"answer briefly"}]},
                {"role":"developer", "content":[{"type":"input_text","text":"keep roles"}]}
            ])
        );
    }

    #[test]
    fn minor_task6_chatgpt_system_only_uses_developer_input() {
        let body = br#"{"messages":[{"role":"system","content":"answer briefly"}]}"#;
        let out = json_of(
            &chat_request_to_responses(
                body,
                Some(crate::catalog::UpstreamFlavor::ChatgptResponses),
            )
            .unwrap(),
        );
        assert!(out.get("instructions").is_none());
        assert_eq!(
            out["input"],
            json!([{"role":"developer", "content":[{"type":"input_text","text":"answer briefly"}]}])
        );
    }

    /// system/developer-only 的**整份请求体**夹具(2026-11-15,台账 #144
    /// 后续复审):不得出现 `input: []`、不得把 system 正文伪造成用户正文、
    /// 混合对话回到 `instructions` 且不重复正文。
    ///
    /// 形态依据同仓既有工作样例:反方向 `responses_request_to_chat` 把
    /// `instructions` 映射成**首条 system**(绝不降成 user),
    /// `anthropic_to_responses` 把 `system` 放顶层 `instructions`。Responses
    /// 的 `input` 是必填项,所以「只有 system」时唯一不丢内容、不捏造用户
    /// 请求的最小形态 = 把原角色消息放进 `input`(ChatGPT flavor 只认
    /// developer),而不是发空数组。
    #[test]
    fn system_only_request_never_emits_empty_input() {
        // ① system 字符串 + developer 文本块(混合形状)。
        let body = br#"{"model":"m","messages":[{"role":"system","content":"answer briefly"},{"role":"developer","content":[{"type":"text","text":"keep roles"}]}],"stream":false}"#;
        assert_eq!(
            json_of(&chat_request_to_responses(body, None).unwrap()),
            json!({
                "model": "m",
                "input": [
                    {"role":"system", "content":[{"type":"input_text","text":"answer briefly"}]},
                    {"role":"developer", "content":[{"type":"input_text","text":"keep roles"}]}
                ],
                "stream": false,
            }),
            "只有 system/developer 时:正文进 input、原角色保留、不发 instructions"
        );

        // ② ChatGPT flavor:system 只改成 developer,正文一字不丢。
        assert_eq!(
            json_of(
                &chat_request_to_responses(
                    body,
                    Some(crate::catalog::UpstreamFlavor::ChatgptResponses),
                )
                .unwrap(),
            )["input"],
            json!([
                {"role":"developer", "content":[{"type":"input_text","text":"answer briefly"}]},
                {"role":"developer", "content":[{"type":"input_text","text":"keep roles"}]}
            ]),
            "ChatGPT plan 不接受 system 消息:降为 developer,绝不降为 user"
        );

        // ③ 各种 system-only 形状都不产出空 input。
        for messages in [
            r#"[{"role":"system","content":"only system"}]"#,
            r#"[{"role":"system","content":[{"type":"text","text":"only parts"}]}]"#,
            r#"[{"role":"developer","content":"dev only"},{"role":"system","content":"sys only"}]"#,
        ] {
            let body = format!(r#"{{"messages":{messages}}}"#);
            let out = json_of(&chat_request_to_responses(body.as_bytes(), None).unwrap());
            assert!(
                out["input"]
                    .as_array()
                    .is_some_and(|items| !items.is_empty()),
                "system-only 不得产出空 input: {out}"
            );
            assert!(
                out.get("instructions").is_none(),
                "正文已进 input,不得重复发送 instructions: {out}"
            );
            assert!(
                out["input"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|item| item["role"] != "user"),
                "不得把 system 正文伪造成用户正文: {out}"
            );
        }

        // ④ 混合对话(system + user):仍走 instructions + input,正文不重复。
        let mixed = br#"{"messages":[{"role":"system","content":"be brief"},{"role":"user","content":"hi"}]}"#;
        let out = json_of(&chat_request_to_responses(mixed, None).unwrap());
        assert_eq!(out["instructions"], "be brief");
        assert_eq!(
            out["input"],
            json!([{"role":"user", "content":[{"type":"input_text","text":"hi"}]}])
        );
    }

    /// 流式**首帧**严格夹具(2026-11-15,台账 #144 后续复审):OpenAI Chat
    /// 流协议要求首个 chunk 的 `delta` 带 `role: "assistant"`;整帧形状
    /// (id/object/created/model/choices/finish_reason)一并锁住,后续帧不得
    /// 重复 role、终局帧仍按 finish_reason → `[DONE]` 收口。
    #[test]
    fn first_stream_chunk_is_a_full_chat_role_frame() {
        let mut converter = ResponsesSseToChat::new("kaya/m".into());
        let out = converter
            .push(b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n\n")
            .unwrap();
        let text = String::from_utf8(out).unwrap();
        let frame: Value = serde_json::from_str(
            text.lines()
                .find_map(|l| l.strip_prefix("data: "))
                .expect("首帧必须可解析"),
        )
        .unwrap();
        assert_eq!(frame["object"], "chat.completion.chunk");
        assert_eq!(frame["model"], "kaya/m");
        assert!(frame["id"].as_str().is_some_and(|id| !id.is_empty()));
        assert!(frame["created"].as_u64().is_some());
        assert_eq!(
            frame["choices"],
            json!([{
                "index": 0,
                "delta": {"role": "assistant", "content": "hi"},
                "finish_reason": Value::Null,
            }]),
            "首帧 delta 必须同时带 role 与正文"
        );

        // 终局:finish_reason chunk 不重复 role,然后 [DONE]。
        let out = converter
            .push(b"data: {\"type\":\"response.completed\",\"response\":{}}\n\n")
            .unwrap();
        let text = String::from_utf8(out).unwrap();
        let events: Vec<&str> = text
            .lines()
            .filter_map(|l| l.strip_prefix("data: "))
            .collect();
        assert_eq!(events.len(), 2, "终局一帧 + [DONE]: {text}");
        let terminal: Value = serde_json::from_str(events[0]).unwrap();
        assert_eq!(terminal["choices"][0]["finish_reason"], "stop");
        assert!(
            terminal["choices"][0]["delta"].get("role").is_none(),
            "role 只在首帧出现: {terminal}"
        );
        assert_eq!(events[1], "[DONE]");
    }

    #[test]
    fn minor_task6_first_chat_chunk_has_assistant_role() {
        for frame in [
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"你好🌍\"}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{}}\n\n",
            "data: {\"type\":\"response.output_item.added\",\"item\":{\"type\":\"function_call\",\"call_id\":\"c\",\"name\":\"工具\"}}\n\n",
        ] {
            let mut converter = ResponsesSseToChat::new("m".into());
            let out = converter.push(frame.as_bytes()).unwrap();
            let text = std::str::from_utf8(&out).unwrap();
            let first = text.lines().find_map(|l| l.strip_prefix("data: ")).unwrap();
            let chunk: Value = serde_json::from_str(first).unwrap();
            assert_eq!(chunk["choices"][0]["delta"]["role"], "assistant");
        }
    }

    fn json_of(bytes: &[u8]) -> Value {
        serde_json::from_slice(bytes).expect("adapter output must be valid JSON")
    }

    fn chat_sse_events(bytes: &[u8]) -> Vec<Value> {
        std::str::from_utf8(bytes)
            .expect("adapter SSE output must be UTF-8")
            .split("\n\n")
            .filter(|block| !block.trim().is_empty())
            .filter_map(|block| {
                block
                    .lines()
                    .find_map(|line| line.strip_prefix("data:"))
                    .map(|data| data.trim().to_string())
                    .filter(|data| data != "[DONE]")
                    .map(|data| serde_json::from_str(&data).expect("SSE data must be JSON"))
            })
            .collect()
    }

    fn responses_sse(name: &str, payload: Value) -> Vec<u8> {
        format!("event: {name}\ndata: {payload}\n\n").into_bytes()
    }

    /// 2026-10-28(第五轮 review M3):`response_format.json_schema` 的
    /// `strict` 与 `description` 必须按 Responses `text.format` 契约**透传**
    /// (有才写;**不默认发明** `strict`)。缺省形状(只有 name / schema)逐字
    /// 不变 —— 加字段是纯增补,老客户端照旧解析。
    #[test]
    fn request_passes_through_json_schema_strict_and_description() {
        let body = serde_json::to_vec(&json!({
            "model": "m",
            "messages": [{"role": "user", "content": "hi"}],
            "response_format": {
                "type": "json_schema",
                "json_schema": {
                    "name": "answer",
                    "description": "structured answer",
                    "strict": true,
                    "schema": {"type": "object", "properties": {"a": {"type": "string"}}}
                }
            }
        }))
        .unwrap();
        let out = json_of(&chat_request_to_responses(&body, None).unwrap());
        let format = &out["text"]["format"];
        assert_eq!(format["type"], "json_schema");
        assert_eq!(format["name"], "answer");
        assert_eq!(format["strict"], true, "strict 必须透传: {format}");
        assert_eq!(
            format["description"], "structured answer",
            "description 必须透传: {format}"
        );
        assert_eq!(format["schema"]["type"], "object");

        // strict:false 同样透传(显式「不严格」不是缺省)。
        let body = serde_json::to_vec(&json!({
            "model": "m",
            "messages": [{"role": "user", "content": "hi"}],
            "response_format": {
                "type": "json_schema",
                "json_schema": {"name": "answer", "strict": false, "schema": {"type": "object"}}
            }
        }))
        .unwrap();
        let out = json_of(&chat_request_to_responses(&body, None).unwrap());
        assert_eq!(out["text"]["format"]["strict"], false);

        // 缺省(既无 strict 也无 description)→ 不发明字段,形状不变。
        let body = serde_json::to_vec(&json!({
            "model": "m",
            "messages": [{"role": "user", "content": "hi"}],
            "response_format": {
                "type": "json_schema",
                "json_schema": {"name": "answer", "schema": {"type": "object"}}
            }
        }))
        .unwrap();
        let out = json_of(&chat_request_to_responses(&body, None).unwrap());
        let format = out["text"]["format"].as_object().unwrap();
        assert!(
            format.get("strict").is_none(),
            "不得默认发明 strict: {format:?}"
        );
        assert!(format.get("description").is_none());
        assert_eq!(
            format.len(),
            3,
            "缺省形状 = type / name / schema: {format:?}"
        );
    }

    /// 2026-10-28(复审 Important #3):Chat 的 `reasoning_effort` 必须映射成
    /// Responses 的 `reasoning.effort` —— Chat 键上游不认,静默丢弃等于把
    /// 用户的思考档位降级(mock 覆盖:这是 Kimi Code / OpenCode 传档位的
    /// 唯一入口)。
    #[test]
    fn request_maps_reasoning_effort_to_reasoning_object() {
        let body = serde_json::to_vec(&json!({
            "model": "m",
            "messages": [{"role": "user", "content": "hi"}],
            "reasoning_effort": "high",
        }))
        .unwrap();
        let out = json_of(&chat_request_to_responses(&body, None).unwrap());
        assert_eq!(out["reasoning"]["effort"], "high");
        assert!(
            out.get("reasoning_effort").is_none(),
            "Chat 键不得上行(上游不认): {out}"
        );
        // 缺省 / 空白 / 非字符串 → 不造 `reasoning` 对象。
        for raw in [
            json!({"model": "m", "messages": []}),
            json!({"model": "m", "messages": [], "reasoning_effort": "   "}),
            json!({"model": "m", "messages": [], "reasoning_effort": 3}),
        ] {
            let body = serde_json::to_vec(&raw).unwrap();
            let out = json_of(&chat_request_to_responses(&body, None).unwrap());
            assert!(out.get("reasoning").is_none(), "{raw} → {out}");
        }
    }

    /// 2026-10-28:`stream_options` 不进上游(Responses 无此概念),但它的
    /// `include_usage` 语义必须被识别出来交给回程转换器。
    #[test]
    fn stream_options_are_dropped_upstream_but_usage_intent_is_parsed() {
        let body = br#"{"model":"m","messages":[{"role":"user","content":"hi"}],"stream":true,"stream_options":{"include_usage":true}}"#;
        let out = json_of(&chat_request_to_responses(body, None).unwrap());
        assert!(
            out.get("stream_options").is_none(),
            "上游不认 Chat 键: {out}"
        );
        assert!(chat_request_wants_stream_usage(body), "入站要求用量块");

        // 非流式 / 未要求 / 非 JSON → 不要求。
        assert!(!chat_request_wants_stream_usage(
            br#"{"stream":false,"stream_options":{"include_usage":true}}"#
        ));
        assert!(!chat_request_wants_stream_usage(br#"{"stream":true}"#));
        assert!(!chat_request_wants_stream_usage(
            br#"{"stream":true,"stream_options":{}}"#
        ));
        assert!(!chat_request_wants_stream_usage(b"not json"));
    }

    /// 2026-10-28(复审 Important #3):`stream_options.include_usage` 的语义
    /// 在回程保留 —— 要求了才补一条 `choices: []` + `usage` 的 chunk(位置:
    /// `finish_reason` chunk 之后、`[DONE]` 之前);没要求就不多发。
    #[test]
    fn stream_usage_chunk_only_when_inbound_requested_it() {
        let completed = responses_sse(
            "response.completed",
            json!({"type": "response.completed",
                   "response": {"usage": {"input_tokens": 7, "output_tokens": 3, "total_tokens": 10}}}),
        );
        // ① 未要求 → 零 usage 块。
        let mut plain = ResponsesSseToChat::new("kaya/x".into());
        let mut out = plain.push(&completed).unwrap();
        out.extend(plain.finish().unwrap());
        let events = chat_sse_events(&out);
        assert!(
            events.iter().all(|e| e.get("usage").is_none()),
            "没要求就不许发用量块: {events:?}"
        );
        assert_eq!(
            events.last().unwrap()["choices"][0]["finish_reason"],
            "stop"
        );

        // ② 要求了 → 收尾 chunk 之后补 usage 块,再 [DONE]。
        let mut with_usage = ResponsesSseToChat::new("kaya/x".into());
        with_usage.set_include_usage(true);
        let mut out = with_usage.push(&completed).unwrap();
        out.extend(with_usage.finish().unwrap());
        let events = chat_sse_events(&out);
        let usage_chunk = events
            .iter()
            .find(|e| e.get("usage").is_some())
            .expect("要求了就必须给用量块");
        assert_eq!(usage_chunk["choices"], json!([]), "用量块的 choices 为空");
        assert_eq!(usage_chunk["usage"]["prompt_tokens"], 7);
        assert_eq!(usage_chunk["usage"]["completion_tokens"], 3);
        assert_eq!(usage_chunk["usage"]["total_tokens"], 10);
        assert_eq!(
            usage_chunk["object"], "chat.completion.chunk",
            "用量块仍是 chunk 形状"
        );
        // 顺序:finish_reason chunk → usage chunk(它是最后一个 data 事件)。
        assert_eq!(
            events.last().unwrap()["choices"],
            json!([]),
            "usage 块必须是最后一个 data 事件: {events:?}"
        );
        assert!(std::str::from_utf8(&out).unwrap().contains("[DONE]"));

        // ③ 上游没给 usage → 不造数(不发空用量块)。
        let mut no_usage = ResponsesSseToChat::new("kaya/x".into());
        no_usage.set_include_usage(true);
        let mut out = no_usage
            .push(&responses_sse(
                "response.completed",
                json!({"type": "response.completed", "response": {}}),
            ))
            .unwrap();
        out.extend(no_usage.finish().unwrap());
        let events = chat_sse_events(&out);
        assert!(
            events.iter().all(|e| e.get("usage").is_none()),
            "上游没给 usage 就不造数: {events:?}"
        );
    }

    /// 2026-10-28(复审 Important #4):上游 `response.failed` 必须被如实上报
    /// (转发层据此把请求事件结局记成 upstream_error —— 回给客户端的是
    /// 200 上的错误终帧,只看状态会把失败算成功)。
    #[test]
    fn upstream_failed_is_reported_to_the_forwarder() {
        let mut adapter = ResponsesSseToChat::new("kaya/x".into());
        assert!(!adapter.upstream_failed(), "尚未失败");
        let out = adapter
            .push(&responses_sse(
                "response.failed",
                json!({"type": "response.failed", "response": {"error": {"code": "server_error"}}}),
            ))
            .unwrap();
        assert!(adapter.upstream_failed(), "必须是 upstream_error 结局");
        // 错误终帧按 Chat 的标准错误契约发(顶层 error + `[DONE]`),
        // 绝不补正常收尾的 `finish_reason`。
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("\"error\""));
        assert!(text.ends_with("data: [DONE]\n\n"));
        assert!(!text.contains("finish_reason"));
    }

    /// system → instructions;user 文本 → input_text;assistant → output_text。
    #[test]
    fn request_maps_system_and_text_messages() {
        let body = serde_json::to_vec(&json!({
            "model": "gpt-6-astra",
            "messages": [
                {"role": "system", "content": "you are helpful"},
                {"role": "user", "content": "hello"}
            ],
            "max_tokens": 128,
        }))
        .unwrap();
        let out = json_of(
            &chat_request_to_responses(
                &body,
                Some(crate::catalog::UpstreamFlavor::ChatgptResponses),
            )
            .unwrap(),
        );
        assert_eq!(out["model"], "gpt-6-astra");
        assert_eq!(out["instructions"], "you are helpful");
        assert_eq!(out["input"][0]["role"], "user");
        assert_eq!(out["input"][0]["content"][0]["type"], "input_text");
        assert_eq!(out["input"][0]["content"][0]["text"], "hello");
        assert_eq!(out["max_output_tokens"], 128);
        // ChatGPT 契约:store=false + 加密推理内容。
        assert_eq!(out["store"], json!(false));
        assert_eq!(out["include"], json!(["reasoning.encrypted_content"]));
    }

    /// 图片 → input_image;assistant 文本 → output_text。
    #[test]
    fn request_maps_image_and_assistant_text() {
        let body = serde_json::to_vec(&json!({
            "model": "m",
            "messages": [
                {"role": "user", "content": [
                    {"type": "text", "text": "what is this"},
                    {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAA"}},
                ]},
                {"role": "assistant", "content": "sure"},
            ],
        }))
        .unwrap();
        let out = json_of(&chat_request_to_responses(&body, None).unwrap());
        assert_eq!(out["input"][0]["content"][0]["type"], "input_text");
        assert_eq!(out["input"][0]["content"][1]["type"], "input_image");
        assert_eq!(
            out["input"][0]["content"][1]["image_url"],
            "data:image/png;base64,AAA"
        );
        assert_eq!(out["input"][1]["role"], "assistant");
        assert_eq!(out["input"][1]["content"][0]["type"], "output_text");
    }

    /// 2026-10-28(复审):assistant 的 `content` **数组**形态(多段历史文本,
    /// Kimi Code / OpenCode 都会发)不得被整段丢弃 —— 文本块聚合成**一条**
    /// assistant `output_text`,并保持与 tool_calls 的相对语义(文本在前、
    /// function_call 随后)。非文本块(**不**伪装成文本):既不能变成
    /// output_text,也不能在 input 里留下痕。
    #[test]
    fn request_maps_assistant_content_parts() {
        let body = serde_json::to_vec(&json!({
            "model": "m",
            "messages": [
                {"role": "user", "content": "run"},
                {
                    "role": "assistant",
                    "content": [
                        {"type": "text", "text": "我先看一"},
                        {"type": "text", "text": "下目录"},
                        {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAA"}},
                        {"type": "refusal", "refusal": "nope"}
                    ],
                    "tool_calls": [
                        {"id": "call_a", "type": "function", "function": {"name": "f1", "arguments": "{}"}}
                    ]
                },
                {"role": "tool", "tool_call_id": "call_a", "content": "ok"}
            ],
        }))
        .unwrap();
        let out = json_of(&chat_request_to_responses(&body, None).unwrap());
        let input = out["input"].as_array().unwrap();
        let assistant: Vec<&Value> = input
            .iter()
            .filter(|item| item["role"] == "assistant")
            .collect();
        assert_eq!(assistant.len(), 1, "文本块聚合成**一条** assistant 消息");
        let content = assistant[0]["content"].as_array().unwrap();
        assert_eq!(content.len(), 1, "只有文本块落地: {content:?}");
        assert_eq!(content[0]["type"], "output_text");
        assert_eq!(content[0]["text"], "我先看一下目录");
        // 非文本块不伪装成文本:既不进 output_text,也不作为 input 项留下痕。
        let dumped = serde_json::to_string(&input).unwrap();
        assert!(!dumped.contains("nope"), "refusal 不得变文本: {dumped}");
        assert!(
            !dumped.contains("base64,AAA"),
            "图片块不得进对话历史文本: {dumped}"
        );
        // 相对语义:assistant 文本在它自己的 function_call **之前**,
        // 工具结果在调用之后(顺序即 Responses input 的时序事实)。
        let text_at = input
            .iter()
            .position(|item| item["role"] == "assistant")
            .unwrap();
        let call_at = input
            .iter()
            .position(|item| item["type"] == "function_call")
            .unwrap();
        let output_at = input
            .iter()
            .position(|item| item["type"] == "function_call_output")
            .unwrap();
        assert!(text_at < call_at, "文本必须在 function_call 之前");
        assert!(call_at < output_at, "工具结果必须在调用之后");
    }

    #[test]
    fn request_preserves_explicit_assistant_refusal_in_history() {
        let body = serde_json::to_vec(&json!({"model":"m", "messages":[
            {"role":"user", "content":"First request"},
            {"role":"assistant", "content":null, "refusal":"I cannot do that."},
            {"role":"user", "content":"Second request"},
            {"role":"assistant", "content":"I can help with part of it. ", "refusal":"I cannot do the rest."},
            {"role":"user", "content":"Follow up"},
        ]})).unwrap();
        for flavor in [None, Some(crate::catalog::UpstreamFlavor::ChatgptResponses)] {
            let out = json_of(&chat_request_to_responses(&body, flavor).unwrap());
            let history = out["input"].as_array().unwrap();
            assert_eq!(history.len(), 5);
            assert_eq!(history[1]["type"], "message");
            assert_eq!(history[1]["role"], "assistant");
            assert_eq!(history[1]["status"], "completed");
            assert_eq!(
                history[1]["content"],
                json!([
                    {"type":"refusal", "refusal":"I cannot do that."}
                ])
            );
            assert_eq!(
                history[3]["content"],
                json!([
                    {"type":"output_text", "text":"I can help with part of it. ", "annotations":[]},
                    {"type":"refusal", "refusal":"I cannot do the rest."}
                ])
            );
            assert!(history[1]["id"].as_str().is_some_and(|id| !id.is_empty()));
            assert_ne!(history[1]["id"], history[3]["id"]);
        }
    }

    /// 多个 tool call → 多个 function_call 项;tool 结果 → function_call_output。
    #[test]
    fn request_maps_tool_calls_and_results() {
        let body = serde_json::to_vec(&json!({
            "model": "m",
            "messages": [
                {"role": "user", "content": "run"},
                {"role": "assistant", "content": null, "tool_calls": [
                    {"id": "call_a", "type": "function", "function": {"name": "f1", "arguments": "{\"x\":1}"}},
                    {"id": "call_b", "type": "function", "function": {"name": "f2", "arguments": "{}"}},
                ]},
                {"role": "tool", "tool_call_id": "call_a", "content": "42"},
            ],
            "tools": [{
                "type": "function",
                "function": {"name": "f1", "description": "d", "parameters": {"type": "object"}},
            }],
            "tool_choice": {"type": "function", "function": {"name": "f1"}},
        }))
        .unwrap();
        let out = json_of(&chat_request_to_responses(&body, None).unwrap());
        let input = out["input"].as_array().unwrap();
        let calls: Vec<_> = input
            .iter()
            .filter(|i| i["type"] == "function_call")
            .collect();
        assert_eq!(calls.len(), 2, "两个 tool call 都要保留");
        assert_eq!(calls[0]["call_id"], "call_a");
        assert_eq!(calls[0]["name"], "f1");
        assert_eq!(calls[0]["arguments"], "{\"x\":1}");
        let output = input
            .iter()
            .find(|i| i["type"] == "function_call_output")
            .expect("tool 结果必须映射");
        assert_eq!(output["call_id"], "call_a");
        assert_eq!(output["output"], "42");
        // tools / tool_choice 改写。
        assert_eq!(out["tools"][0]["type"], "function");
        assert_eq!(out["tools"][0]["name"], "f1");
        assert_eq!(out["tools"][0]["parameters"]["type"], "object");
        assert_eq!(
            out["tool_choice"],
            json!({"type": "function", "name": "f1"})
        );
    }

    #[test]
    fn chat_tool_adaptation_preserves_non_strict_default_and_explicit_strictness() {
        let parameters = json!({
            "type":"object",
            "properties":{"path":{"type":"string"},"encoding":{"type":"string"}},
            "required":["path"]
        });
        let request = json!({
            "messages":[{"role":"user","content":"Inspect the file"}],
            "tools":[
                {"type":"function","function":{"name":"inspect","parameters":parameters}},
                {"type":"function","function":{"name":"list","strict":false}},
                {"type":"function","function":{"name":"summary","strict":true}}
            ]
        });
        let output = json_of(
            &chat_request_to_responses(
                &serde_json::to_vec(&request).unwrap(),
                Some(crate::catalog::UpstreamFlavor::ChatgptResponses),
            )
            .unwrap(),
        );
        assert_eq!(output["tools"][0]["strict"], false);
        assert_eq!(output["tools"][0]["parameters"], parameters);
        assert_eq!(output["tools"][1]["strict"], false);
        assert_eq!(output["tools"][2]["strict"], true);
    }

    /// 非流式回程:文本 + 工具调用 + usage + finish_reason。
    #[test]
    fn response_maps_text_tool_calls_and_usage() {
        let upstream = serde_json::to_vec(&json!({
            "id": "resp_1",
            "created_at": 123,
            "status": "completed",
            "output": [
                {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "hi"}]},
                {"type": "function_call", "call_id": "call_a", "name": "f1", "arguments": "{\"x\":1}"},
            ],
            "usage": {"input_tokens": 10, "output_tokens": 5, "total_tokens": 15},
        }))
        .unwrap();
        let out = json_of(&responses_response_to_chat(&upstream, "kaya/x").unwrap());
        assert_eq!(out["object"], "chat.completion");
        assert_eq!(out["model"], "kaya/x");
        assert_eq!(out["choices"][0]["message"]["content"], "hi");
        assert_eq!(
            out["choices"][0]["message"]["tool_calls"][0]["id"],
            "call_a"
        );
        assert_eq!(
            out["choices"][0]["message"]["tool_calls"][0]["function"]["name"],
            "f1"
        );
        assert_eq!(out["choices"][0]["finish_reason"], "tool_calls");
        assert_eq!(out["usage"]["prompt_tokens"], 10);
        assert_eq!(out["usage"]["completion_tokens"], 5);
        assert_eq!(out["usage"]["total_tokens"], 15);
    }

    /// 2026-10-28(复审):非流式回程**上游没有 usage** 时不得造全 0 ——
    /// 假用量会被 agent 当成真读数(上下文百分比 / 计费),比缺字段更糟。
    /// 有部分字段时按既有规则补齐(缺失按 0,total 由 input+output 求和)。
    #[test]
    fn response_usage_only_when_upstream_reports_it() {
        let base = json!({
            "id": "resp_1",
            "status": "completed",
            "output": [
                {"type": "message", "role": "assistant",
                 "content": [{"type": "output_text", "text": "hi"}]},
            ],
        });
        // ① 完全没有 usage 键 → Chat 体里也没有 usage 字段。
        let out = json_of(
            &responses_response_to_chat(&serde_json::to_vec(&base).unwrap(), "kaya/x").unwrap(),
        );
        assert!(
            out.get("usage").is_none(),
            "上游没有 usage 时不得造全 0: {out}"
        );
        // ② usage 是 null → 等同于缺省(不输出)。
        let mut null_usage = base.clone();
        null_usage["usage"] = Value::Null;
        let out = json_of(
            &responses_response_to_chat(&serde_json::to_vec(&null_usage).unwrap(), "kaya/x")
                .unwrap(),
        );
        assert!(out.get("usage").is_none(), "usage=null 不输出: {out}");
        // ③ 部分字段 → 既有规则补齐(缺的按 0,total 求和)。
        let mut partial = base;
        partial["usage"] = json!({"output_tokens": 7});
        let out = json_of(
            &responses_response_to_chat(&serde_json::to_vec(&partial).unwrap(), "kaya/x").unwrap(),
        );
        assert_eq!(out["usage"]["prompt_tokens"], 0);
        assert_eq!(out["usage"]["completion_tokens"], 7);
        assert_eq!(out["usage"]["total_tokens"], 7);
    }

    /// 流式:文本增量 → content delta;参数增量 → tool_calls 增量;收尾 →
    /// finish_reason + `[DONE]`。
    #[test]
    fn stream_maps_text_and_tool_argument_deltas() {
        let mut adapter = ResponsesSseToChat::new("kaya/x".into());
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
                    json!({"type": "response.output_item.added", "output_index": 0,
                           "item": {"type": "function_call", "call_id": "call_a", "name": "f1"}}),
                ))
                .unwrap(),
        );
        out.extend(
            adapter
                .push(&responses_sse(
                    "response.function_call_arguments.delta",
                    json!({"type": "response.function_call_arguments.delta", "output_index": 0,
                           "delta": "{\"x\":"}),
                ))
                .unwrap(),
        );
        // 2026-10-28(第十轮 review M2):没有终局事件的 EOF 现在按**截断**处理
        // (错误终帧)。本用例锁的是增量映射与正常收尾原因,故补上游的
        // `response.completed`。
        out.extend(
            adapter
                .push(&responses_sse(
                    "response.completed",
                    json!({"type": "response.completed", "response": {"output": [{
                        "type": "function_call", "call_id": "call_a", "name": "f1",
                        "arguments": "{\"x\":1}", "status": "completed",
                    }]}}),
                ))
                .unwrap(),
        );
        out.extend(adapter.finish().unwrap());
        let events = chat_sse_events(&out);
        assert_eq!(events[0]["choices"][0]["delta"]["content"], "he");
        assert_eq!(
            events[1]["choices"][0]["delta"]["tool_calls"][0]["id"],
            "call_a"
        );
        assert_eq!(
            events[2]["choices"][0]["delta"]["tool_calls"][0]["function"]["arguments"],
            "{\"x\":"
        );
        assert_eq!(
            events[3]["choices"][0]["delta"]["tool_calls"][0]["function"]["arguments"],
            "1}"
        );
        let last = events.last().unwrap();
        // 本流里宣告了一个工具调用 → 收尾必须是 `tool_calls`(恒 `stop` 会
        // 让 agent 以为模型答完了,直接丢掉工具调用)。
        assert_eq!(last["choices"][0]["finish_reason"], "tool_calls");
        assert!(std::str::from_utf8(&out).unwrap().contains("[DONE]"));
    }

    /// 流式收尾原因:有工具调用 → `tool_calls`;无工具 → `stop`;
    /// `response.incomplete`(输出被截断)→ `length`。
    #[test]
    fn stream_finish_reason_matches_outcome() {
        // ① 有工具调用 → tool_calls。
        let mut with_tool = ResponsesSseToChat::new("kaya/x".into());
        let mut out = Vec::new();
        out.extend(
            with_tool
                .push(&responses_sse(
                    "response.output_item.added",
                    json!({"type": "response.output_item.added", "output_index": 0,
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
        let events = chat_sse_events(&out);
        assert_eq!(
            events.last().unwrap()["choices"][0]["finish_reason"],
            "tool_calls"
        );

        // ② 无工具调用 → stop。
        let mut plain = ResponsesSseToChat::new("kaya/x".into());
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
        let events = chat_sse_events(&out);
        assert_eq!(
            events.last().unwrap()["choices"][0]["finish_reason"],
            "stop"
        );

        // ③ response.incomplete → length(输出被截断)。
        let mut truncated = ResponsesSseToChat::new("kaya/x".into());
        let mut out = Vec::new();
        out.extend(
            truncated
                .push(&responses_sse(
                    "response.output_item.added",
                    json!({"type": "response.output_item.added", "output_index": 0,
                           "item": {"type": "function_call", "call_id": "call_a", "name": "f1"}}),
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
        let events = chat_sse_events(&out);
        assert_eq!(
            events.last().unwrap()["choices"][0]["finish_reason"],
            "length",
            "输出被截断(incomplete)必须是 length"
        );
    }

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
        assert!(completed.len() < 1024 * 1024);

        let mut adapter = ResponsesSseToChat::new("kaya/x".into());
        // 入站 Chat 客户端显式要求流式用量块(转发层据入站 body 置位)——
        // 大完成事件里的用量必须**对客户端可见**。
        adapter.set_include_usage(true);
        let mut out = Vec::new();
        for chunk in completed.chunks(16 * 1024) {
            out.extend(adapter.push(chunk).unwrap());
        }
        out.extend(adapter.finish().unwrap());

        assert!(!adapter.upstream_failed());
        assert_eq!(adapter.parsed_usage().unwrap().total_tokens, Some(10));
        let text = String::from_utf8(out).unwrap();
        assert!(text.ends_with("data: [DONE]\n\n"));
        assert!(
            !text.contains("\"error\""),
            "成功流不得夹带错误终帧: {text}"
        );
        let events = chat_sse_events(text.as_bytes());
        assert_eq!(events.len(), 2, "不得补错误终帧: {events:?}");
        assert_eq!(events[0]["choices"][0]["finish_reason"], "stop");
        // 客户端可见的用量块(choices 为空数组 + 顶层 usage)。
        assert_eq!(events[1]["choices"], json!([]));
        assert_eq!(events[1]["usage"]["prompt_tokens"], 7);
        assert_eq!(events[1]["usage"]["completion_tokens"], 3);
        assert_eq!(events[1]["usage"]["total_tokens"], 10);
    }

    /// 单个 SSE 事件超过 1 MiB 上限:只补**一帧错误终帧**(顶层 `error` +
    /// `[DONE]`),**绝不**补正常收尾(`finish_reason` chunk);`finish` 幂等;
    /// 结局必须如实上报 `upstream_failed`(转发层据此记 `upstream_error`,
    /// 失败请求不得算成功)。
    #[test]
    fn stream_over_1mib_event_only_emits_error_terminal_frame() {
        let mut adapter = ResponsesSseToChat::new("kaya/x".into());
        // 一个超过 1 MiB 的**未结束**事件(没有结尾空行):超限发生在事件
        // 凑齐之前,不得产出任何半成品。
        let mut oversized = Vec::with_capacity(MAX_SSE_EVENT_BYTES + 4096);
        oversized.extend_from_slice(
            b"event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"",
        );
        oversized.extend(std::iter::repeat_n(b'x', MAX_SSE_EVENT_BYTES));
        assert!(oversized.len() > MAX_SSE_EVENT_BYTES);

        assert!(adapter.push(&oversized).is_err(), "超限必须报错");

        let tail = adapter.finish().unwrap();
        let text = String::from_utf8(tail).unwrap();
        assert!(text.contains("\"error\""), "必须补错误终帧: {text}");
        assert!(
            !text.contains("finish_reason"),
            "不得补正常收尾的 finish_reason: {text}"
        );
        assert!(text.ends_with("data: [DONE]\n\n"), "{text}");
        assert!(
            adapter.upstream_failed(),
            "超限失败必须上报 upstream_error 结局"
        );
        assert!(adapter.finish().unwrap().is_empty(), "错误终帧只发一次");
    }

    /// 2026-10-28(第十轮 review M2):上游在**干净的事件边界** EOF、却从未给
    /// 终局事件(`response.completed` / `incomplete` / `failed`)= 截断 ——
    /// 不得合成成功终帧(否则客户端看到「答完了」,请求事件还记 completed)。
    #[test]
    fn stream_eof_without_terminal_event_is_a_failure() {
        let mut adapter = ResponsesSseToChat::new("kaya/x".into());
        let mut out = adapter
            .push(&responses_sse(
                "response.output_text.delta",
                json!({"type": "response.output_text.delta", "delta": "he"}),
            ))
            .unwrap();
        // 事件边界干净(`\n\n` 结尾),随后 EOF —— 没有终局事件。
        out.extend(adapter.finish().unwrap());
        let text = String::from_utf8(out).unwrap();
        assert!(
            adapter.upstream_failed(),
            "未见终局事件必须上报 upstream_error 结局"
        );
        assert!(text.contains("\"error\""), "必须补错误终帧: {text}");
        assert!(
            text.ends_with("data: [DONE]\n\n"),
            "错误终帧后仍以 [DONE] 收口: {text}"
        );
        assert!(
            !text.contains("\"finish_reason\":\""),
            "不得补正常 finish_reason: {text}"
        );
        assert!(adapter.finish().unwrap().is_empty(), "错误终帧只发一次");
    }

    #[test]
    fn stream_eof_discards_undelimited_tool_snapshot() {
        let mut adapter = ResponsesSseToChat::new("kaya/x".into());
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
        let frames = chat_sse_events(&tail);
        assert!(adapter.upstream_failed(), "未派发的上游事件: {frames:?}");
        assert!(frames[0]["error"].is_object(), "{frames:?}");
        assert_eq!(frames.len(), 1, "不得发工具调用或正向完成: {frames:?}");
        assert!(tail.ends_with(b"data: [DONE]\n\n"));
        assert!(adapter.finish().unwrap().is_empty());
    }

    /// 流中途失败(2026-10-28 复审):按 OpenAI Chat 的**标准错误终帧**收口
    /// —— 顶层 `error` 帧 + `[DONE]`,**不补**正常收尾的 `finish_reason`。
    /// `finish_reason:"error"` 不是 Chat 协议里的值(Kimi Code / OpenCode
    /// 按未知值处理,可能当成「正常收尾但原因不明」继续往下跑);顶层
    /// `error` 对象才是 Chat 的错误契约。
    #[test]
    fn stream_error_emits_top_level_error_frame_then_done() {
        let mut adapter = ResponsesSseToChat::new("kaya/x".into());
        assert!(adapter.push(b"event: x\ndata: not-json\n\n").is_err());
        let tail = adapter.finish().unwrap();
        let text = String::from_utf8(tail).unwrap();
        // 顶层 error 帧(不带 choices / finish_reason),随后 [DONE]。
        let mut blocks: Vec<&str> = text
            .split("\n\n")
            .filter(|block| !block.trim().is_empty())
            .collect();
        let done = blocks.pop().expect("必须有终帧");
        assert_eq!(done.trim(), "data: [DONE]", "错误流也必须以 [DONE] 收口");
        assert_eq!(blocks.len(), 1, "失败只发一帧错误: {text}");
        let payload: Value =
            serde_json::from_str(blocks[0].trim_start_matches("data: ").trim()).unwrap();
        assert_eq!(payload["error"]["type"], "upstream_error");
        assert_eq!(payload["error"]["message"], "upstream stream failed");
        assert!(
            payload.get("choices").is_none(),
            "错误帧不得携带 choices / finish_reason: {payload}"
        );
        assert!(adapter.finish().unwrap().is_empty());
    }

    /// 2026-11-22(Task 1):上游(ChatGPT Responses)在流内显式发 `event: error`
    /// —— 转换器必须**立即**按 Chat 标准错误契约收口:
    /// 恰好一帧顶层 `error` + 唯一 `[DONE]`,无 `finish_reason`,固定信封
    /// 绝不带上游 `message` / `param` 原文;`upstream_failed()` 如实置位,
    /// 其后的伪 `response.completed`(独立投喂与同一 chunk 两变体)不得
    /// 复活流、不得补第二帧终局 / 第二个 `[DONE]`。
    #[test]
    fn responses_error_event_emits_single_error_terminal_immediately() {
        let error_wire = concat!(
            "event: error\n",
            "data: {\"type\":\"error\",\"code\":\"invalid_prompt\",",
            "\"message\":\"fixture_message_not_for_logs\",\"param\":\"fixture_param_not_for_logs\"}\n\n",
        );

        // ① 显式 error 事件:push 当轮即出完整错误尾。
        let mut converter = ResponsesSseToChat::new("kaya/x".into());
        assert!(!converter.upstream_failed(), "尚未失败");
        let out = converter.push(error_wire.as_bytes()).unwrap();
        let text = String::from_utf8(out).unwrap();
        let blocks: Vec<&str> = text
            .split("\n\n")
            .filter(|block| !block.trim().is_empty())
            .collect();
        assert_eq!(blocks.len(), 2, "恰好一帧错误 + 一个 [DONE]: {text}");
        let payload: Value =
            serde_json::from_str(blocks[0].trim_start_matches("data: ").trim()).unwrap();
        assert_eq!(payload["error"]["type"], "upstream_error");
        assert_eq!(payload["error"]["message"], "upstream stream failed");
        assert!(
            payload.get("choices").is_none(),
            "错误帧不得携带 choices / finish_reason: {payload}"
        );
        assert_eq!(blocks[1].trim(), "data: [DONE]");
        assert!(!text.contains("finish_reason"), "{text}");
        assert!(
            !text.contains("fixture_message_not_for_logs"),
            "上游 message 原文绝不外露: {text}"
        );
        assert!(
            !text.contains("fixture_param_not_for_logs"),
            "上游 param 原文绝不外露: {text}"
        );
        assert!(converter.upstream_failed(), "必须是 upstream_error 结局");

        // ② 错误之后再送伪 completed(带 usage)——零输出。
        let mut tail = converter
            .push(&responses_sse(
                "response.completed",
                json!({"type": "response.completed",
                       "response": {"usage": {"input_tokens": 1, "output_tokens": 1}}}),
            ))
            .unwrap();
        tail.extend(converter.finish().unwrap());
        assert!(
            tail.is_empty(),
            "失败已定局,伪 completed 不得复活流: {tail:?}"
        );

        // ③ 同一 chunk 内 error + 伪 completed:仍只有一份错误尾。
        let mut same_chunk = ResponsesSseToChat::new("kaya/x".into());
        let mut wire = error_wire.as_bytes().to_vec();
        wire.extend_from_slice(
            b"event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}\n\n",
        );
        let out = same_chunk.push(&wire).unwrap();
        let text = String::from_utf8(out).unwrap();
        let blocks: Vec<&str> = text
            .split("\n\n")
            .filter(|block| !block.trim().is_empty())
            .collect();
        assert_eq!(
            blocks.len(),
            2,
            "同 chunk 的伪 completed 不得再产帧: {text}"
        );
        assert!(same_chunk.upstream_failed(), "同 chunk 变体同样失败");
        let mut tail = same_chunk.finish().unwrap();
        tail.extend(same_chunk.push(b"event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{}}\n\n").unwrap());
        assert!(tail.is_empty(), "终局只发一次: {tail:?}");
    }

    /// data-only 变体(无 `event:` 行,事件名取自 payload `type`)与嵌套
    /// `error.code` 形态,必须与显式形态走同一收口(2026-11-22 Task 1)。
    #[test]
    fn responses_error_event_data_only_nested_error_shape() {
        let mut converter = ResponsesSseToChat::new("kaya/x".into());
        let out = converter
            .push(
                concat!(
                    "data: {\"type\":\"error\",\"error\":{\"code\":\"server_error\",",
                    "\"message\":\"nested_fixture_message\",\"param\":\"nested_fixture_param\"}}\n\n",
                )
                .as_bytes(),
            )
            .unwrap();
        let text = String::from_utf8(out).unwrap();
        let blocks: Vec<&str> = text
            .split("\n\n")
            .filter(|block| !block.trim().is_empty())
            .collect();
        assert_eq!(
            blocks.len(),
            2,
            "data-only 形态同样一帧错误 + [DONE]: {text}"
        );
        let payload: Value =
            serde_json::from_str(blocks[0].trim_start_matches("data: ").trim()).unwrap();
        assert_eq!(payload["error"]["type"], "upstream_error");
        assert_eq!(payload["error"]["message"], "upstream stream failed");
        assert!(payload.get("choices").is_none(), "{payload}");
        assert!(!text.contains("nested_fixture_message"), "{text}");
        assert!(!text.contains("nested_fixture_param"), "{text}");
        assert!(converter.upstream_failed());
    }

    /// 2026-11-22(Task 1):`response.failed` 事件附带的 **usage 必须保留**
    /// (失败结算照常归账,不造数也不丢数),错误终帧仍只发一份、无
    /// `finish_reason`。
    #[test]
    fn responses_response_failed_event_keeps_usage_for_settlement() {
        let mut converter = ResponsesSseToChat::new("kaya/x".into());
        converter.set_include_usage(true);
        let mut out = converter
            .push(&responses_sse(
                "response.output_text.delta",
                json!({"type": "response.output_text.delta", "delta": "he"}),
            ))
            .unwrap();
        out.extend(
            converter
                .push(&responses_sse(
                    "response.failed",
                    json!({"type": "response.failed", "response": {
                        "status": "failed",
                        "error": {"code": "context_length_exceeded", "message": "ctx fixture"},
                        "usage": {"input_tokens": 11, "output_tokens": 2, "total_tokens": 13},
                    }}),
                ))
                .unwrap(),
        );
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("\"error\""), "{text}");
        assert!(!text.contains("\"finish_reason\":\""), "{text}");
        assert!(
            !text.contains("ctx fixture"),
            "message 原文绝不外露: {text}"
        );
        assert!(converter.upstream_failed());
        let usage = converter
            .parsed_usage()
            .expect("失败事件附带的 usage 必须保留(结算用)");
        assert_eq!(usage.prompt_tokens, Some(11));
        assert_eq!(usage.completion_tokens, Some(2));
        assert_eq!(usage.total_tokens, Some(13));
        // 收尾幂等:错误终帧只发一次。
        assert!(converter.finish().unwrap().is_empty());
    }

    /// 2026-11-22(Task 1):流失败类别固定词汇、第一次失败原因获胜、白名单
    /// code(未知码省略——绝不透传任意 code 字符串),正常完成无失败。
    #[test]
    fn stream_failure_classification_first_reason_wins() {
        use super::ChatStreamFailure as F;

        // upstream_error_event + 白名单 code。
        let mut c = ResponsesSseToChat::new("kaya/x".into());
        c.push(
            b"event: error\ndata: {\"type\":\"error\",\"code\":\"invalid_prompt\",\"message\":\"m\"}\n\n",
        )
        .unwrap();
        assert_eq!(
            c.stream_failure(),
            Some((F::UpstreamErrorEvent, Some("invalid_prompt")))
        );

        // 未知 code → None(不透传任意 code 字符串)。
        let mut c = ResponsesSseToChat::new("kaya/x".into());
        c.push(
            b"data: {\"type\":\"error\",\"error\":{\"code\":\"weird_code_xyz\",\"message\":\"m\"}}\n\n",
        )
        .unwrap();
        assert_eq!(c.stream_failure(), Some((F::UpstreamErrorEvent, None)));

        // response.failed + 白名单 code(第一次失败原因获胜:其后的
        // missing_terminal 不得覆盖)。
        let mut c = ResponsesSseToChat::new("kaya/x".into());
        c.push(&responses_sse(
            "response.failed",
            json!({"type": "response.failed", "response": {"status": "failed",
                   "error": {"code": "rate_limit_exceeded"}}}),
        ))
        .unwrap();
        c.finish().unwrap();
        assert_eq!(
            c.stream_failure(),
            Some((F::UpstreamResponseFailed, Some("rate_limit_exceeded")))
        );

        // missing_terminal:delta 后干净 EOF、无终局事件。
        let mut c = ResponsesSseToChat::new("kaya/x".into());
        c.push(&responses_sse(
            "response.output_text.delta",
            json!({"type": "response.output_text.delta", "delta": "he"}),
        ))
        .unwrap();
        c.finish().unwrap();
        assert_eq!(c.stream_failure(), Some((F::MissingTerminal, None)));

        // invalid_event_json:push 报错 + finish 补一帧错误。
        let mut c = ResponsesSseToChat::new("kaya/x".into());
        assert!(c.push(b"data: {not-json}\n\n").is_err());
        assert!(String::from_utf8(c.finish().unwrap())
            .unwrap()
            .contains("\"error\""));
        assert_eq!(c.stream_failure(), Some((F::InvalidEventJson, None)));

        // invalid_event_utf8:事件体非 UTF-8(分类先于 JSON 解析)。
        let mut c = ResponsesSseToChat::new("kaya/x".into());
        assert!(c.push(b"data: {\"x\":\"\xff\xfe\"}\n\n").is_err());
        c.finish().unwrap();
        assert_eq!(c.stream_failure(), Some((F::InvalidEventUtf8, None)));

        // event_limit:单个未结束事件超 1 MiB。
        let mut c = ResponsesSseToChat::new("kaya/x".into());
        let mut oversized = Vec::with_capacity(MAX_SSE_EVENT_BYTES + 4096);
        oversized.extend_from_slice(
            b"event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"",
        );
        oversized.extend(std::iter::repeat_n(b'x', MAX_SSE_EVENT_BYTES));
        assert!(c.push(&oversized).is_err());
        assert_eq!(c.stream_failure(), Some((F::EventLimit, None)));

        // stream_limit:单 chunk 超 64 MiB(与单事件限额区分)。
        let mut c = ResponsesSseToChat::new("kaya/x".into());
        let huge = vec![b'x'; MAX_STREAM_BYTES + 1];
        assert!(c.push(&huge).is_err());
        assert_eq!(c.stream_failure(), Some((F::StreamLimit, None)));

        // 正常完成:无失败、无 upstream_failed。
        let mut c = ResponsesSseToChat::new("kaya/x".into());
        c.push(&responses_sse(
            "response.completed",
            json!({"type": "response.completed", "response": {}}),
        ))
        .unwrap();
        c.finish().unwrap();
        assert_eq!(c.stream_failure(), None);
        assert!(!c.upstream_failed());
    }

    /// 流式 usage:从 `response.completed` 的 usage 取(input/output 口径)。
    #[test]
    fn stream_parses_responses_usage() {
        let mut adapter = ResponsesSseToChat::new("kaya/x".into());
        adapter
            .push(&responses_sse(
                "response.completed",
                json!({"type": "response.completed",
                       "response": {"usage": {"input_tokens": 7, "output_tokens": 3, "total_tokens": 10}}}),
            ))
            .unwrap();
        let usage = adapter.parsed_usage().expect("usage 必须解析");
        assert_eq!(usage.prompt_tokens, Some(7));
        assert_eq!(usage.completion_tokens, Some(3));
        assert_eq!(usage.total_tokens, Some(10));
    }
    #[test]
    fn request_retains_tool_image_detail_and_shared_cache_controls() {
        let request = json!({"model":"m","prompt_cache_key":"coding", "prompt_cache_retention":"in_memory",
        "messages":[{"role":"tool","tool_call_id":"c","content":[
            {"type":"text","text":"zoom"},
            {"type":"image_url","image_url":{"url":"https://example.com/a.png","detail":"high"}}
        ]}]});
        let out = json_of(
            &chat_request_to_responses(&serde_json::to_vec(&request).unwrap(), None).unwrap(),
        );
        assert_eq!(out["prompt_cache_key"], "coding");
        assert_eq!(out["prompt_cache_retention"], "in_memory");
        assert_eq!(
            out["input"][0]["output"],
            json!([
                {"type":"input_text","text":"zoom"},
                {"type":"input_image","image_url":"https://example.com/a.png","detail":"high"}
            ])
        );
    }
}
