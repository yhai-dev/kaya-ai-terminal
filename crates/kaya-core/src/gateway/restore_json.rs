//! 响应载体恢复:外层 JSON 字符串先解码,工具参数的内层 JSON 再独立转义。
//! SSE 文本与参数流按协议身份隔离滑窗,只暂留可能跨事件的尾部及其
//! 顺序后缀;超限终止恢复,由 server 发既有上游错误终帧,不伪造成功结束。

use super::{append_output, BoundedSizeWriter, TokenRestorer};
use crate::gateway::schema::SchemaContext;
use serde_json::Value;
use std::collections::{HashMap, HashSet, VecDeque};

const MAX_PENDING_BYTES: usize = 1024 * 1024;
const MAX_PENDING_EVENTS: usize = 1024;
const MAX_ACTIVE_STREAMS: usize = 256;

struct BoundedJsonWriter<'a> {
    bytes: &'a mut Vec<u8>,
    limit: Option<usize>,
}

impl std::io::Write for BoundedJsonWriter<'_> {
    fn write(&mut self, chunk: &[u8]) -> std::io::Result<usize> {
        if append_output(self.bytes, chunk, self.limit) {
            Ok(chunk.len())
        } else {
            Err(std::io::Error::other(
                "restored response exceeds its budget",
            ))
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// 内层 JSON 参数已具备自己的引号，只编码真值的字符串内容。
struct StringContents;

impl serde_json::ser::Formatter for StringContents {
    fn begin_string<W: std::io::Write + ?Sized>(&mut self, _: &mut W) -> std::io::Result<()> {
        Ok(())
    }

    fn end_string<W: std::io::Write + ?Sized>(&mut self, _: &mut W) -> std::io::Result<()> {
        Ok(())
    }
}

fn write_string_contents(writer: impl std::io::Write, text: &str) -> serde_json::Result<()> {
    let mut serializer = serde_json::Serializer::with_formatter(writer, StringContents);
    serde::Serialize::serialize(text, &mut serializer)
}

pub(super) fn append_string_contents(
    bytes: &mut Vec<u8>,
    text: &str,
    limit: Option<usize>,
) -> bool {
    write_string_contents(BoundedJsonWriter { bytes, limit }, text).is_ok()
}

/// 由协议对象的位置传递语境,不能靠任意业务对象中的同名 key/type 豁免。
#[derive(Clone, Copy)]
enum Context {
    Unknown,
    Business,
    Chat,
    Choices,
    Choice,
    ChatMessage,
    ChatAudio,
    ToolCalls,
    ToolCall,
    ToolDefinitions,
    ToolDefinition,
    Function,
    AnthropicMessage,
    Blocks,
    Block,
    AnthropicEvent,
    BlockDelta,
    MessageDelta,
    Responses,
    Items,
    Item,
    Parts,
    Part,
    ResponsesEvent,
    Error,
    Details,
    Source,
    TextConfig,
    Format,
    Schema(SchemaContext),
}

impl Context {
    fn from_schema(schema: SchemaContext) -> Self {
        match schema {
            SchemaContext::Unknown => Self::Unknown,
            SchemaContext::Business => Self::Business,
            _ => Self::Schema(schema),
        }
    }

    fn root(value: &Value) -> Self {
        let kind = value["type"].as_str().unwrap_or("");
        if value.get("choices").is_some() {
            Self::Chat
        } else if kind.starts_with("response.") {
            Self::ResponsesEvent
        } else if kind == "error" {
            Self::Error
        } else if value.get("output").is_some() || value["object"] == "response" {
            Self::Responses
        } else if matches!(
            kind,
            "message_start"
                | "message_delta"
                | "message_stop"
                | "content_block_start"
                | "content_block_delta"
                | "content_block_stop"
                | "ping"
        ) {
            Self::AnthropicEvent
        } else if kind == "message" || value.get("content").is_some() {
            Self::AnthropicMessage
        } else {
            Self::Unknown
        }
    }

    fn element(self) -> Self {
        match self {
            Self::Choices => Self::Choice,
            Self::ToolCalls => Self::ToolCall,
            Self::ToolDefinitions => Self::ToolDefinition,
            Self::Blocks => Self::Block,
            Self::Items => Self::Item,
            Self::Parts => Self::Part,
            Self::Business => Self::Business,
            Self::Schema(schema) => Self::from_schema(schema.element()),
            _ => Self::Unknown,
        }
    }

    fn child(self, kind: &str, key: &str) -> Self {
        match (self, key) {
            (Self::Business, _) => Self::Business,
            (Self::Schema(schema), _) => Self::from_schema(schema.child(key)),
            (Self::Chat, "choices") => Self::Choices,
            (Self::Choice, "message" | "delta") => Self::ChatMessage,
            (Self::ChatMessage, "tool_calls") => Self::ToolCalls,
            (Self::ChatMessage, "function_call") | (Self::ToolCall, "function") => Self::Function,
            (Self::ChatMessage, "content") => Self::Parts,
            (Self::ChatMessage, "audio") => Self::ChatAudio,
            (Self::AnthropicMessage, "content") => Self::Blocks,
            (Self::Block, "input") if matches!(kind, "tool_use" | "server_tool_use") => {
                Self::Business
            }
            (Self::Block, "content") if kind == "tool_result" => Self::Blocks,
            (Self::AnthropicEvent, "message") if kind == "message_start" => Self::AnthropicMessage,
            (Self::AnthropicEvent, "content_block") if kind == "content_block_start" => Self::Block,
            (Self::AnthropicEvent, "delta") if kind == "content_block_delta" => Self::BlockDelta,
            (Self::AnthropicEvent, "delta") if kind == "message_delta" => Self::MessageDelta,
            (Self::Responses, "output") => Self::Items,
            (Self::Responses, "metadata") => Self::Business,
            (Self::Responses, "incomplete_details") => Self::Details,
            (Self::Responses, "text") => Self::TextConfig,
            (Self::Responses, "tool_choice") => Self::Function,
            (Self::Responses, "tools") => Self::ToolDefinitions,
            (Self::TextConfig, "format") => Self::Format,
            (Self::Format, "schema") if kind == "json_schema" => Self::Schema(SchemaContext::Node),
            (Self::ToolDefinition, "parameters") if kind == "function" => {
                Self::Schema(SchemaContext::Node)
            }
            (Self::Item, "content" | "summary") => Self::Parts,
            (Self::Item, "input" | "output" | "result") => Self::Business,
            (Self::ResponsesEvent, "response") => Self::Responses,
            (Self::ResponsesEvent, "item") => Self::Item,
            (Self::ResponsesEvent, "part" | "content_part") => Self::Part,
            (Self::Block | Self::Part, "source" | "image_url")
                if matches!(
                    kind,
                    "image" | "image_url" | "input_image" | "audio" | "output_audio"
                ) =>
            {
                Self::Source
            }
            (
                Self::Chat
                | Self::AnthropicEvent
                | Self::Responses
                | Self::ResponsesEvent
                | Self::Error,
                "error",
            ) => Self::Error,
            _ => Self::Unknown,
        }
    }

    fn opaque(self, kind: &str, key: &str) -> bool {
        let fields: &[&str] = match self {
            Self::Chat => &[
                "id",
                "object",
                "model",
                "system_fingerprint",
                "service_tier",
            ],
            Self::Choice => &["finish_reason"],
            Self::ChatMessage => &["role", "tool_call_id", "name"],
            Self::ChatAudio => &["id", "data"],
            Self::ToolCall => &["id", "type", "name"],
            Self::ToolDefinition => &["type", "name"],
            Self::Function => &["type", "name"],
            Self::AnthropicMessage => &[
                "id",
                "type",
                "model",
                "role",
                "stop_reason",
                "stop_sequence",
            ],
            Self::Block => match kind {
                "thinking" => &["type", "thinking", "signature"],
                "redacted_thinking" => &["type", "data"],
                "tool_use" | "server_tool_use" => &["type", "id", "name"],
                "tool_result" => &["type", "tool_use_id"],
                _ => &["type"],
            },
            Self::AnthropicEvent => &["type"],
            Self::BlockDelta => match kind {
                "thinking_delta" => &["type", "thinking"],
                "signature_delta" => &["type", "signature"],
                _ => &["type"],
            },
            Self::MessageDelta => &["stop_reason", "stop_sequence"],
            Self::Responses => &[
                "id",
                "object",
                "model",
                "status",
                "service_tier",
                "tool_choice",
                "truncation",
            ],
            Self::Item if kind == "reasoning" => &["id", "type", "status", "encrypted_content"],
            Self::Item if kind == "compaction" => {
                &["id", "type", "encrypted_content", "created_by"]
            }
            Self::Item if kind == "context_compaction" => &["id", "type", "encrypted_content"],
            Self::Item if kind == "message" => &["id", "type", "status", "role"],
            Self::Item if matches!(kind, "function_call" | "custom_tool_call") => {
                &["id", "type", "status", "call_id", "name"]
            }
            Self::Item if matches!(kind, "function_call_output" | "custom_tool_call_output") => {
                &["id", "type", "status", "call_id"]
            }
            Self::Item => &["id", "type", "status"],
            Self::Part => match kind {
                "image" | "image_url" | "input_image" | "audio" | "output_audio" => {
                    &["type", "data", "url", "image_url"]
                }
                _ => &["type"],
            },
            Self::ResponsesEvent if kind == "response.audio.delta" => {
                &["type", "item_id", "response_id", "delta"]
            }
            Self::ResponsesEvent => &["type", "item_id", "response_id", "name"],
            Self::Error => &["type", "code", "param"],
            Self::Details => &["reason"],
            Self::Source => &["type", "media_type", "data", "url"],
            Self::Format => &["type", "name"],
            _ => &[],
        };
        fields.contains(&key)
    }

    fn arguments(self, kind: &str, key: &str) -> bool {
        matches!((self, key), (Self::Function, "arguments"))
            || matches!(
                (self, kind, key),
                (Self::Item, "function_call", "arguments")
                    | (
                        Self::ResponsesEvent,
                        "response.function_call_arguments.done",
                        "arguments"
                    )
                    | (Self::BlockDelta, "input_json_delta", "partial_json")
            )
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum ChannelKey {
    Chat(u64, u64),
    ChatLegacy(u64),
    ChatText(u64, TextKind),
    Responses(String, u64),
    ResponsesCustom(String, u64),
    ResponsesText(String, u64, u64, TextKind),
    Anthropic(u64),
    AnthropicText(u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum TextKind {
    Content,
    AudioTranscript,
    Refusal,
    Reasoning,
    ReasoningSummary,
}

impl ChannelKey {
    fn plain_text(&self) -> bool {
        matches!(
            self,
            Self::ChatText(..)
                | Self::ResponsesText(..)
                | Self::AnthropicText(_)
                | Self::ResponsesCustom(..)
        )
    }
}

struct Channel {
    restorer: TokenRestorer,
    /// 字节滑窗可在 UTF-8 字符中间吐出,JSON 标量只接收完整字符。
    utf8_tail: Vec<u8>,
    waiting_event: Option<(u64, String)>,
    syntax: ArgumentSyntax,
}

/// 仅跟踪对象/数组的闭合,不替代 JSON 解析器或为截断参数补括号。
/// 闭合后即可释放最后一个 delta,不必等整个模型响应结束。
#[derive(Default)]
struct ArgumentSyntax {
    depth: usize,
    started: bool,
    quoted: bool,
    escaped: bool,
    complete: bool,
}

impl ArgumentSyntax {
    fn feed(&mut self, text: &str) {
        for byte in text.bytes() {
            if self.quoted {
                if self.escaped {
                    self.escaped = false;
                } else if byte == b'\\' {
                    self.escaped = true;
                } else if byte == b'"' {
                    self.quoted = false;
                }
                continue;
            }
            match byte {
                b'"' => self.quoted = true,
                b'{' | b'[' => {
                    self.started = true;
                    self.depth += 1;
                }
                b'}' | b']' if self.depth > 0 => {
                    self.depth -= 1;
                    self.complete = self.started && self.depth == 0;
                }
                _ => {}
            }
        }
    }
}

impl Channel {
    fn text(&mut self, mut bytes: Vec<u8>) -> String {
        let mut all = std::mem::take(&mut self.utf8_tail);
        all.append(&mut bytes);
        let valid = match std::str::from_utf8(&all) {
            Ok(_) => all.len(),
            Err(error) => {
                debug_assert!(error.error_len().is_none(), "参数流输入为已解码 UTF-8");
                error.valid_up_to()
            }
        };
        self.utf8_tail = all.split_off(valid);
        String::from_utf8(all).expect("已取完整 UTF-8 前缀")
    }
}

struct Event {
    id: u64,
    raw: Vec<u8>,
    value: Option<Value>,
    waiting: usize,
    memory: usize,
    counts: Vec<(String, u64)>,
}

/// SSE 的 CR、LF 与 CRLF 都是行结束符；保留结束符供原样转发。
fn sse_lines(mut raw: &[u8]) -> impl Iterator<Item = &[u8]> {
    std::iter::from_fn(move || {
        if raw.is_empty() {
            return None;
        }
        let end = raw.iter().position(|b| matches!(b, b'\r' | b'\n'));
        let len = match end {
            Some(at) if raw[at] == b'\r' && raw.get(at + 1) == Some(&b'\n') => at + 2,
            Some(at) => at + 1,
            None => raw.len(),
        };
        let (line, rest) = raw.split_at(len);
        raw = rest;
        Some(line)
    })
}

fn sse_line_content(line: &[u8]) -> &[u8] {
    line.strip_suffix(b"\r\n")
        .or_else(|| line.strip_suffix(b"\r"))
        .or_else(|| line.strip_suffix(b"\n"))
        .unwrap_or(line)
}

impl Event {
    /// 重编码 data 后，事件中除 JSON 之外保留下来的字节数。
    fn render_overhead(&self) -> usize {
        let mut written = false;
        let mut size = 0usize;
        for line in sse_lines(&self.raw) {
            let field = line.strip_prefix(b"\xef\xbb\xbf").unwrap_or(line);
            if field.starts_with(b"data:") {
                if !written {
                    let ending = line.len() - sse_line_content(line).len();
                    size += line.len() - field.len() + b"data: ".len() + ending;
                    written = true;
                }
            } else {
                size += line.len();
            }
        }
        size
    }

    fn render(self) -> Vec<u8> {
        let Some(value) = self.value else {
            return self.raw;
        };
        let data = serde_json::to_vec(&value).expect("JSON Value 可序列化");
        let mut out = Vec::new();
        let mut written = false;
        for line in sse_lines(&self.raw) {
            let field = line.strip_prefix(b"\xef\xbb\xbf").unwrap_or(line);
            if field.starts_with(b"data:") {
                if !written {
                    let ending = &line[sse_line_content(line).len()..];
                    out.extend_from_slice(&line[..line.len() - field.len()]);
                    out.extend_from_slice(b"data: ");
                    out.extend_from_slice(&data);
                    out.extend_from_slice(ending);
                    written = true;
                }
            } else {
                // event/id/retry/注释和空行逐字保留;不改事件类型与终局语义。
                out.extend_from_slice(line);
            }
        }
        out
    }
}

pub(super) struct JsonRestorer {
    plain: TokenRestorer,
    arguments: TokenRestorer,
    /// None=尚无有效字节,true=完整 JSON body,false=SSE。
    json_body: Option<bool>,
    buf: Vec<u8>,
    line_start: usize,
    after_cr: bool,
    cr_ended_frame: bool,
    pending: VecDeque<Event>,
    pending_bytes: usize,
    channels: HashMap<ChannelKey, Channel>,
    next_event: u64,
    response_id: Option<String>,
    restored: HashMap<String, u64>,
    failed: bool,
}

impl JsonRestorer {
    pub(super) fn new(matcher: super::RestoreMatcher) -> Self {
        let plain = TokenRestorer::with_matcher(matcher);
        let arguments = plain.argument_template();
        Self {
            plain,
            arguments,
            json_body: None,
            buf: Vec::new(),
            line_start: 0,
            after_cr: false,
            cr_ended_frame: false,
            pending: VecDeque::new(),
            pending_bytes: 0,
            channels: HashMap::new(),
            next_event: 0,
            response_id: None,
            restored: HashMap::new(),
            failed: false,
        }
    }

    pub(super) fn has_failed(&self) -> bool {
        self.failed
    }

    pub(super) fn set_sse(&mut self) {
        self.json_body = Some(false);
    }

    pub(super) fn take_restored(&mut self) -> Vec<(String, u64)> {
        self.restored.drain().collect()
    }

    fn fail(&mut self) {
        self.failed = true;
        self.buf.clear();
        self.pending.clear();
        self.channels.clear();
        self.pending_bytes = 0;
    }

    fn count(&mut self, counts: Vec<(String, u64)>) {
        for (token, count) in counts {
            *self.restored.entry(token).or_default() += count;
        }
    }

    pub(super) fn feed(&mut self, chunk: &[u8]) -> Vec<u8> {
        if self.failed {
            return Vec::new();
        }
        if self.json_body.is_none() {
            self.json_body = chunk.iter().find(|b| !b.is_ascii_whitespace()).map(|b| {
                matches!(
                    b,
                    b'{' | b'[' | b'"' | b'-' | b'0'..=b'9' | b't' | b'f' | b'n'
                )
            });
        }
        if self.json_body != Some(false) {
            self.buf.extend_from_slice(chunk);
            return Vec::new();
        }
        self.plain.output_limit = Some(MAX_PENDING_BYTES);
        self.arguments.output_limit = Some(MAX_PENDING_BYTES);
        let mut out = Vec::new();
        let mut remaining = chunk;
        while !remaining.is_empty() {
            if self.after_cr {
                self.after_cr = false;
                if remaining[0] == b'\n' {
                    remaining = &remaining[1..];
                    if self.cr_ended_frame {
                        if let Some(event) = self.pending.back_mut() {
                            event.raw.push(b'\n');
                            event.memory += 1;
                            self.pending_bytes += 1;
                            let channel_bytes: usize = self
                                .channels
                                .values()
                                .map(|channel| {
                                    channel.restorer.pending_len()
                                        + channel.restorer.history.len()
                                        + channel.utf8_tail.len()
                                })
                                .sum();
                            if self.pending_bytes.saturating_add(channel_bytes) > MAX_PENDING_BYTES
                            {
                                self.fail();
                                break;
                            }
                        } else {
                            out.push(b'\n');
                        }
                    } else {
                        if self.buf.len() >= MAX_PENDING_BYTES {
                            self.fail();
                            break;
                        }
                        self.buf.push(b'\n');
                        self.line_start += 1;
                    }
                    continue;
                }
            }
            let ending = remaining
                .iter()
                .position(|byte| matches!(byte, b'\r' | b'\n'));
            let mut part_len = ending.map_or(remaining.len(), |index| index + 1);
            let byte = ending.map(|index| remaining[index]);
            let empty_line = ending.is_some_and(|index| self.line_start == self.buf.len() + index);
            let crlf = byte == Some(b'\r') && remaining.get(part_len) == Some(&b'\n');
            if crlf {
                part_len += 1;
            }
            if self.buf.len().saturating_add(part_len) > MAX_PENDING_BYTES {
                self.fail();
                break;
            }
            self.buf.extend_from_slice(&remaining[..part_len]);
            remaining = &remaining[part_len..];
            if byte.is_none() {
                continue;
            }
            self.after_cr = byte == Some(b'\r') && !crlf;
            self.cr_ended_frame = empty_line;
            if empty_line {
                let frame = std::mem::take(&mut self.buf);
                self.line_start = 0;
                self.event(frame, &mut out);
                out.extend(self.drain());
                if self.failed {
                    break;
                }
            } else {
                self.line_start = self.buf.len();
            }
        }
        out
    }

    pub(super) fn finish(&mut self) -> Vec<u8> {
        if self.failed {
            return Vec::new();
        }
        let raw = std::mem::take(&mut self.buf);
        if self.json_body == Some(true) {
            let Ok(value) = serde_json::from_slice::<Value>(&raw) else {
                return raw;
            };
            return self.restore_document(value, None).unwrap_or_default();
        }
        let mut out = Vec::new();
        if !raw.is_empty() {
            self.event(raw, &mut out);
        }
        if !self.failed {
            self.flush(|_| true, &mut out);
            out.extend(self.drain());
        }
        out
    }

    pub(super) fn restore_document(
        &mut self,
        mut value: Value,
        limit: Option<usize>,
    ) -> Option<Vec<u8>> {
        let context = Context::root(&value);
        let mut counts = Vec::new();
        let mut remaining = limit;
        if self
            .walk(
                &mut value,
                "",
                context,
                &HashSet::new(),
                &mut counts,
                &mut remaining,
            )
            .is_err()
        {
            self.fail();
            return None;
        }
        let bytes = if let Some(limit) = limit {
            // 标量预算阻止替换放大；最终编码还要计入转义、键名和结构字符。
            let mut bytes = Vec::new();
            let output = BoundedJsonWriter {
                bytes: &mut bytes,
                limit: Some(limit),
            };
            if serde_json::to_writer(output, &value).is_err() {
                self.fail();
                return None;
            }
            bytes
        } else {
            serde_json::to_vec(&value).expect("JSON Value 可序列化")
        };
        self.count(counts);
        Some(bytes)
    }

    fn event(&mut self, raw: Vec<u8>, out: &mut Vec<u8>) {
        let mut data = Vec::new();
        let mut seen_data = false;
        for line in sse_lines(&raw) {
            let line = sse_line_content(line);
            let line = line.strip_prefix(b"\xef\xbb\xbf").unwrap_or(line);
            if let Some(part) = line.strip_prefix(b"data:") {
                if seen_data {
                    data.push(b'\n');
                }
                seen_data = true;
                data.extend_from_slice(part.strip_prefix(b" ").unwrap_or(part));
            }
        }
        let mut value = serde_json::from_slice::<Value>(&data).ok();
        if data == b"[DONE]" {
            self.flush(|_| true, out);
            out.extend(self.drain());
        }
        if self.failed {
            return;
        }
        let id = self.next_event;
        self.next_event += 1;
        let mut event = Event {
            id,
            memory: raw.len(),
            raw,
            value: None,
            waiting: 0,
            counts: Vec::new(),
        };
        let mut completed = Vec::new();
        let mut remaining = Some(MAX_PENDING_BYTES);
        if let Some(value) = &mut value {
            if let Some(response_id) = response_identity(value) {
                if self
                    .response_id
                    .as_ref()
                    .is_some_and(|old| old != &response_id)
                {
                    self.flush(|_| true, out);
                    out.extend(self.drain());
                    if self.failed {
                        return;
                    }
                }
                self.response_id = Some(response_id);
            }
            let fields = stream_fragments(value);
            let skip: HashSet<String> = fields.iter().map(|(_, path)| path.clone()).collect();
            let mut seen = HashSet::new();
            for (key, pointer) in fields {
                if !seen.insert(key.clone()) {
                    self.fail();
                    return;
                }
                let Some(fragment) = value.pointer(&pointer).and_then(Value::as_str) else {
                    continue;
                };
                let mut channel = if let Some(channel) = self.channels.remove(&key) {
                    if let Some((event, _)) = &channel.waiting_event {
                        if let Some(previous) = self.pending.iter_mut().find(|e| e.id == *event) {
                            previous.waiting -= 1;
                        }
                    }
                    channel
                } else {
                    if self.channels.len() >= MAX_ACTIVE_STREAMS {
                        self.fail();
                        return;
                    }
                    Channel {
                        restorer: if key.plain_text() {
                            self.plain.fresh()
                        } else {
                            self.arguments.fresh()
                        },
                        utf8_tail: Vec::new(),
                        waiting_event: None,
                        syntax: ArgumentSyntax::default(),
                    }
                };
                if !key.plain_text() {
                    channel.syntax.feed(fragment);
                }
                let finished = channel.syntax.complete || stream_finished(value, &key);
                let mut bytes = channel.restorer.feed(fragment.as_bytes());
                if channel.restorer.has_failed() {
                    self.fail();
                    return;
                }
                // 本事件已结束该流时，先结算尾部再计算待决预算。
                // 否则一个可以立即交付的大事件会被误计为排队积压。
                if finished {
                    let tail = channel.restorer.finish();
                    if channel.restorer.has_failed()
                        || !append_output(&mut bytes, &tail, Some(MAX_PENDING_BYTES))
                    {
                        self.fail();
                        return;
                    }
                }
                let text = channel.text(bytes);
                let Some(budget) = remaining
                    .as_mut()
                    .and_then(|budget| budget.checked_sub(text.len()))
                else {
                    self.fail();
                    return;
                };
                remaining = Some(budget);
                event.memory = event.memory.saturating_add(text.len());
                *value.pointer_mut(&pointer).expect("已读取同一路径") = Value::String(text);
                event.counts.extend(channel.restorer.take_restored());
                channel.waiting_event =
                    if channel.restorer.pending_len() == 0 && channel.utf8_tail.is_empty() {
                        None
                    } else {
                        event.waiting += 1;
                        Some((id, pointer))
                    };
                if !finished {
                    self.channels.insert(key, channel);
                }
            }
            let context = Context::root(value);
            if self
                .walk(value, "", context, &skip, &mut event.counts, &mut remaining)
                .is_err()
            {
                self.fail();
                return;
            }
            completed.extend(
                self.channels
                    .keys()
                    .filter(|key| stream_finished(value, key))
                    .cloned(),
            );
            // 终止标记也可能位于与待决片段不同的事件。先释放先前事件，
            // 后续计量才能正确识别本事件是否可立即交付。
            self.flush(|key| completed.contains(key), out);
            if self.failed {
                return;
            }
            out.extend(self.drain());
            // 前序事件均已就绪且本事件没有等待时可立即交付：限制重编码后的
            // 单事件大小，不把短暂共存的 raw/value/输出副本当成排队积压。
            // 仍会排队的事件继续按原有合计预算计数。
            let immediate = event.waiting == 0 && self.pending.iter().all(|e| e.waiting == 0);
            let budget = if immediate {
                MAX_PENDING_BYTES.saturating_sub(event.render_overhead())
            } else {
                MAX_PENDING_BYTES.saturating_sub(self.pending_bytes + event.memory)
            };
            let mut size = BoundedSizeWriter(budget);
            if serde_json::to_writer(&mut size, value).is_err() {
                self.fail();
                return;
            }
            if immediate {
                // 本事件在本轮 drain 前绝不等待，不占用待决队列预算。
                event.memory = 0;
            } else {
                event.memory += budget - size.0;
            }
        }
        event.value = value;
        self.pending_bytes = self.pending_bytes.saturating_add(event.memory);
        self.pending.push_back(event);
        let channel_bytes: usize = self
            .channels
            .values()
            .map(|channel| {
                channel.restorer.pending_len()
                    + channel.restorer.history.len()
                    + channel.utf8_tail.len()
            })
            .sum();
        if self.pending_bytes.saturating_add(channel_bytes) > MAX_PENDING_BYTES
            || self.pending.len() > MAX_PENDING_EVENTS
        {
            self.fail();
        }
    }

    fn flush(&mut self, matches: impl Fn(&ChannelKey) -> bool, out: &mut Vec<u8>) {
        let mut keys: Vec<_> = self
            .channels
            .keys()
            .filter(|key| matches(key))
            .cloned()
            .collect();
        if keys.is_empty() {
            return;
        }
        // 按事件顺序释放，这样可交付的前缀不会被后方尚在等待的流阻塞。
        keys.sort_by_key(|key| {
            self.channels[key]
                .waiting_event
                .as_ref()
                .map_or(u64::MAX, |(id, _)| *id)
        });
        let mut releases = HashMap::<u64, usize>::new();
        for key in &keys {
            if let Some((id, _)) = &self.channels[key].waiting_event {
                *releases.entry(*id).or_default() += 1;
            }
        }
        let last_releasable = self
            .pending
            .iter()
            .take_while(|event| event.waiting <= releases.get(&event.id).copied().unwrap_or(0))
            .last()
            .map(|event| event.id);
        let mut ready_budget = None;
        for key in keys {
            let mut channel = self.channels.remove(&key).expect("键来自本表");
            let bytes = channel.restorer.finish();
            if channel.restorer.has_failed() {
                self.fail();
                return;
            }
            let tail = channel.text(bytes);
            let ready_after = channel
                .waiting_event
                .as_ref()
                .is_some_and(|(id, _)| last_releasable.is_some_and(|last| *id <= last));
            if let Some((event, pointer)) = channel.waiting_event.and_then(|(id, pointer)| {
                self.pending
                    .iter_mut()
                    .find(|e| e.id == id)
                    .map(|event| (event, pointer))
            }) {
                if event
                    .value
                    .as_ref()
                    .and_then(|v| v.pointer(&pointer))
                    .is_some_and(Value::is_string)
                {
                    // 此段之后才加入已计量的 JSON，必须计入外层转义放大。
                    // 若该尾部完成后前缀可交付，此时按该事件
                    // 的重编码大小计量，避免把已就绪事件误当成排队积压。
                    let budget = if ready_after {
                        if let Some((_, budget)) = ready_budget.filter(|(id, _)| *id == event.id) {
                            budget
                        } else {
                            let mut size = BoundedSizeWriter(
                                MAX_PENDING_BYTES.saturating_sub(event.render_overhead()),
                            );
                            if serde_json::to_writer(
                                &mut size,
                                event.value.as_ref().expect("已检查"),
                            )
                            .is_err()
                            {
                                self.fail();
                                return;
                            }
                            size.0
                        }
                    } else {
                        MAX_PENDING_BYTES.saturating_sub(self.pending_bytes)
                    };
                    let mut size = BoundedSizeWriter(budget);
                    if write_string_contents(&mut size, &tail).is_err() {
                        self.fail();
                        return;
                    }
                    if ready_after {
                        ready_budget = Some((event.id, size.0));
                    }
                    let Some(Value::String(text)) =
                        event.value.as_mut().and_then(|v| v.pointer_mut(&pointer))
                    else {
                        unreachable!("已检查同一路径")
                    };
                    text.push_str(&tail);
                    event.memory += budget - size.0;
                    self.pending_bytes += budget - size.0;
                }
                event.counts.extend(channel.restorer.take_restored());
                event.waiting -= 1;
            }
            out.extend(self.drain());
            if self.pending_bytes > MAX_PENDING_BYTES && !ready_after {
                self.fail();
                return;
            }
        }
    }

    fn drain(&mut self) -> Vec<u8> {
        let mut out = Vec::new();
        while self.pending.front().is_some_and(|event| event.waiting == 0) {
            let mut event = self.pending.pop_front().expect("已检查头部");
            self.pending_bytes = self.pending_bytes.saturating_sub(event.memory);
            self.count(std::mem::take(&mut event.counts));
            out.extend(event.render());
        }
        out
    }

    fn scalar(
        &self,
        text: &str,
        arguments: bool,
        counts: &mut Vec<(String, u64)>,
        remaining: &mut Option<usize>,
    ) -> Result<String, ()> {
        let mut restorer = if arguments {
            self.arguments.fresh()
        } else {
            self.plain.fresh()
        };
        let bytes = restorer
            .restore_complete_text(text.as_bytes(), *remaining)
            .ok_or(())?;
        if let Some(budget) = remaining {
            *budget -= bytes.len();
        }
        counts.extend(restorer.take_restored());
        Ok(String::from_utf8(bytes).expect("完整 JSON 标量恢复仍是 UTF-8"))
    }

    fn walk(
        &self,
        value: &mut Value,
        path: &str,
        context: Context,
        skip: &HashSet<String>,
        counts: &mut Vec<(String, u64)>,
        remaining: &mut Option<usize>,
    ) -> Result<(), ()> {
        if skip.contains(path) {
            return Ok(());
        }
        match value {
            Value::String(_) if matches!(context, Context::Schema(schema) if schema.is_structural_string()) =>
                {}
            Value::String(text) => *text = self.scalar(text, false, counts, remaining)?,
            Value::Array(items) => {
                for (index, item) in items.iter_mut().enumerate() {
                    self.walk(
                        item,
                        &format!("{path}/{index}"),
                        context.element(),
                        skip,
                        counts,
                        remaining,
                    )?;
                }
            }
            Value::Object(object) => {
                let kind = object
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let function_call = kind == "function_call"
                    && ["name", "call_id", "arguments"]
                        .iter()
                        .all(|key| object.get(*key).is_some_and(Value::is_string));
                for (key, item) in object.iter_mut() {
                    // opaque 仅保留协议规定的字符串/null;畸形结构继续扫描,
                    // thinking 的额外字段和同名工具业务字段也不享有整块豁免。
                    // Codex function_call 的加密参数是 Vec<String>；仅完整合法的
                    // 字符串数组按原样回传，异常数组整体仍按业务内容恢复。
                    if matches!(context, Context::Item)
                        && function_call
                        && key == "encrypted_function_args"
                        && item
                            .as_array()
                            .is_some_and(|values| values.iter().all(Value::is_string))
                    {
                        continue;
                    }
                    let opaque = context.opaque(&kind, key);
                    if opaque && matches!(item, Value::String(_) | Value::Null) {
                        continue;
                    }
                    let child = format!("{path}/{}", key.replace('~', "~0").replace('/', "~1"));
                    if skip.contains(&child) {
                        continue;
                    }
                    if context.arguments(&kind, key) {
                        if let Value::String(text) = item {
                            *text = self.scalar(text, true, counts, remaining)?;
                            continue;
                        }
                    }
                    self.walk(
                        item,
                        &child,
                        context.child(&kind, key),
                        skip,
                        counts,
                        remaining,
                    )?;
                }
            }
            _ => {}
        }
        Ok(())
    }
}

fn response_identity(value: &Value) -> Option<String> {
    if value.get("choices").is_some() {
        return value["id"].as_str().map(|id| format!("chat:{id}"));
    }
    match value["type"].as_str()? {
        "response.created" => value["response"]["id"]
            .as_str()
            .map(|id| format!("responses:{id}")),
        "message_start" => value["message"]["id"]
            .as_str()
            .map(|id| format!("anthropic:{id}")),
        _ => None,
    }
}

fn responses_key(value: &Value) -> ChannelKey {
    ChannelKey::Responses(
        value["item_id"].as_str().unwrap_or("").to_string(),
        value["output_index"].as_u64().unwrap_or(0),
    )
}

fn custom_key(value: &Value) -> ChannelKey {
    ChannelKey::ResponsesCustom(
        value["item_id"].as_str().unwrap_or("").to_string(),
        value["output_index"].as_u64().unwrap_or(0),
    )
}

fn stream_fragments(value: &Value) -> Vec<(ChannelKey, String)> {
    let mut fields = Vec::new();
    if let Some(choices) = value["choices"].as_array() {
        for (ci, choice) in choices.iter().enumerate() {
            let choice_index = choice["index"].as_u64().unwrap_or(ci as u64);
            for (field, kind) in [
                ("content", TextKind::Content),
                ("refusal", TextKind::Refusal),
                ("reasoning_content", TextKind::Reasoning),
            ] {
                if choice["delta"][field].is_string() {
                    fields.push((
                        ChannelKey::ChatText(choice_index, kind),
                        format!("/choices/{ci}/delta/{field}"),
                    ));
                }
            }
            if choice["delta"]["audio"]["transcript"].is_string() {
                fields.push((
                    ChannelKey::ChatText(choice_index, TextKind::AudioTranscript),
                    format!("/choices/{ci}/delta/audio/transcript"),
                ));
            }
            if let Some(calls) = choice["delta"]["tool_calls"].as_array() {
                for (ti, call) in calls.iter().enumerate() {
                    if call["function"]["arguments"].is_string() {
                        fields.push((
                            ChannelKey::Chat(
                                choice_index,
                                call["index"].as_u64().unwrap_or(ti as u64),
                            ),
                            format!("/choices/{ci}/delta/tool_calls/{ti}/function/arguments"),
                        ));
                    }
                }
            }
            if choice["delta"]["function_call"]["arguments"].is_string() {
                fields.push((
                    ChannelKey::ChatLegacy(choice_index),
                    format!("/choices/{ci}/delta/function_call/arguments"),
                ));
            }
        }
    }
    match value["type"].as_str() {
        Some("response.output_text.delta") if value["delta"].is_string() => fields.push((
            responses_text_key(value, TextKind::Content),
            "/delta".into(),
        )),
        Some("response.refusal.delta") if value["delta"].is_string() => fields.push((
            responses_text_key(value, TextKind::Refusal),
            "/delta".into(),
        )),
        Some("response.reasoning_text.delta") if value["delta"].is_string() => fields.push((
            responses_text_key(value, TextKind::Reasoning),
            "/delta".into(),
        )),
        Some("response.reasoning_summary_text.delta") if value["delta"].is_string() => {
            fields.push((
                responses_text_key(value, TextKind::ReasoningSummary),
                "/delta".into(),
            ))
        }
        Some("response.content_part.added")
            if value["part"]["type"] == "output_text" && value["part"]["text"].is_string() =>
        {
            fields.push((
                responses_text_key(value, TextKind::Content),
                "/part/text".into(),
            ))
        }
        Some("response.content_part.added")
            if value["part"]["type"] == "refusal" && value["part"]["refusal"].is_string() =>
        {
            fields.push((
                responses_text_key(value, TextKind::Refusal),
                "/part/refusal".into(),
            ))
        }
        Some("content_block_start")
            if value["content_block"]["type"] == "text"
                && value["content_block"]["text"].is_string() =>
        {
            fields.push((
                ChannelKey::AnthropicText(value["index"].as_u64().unwrap_or(0)),
                "/content_block/text".into(),
            ))
        }
        Some("content_block_delta")
            if value["delta"]["type"] == "text_delta" && value["delta"]["text"].is_string() =>
        {
            fields.push((
                ChannelKey::AnthropicText(value["index"].as_u64().unwrap_or(0)),
                "/delta/text".into(),
            ))
        }
        Some("response.function_call_arguments.delta") if value["delta"].is_string() => {
            fields.push((responses_key(value), "/delta".into()))
        }
        Some("response.custom_tool_call_input.delta") if value["delta"].is_string() => {
            fields.push((custom_key(value), "/delta".into()))
        }
        Some("content_block_delta")
            if value["delta"]["type"] == "input_json_delta"
                && value["delta"]["partial_json"].is_string() =>
        {
            fields.push((
                ChannelKey::Anthropic(value["index"].as_u64().unwrap_or(0)),
                "/delta/partial_json".into(),
            ))
        }
        _ => {}
    }
    fields
}

fn responses_text_key(value: &Value, kind: TextKind) -> ChannelKey {
    ChannelKey::ResponsesText(
        value["item_id"].as_str().unwrap_or("").to_string(),
        value["output_index"].as_u64().unwrap_or(0),
        value[if kind == TextKind::ReasoningSummary {
            "summary_index"
        } else {
            "content_index"
        }]
        .as_u64()
        .unwrap_or(0),
        kind,
    )
}

fn stream_finished(value: &Value, key: &ChannelKey) -> bool {
    if value.get("error").is_some_and(|error| !error.is_null())
        || matches!(
            value["type"].as_str(),
            Some(
                "response.completed"
                    | "response.failed"
                    | "response.incomplete"
                    | "error"
                    | "message_stop"
            )
        )
    {
        return true;
    }
    match key {
        ChannelKey::Chat(index, _)
        | ChannelKey::ChatLegacy(index)
        | ChannelKey::ChatText(index, _) => value["choices"].as_array().is_some_and(|choices| {
            choices.iter().enumerate().any(|(i, choice)| {
                choice["index"].as_u64().unwrap_or(i as u64) == *index
                    && choice
                        .get("finish_reason")
                        .is_some_and(|reason| !reason.is_null())
            })
        }),
        ChannelKey::Responses(_, _) => {
            value["type"] == "response.function_call_arguments.done" && &responses_key(value) == key
        }
        ChannelKey::ResponsesCustom(_, _) => {
            value["type"] == "response.custom_tool_call_input.done" && &custom_key(value) == key
        }
        ChannelKey::ResponsesText(_, _, _, kind) => {
            let finished = match kind {
                TextKind::AudioTranscript => false,
                TextKind::Content => {
                    value["type"] == "response.output_text.done"
                        || (value["type"] == "response.content_part.done"
                            && value["part"]["type"] == "output_text")
                }
                TextKind::Refusal => {
                    value["type"] == "response.refusal.done"
                        || (value["type"] == "response.content_part.done"
                            && value["part"]["type"] == "refusal")
                }
                TextKind::Reasoning => value["type"] == "response.reasoning_text.done",
                TextKind::ReasoningSummary => {
                    value["type"] == "response.reasoning_summary_text.done"
                }
            };
            finished && &responses_text_key(value, *kind) == key
        }
        ChannelKey::Anthropic(index) | ChannelKey::AnthropicText(index) => {
            value["type"] == "content_block_stop" && value["index"].as_u64().unwrap_or(0) == *index
        }
    }
}

#[cfg(test)]
mod terminal_event_tests {
    use super::{TokenRestorer, MAX_PENDING_EVENTS};

    #[test]
    fn cr_only_terminal_flushes_restored_content_before_eof() {
        let mut restorer = TokenRestorer::new_sse(vec![("kaytok_x".into(), "private".into())]);
        assert!(restorer
            .feed(b"data: {\"choices\":[{\"delta\":{\"content\":\"kaytok_x\"}}]}\r\r")
            .is_empty());
        let out = restorer.feed(b"data: [DONE]\r\r");
        let text = std::str::from_utf8(&out).unwrap();
        assert!(text.contains("\"content\":\"private\""));
        assert!(text.ends_with("data: [DONE]\r\r"));
        assert!(!restorer.has_failed());
        assert!(restorer.finish().is_empty());
    }

    #[test]
    fn mixed_line_endings_and_split_crlf_preserve_order_and_bytes() {
        let mut restorer = TokenRestorer::new_sse(vec![("kaytok_x".into(), "private".into())]);
        let mut out = restorer
            .feed(b": before\r\ndata: {\"choices\":[{\"delta\":{\"content\":\"kaytok_x\"}}]}\r");
        out.extend(restorer.feed(b"\n\r"));
        assert!(out.is_empty());
        out.extend(restorer.feed(b"\n: middle\r\rdata: [DONE]\r"));
        out.extend(restorer.feed(b"\n\r"));
        assert!(std::str::from_utf8(&out)
            .unwrap()
            .contains("\"content\":\"private\""));
        out.extend(restorer.feed(b"\n"));
        out.extend(restorer.finish());
        assert_eq!(
            std::str::from_utf8(&out).unwrap(),
            ": before\r\ndata: {\"choices\":[{\"delta\":{\"content\":\"private\"}}]}\r\n\r\n: middle\r\rdata: [DONE]\r\n\r\n"
        );
        assert!(!restorer.has_failed());
    }

    #[test]
    fn terminal_event_drains_a_full_ready_queue() {
        let mut restorer = TokenRestorer::new_sse(vec![("kaytok_x".into(), "private".into())]);
        let first = b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"kay\"}}]}\n\n";
        assert!(restorer.feed(first).is_empty());
        let queued = b": queued\n\n";
        for _ in 1..MAX_PENDING_EVENTS {
            assert!(restorer.feed(queued).is_empty());
            assert!(!restorer.has_failed());
        }
        let terminal =
            b"data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n";
        let out = restorer.feed(terminal);
        assert!(!restorer.has_failed());
        let text = std::str::from_utf8(&out).unwrap();
        assert!(text.contains("\"content\":\"kay\""));
        assert_eq!(text.matches(": queued\n\n").count(), MAX_PENDING_EVENTS - 1);
        assert!(text.contains("\"finish_reason\":\"stop\""));
    }

    #[test]
    fn terminal_event_releases_expanded_tail_with_ready_queue() {
        let secret = "s".repeat(970_000);
        let mut restorer = TokenRestorer::new_sse(vec![("kaytok_x".into(), secret.clone())]);
        assert!(restorer
            .feed(b"data: {\"choices\":[{\"delta\":{\"content\":\"kaytok_x\"}}]}\n\n")
            .is_empty());
        let queued = format!(": {}\n\n", "q".repeat(100_000));
        assert!(restorer.feed(queued.as_bytes()).is_empty());
        assert!(!restorer.has_failed());
        let terminal = b"data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n";
        let out = restorer.feed(terminal);
        assert!(!restorer.has_failed());
        let text = std::str::from_utf8(&out).unwrap();
        assert!(text.contains(&secret));
        assert!(text.contains(&queued));
        assert!(text.contains("\"finish_reason\":\"stop\""));
    }

    #[test]
    fn terminal_event_releases_multiple_tails_in_one_ready_event() {
        let first = "a".repeat(480_000);
        let second = "b".repeat(480_000);
        let mut restorer = TokenRestorer::new_sse(vec![
            ("kaytok_a".into(), first.clone()),
            ("kaytok_b".into(), second.clone()),
        ]);
        let event = b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"kaytok_a\"}},{\"index\":1,\"delta\":{\"content\":\"kaytok_b\"}}]}\n\n";
        assert!(restorer.feed(event).is_empty());
        let queued = format!(": {}\n\n", "q".repeat(600_000));
        assert!(restorer.feed(queued.as_bytes()).is_empty());
        assert!(!restorer.has_failed());
        let out = restorer.feed(b"data: [DONE]\n\n");
        assert!(!restorer.has_failed());
        let text = std::str::from_utf8(&out).unwrap();
        assert!(text.contains(&first));
        assert!(text.contains(&second));
        assert!(text.contains(&queued));
        assert!(text.ends_with("data: [DONE]\n\n"));
    }

    #[test]
    fn ready_prefix_survives_failure_of_terminal_event() {
        let mut restorer = TokenRestorer::new_sse(vec![
            ("kaytok_x".into(), "secret".into()),
            ("other_token".into(), "s".repeat(200)),
        ]);
        assert!(restorer
            .feed(b"data: {\"choices\":[{\"delta\":{\"content\":\"kay\"}}]}\n\n")
            .is_empty());
        let terminal = serde_json::json!({"model":"x".repeat(1_048_400),"payload":"other_token ","choices":[{"delta":{},"finish_reason":"stop"}]});
        let out = restorer.feed(format!("data: {terminal}\n\n").as_bytes());
        assert!(restorer.has_failed());
        assert!(std::str::from_utf8(&out)
            .unwrap()
            .contains("\"content\":\"kay\""));
    }

    #[test]
    fn terminal_chat_delta_flushes_token_tail_before_pending_budget() {
        for (suffix, expected_suffix, expected_count) in
            [("kay", "kay", 0), ("kaytok_x", "private", 1)]
        {
            let text = format!("{} {suffix}", "z".repeat(400_000));
            let event = serde_json::json!({"choices":[{
                "index":0,"delta":{"content":text},"finish_reason":"stop"
            }]});
            let mut restorer = TokenRestorer::new_sse(vec![("kaytok_x".into(), "private".into())]);
            let output = restorer.feed(format!("data: {event}\n\n").as_bytes());
            assert!(!restorer.has_failed(), "terminal suffix {suffix}");
            let data = std::str::from_utf8(&output)
                .unwrap()
                .strip_prefix("data: ")
                .unwrap()
                .trim_end();
            let value: serde_json::Value = serde_json::from_str(data).unwrap();
            assert_eq!(
                value["choices"][0]["delta"]["content"],
                format!("{} {expected_suffix}", "z".repeat(400_000))
            );
            assert_eq!(
                restorer.take_restored().iter().map(|(_, n)| n).sum::<u64>(),
                expected_count
            );
        }
    }

    #[test]
    fn terminal_chat_event_releases_prior_tail_before_pending_budget() {
        let mut restorer = TokenRestorer::new_sse(vec![("kaytok_x".into(), "private".into())]);
        assert!(restorer
            .feed(b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"kay\"}}]}\n\n")
            .is_empty());
        let body = "z".repeat(400_000);
        let event = serde_json::json!({"choices":[
            {"index":0,"delta":{},"finish_reason":"stop"},
            {"index":1,"delta":{"content":body}}
        ]});
        let output = restorer.feed(format!("data: {event}\n\n").as_bytes());
        assert!(!restorer.has_failed());
        let values: Vec<serde_json::Value> = std::str::from_utf8(&output)
            .unwrap()
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(values.len(), 2);
        assert_eq!(values[0]["choices"][0]["delta"]["content"], "kay");
        assert_eq!(values[1]["choices"][1]["delta"]["content"], body);
        assert!(restorer.take_restored().is_empty());
    }
}
