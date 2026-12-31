//! 协议适配层(2026-10-19 Task 6):入站协议与上游协议不一致时的纯形状转换。
//!
//! 形态一览(2026-10-27 起三个):
//! - [`AdapterKind::ResponsesToChat`]:OpenAI Responses 入站 → OpenAI Chat 上游
//!   (设计 §5.5);
//! - [`AdapterKind::ChatToResponses`]:OpenAI Chat 入站 → OpenAI Responses 上游
//!   (Kimi Code / OpenCode 经 Chat 入站打 ChatGPT 订阅);
//! - [`AdapterKind::AnthropicToResponses`]:Anthropic Messages 入站 →
//!   OpenAI Responses 上游(Claude Code 经 Anthropic 入站打 ChatGPT 订阅)。
//!
//! 适配器不读 keychain / vault / 网络,也不落日志;失败分类由网关转发层
//! 映射成错误哨兵。

pub mod anthropic_to_responses;
pub mod chat_to_responses;
pub mod responses_to_chat;

pub use anthropic_to_responses::{
    anthropic_request_to_responses, responses_response_to_anthropic, ResponsesSseToAnthropic,
};
pub(crate) use chat_to_responses::ChatStreamFailure;
pub use chat_to_responses::{
    chat_request_to_responses, chat_request_wants_stream_usage, responses_response_to_chat,
    ResponsesSseToChat,
};
use responses_to_chat::CodexToolMap;
pub use responses_to_chat::{
    chat_response_to_responses, chat_response_to_responses_with_bridge,
    chat_response_to_responses_with_options, codex_responses_request_to_chat,
    codex_responses_request_to_chat_with_options, responses_request_to_chat,
    responses_request_to_chat_with_options, AdapterError, ChatAdapterOptions, ChatSseToResponses,
};

use crate::gateway::state::AdapterKind;
use crate::gateway::usage_parse::ParsedUsage;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};

/// 仅显式 ChatGPT 上游启用其无状态推理契约;通用适配不发明这些选项。
fn apply_responses_flavor(
    out: &mut serde_json::Map<String, serde_json::Value>,
    flavor: Option<crate::catalog::UpstreamFlavor>,
) {
    if flavor == Some(crate::catalog::UpstreamFlavor::ChatgptResponses) {
        out.insert("store".into(), serde_json::json!(false));
        out.insert(
            "include".into(),
            serde_json::json!(["reasoning.encrypted_content"]),
        );
    }
}

#[cfg(test)]
thread_local! {
    pub(in crate::gateway) static NATIVE_CHATGPT_BODY_DECODES: std::cell::Cell<usize> = const {
        std::cell::Cell::new(0)
    };
}

/// ChatGPT 原生 Responses 只接受空的历史 reasoning content；加密推理仍回放。
pub fn normalize_chatgpt_native_responses_request(
    body: Vec<u8>,
    flavor: Option<crate::catalog::UpstreamFlavor>,
) -> Vec<u8> {
    if flavor != Some(crate::catalog::UpstreamFlavor::ChatgptResponses) {
        return body;
    }
    #[cfg(test)]
    NATIVE_CHATGPT_BODY_DECODES.with(|count| count.set(count.get() + 1));
    let Ok(mut value) = serde_json::from_slice::<serde_json::Value>(&body) else {
        return body;
    };
    if !normalize_chatgpt_native_responses_value(&mut value) {
        return body;
    }
    serde_json::to_vec(&value).unwrap_or(body)
}

/// 在脱敏之后投影已解析的原生请求。返回是否有可处理的 input 数组。
pub(super) fn normalize_chatgpt_native_responses_value(value: &mut Value) -> bool {
    let Some(input) = value
        .get_mut("input")
        .and_then(serde_json::Value::as_array_mut)
    else {
        return false;
    };
    for item in input {
        let Some(object) = item.as_object_mut() else {
            continue;
        };
        if object.get("type").and_then(serde_json::Value::as_str) != Some("reasoning") {
            continue;
        }
        if object
            .get("content")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|content| !content.is_empty())
        {
            object.insert("content".into(), serde_json::Value::Null);
        }
    }
    true
}

/// 上游 Responses 响应体是否以**失败**收尾(`status: "failed" | "cancelled"`)。
///
/// 2026-10-28(收尾):非流式回程里上游可能 **HTTP 200 但 `status:"failed"`**
/// —— Responses 协议允许「请求成功、生成失败」。两个 Responses 上游适配形态
/// (入站 Chat / 入站 Anthropic)据此交失败语义;不得把它转成正常
/// completed / stop(客户端会以为模型答完了,请求统计也会把失败算成成功)。
/// 原生 Responses 直通不消费它(客户端自己读 `status`)。
///
/// 非 JSON / 缺 `status` / 其它值(`completed` / `incomplete` / `in_progress`
/// 等)一律 false —— 只认明确的失败终止态。
pub fn responses_body_failed(body: &[u8]) -> bool {
    serde_json::from_slice::<Value>(body).is_ok_and(|value| responses_value_failed(&value))
}

pub(super) fn responses_value_failed(value: &Value) -> bool {
    matches!(
        value.get("status").and_then(serde_json::Value::as_str),
        Some("failed" | "cancelled")
    )
}

fn responses_stream_event<'a>(name: &'a str, payload: &'a serde_json::Value) -> &'a str {
    let kind = payload
        .get("type")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    if name == "error"
        || kind == "error"
        || payload.get("error").is_some_and(|error| !error.is_null())
    {
        return "error";
    }
    if matches!(name, "response.failed" | "response.cancelled") {
        return name;
    }
    if matches!(kind, "response.failed" | "response.cancelled") {
        return kind;
    }
    if matches!(
        payload
            .pointer("/response/status")
            .and_then(serde_json::Value::as_str),
        Some("failed" | "cancelled")
    ) {
        return "response.failed";
    }
    if name.is_empty() {
        kind
    } else {
        name
    }
}

fn response_message_parts(item: &Value) -> impl Iterator<Item = &Value> {
    item.get("type")
        .filter(|kind| kind.as_str() == Some("message"))
        .and_then(|_| item.get("content")?.as_array())
        .into_iter()
        .flatten()
}

fn response_refusal(part: &Value) -> Option<&str> {
    if part.get("type")?.as_str()? != "refusal" {
        return None;
    }
    part.get("refusal")?.as_str()
}

fn completed_response_tool<'a>(
    item: &'a Value,
    call_ids: &mut HashSet<&'a str>,
) -> Result<(&'a str, &'a str, &'a str), AdapterError> {
    let call_id = tool_field(item, "call_id")
        .filter(|id| !id.trim().is_empty())
        .ok_or_else(invalid_tool_identity)?;
    let name = tool_field(item, "name")
        .filter(|name| !name.trim().is_empty())
        .ok_or_else(invalid_tool_identity)?;
    if !call_ids.insert(call_id) {
        return Err(invalid_tool_identity());
    }
    if item
        .get("status")
        .is_some_and(|status| !status.is_null() && status != "completed")
    {
        return Err(invalid_tool_arguments());
    }
    let arguments = item["arguments"]
        .as_str()
        .ok_or_else(invalid_tool_arguments)?;
    Ok((call_id, name, arguments))
}

#[derive(Default)]
struct ResponsesTextParts {
    parts: HashMap<(Option<u64>, u64, bool), TextPart>,
    refused: bool,
    indexless_output_text: bool,
}

#[derive(Default)]
struct TextPart {
    bytes: usize,
    digest: Sha256,
    finished: bool,
}

struct TextDelta<'a> {
    output_index: Option<u64>,
    content_index: u64,
    refusal: bool,
    text: &'a str,
}

fn response_text_part(part: &Value) -> Option<(bool, &str)> {
    match part["type"].as_str()? {
        "output_text" => Some((false, part["text"].as_str()?)),
        "refusal" => Some((true, part["refusal"].as_str()?)),
        _ => None,
    }
}

impl ResponsesTextParts {
    fn observe<'a>(
        &mut self,
        kind: &str,
        payload: &'a Value,
    ) -> Result<Vec<TextDelta<'a>>, AdapterError> {
        let output_index = payload["output_index"].as_u64();
        let content_index = payload["content_index"].as_u64();
        let mut emitted = Vec::new();
        match kind {
            "response.output_text.delta"
            | "response.output_text.done"
            | "response.refusal.delta"
            | "response.refusal.done"
            | "response.content_part.done" => {
                let part = match kind {
                    "response.output_text.delta" => {
                        payload["delta"].as_str().map(|text| (false, text))
                    }
                    "response.output_text.done" => {
                        payload["text"].as_str().map(|text| (false, text))
                    }
                    "response.refusal.delta" => payload["delta"].as_str().map(|text| (true, text)),
                    "response.refusal.done" => payload["refusal"].as_str().map(|text| (true, text)),
                    _ => response_text_part(&payload["part"]),
                };
                if let Some((refusal, text)) = part {
                    let finished = !kind.ends_with(".delta");
                    let indexed = output_index.is_some() && content_index.is_some();
                    if !refusal && !indexed && finished {
                        return Ok(emitted);
                    }
                    if !refusal && !indexed && !text.is_empty() {
                        // 部分兼容端点省略下标。此前照常交付增量；缺少明确归属时
                        // 跳过正文快照，避免猜测从而重复输出。
                        self.indexless_output_text = true;
                    }
                    self.append(
                        TextDelta {
                            output_index: if refusal {
                                output_index.or(Some(0))
                            } else {
                                output_index
                            },
                            content_index: content_index.unwrap_or(0),
                            refusal,
                            text,
                        },
                        finished,
                        &mut emitted,
                    )?;
                }
            }
            "response.output_item.done" => {
                self.append_item(output_index, &payload["item"], &mut emitted)?;
            }
            "response.completed" | "response.incomplete" => {
                if let Some(output) = payload
                    .pointer("/response/output")
                    .and_then(Value::as_array)
                {
                    for (index, item) in output.iter().enumerate() {
                        self.append_item(Some(index as u64), item, &mut emitted)?;
                    }
                }
            }
            _ => {}
        }
        Ok(emitted)
    }

    fn append_item<'a>(
        &mut self,
        index: Option<u64>,
        item: &'a Value,
        emitted: &mut Vec<TextDelta<'a>>,
    ) -> Result<(), AdapterError> {
        for (part_index, part) in response_message_parts(item).enumerate() {
            if let Some((refusal, text)) = response_text_part(part) {
                self.append(
                    TextDelta {
                        output_index: if refusal { index.or(Some(0)) } else { index },
                        content_index: part_index as u64,
                        refusal,
                        text,
                    },
                    true,
                    emitted,
                )?;
            }
        }
        Ok(())
    }

    fn append<'a>(
        &mut self,
        mut delta: TextDelta<'a>,
        finished: bool,
        emitted: &mut Vec<TextDelta<'a>>,
    ) -> Result<(), AdapterError> {
        if !delta.refusal {
            if finished && (self.indexless_output_text || delta.output_index.is_none()) {
                return Ok(());
            }
            if !finished && delta.text.is_empty() {
                return Ok(());
            }
        }
        const MAX_TEXT_PARTS: usize = 1024;
        let content_index = if delta.output_index.is_none() {
            0
        } else {
            delta.content_index
        };
        let key = (delta.output_index, content_index, delta.refusal);
        let new = !self.parts.contains_key(&key);
        if new && self.parts.len() >= MAX_TEXT_PARTS {
            return Err(AdapterError::Upstream("too many SSE text parts".into()));
        }
        let part = self.parts.entry(key).or_default();
        if !delta.refusal && self.indexless_output_text {
            // 兼容流不校对正文快照，但已提供下标的分块仍计入容量。
            emitted.push(delta);
            return Ok(());
        }
        delta.text = if finished {
            // 快照只补已经交付的原字节之后的尾部。摘要避免为去重保留整段流式正文。
            let prefix = delta.text.get(..part.bytes);
            if (part.finished && delta.text.len() != part.bytes)
                || !prefix
                    .is_some_and(|prefix| Sha256::digest(prefix) == part.digest.clone().finalize())
            {
                return Err(AdapterError::Upstream("SSE text snapshot changed".into()));
            }
            part.finished = true;
            &delta.text[part.bytes..]
        } else {
            if part.finished {
                return Err(AdapterError::Upstream(
                    "SSE text continued after completion".into(),
                ));
            }
            delta.text
        };
        self.refused |= delta.refusal;
        if !delta.text.is_empty() || (delta.refusal && new) {
            part.bytes += delta.text.len();
            part.digest.update(delta.text);
            emitted.push(delta);
        }
        Ok(())
    }
}

#[derive(Default)]
struct ResponsesToolCalls {
    calls: Vec<ResponsesToolCall>,
}

struct ResponsesToolCall {
    index: usize,
    output_index: Option<u64>,
    item_id: Option<String>,
    call_id: String,
    name: String,
    arguments: String,
    completed: bool,
    incomplete: bool,
}

struct ToolCallDelta<'a> {
    index: usize,
    output_index: Option<u64>,
    declaration: Option<(&'a str, &'a str)>,
    arguments: &'a str,
}

impl ResponsesToolCalls {
    fn is_empty(&self) -> bool {
        self.calls.is_empty()
    }

    fn item<'a>(
        &mut self,
        output_index: Option<u64>,
        item: &'a serde_json::Value,
        index: usize,
        completed: bool,
    ) -> Result<Option<ToolCallDelta<'a>>, AdapterError> {
        if tool_field(item, "type") != Some("function_call") {
            return Ok(None);
        }
        let item_id = tool_field(item, "id");
        let call_id = tool_field(item, "call_id");
        let mut declaration = None;
        let position = match self.position(output_index, item_id, call_id)? {
            Some(position) => position,
            None => {
                let call_id = call_id.ok_or_else(invalid_tool_identity)?;
                let name = tool_field(item, "name").ok_or_else(invalid_tool_identity)?;
                declaration = Some((call_id, name));
                self.calls.push(ResponsesToolCall {
                    index,
                    output_index,
                    item_id: item_id.map(str::to_owned),
                    call_id: call_id.to_owned(),
                    name: name.to_owned(),
                    arguments: String::new(),
                    completed: false,
                    incomplete: false,
                });
                self.calls.len() - 1
            }
        };
        let call = &mut self.calls[position];
        if tool_field(item, "name").is_some_and(|name| name != call.name) {
            return Err(invalid_tool_identity());
        }
        if call.item_id.is_none() {
            call.item_id = item_id.map(str::to_owned);
        }
        call.output_index = call.output_index.or(output_index);
        let arguments = match item.get("arguments").and_then(serde_json::Value::as_str) {
            Some(arguments) => call.add_arguments(arguments, completed)?,
            None => "",
        };
        if completed {
            call.incomplete =
                tool_field(item, "status").is_some_and(|status| status != "completed");
            call.completed = !call.incomplete;
        }
        Ok(Some(ToolCallDelta {
            index: call.index,
            output_index: call.output_index,
            declaration,
            arguments,
        }))
    }

    fn arguments<'a>(
        &mut self,
        payload: &'a serde_json::Value,
        completed: bool,
    ) -> Result<ToolCallDelta<'a>, AdapterError> {
        let output_index = payload
            .get("output_index")
            .and_then(serde_json::Value::as_u64);
        let item_id = tool_field(payload, "item_id");
        let call_id = tool_field(payload, "call_id");
        let position = self
            .position(output_index, item_id, call_id)?
            .ok_or_else(invalid_tool_identity)?;
        let key = if completed { "arguments" } else { "delta" };
        let call = &mut self.calls[position];
        if tool_field(payload, "name").is_some_and(|name| name != call.name) {
            return Err(invalid_tool_identity());
        }
        if call.item_id.is_none() {
            call.item_id = item_id.map(str::to_owned);
        }
        call.output_index = call.output_index.or(output_index);
        let arguments = payload
            .get(key)
            .and_then(serde_json::Value::as_str)
            .ok_or_else(invalid_tool_arguments)?;
        Ok(ToolCallDelta {
            index: call.index,
            output_index: call.output_index,
            declaration: None,
            arguments: call.add_arguments(arguments, completed)?,
        })
    }

    fn terminal<'a>(
        &mut self,
        output: Option<&'a serde_json::Value>,
        next_index: usize,
    ) -> Result<Vec<ToolCallDelta<'a>>, AdapterError> {
        let mut deltas = Vec::new();
        if let Some(output) = output {
            let output = output.as_array().ok_or_else(invalid_tool_identity)?;
            let mut seen = std::collections::HashSet::new();
            let mut next_index = next_index;
            for (output_index, item) in output.iter().enumerate() {
                if tool_field(item, "type") == Some("function_call")
                    && item
                        .get("status")
                        .is_some_and(|status| !status.is_null() && status != "completed")
                {
                    return Err(invalid_tool_arguments());
                }
                if let Some(delta) = self.item(Some(output_index as u64), item, next_index, true)? {
                    if !seen.insert(delta.index) {
                        return Err(invalid_tool_identity());
                    }
                    next_index += usize::from(delta.declaration.is_some());
                    deltas.push(delta);
                }
            }
            if seen.len() != self.calls.len() {
                return Err(invalid_tool_identity());
            }
        }
        self.validate_arguments()?;
        Ok(deltas)
    }

    fn validate_arguments(&self) -> Result<(), AdapterError> {
        for call in &self.calls {
            // 参数是目标协议的工具输入对象。空串、残片及非对象不会成为可执行调用。
            if call.incomplete
                || !serde_json::from_str::<serde_json::Value>(&call.arguments)
                    .is_ok_and(|arguments| arguments.is_object())
            {
                return Err(invalid_tool_arguments());
            }
        }
        Ok(())
    }

    fn incomplete<'a>(
        &mut self,
        output: Option<&'a serde_json::Value>,
    ) -> Result<Vec<ToolCallDelta<'a>>, AdapterError> {
        let mut deltas = Vec::new();
        if let Some(output) = output.and_then(serde_json::Value::as_array) {
            for (index, item) in output.iter().enumerate() {
                if tool_field(item, "type") != Some("function_call") {
                    continue;
                }
                let output_index = Some(index as u64);
                let Some(position) = self.position(
                    output_index,
                    tool_field(item, "id"),
                    tool_field(item, "call_id"),
                )?
                else {
                    // 已截断的响应不引入尚未声明的工具。
                    continue;
                };
                match item.get("status") {
                    Some(status) if status == "completed" => {}
                    Some(status) if !status.is_null() => return Err(invalid_tool_arguments()),
                    _ => continue,
                }
                if let Some(delta) =
                    self.item(output_index, item, self.calls[position].index, true)?
                {
                    deltas.push(delta);
                }
            }
        }
        if self.calls.iter().any(|call| !call.completed) {
            return Err(invalid_tool_arguments());
        }
        self.validate_arguments()?;
        Ok(deltas)
    }

    fn position(
        &self,
        output_index: Option<u64>,
        item_id: Option<&str>,
        call_id: Option<&str>,
    ) -> Result<Option<usize>, AdapterError> {
        // 只在上游省略所有标识且没有歧义时回退。
        if output_index.is_none() && item_id.is_none() && call_id.is_none() {
            return Ok((self.calls.len() == 1).then_some(0));
        }
        let mut matched = None;
        for (position, call) in self.calls.iter().enumerate() {
            let same_index = output_index.zip(call.output_index).map(|(a, b)| a == b);
            let same_item = item_id.zip(call.item_id.as_deref()).map(|(a, b)| a == b);
            let same_call = call_id.map(|id| id == call.call_id);
            let identities = [same_index, same_item, same_call];
            if identities.contains(&Some(true)) {
                if identities.contains(&Some(false)) || matched.is_some() {
                    return Err(invalid_tool_identity());
                }
                matched = Some(position);
            }
        }
        Ok(matched)
    }
}

impl ResponsesToolCall {
    fn add_arguments<'a>(
        &mut self,
        arguments: &'a str,
        completed: bool,
    ) -> Result<&'a str, AdapterError> {
        let delta = if completed {
            arguments
                .strip_prefix(&self.arguments)
                .ok_or_else(invalid_tool_arguments)?
        } else {
            arguments
        };
        if self.completed && !delta.is_empty() {
            return Err(invalid_tool_arguments());
        }
        self.arguments.push_str(delta);
        self.completed |= completed;
        Ok(delta)
    }
}

fn tool_field<'a>(value: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    value
        .get(key)
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.is_empty())
}

fn invalid_tool_identity() -> AdapterError {
    AdapterError::Upstream("inconsistent tool call identity".into())
}

fn invalid_tool_arguments() -> AdapterError {
    AdapterError::Upstream("inconsistent tool call arguments".into())
}

/// 适配形态的流式转换器(统一接口,让转发层的流分支只写一份)。
///
/// 三个形态的转换器类型不同(Chat→Responses / Anthropic→Responses /
/// Responses→Chat),但转发层关心的接口一致:投喂字节 → 可转发的字节、
/// 收口、已解析用量。
pub enum AdapterStreamConverter {
    Responses(ChatSseToResponses),
    Chat(ResponsesSseToChat),
    Anthropic(ResponsesSseToAnthropic),
}

impl AdapterStreamConverter {
    /// 按适配形态建转换器(`model` = 入站别名,回程里回写给客户端)。
    pub fn for_kind(kind: AdapterKind, model: String) -> Self {
        match kind {
            AdapterKind::ResponsesToChat => {
                AdapterStreamConverter::Responses(ChatSseToResponses::new(model))
            }
            AdapterKind::ChatToResponses => {
                AdapterStreamConverter::Chat(ResponsesSseToChat::new(model))
            }
            AdapterKind::AnthropicToResponses => {
                AdapterStreamConverter::Anthropic(ResponsesSseToAnthropic::new(model))
            }
        }
    }

    /// 投喂一段上游字节,返回可转发的字节。
    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<u8>, AdapterError> {
        match self {
            AdapterStreamConverter::Responses(c) => c.push(chunk),
            AdapterStreamConverter::Chat(c) => c.push(chunk),
            AdapterStreamConverter::Anthropic(c) => c.push(chunk),
        }
    }

    /// 收口(冲刷残余 + 补终局帧)。
    pub fn finish(&mut self) -> Result<Vec<u8>, AdapterError> {
        match self {
            AdapterStreamConverter::Responses(c) => c.finish(),
            AdapterStreamConverter::Chat(c) => c.finish(),
            AdapterStreamConverter::Anthropic(c) => c.finish(),
        }
    }

    /// 已为入站协议生成终局，调用方可以停止读取上游。
    pub(crate) fn is_terminal(&self) -> bool {
        match self {
            Self::Responses(c) => c.is_terminal(),
            Self::Chat(c) => c.is_terminal(),
            Self::Anthropic(c) => c.is_terminal(),
        }
    }

    pub(crate) fn take_progress(&mut self) -> bool {
        match self {
            Self::Responses(c) => c.take_progress(),
            Self::Chat(c) => c.take_progress(),
            Self::Anthropic(c) => c.take_progress(),
        }
    }

    /// 入站要求流式用量块(`stream_options.include_usage`,2026-10-28):
    /// 只有 Chat 入站有这个语义(Anthropic 的 usage 在 `message_start` /
    /// `message_delta` 内建,Responses 在 `response.completed` 内建),故只对
    /// Chat 形态生效,其余形态是 no-op。
    pub fn set_include_usage(&mut self, on: bool) {
        if let AdapterStreamConverter::Chat(c) = self {
            c.set_include_usage(on);
        }
    }

    /// 2026-11-21 Task 3:请求级 Codex `apply_patch` 桥接(只作用于
    /// ResponsesToChat 形态的流式回程;其余形态 no-op)。开启条件由转发层
    /// 裁决(已认证 codex + 本次 tools 唯一 custom apply_patch 声明)。
    pub fn set_apply_patch_bridge(&mut self, on: bool) {
        if let AdapterStreamConverter::Responses(c) = self {
            c.set_apply_patch_bridge(on);
        }
    }

    /// 已认证 Codex 通过标准 Responses reasoning item 回放 Chat 推理正文。
    pub(crate) fn set_codex_reasoning_replay(&mut self, on: bool) {
        if let Self::Responses(converter) = self {
            converter.set_codex_reasoning_replay(on);
        }
    }

    /// 2026-11-25 Task 3:请求级 namespace 映射(只作用于 ResponsesToChat
    /// 形态的回程;其余形态 no-op)。
    pub(crate) fn set_codex_tool_map(&mut self, map: CodexToolMap) {
        if let Self::Responses(converter) = self {
            converter.set_codex_tool_map(map);
        }
    }

    /// 上游是否以失败收尾(2026-10-28):**三种**适配形态都如实上报 ——
    /// 转发层据此把请求事件结局记成 `upstream_error`(错误终帧是**成功形状**
    /// 的回复,只看 HTTP 状态会把失败算成成功)。
    ///
    /// - `ResponsesToChat`(上游 Chat):流内 `error` chunk → 转成
    ///   `response.failed` 发给客户端,同时置位 `ChatSseToResponses::upstream_failed`;
    /// - `ChatToResponses` / `AnthropicToResponses`(上游 Responses):
    ///   上游 `response.failed` 事件。
    ///
    /// 原生 Responses 直通不走这里 —— 它的流内失败由直通分支复用的行级 SSE
    /// 观察器(`StreamUsageParser::upstream_failed`)给出,结局口径一致。
    pub fn upstream_failed(&self) -> bool {
        match self {
            AdapterStreamConverter::Responses(c) => c.upstream_failed(),
            AdapterStreamConverter::Chat(c) => c.upstream_failed(),
            AdapterStreamConverter::Anthropic(c) => c.upstream_failed(),
        }
    }

    /// 已解析的上游用量(上游没给 → None,不造数)。
    pub fn parsed_usage(&self) -> Option<ParsedUsage> {
        match self {
            AdapterStreamConverter::Responses(c) => c.parsed_usage(),
            AdapterStreamConverter::Chat(c) => c.parsed_usage(),
            AdapterStreamConverter::Anthropic(c) => c.parsed_usage(),
        }
    }

    /// 2026-11-22 Task 1:Chat 入站流失败观察 —— **只有 Chat variant 才有值**
    /// (固定失败类别 + 白名单上游 code);其它两种形态无此概念,恒 None,维持
    /// 既有收尾路径。转发层据此在下发错误终帧之前完成结算与诊断。
    pub(crate) fn chat_stream_failure(&self) -> Option<(ChatStreamFailure, Option<&'static str>)> {
        match self {
            AdapterStreamConverter::Chat(c) => c.stream_failure(),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{normalize_chatgpt_native_responses_request, responses_body_failed};
    use crate::catalog::UpstreamFlavor;
    use serde_json::json;

    #[test]
    fn adapters_dispatch_cr_and_split_crlf_events() {
        use super::{AdapterKind, AdapterStreamConverter};
        for kind in [
            AdapterKind::ResponsesToChat,
            AdapterKind::ChatToResponses,
            AdapterKind::AnthropicToResponses,
        ] {
            let mut converter = AdapterStreamConverter::for_kind(kind, "m".into());
            let (first, second) = if kind == AdapterKind::ResponsesToChat {
                (
                    b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hello\"}}]}\r\r"
                        .as_slice(),
                    b"\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\r\rdata: [DONE]\r\r".as_slice(),
                )
            } else {
                (b"event: response.output_text.delta\r\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"hello\"}\n\r".as_slice(),
                 b"\ndata: {\"type\":\"response.completed\"}\r\r".as_slice())
            };
            let mut output = Vec::new();
            for byte in first {
                output.extend(converter.push(std::slice::from_ref(byte)).unwrap());
            }
            assert!(std::str::from_utf8(&output).unwrap().contains("hello"));
            for byte in second {
                output.extend(converter.push(std::slice::from_ref(byte)).unwrap());
            }
            assert!(converter.is_terminal());
            assert!(!converter.upstream_failed(), "{kind:?}");
        }
    }

    #[test]
    fn adapters_reject_crlf_event_over_raw_byte_limit() {
        use super::{AdapterKind, AdapterStreamConverter};
        const LIMIT: usize = super::responses_to_chat::MAX_SSE_EVENT_BYTES;
        for kind in [
            AdapterKind::ResponsesToChat,
            AdapterKind::ChatToResponses,
            AdapterKind::AnthropicToResponses,
        ] {
            let mut converter = AdapterStreamConverter::for_kind(kind, "m".into());
            let mut oversized = b": ".to_vec();
            oversized.resize(LIMIT - 3, b'x');
            oversized.extend_from_slice(b"\r\n\r\n");
            assert_eq!(oversized.len(), LIMIT + 1);
            assert!(converter.push(&oversized).is_err(), "{kind:?}");
            let mut split = AdapterStreamConverter::for_kind(kind, "m".into());
            assert!(split.push(&oversized[..LIMIT]).is_ok(), "{kind:?}");
            assert!(split.push(&oversized[LIMIT..]).is_ok(), "{kind:?}");
        }
    }

    #[test]
    fn adapters_dispatch_terminal_bare_cr_at_exact_event_limit() {
        use super::{AdapterKind, AdapterStreamConverter};
        const LIMIT: usize = super::responses_to_chat::MAX_SSE_EVENT_BYTES;
        for kind in [
            AdapterKind::ResponsesToChat,
            AdapterKind::ChatToResponses,
            AdapterKind::AnthropicToResponses,
        ] {
            let mut converter = AdapterStreamConverter::for_kind(kind, "m".into());
            let suffix = if kind == AdapterKind::ResponsesToChat {
                converter
                    .push(b"data: {\"choices\":[{\"index\":0,\"finish_reason\":\"stop\"}]}\n\n")
                    .unwrap();
                b"\rdata: [DONE]\r\r".as_slice()
            } else {
                b"\rdata: {\"type\":\"response.completed\"}\r\r".as_slice()
            };
            let mut event = vec![b':'; LIMIT - suffix.len()];
            event.extend_from_slice(suffix);
            assert_eq!(event.len(), LIMIT);
            converter.push(&event).unwrap();
            assert!(converter.is_terminal(), "{kind:?}");
            assert!(!converter.upstream_failed(), "{kind:?}");
        }
    }

    #[test]
    fn non_stream_responses_tool_identity_is_unique_for_both_client_protocols() {
        let body = serde_json::to_vec(&json!({"status":"completed","output":[
            {"type":"function_call","id":"fc_one","call_id":"call_same",
             "name":"first","arguments":"{}","status":"completed"},
            {"type":"function_call","id":"fc_two","call_id":"call_same",
             "name":"second","arguments":"{}","status":"completed"}
        ]}))
        .unwrap();

        for output in [
            super::responses_response_to_chat(&body, "m"),
            super::responses_response_to_anthropic(&body, "m"),
        ] {
            assert!(matches!(output, Err(super::AdapterError::Upstream(_))));
        }
    }

    #[test]
    fn non_stream_chat_incomplete_response_omits_partial_tool_calls() {
        let body = serde_json::to_vec(&json!({
            "status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},
            "output":[
                {"type":"message","content":[{"type":"output_text","text":"Checking."}]},
                {"type":"function_call","id":"fc_one","call_id":"call_one",
                 "name":"inspect","arguments":"{\"path\":","status":"incomplete"}
            ]
        }))
        .unwrap();
        let converted = super::responses_response_to_chat(&body, "m").unwrap();
        let output: serde_json::Value = serde_json::from_slice(&converted).unwrap();

        assert_eq!(output["choices"][0]["finish_reason"], "length");
        assert_eq!(output["choices"][0]["message"]["content"], "Checking.");
        assert!(output["choices"][0]["message"].get("tool_calls").is_none());
    }

    #[test]
    fn responses_refusal_never_completes_a_previously_started_tool() {
        use super::{AdapterKind, AdapterStreamConverter};
        for adapter in [
            AdapterKind::ChatToResponses,
            AdapterKind::AnthropicToResponses,
        ] {
            let mut converter = AdapterStreamConverter::for_kind(adapter, "m".into());
            let tool = json!({"type":"response.output_item.added","output_index":0,"item":{
                "type":"function_call","id":"fc_fixture","call_id":"call_fixture","name":"fixture"
            }});
            let prior = converter
                .push(format!("data: {tool}\n\n").as_bytes())
                .unwrap();
            assert!(std::str::from_utf8(&prior)
                .unwrap()
                .contains("call_fixture"));

            let refusal = json!({"type":"response.refusal.delta","output_index":1,
                "content_index":0,"delta":"Unable to help."});
            let tail = converter
                .push(format!("data: {refusal}\n\n").as_bytes())
                .unwrap();
            let tail = std::str::from_utf8(&tail).unwrap();
            assert!(tail.contains("Unable to help."));
            assert!(tail.contains("\"error\""));
            assert!(!tail.contains("message_stop"));
            assert!(!tail.contains("content_block_stop"));
            assert!(!tail.contains("\"finish_reason\":\"tool_calls\""));
            assert!(converter.is_terminal());
            assert!(converter.upstream_failed());
        }
    }

    #[test]
    fn responses_refusal_rejects_a_conflicting_final_snapshot() {
        use super::{AdapterKind, AdapterStreamConverter};
        for adapter in [
            AdapterKind::ChatToResponses,
            AdapterKind::AnthropicToResponses,
        ] {
            let mut converter = AdapterStreamConverter::for_kind(adapter, "m".into());
            let delta = json!({"type":"response.refusal.delta","output_index":0,
                "content_index":0,"delta":"Unable"});
            let emitted = converter
                .push(format!("data: {delta}\n\n").as_bytes())
                .unwrap();
            assert!(std::str::from_utf8(&emitted).unwrap().contains("Unable"));
            let snapshot = json!({"type":"response.refusal.done","output_index":0,
                "content_index":0,"refusal":"Cannot help."});
            assert!(converter
                .push(format!("data: {snapshot}\n\n").as_bytes())
                .is_err());
            let tail = converter.finish().unwrap();
            assert!(!std::str::from_utf8(&tail).unwrap().contains("Cannot help."));
            assert!(converter.upstream_failed());
        }
    }

    #[test]
    fn responses_text_snapshots_resume_without_duplicate_deltas() {
        use super::{AdapterKind, AdapterStreamConverter};
        for adapter in [
            AdapterKind::ChatToResponses,
            AdapterKind::AnthropicToResponses,
        ] {
            let mut converter = AdapterStreamConverter::for_kind(adapter, "m".into());
            let mut push = |data: serde_json::Value| {
                let out = converter
                    .push(format!("data: {data}\n\n").as_bytes())
                    .unwrap();
                String::from_utf8(out).unwrap()
            };
            let initial = push(json!({"type":"response.output_text.delta","output_index":1,
                "content_index":0,"delta":"first prefix"}));
            assert!(initial.contains("first prefix"));
            let done = push(json!({"type":"response.output_text.done","output_index":1,
                "content_index":0,"text":"first prefix unseen suffix"}));
            assert!(done.contains(" unseen suffix"), "{adapter:?}: {done}");
            assert!(!done.contains("first prefix"));

            let message = json!({"type":"message","role":"assistant","content":[
                {"type":"output_text","text":"first prefix unseen suffix"}
            ]});
            let repeated = push(json!({"type":"response.output_item.done","output_index":1,
                "item":message}));
            assert!(!repeated.contains("unseen suffix"));

            let terminal = push(json!({"type":"response.completed","response":{"output":[
                {"type":"reasoning","summary":[]}, message,
                {"type":"message","role":"assistant","content":[
                    {"type":"output_text","text":"terminal only"}
                ]}
            ]}}));
            assert!(terminal.contains("terminal only"));
            assert!(!terminal.contains("unseen suffix"));
            assert!(converter.is_terminal());
            assert!(!converter.upstream_failed());
        }
    }

    #[test]
    fn responses_indexless_text_deltas_are_not_duplicated_by_a_later_snapshot() {
        use super::{AdapterKind, AdapterStreamConverter};
        for adapter in [
            AdapterKind::ChatToResponses,
            AdapterKind::AnthropicToResponses,
        ] {
            let mut converter = AdapterStreamConverter::for_kind(adapter, "m".into());
            let delta = json!({"type":"response.output_text.delta","delta":"visible text"});
            let output = converter
                .push(format!("data: {delta}\n\n").as_bytes())
                .unwrap();
            assert!(String::from_utf8(output).unwrap().contains("visible text"));
            let terminal = json!({"type":"response.completed","response":{"output":[
                {"type":"reasoning","summary":[]},
                {"type":"message","content":[{"type":"output_text","text":"visible text"}]}
            ]}});
            let output = converter
                .push(format!("data: {terminal}\n\n").as_bytes())
                .unwrap();
            assert!(!String::from_utf8(output).unwrap().contains("visible text"));
            assert!(converter.is_terminal());
            assert!(!converter.upstream_failed());
        }
    }

    #[test]
    fn anthropic_text_part_limit_still_applies_after_an_indexless_delta() {
        use super::{AdapterKind, AdapterStreamConverter};
        let mut converter =
            AdapterStreamConverter::for_kind(AdapterKind::AnthropicToResponses, "m".into());
        let legacy = json!({"type":"response.output_text.delta","delta":"visible text"});
        assert!(converter
            .push(format!("data: {legacy}\n\n").as_bytes())
            .is_ok());
        for output_index in 0..1023 {
            let delta = json!({"type":"response.output_text.delta","output_index":output_index,
                "content_index":0,"delta":"indexed text"});
            assert!(converter
                .push(format!("data: {delta}\n\n").as_bytes())
                .is_ok());
        }
        let overflow = json!({"type":"response.output_text.delta","output_index":1023,
            "content_index":0,"delta":"overflow"});
        assert!(converter
            .push(format!("data: {overflow}\n\n").as_bytes())
            .is_err());
    }

    #[test]
    fn responses_text_snapshot_cannot_extend_a_finished_part() {
        use super::{AdapterKind, AdapterStreamConverter};
        for adapter in [
            AdapterKind::ChatToResponses,
            AdapterKind::AnthropicToResponses,
        ] {
            let mut converter = AdapterStreamConverter::for_kind(adapter, "m".into());
            let done = json!({"type":"response.output_text.done","output_index":0,
                "content_index":0,"text":"Final."});
            let output = converter
                .push(format!("data: {done}\n\n").as_bytes())
                .unwrap();
            assert!(String::from_utf8(output).unwrap().contains("Final."));

            let terminal = json!({"type":"response.completed","response":{"output":[
                {"type":"message","content":[{"type":"output_text","text":"Final. Changed."}]}
            ]}});
            assert!(converter
                .push(format!("data: {terminal}\n\n").as_bytes())
                .is_err());
            let tail = String::from_utf8(converter.finish().unwrap()).unwrap();
            assert!(!tail.contains("Changed."));
            assert!(converter.upstream_failed());
        }
    }

    #[test]
    fn anthropic_terminal_text_and_tool_calls_keep_snapshot_order() {
        use super::{AdapterKind, AdapterStreamConverter};
        let output = json!({"type":"response.completed","response":{"output":[
            {"type":"message","role":"assistant","content":[
                {"type":"output_text","text":"Before."}, {"type":"output_text","text":"Also before."}
            ]},
            {"type":"function_call","id":"fc_fixture","call_id":"call_fixture",
             "name":"inspect","arguments":"{}","status":"completed"},
            {"type":"message","role":"assistant","content":[
                {"type":"output_text","text":"After."}
            ]},
            {"type":"function_call","id":"fc_other","call_id":"call_other",
             "name":"summarize","arguments":"{}","status":"completed"}
        ]}});
        for streamed_prefix in [false, true] {
            let mut converter =
                AdapterStreamConverter::for_kind(AdapterKind::AnthropicToResponses, "m".into());
            let mut wire = Vec::new();
            if streamed_prefix {
                let delta = json!({"type":"response.output_text.delta","output_index":0,
                    "content_index":0,"delta":"Be"});
                wire.extend(
                    converter
                        .push(format!("data: {delta}\n\n").as_bytes())
                        .unwrap(),
                );
            }
            wire.extend(
                converter
                    .push(format!("data: {output}\n\n").as_bytes())
                    .unwrap(),
            );
            let wire = String::from_utf8(wire).unwrap();
            let mut previous = 0;
            for expected in [
                if streamed_prefix { "fore." } else { "Before." },
                "Also before.",
                "call_fixture",
                "After.",
                "call_other",
            ] {
                let position = wire
                    .find(expected)
                    .unwrap_or_else(|| panic!("{expected}: {wire}"));
                assert!(position > previous, "{wire}");
                previous = position;
            }
            // SDK 的内容块回调按最后开启的 block 消费结束事件。
            let lifecycle: Vec<(String, u64)> = wire
                .lines()
                .filter_map(|line| line.strip_prefix("data: "))
                .map(|data| serde_json::from_str::<serde_json::Value>(data).unwrap())
                .filter_map(|event| {
                    let kind = event["type"].as_str()?.strip_prefix("content_block_")?;
                    Some((kind.to_owned(), event["index"].as_u64()?))
                })
                .collect();
            let mut expected: Vec<_> = (0..5)
                .flat_map(|index| ["start", "delta", "stop"].map(|event| (event.to_owned(), index)))
                .collect();
            if streamed_prefix {
                expected.insert(2, ("delta".to_owned(), 0));
            }
            assert_eq!(lifecycle, expected);
            assert!(converter.is_terminal());
            assert!(!converter.upstream_failed());
        }
    }

    #[test]
    fn responses_terminal_output_recovers_tools_before_success() {
        use super::{AdapterKind, AdapterStreamConverter};
        for adapter in [
            AdapterKind::ChatToResponses,
            AdapterKind::AnthropicToResponses,
        ] {
            let mut converter = AdapterStreamConverter::for_kind(adapter, "kaya/m".into());
            let tool = json!({
                "type": "function_call", "id": "fc_first", "call_id": "call_first",
                "name": "first", "arguments": "{\"a\":1}", "status": "completed",
            });
            let title = json!({
                "type": "response.completed", "response": {"output": [tool]},
            });
            let output = converter
                .push(format!("data: {title}\n\n").as_bytes())
                .unwrap();
            let output = String::from_utf8(output).unwrap();
            assert!(output.contains("call_first"), "{adapter:?}: {output}");
            assert!(output.contains("{\\\"a\\\":1}"), "{adapter:?}: {output}");
            assert!(converter.is_terminal());
            assert!(!converter.upstream_failed());
        }
    }

    #[test]
    fn incomplete_terminal_overrules_prior_tool_arguments_done() {
        use super::{AdapterKind, AdapterStreamConverter};
        let mut converter =
            AdapterStreamConverter::for_kind(AdapterKind::AnthropicToResponses, "kaya/m".into());
        let tool = json!({
            "type":"function_call","id":"fc_first","call_id":"call_first","name":"first",
            "arguments":"{}","status":"incomplete"
        });
        for payload in [
            json!({"type":"response.output_item.added","output_index":0,"item":tool}),
            json!({"type":"response.function_call_arguments.done","item_id":"fc_first","arguments":"{}"}),
        ] {
            assert!(converter
                .push(format!("data: {payload}\n\n").as_bytes())
                .is_ok());
        }
        let payload = json!({"type":"response.incomplete","response":{"output":[tool]}});
        assert!(converter
            .push(format!("data: {payload}\n\n").as_bytes())
            .is_err());
        let tail = String::from_utf8(converter.finish().unwrap()).unwrap();
        assert!(tail.contains("event: error"));
        assert!(!tail.contains("content_block_stop"));
    }

    #[test]
    fn responses_partial_tool_arguments_cannot_complete() {
        use super::{AdapterKind, AdapterStreamConverter};
        for (adapter, terminal, delta) in [
            (
                AdapterKind::ChatToResponses,
                "response.completed",
                "{\"a\":",
            ),
            (
                AdapterKind::AnthropicToResponses,
                "response.completed",
                "{\"a\":",
            ),
            (
                AdapterKind::AnthropicToResponses,
                "response.incomplete",
                "{\"a\":",
            ),
            (
                AdapterKind::AnthropicToResponses,
                "response.incomplete",
                "{}",
            ),
        ] {
            let mut converter = AdapterStreamConverter::for_kind(adapter, "kaya/m".into());
            for payload in [
                json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","id":"fc_first","call_id":"call_first","name":"first"}}),
                json!({"type":"response.function_call_arguments.delta","item_id":"fc_first","delta":delta}),
            ] {
                assert!(converter
                    .push(format!("data: {payload}\n\n").as_bytes())
                    .is_ok());
            }
            let close = json!({"type":terminal,"response":{}});
            assert!(converter
                .push(format!("data: {close}\n\n").as_bytes())
                .is_err());
            let tail = String::from_utf8(converter.finish().unwrap()).unwrap();
            assert!(converter.upstream_failed());
            assert!(tail.contains("\"error\""), "{adapter:?}: {tail}");
            assert!(!tail.contains("content_block_stop"), "{tail}");
            assert!(!tail.contains("finish_reason"), "{tail}");
        }
    }

    #[test]
    fn responses_tool_argument_completion_recovers_only_the_unseen_suffix() {
        use super::{AdapterKind, AdapterStreamConverter};
        for adapter in [
            AdapterKind::ChatToResponses,
            AdapterKind::AnthropicToResponses,
        ] {
            let mut c = AdapterStreamConverter::for_kind(adapter, "kaya/m".into());
            let mut feed =
                |data: serde_json::Value| c.push(format!("data: {data}\n\n").as_bytes()).unwrap();
            feed(
                json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","id":"fc_first","call_id":"call_first","name":"first"}}),
            );
            feed(
                json!({"type":"response.output_item.added","output_index":1,"item":{"type":"function_call","id":"fc_second","call_id":"call_second","name":"second"}}),
            );
            let first_delta = feed(
                json!({"type":"response.function_call_arguments.delta","item_id":"fc_first","delta":"{\"a\":"}),
            );
            assert!(!first_delta.is_empty(), "增量应及时交付");
            let recovered = feed(
                json!({"type":"response.function_call_arguments.done","item_id":"fc_first","arguments":"{\"a\":1}"}),
            );
            let recovered = String::from_utf8(recovered).unwrap();
            let deltas: Vec<serde_json::Value> = recovered
                .lines()
                .filter_map(|line| line.strip_prefix("data: "))
                .map(|data| serde_json::from_str(data).unwrap())
                .collect();
            assert_eq!(deltas.len(), 1, "{adapter:?}: {recovered}");
            match adapter {
                AdapterKind::ChatToResponses => {
                    assert_eq!(
                        deltas[0]["choices"][0]["delta"]["tool_calls"][0]["index"],
                        0
                    );
                    assert_eq!(
                        deltas[0]["choices"][0]["delta"]["tool_calls"][0]["function"]["arguments"],
                        "1}"
                    );
                }
                AdapterKind::AnthropicToResponses => {
                    assert_eq!(deltas[0]["index"], 0);
                    assert_eq!(deltas[0]["delta"]["partial_json"], "1}");
                }
                _ => unreachable!(),
            }
            let repeated = feed(
                json!({"type":"response.output_item.done","output_index":0,"item":{"type":"function_call","id":"fc_first","call_id":"call_first","name":"first","arguments":"{\"a\":1}"}}),
            );
            assert!(repeated.is_empty(), "同一完整参数不能重发");
            let only_done = feed(
                json!({"type":"response.output_item.done","output_index":1,"item":{"type":"function_call","id":"fc_second","call_id":"call_second","name":"second","arguments":"{\"b\":2}"}}),
            );
            assert!(String::from_utf8_lossy(&only_done).contains("{\\\"b\\\":2}"));
        }
    }

    /// 2026-10-28(收尾):只把明确的失败终止态当失败;`completed` /
    /// `incomplete`(截断)/ 缺字段 / 非 JSON 都不得误判(误判会把正常回复
    /// 打成 502)。
    #[test]
    fn responses_body_failed_only_for_terminal_failures() {
        let encode = |v: serde_json::Value| serde_json::to_vec(&v).unwrap();
        assert!(responses_body_failed(&encode(json!({"status": "failed"}))));
        assert!(responses_body_failed(&encode(
            json!({"status": "cancelled"})
        )));
        assert!(!responses_body_failed(&encode(
            json!({"status": "completed", "output": []})
        )));
        assert!(!responses_body_failed(&encode(
            json!({"status": "incomplete", "output": []})
        )));
        assert!(!responses_body_failed(&encode(json!({"output": []}))));
        assert!(!responses_body_failed(&encode(json!({"status": 1}))));
        assert!(!responses_body_failed(b"not json"));
        assert!(!responses_body_failed(b"[]"));
    }

    #[test]
    fn chatgpt_native_reasoning_content_is_cleared_without_losing_history() {
        let body = serde_json::to_vec(&json!({
            "input": [
                {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "keep"}]},
                {"type": "reasoning", "summary": [{"type": "summary_text", "text": "summary"}], "content": [{"type": "reasoning_text", "text": "plain"}], "encrypted_content": "encrypted"},
                {"type": "reasoning", "content": []},
                {"type": "function_call", "call_id": "call-1", "name": "tool", "arguments": "{}"}
            ]
        }))
        .unwrap();
        let normalized = normalize_chatgpt_native_responses_request(
            body.clone(),
            Some(UpstreamFlavor::ChatgptResponses),
        );
        let value: serde_json::Value = serde_json::from_slice(&normalized).unwrap();
        assert_eq!(
            value["input"][0],
            json!({"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "keep"}]})
        );
        assert_eq!(value["input"][1]["content"], serde_json::Value::Null);
        assert_eq!(value["input"][1]["summary"][0]["text"], "summary");
        assert_eq!(value["input"][1]["encrypted_content"], "encrypted");
        assert_eq!(value["input"][2]["content"], json!([]));
        assert_eq!(value["input"][3]["type"], "function_call");
        assert_eq!(
            normalize_chatgpt_native_responses_request(
                normalized,
                Some(UpstreamFlavor::ChatgptResponses)
            ),
            normalize_chatgpt_native_responses_request(
                body.clone(),
                Some(UpstreamFlavor::ChatgptResponses)
            )
        );
        assert_eq!(
            normalize_chatgpt_native_responses_request(body.clone(), None),
            body,
            "普通 Responses 供应商不得被改写"
        );
    }
}
