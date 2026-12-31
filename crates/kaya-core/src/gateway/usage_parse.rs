//! 网关上游响应的 token 用量解析(2026-10-21)。
//!
//! 设计:`docs/superpowers/specs/2026-10-21-token-usage-and-gateway-privacy-stats-design.md`
//! §3.2(e)(网关路径采集点)/ §3.3(agent 维度)/ §3.4(存储)。
//!
//! 用量只读取计数字段(prompt / completion / total tokens)。解析失败或上游未给
//! usage 时返回 None，身份和序号也不进入日志。
//!
//! 同一份行级解析观察 SSE 终局及 Responses 公开身份，不采集错误内容。
//! 转发层据此结算请求、成型断流终帧，上游字节仍走原生透传路径。
//!
//! 协议口径(spec §3.2e):
//! - Anthropic:`message_start.message.usage.input_tokens` +
//!   `message_delta.usage.output_tokens`;
//! - OpenAI Chat:末 chunk 的顶层 `usage`(`prompt_tokens` /
//!   `completion_tokens` / `total_tokens`);
//! - OpenAI Responses:`response.completed.response.usage`
//!   (`input_tokens` / `output_tokens` / `total_tokens`)。
//!
//! 非流式:响应 JSON 顶层的 `usage` 字段(Chat 与 Responses 同形,
//! Anthropic 是 input/output 两态)。

use std::{borrow::Cow, collections::HashMap};

use serde::{Deserialize, Deserializer};
use serde_json::{value::RawValue, Value};

use crate::gateway::pipeline::Protocol;

// 只为提取计数保留单行;超大内容事件跳过,不能让异常上游无换行流撑满内存。
// 2026-11-11:256 KiB → 1 MiB。原生 Responses 直通的 `response.completed`
// 会**回显完整工具表**(工具多时整行可达数百 KiB),旧上限按整行跳过 →
// 这类**完整**行的用量被整段漏记(统计里少一次请求的 token)。1 MiB 与
// 适配流的单事件上限同量级,仍是**有界**上限:超限的行照旧跳过,不让
// 异常上游的无换行流撑爆内存。
const MAX_USAGE_LINE_BYTES: usize = 1024 * 1024;
const MAX_RESPONSES_EVENT_DATA_BYTES: usize = MAX_USAGE_LINE_BYTES;
const MAX_RESPONSES_LINE_BYTES: usize = MAX_RESPONSES_EVENT_DATA_BYTES + b"data: \r\n".len();
/// 协议终帧字节边界之后允许在有界短尾内继续计账的最大字节数（同块余量与后续块共享同一额度）。
pub(super) const MAX_SSE_TRAILING_BYTES: usize = 16 * 1024;
const UTF8_BOM: &[u8] = b"\xef\xbb\xbf";
const MAX_OBSERVED_CHAT_CHOICES: usize = 1024;
const MAX_RESPONSE_METADATA_BYTES: usize = 1024;

/// 网关统一口径的用量三元组(上游协议差异在此收口)。
///
/// `prompt_tokens` = 上游的 input / prompt 侧;`completion_tokens` =
/// 上游的 output / completion 侧;`total_tokens` = 上游给了就用,没给
/// 且两侧齐全时按两侧之和补。
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ParsedUsage {
    pub prompt_tokens: Option<u64>,
    pub completion_tokens: Option<u64>,
    pub total_tokens: Option<u64>,
    pub cached_input_tokens: Option<u64>,
    pub reasoning_tokens: Option<u64>,
}

impl ParsedUsage {
    /// 三项全缺 = 上游没给用量(不记账,不造数)。
    fn is_empty(&self) -> bool {
        self.prompt_tokens.is_none()
            && self.completion_tokens.is_none()
            && self.total_tokens.is_none()
            && self.cached_input_tokens.is_none()
            && self.reasoning_tokens.is_none()
    }

    /// total 缺失且两侧齐全时补和(Anthropic 恒无 total 字段)。
    fn normalize(&mut self) {
        if self.total_tokens.is_none() {
            if let (Some(p), Some(c)) = (self.prompt_tokens, self.completion_tokens) {
                self.total_tokens = Some(p.saturating_add(c));
            }
        }
    }

    pub(super) fn exact_sides_with(self, cached_is_subset: bool) -> Option<(u64, u64)> {
        let (input, output) = (self.prompt_tokens?, self.completion_tokens?);
        let total = input.checked_add(output)?;
        (self.total_tokens == Some(total) && !self.has_conflicting_counts_with(cached_is_subset))
            .then_some((input, output))
    }

    fn has_conflicting_counts_with(self, cached_is_subset: bool) -> bool {
        let (input, output, total) = (
            self.prompt_tokens,
            self.completion_tokens,
            self.total_tokens,
        );
        (cached_is_subset
            && matches!((self.cached_input_tokens, input), (Some(detail), Some(side)) if detail > side))
            || matches!((self.reasoning_tokens, output), (Some(detail), Some(side)) if detail > side)
            || match (input, output, total) {
                (Some(input), Some(output), total) => input
                    .checked_add(output)
                    .is_none_or(|sum| total.is_some_and(|total| total != sum)),
                (Some(side), None, Some(total)) | (None, Some(side), Some(total)) => side > total,
                _ => false,
            }
    }

    pub(super) fn conflicts_with(self, other: Self) -> bool {
        [
            (self.prompt_tokens, other.prompt_tokens),
            (self.completion_tokens, other.completion_tokens),
            (self.total_tokens, other.total_tokens),
            (self.cached_input_tokens, other.cached_input_tokens),
            (self.reasoning_tokens, other.reasoning_tokens),
        ]
        .into_iter()
        .any(|(a, b)| a.zip(b).is_some_and(|(a, b)| a != b))
    }
}

/// 预算结算保留已观测的最大计数。后续帧不能抹掉超额或矛盾的上游证据。
#[derive(Clone, Copy, Default)]
pub(super) struct StreamUsageEvidence {
    observed: ParsedUsage,
    contradictory: bool,
    non_subset_cached: bool,
}

impl StreamUsageEvidence {
    pub(super) fn observe(&mut self, usage: &Value, protocol: Protocol) {
        self.observe_counts(usage, protocol, false);
    }

    fn observe_counts(&mut self, usage: &Value, protocol: Protocol, input_only: bool) {
        self.contradictory |= !usage.is_object();
        let cached_is_subset = protocol != Protocol::Anthropic;
        self.non_subset_cached |= !cached_is_subset;
        let mut invalid = false;
        let counts = read_usage_counts(protocol, |path| {
            if input_only && !matches!(path, "/input_tokens" | "/cache_read_input_tokens") {
                return None;
            }
            let value = usage.pointer(path).filter(|value| !value.is_null())?;
            if let Some(count) = value.as_u64() {
                return Some(count);
            }
            invalid = true;
            // 畸形但可见的正数仍按向上取整记账，超出整数域时饱和。
            value
                .as_f64()
                .filter(|count| *count > 0.0)
                .map(|count| count.ceil() as u64)
        });
        // 新上报的总侧用量不能低于先前已知的同侧明细（OpenAI 族 cached/reasoning 为子集；
        // Anthropic `cache_read_input_tokens` 不包含在 `input_tokens` 内）。
        self.contradictory |= invalid
            || counts.has_conflicting_counts_with(cached_is_subset)
            || (cached_is_subset
                && matches!(
                    (counts.prompt_tokens, self.observed.cached_input_tokens),
                    (Some(input), Some(cached)) if input < cached
                ))
            || matches!(
                (counts.completion_tokens, self.observed.reasoning_tokens),
                (Some(output), Some(reasoning)) if output < reasoning
            );
        let mut merge = |known: &mut Option<u64>, new: Option<u64>| {
            self.contradictory |= matches!((*known, new), (Some(known), Some(new)) if new < known);
            *known = (*known).max(new);
        };
        merge(&mut self.observed.prompt_tokens, counts.prompt_tokens);
        merge(
            &mut self.observed.completion_tokens,
            counts.completion_tokens,
        );
        merge(&mut self.observed.total_tokens, counts.total_tokens);
        merge(
            &mut self.observed.cached_input_tokens,
            counts.cached_input_tokens,
        );
        merge(&mut self.observed.reasoning_tokens, counts.reasoning_tokens);
    }

    pub(super) fn cached_is_subset(self) -> bool {
        !self.non_subset_cached
    }

    pub(super) fn bounds(mut self) -> (ParsedUsage, bool) {
        self.observed.normalize();
        (self.observed, !self.contradictory)
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum StreamTerminal {
    #[default]
    Open,
    Completed,
    Failed,
}

#[derive(Deserialize)]
struct ResponsesEventKind<'a> {
    #[serde(rename = "type", borrow)]
    kind: Cow<'a, str>,
}

#[derive(Deserialize)]
struct ResponsesSuccessEvent<'a> {
    #[serde(borrow)]
    response: Option<&'a RawValue>,
}

#[derive(Deserialize)]
struct ResponsesPayload {
    #[serde(default, deserialize_with = "present_status")]
    status: Option<String>,
}

// 缺字段允许兼容旧完成帧，但显式 null 或其他非字符串值不是缺字段。
fn present_status<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    String::deserialize(deserializer).map(Some)
}

fn responses_terminal(data: &[u8]) -> Option<StreamTerminal> {
    // 失败只看无歧义的直接 type；response/status 的严格校验只适用于成功。
    let data = std::str::from_utf8(data).ok()?;
    if !data.trim_ascii_start().starts_with('{') {
        return None;
    }
    let event: ResponsesEventKind<'_> = serde_json::from_str(data).ok()?;
    let expected = match event.kind.as_ref() {
        "response.completed" => "completed",
        "response.incomplete" => "incomplete",
        "error" | "response.failed" | "response.cancelled" => return Some(StreamTerminal::Failed),
        _ => return None,
    };
    let success: ResponsesSuccessEvent<'_> = serde_json::from_str(data).ok()?;
    let response = success.response?.get();
    if !response.starts_with('{') {
        return None;
    }
    let response: ResponsesPayload = serde_json::from_str(response).ok()?;
    response
        .status
        .as_deref()
        .is_none_or(|status| status == expected)
        .then_some(StreamTerminal::Completed)
}

#[derive(Default)]
pub(super) struct ResponsesStreamPosition<'a> {
    pub response_id: Option<&'a str>,
    pub model: Option<&'a str>,
    pub created_at: Option<u64>,
    pub last_sequence: Option<u64>,
}

pub(super) fn sse_keepalive(kind: &str) -> bool {
    matches!(
        kind,
        "ping"
            | "pong"
            | "heartbeat"
            | "keepalive"
            | "keep-alive"
            | "response.queued"
            | "response.in_progress"
    )
}

/// 非空推理、正文、工具与用量均可推进。兼容未知的供应商扩展事件。
pub(super) fn advances_stream(payload: &Value) -> bool {
    if payload
        .get("type")
        .and_then(Value::as_str)
        .is_some_and(sse_keepalive)
    {
        return false;
    }
    let nonempty = |value: &Value| match value {
        Value::Null => false,
        Value::String(s) => !s.is_empty(),
        Value::Array(values) => !values.is_empty(),
        Value::Object(fields) => !fields.is_empty(),
        _ => true,
    };
    let delta_has_data = |delta: &Value| {
        delta.as_object().map_or_else(
            || nonempty(delta),
            |fields| {
                fields
                    .iter()
                    .any(|(key, value)| !matches!(key.as_str(), "type" | "role") && nonempty(value))
            },
        )
    };
    let carries_usage = payload.get("usage").is_some_and(nonempty);
    if let Some(choices) = payload.get("choices").and_then(Value::as_array) {
        return choices.iter().any(|choice| {
            choice.get("finish_reason").is_some_and(nonempty)
                || choice.get("message").is_some_and(nonempty)
                || choice.get("text").is_some_and(nonempty)
                || choice.get("delta").is_some_and(delta_has_data)
        }) || carries_usage
            || payload.get("error").is_some_and(nonempty);
    }
    if let Some(delta) = payload.get("delta") {
        return delta_has_data(delta) || carries_usage;
    }
    payload.as_object().is_some_and(|fields| !fields.is_empty())
}

/// 流式 SSE 用量解析器:按行缓冲(事件可跨 chunk 拆断),只读 `data:` 帧。
///
/// 协议由构造时给定 —— **必须是上游协议**:直通形态 = 入站协议;
/// Responses→Chat 适配形态 = Chat(上游是 Chat,响应也是 Chat SSE)。
pub struct StreamUsageParser {
    protocol: Protocol,
    buf: Vec<u8>,
    usage: ParsedUsage,
    budget_usage: Option<StreamUsageEvidence>,
    trailing_limit: Option<usize>,
    terminal_reached: bool,
    terminal_pending_lf: bool,
    trailing_bytes_after_terminal: usize,
    trailing_budget_exceeded: bool,
    skipping_line: bool,
    first_line_seen: bool,
    skip_lf_after_cr: bool,
    event_name: StreamTerminal,
    event_data: StreamTerminal,
    event_has_data: bool,
    event_has_json: bool,
    event_keepalive: bool,
    event_progress: bool,
    progress: bool,
    partial_event_data: Vec<u8>,
    skipping_event_data: bool,
    terminal: StreamTerminal,
    saw_incomplete: bool,
    saw_anthropic_complete_stop: bool,
    chat_choices: HashMap<u64, bool>,
    chat_choices_overflow: bool,
    // 只影响预算完成证据；不改变向客户端转发或既有流终止行为。
    chat_completion_ambiguous: bool,
    response_id: Option<String>,
    response_model: Option<String>,
    response_created_at: Option<u64>,
    responses_sequence: Option<u64>,
}

impl StreamUsageParser {
    pub fn new(protocol: Protocol) -> Self {
        Self {
            protocol,
            buf: Vec::new(),
            usage: ParsedUsage::default(),
            budget_usage: None,
            trailing_limit: None,
            terminal_reached: false,
            terminal_pending_lf: false,
            trailing_bytes_after_terminal: 0,
            trailing_budget_exceeded: false,
            skipping_line: false,
            first_line_seen: false,
            skip_lf_after_cr: false,
            event_name: StreamTerminal::Open,
            event_data: StreamTerminal::Open,
            event_has_data: false,
            event_has_json: false,
            event_keepalive: false,
            event_progress: false,
            progress: false,
            partial_event_data: Vec::new(),
            skipping_event_data: false,
            terminal: StreamTerminal::Open,
            saw_incomplete: false,
            saw_anthropic_complete_stop: false,
            chat_choices: HashMap::new(),
            chat_choices_overflow: false,
            chat_completion_ambiguous: false,
            response_id: None,
            response_model: None,
            response_created_at: None,
            responses_sequence: None,
        }
    }

    pub(super) fn with_budget_usage(mut self, track: bool) -> Self {
        self.budget_usage = track.then(StreamUsageEvidence::default);
        self.trailing_limit = track.then_some(MAX_SSE_TRAILING_BYTES);
        self
    }

    pub(super) fn trailing_budget_exceeded(&self) -> bool {
        self.trailing_budget_exceeded
    }

    pub(super) fn budget_usage(&self) -> StreamUsageEvidence {
        self.budget_usage.unwrap_or_default()
    }

    fn mark_budget_usage_unknown(&mut self) {
        if let Some(evidence) = &mut self.budget_usage {
            evidence.contradictory = true;
        }
    }

    /// 投喂一段上游字节。只消费完整行(残行留缓冲,等下一段)。
    /// 按统一逻辑换行（1 字节）计行上限，使 CRLF 无论同块或跨块拆分都得出一致结果；
    /// 终帧字节边界之后若启用了 `trailing_limit`，同块余量与后续块按精确字节共享 16 KiB 短尾额度。
    pub fn feed(&mut self, chunk: &[u8]) {
        let mut remaining = chunk;
        while !remaining.is_empty() {
            if self.trailing_budget_exceeded {
                break;
            }
            if self.skip_lf_after_cr {
                self.skip_lf_after_cr = false;
                if remaining[0] == b'\n' {
                    if self.terminal_pending_lf {
                        // 紧跟终帧末尾 `\r` 的 `\n` 属于终帧自身行尾，不计入终帧后短尾字节。
                        self.terminal_pending_lf = false;
                        remaining = &remaining[1..];
                        continue;
                    }
                    if self.terminal_reached {
                        if let Some(limit) = self.trailing_limit {
                            if self.trailing_bytes_after_terminal >= limit {
                                self.trailing_budget_exceeded = true;
                                self.mark_budget_usage_unknown();
                                break;
                            }
                            self.trailing_bytes_after_terminal += 1;
                        }
                    }
                    remaining = &remaining[1..];
                    continue;
                }
                self.terminal_pending_lf = false;
            }
            let slice_for_step = if self.terminal_reached {
                if let Some(limit) = self.trailing_limit {
                    let allowed = limit.saturating_sub(self.trailing_bytes_after_terminal);
                    if allowed == 0 {
                        self.trailing_budget_exceeded = true;
                        self.mark_budget_usage_unknown();
                        break;
                    }
                    &remaining[..remaining.len().min(allowed)]
                } else {
                    remaining
                }
            } else {
                remaining
            };
            let end = slice_for_step
                .iter()
                .position(|b| matches!(b, b'\r' | b'\n'));
            let len = end.unwrap_or(slice_for_step.len());
            let part = &slice_for_step[..len];
            // 统一按 1 个逻辑换行计入行上限，消除 CRLF 同块 vs 跨块拆分时的行限差异。
            let terminator_bytes = usize::from(end.is_some());
            if !self.skipping_line {
                let line_limit = if self.protocol == Protocol::OpenAiResponses {
                    MAX_RESPONSES_LINE_BYTES + usize::from(!self.first_line_seen) * UTF8_BOM.len()
                } else {
                    MAX_USAGE_LINE_BYTES
                };
                if self
                    .buf
                    .len()
                    .saturating_add(part.len())
                    .saturating_add(terminator_bytes)
                    > line_limit
                {
                    self.skip_oversized_line();
                } else {
                    self.buf.extend_from_slice(part);
                }
            }
            let consumed = len + usize::from(end.is_some());
            if self.terminal_reached && self.trailing_limit.is_some() {
                self.trailing_bytes_after_terminal =
                    self.trailing_bytes_after_terminal.saturating_add(consumed);
            }
            let Some(end) = end else {
                remaining = &remaining[consumed..];
                continue;
            };
            self.skip_lf_after_cr = slice_for_step[end] == b'\r';
            remaining = &remaining[consumed..];
            if self.skipping_line {
                self.skipping_line = false;
                continue;
            }
            let was_terminal = self.terminal_reached;
            let mut line = std::mem::take(&mut self.buf);
            self.consume_line(&line);
            line.clear();
            self.buf = line;
            if !was_terminal && self.terminal != StreamTerminal::Open {
                self.terminal_reached = true;
                self.terminal_pending_lf = self.skip_lf_after_cr;
            }
        }
    }

    fn skip_oversized_line(&mut self) {
        self.first_line_seen = true;
        self.mark_budget_usage_unknown();
        if matches!(self.protocol, Protocol::OpenAiChat | Protocol::BuiltinChat) {
            // 丢失的事件可能含截断或额外 choice，不能据余下帧退还预算。
            self.chat_completion_ambiguous = true;
        }
        // 超长行可能包含以裸 CR 分隔的 data 字段，必须等下一个空行确认边界。
        self.event_has_data = true;
        if self.protocol == Protocol::OpenAiResponses || !self.partial_event_data.is_empty() {
            self.partial_event_data.clear();
            self.skipping_event_data = true;
        }
        self.buf.clear();
        self.skipping_line = true;
    }

    /// Responses 的 EOF 残帧只能贡献真实用量和失败归因。成功需要真实空行。
    pub fn finish(&mut self) {
        if self.trailing_budget_exceeded {
            return;
        }
        if self.protocol == Protocol::OpenAiResponses {
            let mut line = std::mem::take(&mut self.buf);
            let line_limit =
                MAX_RESPONSES_LINE_BYTES + usize::from(!self.first_line_seen) * UTF8_BOM.len();
            // 不补造换行。残行只有 data 字段可以补充用量。
            if !self.skipping_line && line.len() <= line_limit {
                let content = self.line_content(&line);
                if let Some(data) = strip_data_prefix(content) {
                    self.consume_data_line(data);
                }
            }
            self.observe_responses_event(false);
            line.clear();
            self.buf = line;
            return;
        }
        if !self.buf.is_empty() || self.skipping_line {
            let saved_limit = self.trailing_limit.take();
            self.feed(b"\n");
            self.trailing_limit = saved_limit;
        }
        self.finish_event();
        // 部分 Chat 端点以有效 finish_reason 和干净 EOF 结束，不发送 [DONE]。
        if self.terminal == StreamTerminal::Open
            && !self.chat_choices_overflow
            && !self.chat_choices.is_empty()
            && self.chat_choices.values().all(|finished| *finished)
        {
            self.terminal = StreamTerminal::Completed;
        }
    }

    pub(crate) fn terminal(&self) -> StreamTerminal {
        self.terminal
    }

    pub(super) fn responses_position(&self) -> ResponsesStreamPosition<'_> {
        ResponsesStreamPosition {
            response_id: self.response_id.as_deref(),
            model: self.response_model.as_deref(),
            created_at: self.response_created_at,
            last_sequence: self.responses_sequence,
        }
    }

    pub(super) fn at_event_boundary(&self) -> bool {
        self.buf.is_empty() && !self.skipping_line && !self.event_has_data
    }

    pub(super) fn take_progress(&mut self) -> bool {
        std::mem::take(&mut self.progress)
    }

    fn line_content<'a>(&mut self, line: &'a [u8]) -> &'a [u8] {
        let line = if !std::mem::replace(&mut self.first_line_seen, true) {
            line.strip_prefix(UTF8_BOM).unwrap_or(line)
        } else {
            line
        };
        line.strip_suffix(b"\r").unwrap_or(line)
    }

    fn consume_line(&mut self, line: &[u8]) {
        let line = self.line_content(line);
        if line.is_empty() {
            self.finish_event();
        } else if let Some(name) = line.strip_prefix(b"event:") {
            let name = name.trim_ascii();
            self.event_name = self.classify_event(name);
            self.event_keepalive = std::str::from_utf8(name).is_ok_and(sse_keepalive);
        } else if let Some(data) = strip_data_prefix(line) {
            self.consume_data_line(data);
        } else if line == b"data" {
            self.consume_data_line(b"");
        }
    }

    fn consume_data_line(&mut self, data: &[u8]) {
        let previous_data = std::mem::replace(&mut self.event_has_data, true);
        if previous_data && matches!(self.protocol, Protocol::OpenAiChat | Protocol::BuiltinChat) {
            // 多行 data 在 SSE 中是一个事件，单行 JSON 不可分别充当完成证据。
            self.chat_completion_ambiguous = true;
        }
        if self.skipping_event_data {
            return;
        }
        // Responses 只能在空行消费完整的 data 字段。首行恰好是完整 JSON
        // 时，后续 data 行仍可能让客户端拒绝整个事件。
        if self.protocol == Protocol::OpenAiResponses || !self.partial_event_data.is_empty() {
            let size = self.partial_event_data.len() + usize::from(previous_data) + data.len();
            if size > MAX_RESPONSES_EVENT_DATA_BYTES {
                self.partial_event_data.clear();
                self.skipping_event_data = true;
                self.mark_budget_usage_unknown();
            } else {
                if size > self.partial_event_data.capacity() {
                    self.partial_event_data
                        .reserve_exact(size.next_power_of_two() - self.partial_event_data.len());
                }
                if previous_data {
                    self.partial_event_data.push(b'\n');
                }
                self.partial_event_data.extend_from_slice(data);
            }
            return;
        }
        let data = data.trim_ascii();
        if data == b"[DONE]"
            && matches!(self.protocol, Protocol::OpenAiChat | Protocol::BuiltinChat)
        {
            self.event_data = self.event_data.max(StreamTerminal::Completed);
            return;
        }
        match serde_json::from_slice::<Value>(data) {
            Ok(value) => {
                self.event_has_json |= value.is_object();
                if !value.is_object() {
                    self.mark_budget_usage_unknown();
                }
                self.consume(&value);
            }
            // 常见单行事件直接解析。不完整的 JSON 在事件边界按 SSE 规则拼行，
            // 并与单行采用同一上限。未知或畸形的 data 不参与终局观察。
            Err(error) if error.is_eof() && !data.is_empty() => {
                self.partial_event_data.extend_from_slice(data);
            }
            Err(_) => {
                self.mark_budget_usage_unknown();
                if matches!(self.protocol, Protocol::OpenAiChat | Protocol::BuiltinChat) {
                    self.chat_completion_ambiguous = true;
                }
            }
        }
    }

    fn finish_event(&mut self) {
        if self.protocol == Protocol::OpenAiResponses {
            self.observe_responses_event(true);
        } else if !self.partial_event_data.is_empty() {
            let mut data = std::mem::take(&mut self.partial_event_data);
            if let Ok(value) = serde_json::from_slice::<Value>(&data) {
                self.event_has_json |= value.is_object();
                self.consume(&value);
            } else {
                self.mark_budget_usage_unknown();
                if matches!(self.protocol, Protocol::OpenAiChat | Protocol::BuiltinChat) {
                    self.chat_completion_ambiguous = true;
                }
            }
            data.clear();
            self.partial_event_data = data;
        }
        self.skipping_event_data = false;
        if self.event_has_json || self.event_name == StreamTerminal::Failed {
            self.terminal = self.terminal.max(self.event_name);
        }
        self.terminal = self.terminal.max(self.event_data);
        self.progress |= self.event_progress && !self.event_keepalive;
        self.event_name = StreamTerminal::Open;
        self.event_data = StreamTerminal::Open;
        self.event_has_data = false;
        self.event_has_json = false;
        self.event_keepalive = false;
        self.event_progress = false;
    }

    fn classify_event(&self, name: &[u8]) -> StreamTerminal {
        match (self.protocol, name) {
            (_, b"error")
            | (Protocol::OpenAiResponses, b"response.failed" | b"response.cancelled") => {
                StreamTerminal::Failed
            }
            (Protocol::Anthropic, b"message_stop") => StreamTerminal::Completed,
            _ => StreamTerminal::Open,
        }
    }

    /// 收一个事件体(已剥掉 `data:` 前缀的 JSON 文本)。
    ///
    /// 取值语义:**后到的非空值覆盖先到的**(不是「先到为准」)——
    /// Chat 协议可能先给部分 usage 字段、后给全量,先到为准会记残缺值。
    ///
    /// Anthropic 例外:`message_start` 的 `output_tokens` 是占位(常为 1),
    /// 真值在 `message_delta` —— 占位**不取**(截断流会记下上游没给过的数
    /// = 造数),真值到达时直接填 completion 槽。
    fn consume(&mut self, v: &Value) {
        self.event_progress |= advances_stream(v);
        let kind = v.get("type").and_then(Value::as_str).unwrap_or("");
        self.event_data = self.event_data.max(self.classify_event(kind.as_bytes()));
        match self.protocol {
            Protocol::OpenAiChat | Protocol::BuiltinChat => {
                if v.get("error").is_some_and(|e| !e.is_null()) {
                    self.event_data = StreamTerminal::Failed;
                }
                if v.get("status")
                    .and_then(Value::as_str)
                    .is_some_and(|s| s != "completed")
                    || v.get("end_turn").and_then(Value::as_bool) == Some(false)
                    || v.get("incomplete_details").is_some_and(|v| !v.is_null())
                {
                    self.saw_incomplete = true;
                }
                if let Some(choices) = v.get("choices").and_then(Value::as_array) {
                    let mut frame_indices = std::collections::HashSet::new();
                    for (position, choice) in choices.iter().enumerate() {
                        let explicit_index = choice.get("index").and_then(Value::as_u64);
                        if explicit_index.is_none()
                            || !explicit_index.is_some_and(|index| frame_indices.insert(index))
                        {
                            self.chat_completion_ambiguous = true;
                        }
                        let index = explicit_index.unwrap_or(position as u64);
                        if self.chat_choices.len() >= MAX_OBSERVED_CHAT_CHOICES
                            && !self.chat_choices.contains_key(&index)
                        {
                            self.chat_choices_overflow = true;
                            continue;
                        }
                        let finished = self.chat_choices.entry(index).or_default();
                        if *finished {
                            self.chat_completion_ambiguous = true;
                        }
                        if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
                            if matches!(reason, "length" | "content_filter") {
                                self.saw_incomplete = true;
                            }
                            *finished = matches!(
                                reason,
                                "stop"
                                    | "length"
                                    | "tool_calls"
                                    | "content_filter"
                                    | "function_call"
                            );
                        }
                    }
                }
                self.observe_budget_usage(v.get("usage"));
                self.merge_usage(v.get("usage"));
            }
            Protocol::Anthropic => match kind {
                "message_start" => {
                    if let Some(u) = v.get("message").and_then(|m| m.get("usage")) {
                        if let Some(evidence) = &mut self.budget_usage {
                            evidence.observe_counts(u, self.protocol, true);
                        }
                        merge_count(&mut self.usage.prompt_tokens, u, "input_tokens");
                        merge_count(
                            &mut self.usage.cached_input_tokens,
                            u,
                            "cache_read_input_tokens",
                        );
                        // message_start 的 output_tokens 是占位值，只在 message_delta 收真值。
                    }
                }
                "message_delta" => {
                    self.observe_budget_usage(v.get("usage"));
                    match v.pointer("/delta/stop_reason").and_then(Value::as_str) {
                        Some("max_tokens") => {
                            self.saw_incomplete = true;
                        }
                        Some("end_turn" | "stop_sequence" | "tool_use" | "refusal") => {
                            self.saw_anthropic_complete_stop = true;
                        }
                        _ => {}
                    }
                    self.merge_usage(v.get("usage"));
                }
                "error" => {
                    self.observe_budget_usage(v.get("usage"));
                    self.merge_usage(v.get("usage"));
                }
                _ if self.event_name == StreamTerminal::Failed => {
                    self.observe_budget_usage(v.get("usage"));
                    self.merge_usage(v.get("usage"));
                }
                _ => self.observe_budget_usage(v.get("usage")),
            },
            Protocol::OpenAiResponses => {}
        }
    }

    fn observe_responses_event(&mut self, committed: bool) {
        let mut data = std::mem::take(&mut self.partial_event_data);
        if let Ok(v) = serde_json::from_slice::<Value>(&data) {
            let kind = v.get("type").and_then(Value::as_str);
            let mut terminal = match kind {
                Some(
                    "response.completed"
                    | "response.incomplete"
                    | "response.failed"
                    | "response.cancelled"
                    | "error",
                ) => responses_terminal(&data).unwrap_or_default(),
                _ => StreamTerminal::Open,
            };
            if kind == Some("response.incomplete")
                || v.pointer("/response/status").and_then(Value::as_str) == Some("incomplete")
            {
                self.saw_incomplete = true;
            }
            if v.get("error").is_some_and(|error| !error.is_null())
                || matches!(
                    v.pointer("/response/status").and_then(Value::as_str),
                    Some("failed" | "cancelled")
                )
            {
                terminal = StreamTerminal::Failed;
            }
            self.observe_budget_usage(v.pointer("/response/usage"));
            self.observe_budget_usage(v.get("usage"));
            if terminal != StreamTerminal::Open
                || self.event_name == StreamTerminal::Failed
                || matches!(
                    kind,
                    Some(
                        "response.completed"
                            | "response.incomplete"
                            | "response.failed"
                            | "response.cancelled"
                            | "error"
                    )
                )
            {
                self.merge_usage(v.pointer("/response/usage").or_else(|| v.get("usage")));
            }
            if committed {
                self.observe_responses_position(&v);
                self.event_progress |= advances_stream(&v);
                self.event_data = terminal;
            } else if terminal == StreamTerminal::Failed {
                self.terminal = StreamTerminal::Failed;
            }
        } else if !data.is_empty() {
            self.mark_budget_usage_unknown();
        }
        data.clear();
        self.partial_event_data = data;
    }

    fn observe_responses_position(&mut self, event: &Value) {
        if let Some(sequence) = event.get("sequence_number").and_then(Value::as_u64) {
            self.responses_sequence = self.responses_sequence.max(Some(sequence));
        }
        let response = event.get("response");
        let nested_id = response.and_then(|value| value.get("id"));
        let bounded_text = |value: &Value| {
            value
                .as_str()
                .filter(|text| !text.is_empty() && text.len() <= MAX_RESPONSE_METADATA_BYTES)
                .map(str::to_owned)
        };
        if self.response_id.is_none() {
            self.response_id = nested_id
                .or_else(|| event.get("response_id"))
                .and_then(bounded_text);
        }
        if self.response_id.is_some()
            && nested_id.and_then(Value::as_str) == self.response_id.as_deref()
        {
            if let Some(response) = response {
                if self.response_model.is_none() {
                    self.response_model = response.get("model").and_then(bounded_text);
                }
                self.response_created_at = self
                    .response_created_at
                    .or_else(|| response.get("created_at").and_then(Value::as_u64));
            }
        }
    }

    fn merge_usage(&mut self, usage: Option<&Value>) {
        if let Some(usage) = usage {
            let parsed = read_usage_fields(usage, self.protocol);
            let merge = |slot: &mut Option<u64>, value: Option<u64>| {
                if value.is_some() {
                    *slot = value;
                }
            };
            merge(&mut self.usage.prompt_tokens, parsed.prompt_tokens);
            merge(&mut self.usage.completion_tokens, parsed.completion_tokens);
            merge(&mut self.usage.total_tokens, parsed.total_tokens);
            merge(
                &mut self.usage.cached_input_tokens,
                parsed.cached_input_tokens,
            );
            merge(&mut self.usage.reasoning_tokens, parsed.reasoning_tokens);
        }
    }

    fn observe_budget_usage(&mut self, usage: Option<&Value>) {
        if let (Some(evidence), Some(usage)) =
            (&mut self.budget_usage, usage.filter(|u| !u.is_null()))
        {
            evidence.observe(usage, self.protocol);
        }
    }

    /// 当前累计到的用量(全缺 → None = 上游没给,不记账)。
    pub fn usage(&self) -> Option<ParsedUsage> {
        let mut u = self.usage;
        u.normalize();
        (!u.is_empty()).then_some(u)
    }

    /// 是否观测到截断、内容过滤或其它明确的不完整终局。
    pub(crate) fn is_incomplete(&self) -> bool {
        self.saw_incomplete
    }

    /// 预算结算用的协议层正向完整终局判定：
    /// 仅在已观测到协议完整终局且无截断信号时返回 true；裸 `[DONE]` 缺 `finish_reason`、
    /// `response.incomplete`、Anthropic 缺 `stop_reason` 或 `max_tokens` 一律返回 false。
    pub(crate) fn is_budget_protocol_complete(&self) -> bool {
        if self.terminal != StreamTerminal::Completed
            || self.saw_incomplete
            || self.trailing_budget_exceeded
        {
            return false;
        }
        match self.protocol {
            Protocol::OpenAiResponses => true,
            Protocol::OpenAiChat | Protocol::BuiltinChat => {
                !self.chat_completion_ambiguous
                    && !self.chat_choices_overflow
                    && !self.chat_choices.is_empty()
                    && self.chat_choices.values().all(|finished| *finished)
            }
            Protocol::Anthropic => self.saw_anthropic_complete_stop,
        }
    }
}

fn merge_count(slot: &mut Option<u64>, object: &Value, key: &str) {
    if let Some(count) = object.get(key).and_then(Value::as_u64) {
        *slot = Some(count);
    }
}

fn read_usage_counts(
    protocol: Protocol,
    mut count: impl FnMut(&str) -> Option<u64>,
) -> ParsedUsage {
    let total_tokens = count("/total_tokens");
    match protocol {
        Protocol::OpenAiChat | Protocol::BuiltinChat => ParsedUsage {
            prompt_tokens: count("/prompt_tokens"),
            completion_tokens: count("/completion_tokens"),
            total_tokens,
            cached_input_tokens: count("/prompt_tokens_details/cached_tokens"),
            reasoning_tokens: count("/completion_tokens_details/reasoning_tokens"),
        },
        Protocol::OpenAiResponses => ParsedUsage {
            prompt_tokens: count("/input_tokens"),
            completion_tokens: count("/output_tokens"),
            total_tokens,
            cached_input_tokens: count("/input_tokens_details/cached_tokens"),
            reasoning_tokens: count("/output_tokens_details/reasoning_tokens"),
        },
        Protocol::Anthropic => ParsedUsage {
            prompt_tokens: count("/input_tokens"),
            completion_tokens: count("/output_tokens"),
            total_tokens,
            cached_input_tokens: count("/cache_read_input_tokens"),
            reasoning_tokens: None,
        },
    }
}

fn read_usage_fields(usage: &Value, protocol: Protocol) -> ParsedUsage {
    read_usage_counts(protocol, |path| usage.pointer(path).and_then(Value::as_u64))
}

pub(crate) fn parse_usage_object(usage: &Value, protocol: Protocol) -> Option<ParsedUsage> {
    let mut parsed = read_usage_fields(usage, protocol);
    parsed.normalize();
    (!parsed.is_empty()).then_some(parsed)
}

/// 剥 SSE `data:` 前缀(容忍无空格形态 `data:{...}`;SSE 规范允许)。
fn strip_data_prefix(line: &[u8]) -> Option<&[u8]> {
    let rest = line.strip_prefix(b"data:")?;
    Some(rest.strip_prefix(b" ").unwrap_or(rest))
}

/// 非流式:整 body JSON 的顶层 `usage` 字段。
///
/// - Chat:`prompt_tokens` / `completion_tokens` / `total_tokens`;
/// - Anthropic / Responses:`input_tokens` / `output_tokens`(/ `total_tokens`)。
pub fn extract_usage_non_stream(body: &[u8], protocol: Protocol) -> Option<ParsedUsage> {
    let v: Value = serde_json::from_slice(body).ok()?;
    parse_usage_object(v.get("usage")?, protocol)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::pipeline::Protocol;

    #[test]
    fn supervisor_usage_rejects_a_side_below_its_previously_observed_detail() {
        for (side, details, detail) in [
            ("prompt_tokens", "prompt_tokens_details", "cached_tokens"),
            (
                "completion_tokens",
                "completion_tokens_details",
                "reasoning_tokens",
            ),
        ] {
            let feed = |parser: &mut StreamUsageParser, usage: Value| {
                parser.feed(format!("data: {}\n\n", serde_json::json!({"usage":usage})).as_bytes());
                parser.budget_usage().bounds().1
            };
            let small_side = serde_json::json!({(side):10});
            let large_detail = serde_json::json!({(details):{(detail):50}});
            let final_side = serde_json::json!({(side):80});
            let mut parser = StreamUsageParser::new(Protocol::OpenAiChat).with_budget_usage(true);
            assert!(feed(&mut parser, large_detail.clone()));
            assert!(!feed(&mut parser, small_side.clone()), "{side}");
            assert!(!feed(&mut parser, final_side.clone()), "{side}");

            // 一个迟到的明细值可以推进计量，旧的部分总量不限制它。
            let mut parser = StreamUsageParser::new(Protocol::OpenAiChat).with_budget_usage(true);
            assert!(feed(&mut parser, small_side));
            assert!(feed(&mut parser, large_detail));
            assert!(feed(&mut parser, final_side));
        }
    }

    #[test]
    fn anthropic_cache_read_above_input_tokens_is_not_contradictory() {
        let mut parser = StreamUsageParser::new(Protocol::Anthropic).with_budget_usage(true);
        parser.feed(
            b"data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":50,\"cache_read_input_tokens\":400,\"output_tokens\":0}}}\n\n",
        );
        parser.feed(
            b"data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":25}}\n\n",
        );
        parser.feed(b"data: {\"type\":\"message_stop\"}\n\n");
        parser.finish();
        let evidence = parser.budget_usage();
        assert!(!evidence.cached_is_subset());
        let (usage, consistent) = evidence.bounds();
        assert!(
            consistent,
            "Anthropic cache_read_input_tokens > input_tokens is normal"
        );
        assert_eq!(usage.exact_sides_with(false), Some((50, 25)));
    }

    #[test]
    fn cr_only_events_dispatch_progress_and_terminal() {
        let mut parser = StreamUsageParser::new(Protocol::OpenAiResponses);
        parser.feed(b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"x\"}\r");
        assert!(!parser.at_event_boundary());
        assert!(!parser.take_progress());
        parser.feed(b"\r");
        assert!(parser.at_event_boundary());
        assert!(parser.take_progress());
        parser.feed(b"data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":2,\"output_tokens\":3}}}\r\r");
        assert!(parser.terminal() == StreamTerminal::Completed);
        assert_eq!(parser.usage().unwrap().total_tokens, Some(5));
    }

    #[test]
    fn cr_only_chat_and_anthropic_terminal_events_are_observed() {
        for (protocol, bytes) in [
            (Protocol::OpenAiChat, b"data: [DONE]\r\r".as_slice()),
            (
                Protocol::Anthropic,
                b"data: {\"type\":\"message_stop\"}\r\r".as_slice(),
            ),
        ] {
            let mut parser = StreamUsageParser::new(protocol);
            for byte in bytes {
                parser.feed(std::slice::from_ref(byte));
            }
            assert!(
                parser.terminal() == StreamTerminal::Completed,
                "{protocol:?}"
            );
            assert!(parser.at_event_boundary());
        }
    }

    #[test]
    fn responses_eof_does_not_dispatch_unterminated_cr_event() {
        let mut parser = StreamUsageParser::new(Protocol::OpenAiResponses);
        parser.feed(b"data: {\"type\":\"response.completed\"}\r");
        parser.finish();
        assert!(parser.terminal() == StreamTerminal::Open);
        assert!(!parser.at_event_boundary());
    }

    #[test]
    fn mixed_line_endings_and_split_crlf_dispatch_once() {
        let mut parser = StreamUsageParser::new(Protocol::OpenAiResponses);
        parser.feed(b"event: response.output_text.delta\r");
        parser.feed(b"\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"x\"}\n");
        assert!(!parser.at_event_boundary());
        parser.feed(b"\r");
        assert!(parser.at_event_boundary());
        assert!(parser.take_progress());
        parser.feed(b"\ndata: {\"type\":\"response.completed\",\"response\":{}}\r");
        assert!(!parser.at_event_boundary());
        assert!(parser.terminal() == StreamTerminal::Open);
        parser.feed(b"\n\n");
        assert!(parser.at_event_boundary());
        assert!(parser.terminal() == StreamTerminal::Completed);
    }

    #[test]
    fn oversized_cr_line_does_not_consume_following_event() {
        let mut parser = StreamUsageParser::new(Protocol::OpenAiResponses);
        parser.feed(&vec![b'x'; MAX_USAGE_LINE_BYTES + 1]);
        assert!(!parser.at_event_boundary());
        parser.feed(b"\r\rdata: {\"type\":\"response.completed\",\"response\":{}}\r\r");
        assert!(parser.at_event_boundary());
        assert!(parser.terminal() == StreamTerminal::Completed);
    }

    #[test]
    fn exact_limit_bare_cr_line_dispatches_response_terminal() {
        let prefix = b"data: {\"type\":\"response.completed\",\"response\":{},\"padding\":\"";
        let suffix = b"\"}\r";
        let mut line = prefix.to_vec();
        line.resize(MAX_USAGE_LINE_BYTES - suffix.len(), b'x');
        line.extend_from_slice(suffix);
        assert_eq!(line.len(), MAX_USAGE_LINE_BYTES);
        let mut parser = StreamUsageParser::new(Protocol::OpenAiResponses);
        parser.feed(&line);
        assert!(parser.terminal() == StreamTerminal::Open);
        parser.feed(b"\r");
        assert!(parser.terminal() == StreamTerminal::Completed);

        // Chat 协议单行按统一逻辑换行计上限：CRLF 无论同块或跨块拆分均得出一致结果。
        let chat_prefix =
            b"data: {\"choices\":[{\"index\":0,\"finish_reason\":\"stop\",\"padding\":\"";
        let chat_suffix = b"\"}]}\r";
        let mut chat_line = chat_prefix.to_vec();
        chat_line.resize(MAX_USAGE_LINE_BYTES - chat_suffix.len(), b'x');
        chat_line.extend_from_slice(chat_suffix);
        assert_eq!(chat_line.len(), MAX_USAGE_LINE_BYTES);
        let mut crlf = chat_line;
        crlf.extend_from_slice(b"\n\r\n");
        let mut same_chunk = StreamUsageParser::new(Protocol::OpenAiChat);
        same_chunk.feed(&crlf);
        same_chunk.finish();
        assert!(same_chunk.terminal() == StreamTerminal::Completed);
        let mut split = StreamUsageParser::new(Protocol::OpenAiChat);
        split.feed(&crlf[..MAX_USAGE_LINE_BYTES]);
        split.feed(&crlf[MAX_USAGE_LINE_BYTES..]);
        split.finish();
        assert!(split.terminal() == StreamTerminal::Completed);
    }

    #[test]
    fn crlf_line_at_exact_limit_is_chunk_boundary_independent() {
        let chat_prefix =
            b"data: {\"choices\":[{\"index\":0,\"finish_reason\":\"stop\",\"padding\":\"";
        let chat_suffix = b"\"}]}\r";
        let mut chat_line = chat_prefix.to_vec();
        chat_line.resize(MAX_USAGE_LINE_BYTES - chat_suffix.len(), b'x');
        chat_line.extend_from_slice(chat_suffix);
        let mut crlf = chat_line;
        crlf.extend_from_slice(b"\n\r\n");

        let mut same_chunk = StreamUsageParser::new(Protocol::OpenAiChat).with_budget_usage(true);
        same_chunk.feed(&crlf);
        same_chunk.finish();

        let mut split_crlf = StreamUsageParser::new(Protocol::OpenAiChat).with_budget_usage(true);
        split_crlf.feed(&crlf[..MAX_USAGE_LINE_BYTES]);
        split_crlf.feed(&crlf[MAX_USAGE_LINE_BYTES..]);
        split_crlf.finish();

        assert_eq!(
            same_chunk.terminal() == StreamTerminal::Completed,
            split_crlf.terminal() == StreamTerminal::Completed,
            "CRLF line at MAX_USAGE_LINE_BYTES must parse identically whether split across chunks or not"
        );
        assert_eq!(
            same_chunk.is_budget_protocol_complete(),
            split_crlf.is_budget_protocol_complete()
        );
    }

    #[test]
    fn empty_deltas_across_protocols_do_not_reset_stream_progress() {
        for (protocol, frame, progressing) in [
            (Protocol::OpenAiChat,
                br#"{"choices":[{"delta":{"role":"assistant","content":""}}]}"#.as_slice(),
                br#"{"choices":[{"delta":{"reasoning_content":"step"}}]}"#.as_slice()),
            (Protocol::OpenAiResponses,
                br#"{"type":"response.output_text.delta","delta":""}"#.as_slice(),
                br#"{"type":"response.reasoning_text.delta","delta":"step"}"#.as_slice()),
            (Protocol::Anthropic,
                br#"{"type":"content_block_delta","delta":{"type":"text_delta","text":""}}"#.as_slice(),
                br#"{"type":"content_block_delta","delta":{"type":"thinking_delta","thinking":"step"}}"#.as_slice()),
        ] {
            let mut parser = StreamUsageParser::new(protocol);
            for (payload, advances) in [(frame, false), (progressing, true)] {
                parser.feed(b"data: ");
                parser.feed(payload);
                assert!(!parser.take_progress(), "incomplete event");
                parser.feed(b"\r\n\r\n");
                assert_eq!(parser.take_progress(), advances, "{protocol:?}");
            }
        }
    }

    /// 2026-10-28:流内失败标记只认**协议级失败事件**;正常终止
    /// (`response.completed` / `[DONE]` / Anthropic `message_stop`)与截断
    /// (`response.incomplete`)都不得置位 —— 误判会把正常流打成 upstream_error。
    #[test]
    fn gateway_completion_evidence_rejects_ambiguous_or_incomplete_chat() {
        let check = |body: &str, complete: bool| {
            let mut parser = StreamUsageParser::new(Protocol::OpenAiChat);
            parser.feed(body.as_bytes());
            parser.finish();
            assert_eq!(parser.is_budget_protocol_complete(), complete, "{body}");
        };
        check(
            "data: {\"choices\":[{\"index\":0,\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
            true,
        );
        check(
            "data: {\"choices\":[{\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
            false,
        );
        // 缺索引只使预算无法退款，不改变原有透传路径的终局判断。
        let mut passthrough = StreamUsageParser::new(Protocol::OpenAiChat);
        passthrough.feed(b"data: {\"choices\":[{\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n");
        passthrough.finish();
        assert!(passthrough.terminal() == StreamTerminal::Completed);
        check("data: {\"choices\":[{\"index\":0},{\"index\":0}]}\n\ndata: {\"choices\":[{\"index\":0,\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n", false);
        check("data: {\"choices\":\n\ndata: {\"choices\":[{\"index\":0,\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n", false);
        for field in [
            "\"status\":\"incomplete\"",
            "\"end_turn\":false",
            "\"incomplete_details\":{\"reason\":\"max_tokens\"}",
        ] {
            check(&format!("data: {{{field},\"choices\":[{{\"index\":0,\"finish_reason\":\"stop\"}}]}}\n\ndata: [DONE]\n\n"), false);
        }
    }

    #[test]
    fn chat_finish_reason_waits_for_usage_and_allows_clean_eof_without_done() {
        let mut parser = StreamUsageParser::new(Protocol::OpenAiChat);
        parser.feed(b"data: {\"choices\":[{\"index\":0,\"finish_reason\":\"stop\"}]}\r\n\r\n");
        assert!(parser.terminal() == StreamTerminal::Open);
        parser.feed(
            b"data: {\"choices\":[],\"usage\":{\"prompt_tokens\":7,\"completion_tokens\":3,\"prompt_tokens_details\":{\"cached_tokens\":5},\"completion_tokens_details\":{\"reasoning_tokens\":2}}}\r\n\r\n",
        );
        assert!(parser.terminal() == StreamTerminal::Open);
        parser.finish();
        assert!(parser.terminal() == StreamTerminal::Completed);
        assert_eq!(
            parser.usage(),
            Some(ParsedUsage {
                prompt_tokens: Some(7),
                completion_tokens: Some(3),
                total_tokens: Some(10),
                cached_input_tokens: Some(5),
                reasoning_tokens: Some(2)
            })
        );
    }

    #[test]
    fn stream_failure_flag_only_for_terminal_error_events() {
        let feed = |protocol: Protocol, frames: &[&str]| {
            let mut p = StreamUsageParser::new(protocol);
            for f in frames {
                p.feed(f.as_bytes());
            }
            p.finish();
            p.terminal() == StreamTerminal::Failed
        };
        // Responses:失败事件置位;completed / incomplete / 普通 delta 不置位。
        assert!(feed(
            Protocol::OpenAiResponses,
            &["data: {\"type\":\"response.failed\"}\n\n"]
        ));
        assert!(!feed(
            Protocol::OpenAiResponses,
            &["data: {\"type\":\"response.completed\"}\n\n"]
        ));
        assert!(!feed(
            Protocol::OpenAiResponses,
            &["data: {\"type\":\"response.incomplete\"}\n\n"]
        ));
        assert!(!feed(
            Protocol::OpenAiResponses,
            &["data: {\"type\":\"response.output_text.delta\",\"delta\":\"x\"}\n\n"]
        ));
        // Anthropic:error 事件置位;message_stop / message_delta 不置位。
        assert!(feed(
            Protocol::Anthropic,
            &["data: {\"type\":\"error\",\"error\":{\"type\":\"api_error\"}}\n\n"]
        ));
        assert!(!feed(
            Protocol::Anthropic,
            &["data: {\"type\":\"message_stop\"}\n\n"]
        ));
        // Chat:顶层非空 error 置位;`error:null` / 普通 chunk / [DONE] 不置位。
        assert!(feed(
            Protocol::OpenAiChat,
            &["data: {\"error\":{\"type\":\"server_error\"}}\n\n"]
        ));
        assert!(!feed(Protocol::OpenAiChat, &["data: {\"error\":null}\n\n"]));
        assert!(!feed(
            Protocol::OpenAiChat,
            &[
                "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\n",
                "data: [DONE]\n\n"
            ]
        ));
    }

    #[test]
    fn eof_flushes_complete_json_and_ignores_truncated_json() {
        let mut p = StreamUsageParser::new(Protocol::OpenAiChat);
        p.feed(b"data: {\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5}}");
        assert!(p.usage().is_none());
        p.finish();
        assert_eq!(p.usage().unwrap().total_tokens, Some(15));
        p.finish();
        assert_eq!(p.usage().unwrap().total_tokens, Some(15));
        let mut p = StreamUsageParser::new(Protocol::OpenAiChat);
        p.feed(b"data: {\"usage\":{\"prompt_tokens\":10");
        p.finish();
        assert!(p.usage().is_none());
    }

    #[test]
    fn oversized_unterminated_lines_are_bounded_and_next_event_is_parsed() {
        let mut p = StreamUsageParser::new(Protocol::OpenAiChat);
        for _ in 0..5 {
            p.feed(&vec![b'x'; MAX_USAGE_LINE_BYTES]);
            assert!(p.buf.len() <= MAX_USAGE_LINE_BYTES);
        }
        p.feed(b"\ndata: {\"usage\":{\"prompt_tokens\":4,\"completion_tokens\":2}}\n");
        assert_eq!(p.usage().unwrap().total_tokens, Some(6));
    }

    #[test]
    fn chat_stream_captures_final_usage_chunk() {
        let mut p = StreamUsageParser::new(Protocol::OpenAiChat);
        p.feed(b"data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n");
        assert!(p.usage().is_none());
        p.feed(
            b"data: {\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5,\"total_tokens\":15}}\n\ndata: [DONE]\n\n",
        );
        let u = p.usage().unwrap();
        assert_eq!(u.prompt_tokens, Some(10));
        assert_eq!(u.completion_tokens, Some(5));
        assert_eq!(u.total_tokens, Some(15));
    }

    #[test]
    fn anthropic_stream_captures_start_and_delta() {
        let mut p = StreamUsageParser::new(Protocol::Anthropic);
        p.feed(
            b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":25}}}\n\n",
        );
        p.feed(
            b"event: message_delta\ndata: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":12}}\n\n",
        );
        let u = p.usage().unwrap();
        assert_eq!(u.prompt_tokens, Some(25));
        assert_eq!(u.completion_tokens, Some(12));
        assert_eq!(u.total_tokens, Some(37)); // 两侧凑齐时求和
    }

    #[test]
    fn responses_stream_captures_completed() {
        let mut p = StreamUsageParser::new(Protocol::OpenAiResponses);
        p.feed(
            b"event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":8,\"output_tokens\":4,\"total_tokens\":12}}}\n\n",
        );
        let u = p.usage().unwrap();
        assert_eq!(u.prompt_tokens, Some(8));
        assert_eq!(u.completion_tokens, Some(4));
        assert_eq!(u.total_tokens, Some(12));
        assert!(
            p.terminal() == StreamTerminal::Completed,
            "兼容无 status 的原生完成帧"
        );
    }

    #[test]
    fn responses_terminal_requires_a_real_blank_line_across_chunks() {
        for (line_end, payload) in [
            ("\n", r#"data: {"type":"response.completed","response":{"status":"completed"}}"#),
            ("\r\n", "data: {\"type\":\"response.incomplete\",\r\ndata: \"response\":{\"status\":\"incomplete\"}}"),
        ] {
            let mut p = StreamUsageParser::new(Protocol::OpenAiResponses);
            // 首条行结束符只结束最后一条 data 行；第二条行结束符首字节（\n 或 \r）才构成真实空行。
            let before_blank = format!("{payload}{line_end}");
            for byte in before_blank.as_bytes() {
                p.feed(std::slice::from_ref(byte));
                assert!(p.terminal() == StreamTerminal::Open);
            }
            for byte in line_end.as_bytes() {
                p.feed(std::slice::from_ref(byte));
            }
            assert!(p.terminal() == StreamTerminal::Completed);
            p.finish();
            assert!(p.terminal() == StreamTerminal::Completed);
        }
    }

    #[test]
    fn responses_eof_keeps_actual_usage_without_a_terminal() {
        let data = br#"data: {"type":"response.completed","response":{"usage":{"input_tokens":8,"output_tokens":4}}}"#;
        // 0 或 1 个行终止符（不含第二条空行）在 EOF 时都不得判作已完成。
        for suffix in [b"".as_slice(), b"\n", b"\r", b"\r\n"] {
            let mut p = StreamUsageParser::new(Protocol::OpenAiResponses);
            p.feed(data);
            p.feed(suffix);
            p.finish();
            assert_eq!(p.usage().unwrap().total_tokens, Some(12));
            assert!(p.terminal() != StreamTerminal::Completed);
        }
    }

    #[test]
    fn responses_nonterminal_or_ambiguous_payload_is_not_success() {
        for payload in [
            "",
            "data: [DONE]\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"response.completed\"}\n",
            "data: {\"response\":{\"type\":\"response.completed\",\"status\":\"completed\"}}\n",
            "data: {\"type\":\"response.completed\",\"usage\":{\"input_tokens\":1}}\n",
            "data: {\"type\":\"response.completed\",\"response\":null}\n",
            "data: {\"type\":\"response.completed\",\"response\":[]}\n",
            "data: [\"response.completed\",{}]\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"status\":null}}\n",
            "data: {\"type\":\"response.incomplete\",\"response\":{\"status\":\"completed\"}}\n",
            "data: {\"type\":\"response.incomplete\",\"type\":\"response.completed\",\"response\":{}}\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"incomplete\",\"status\":\"completed\"}}\n",
            "data: {\"type\":\"response.completed\",\"response\":null,\"response\":{}}\n",
            "data: {\"type\":\"response.completed\",\"response\":{}}\ndata: {}\n",
        ] {
            let mut p = StreamUsageParser::new(Protocol::OpenAiResponses);
            p.feed(format!("event: response.completed\n{payload}\n").as_bytes());
            p.finish();
            assert!(p.terminal() != StreamTerminal::Completed, "误认终局: {payload:?}");
        }
    }

    #[test]
    fn responses_terminal_fields_must_be_json_strings() {
        let accepted: Vec<_> = [
            r#"{"type":{"response.completed":null},"response":{}}"#,
            r#"{"type":"response.completed","response":{"status":{"completed":null}}}"#,
        ]
        .into_iter()
        .filter(|payload| {
            let mut p = StreamUsageParser::new(Protocol::OpenAiResponses);
            p.feed(format!("data: {payload}\n\n").as_bytes());
            p.terminal() == StreamTerminal::Completed
        })
        .collect();
        assert!(accepted.is_empty(), "误认非字符串字段: {accepted:?}");
    }

    #[test]
    fn responses_failure_wins_in_either_order() {
        let success = b"data: {\"type\":\"response.completed\",\"response\":{}}\n\n";
        let failure = b"data: {\ndata: \"type\":\"response.failed\"}\n\n";
        for events in [[failure.as_slice(), success.as_slice()], [success, failure]] {
            let mut p = StreamUsageParser::new(Protocol::OpenAiResponses);
            for event in events {
                p.feed(event);
            }
            assert!(p.terminal() == StreamTerminal::Failed);
        }
        // 既有兼容：EOF 残行的显式失败不会被先前终局掩盖。
        let mut p = StreamUsageParser::new(Protocol::OpenAiResponses);
        p.feed(success);
        p.feed(b"data: {\"type\":\"response.failed\"}");
        p.finish();
        assert!(p.terminal() == StreamTerminal::Failed);
    }

    #[test]
    fn responses_multiline_failure_with_duplicate_response_wins_in_either_order() {
        let success = b"data: {\"type\":\"response.completed\",\"response\":{}}\n\n";
        let failure =
            b"data: {\"type\":\"response.failed\",\ndata: \"response\":{},\"response\":{}}\n\n";
        for events in [[failure.as_slice(), success.as_slice()], [success, failure]] {
            let mut p = StreamUsageParser::new(Protocol::OpenAiResponses);
            for event in events {
                p.feed(event);
            }
            p.finish();
            assert!(p.terminal() == StreamTerminal::Failed);
        }
    }

    #[test]
    fn responses_multiline_failure_still_requires_unambiguous_type() {
        for payload in [
            "data: {\"type\":\"response.completed\",\ndata: \"type\":\"response.failed\",\"response\":{}}\n\n",
            "data: {\"type\":\"response.failed\",\ndata: \"type\":\"response.failed\"}\n\n",
        ] {
            let mut p = StreamUsageParser::new(Protocol::OpenAiResponses);
            p.feed(payload.as_bytes());
            assert!(p.terminal() == StreamTerminal::Open);
        }
    }

    #[test]
    fn responses_leading_bom_is_split_safe_and_retains_usage() {
        let data = r#"data: {"type":"response.completed","response":{"usage":{"input_tokens":8,"output_tokens":4}}}"#;
        let observed = ["\n", "\r\n"].map(|eol| {
            let mut p = StreamUsageParser::new(Protocol::OpenAiResponses);
            let before_blank = format!("\u{feff}{data}{eol}");
            p.feed(b"");
            for byte in before_blank.as_bytes() {
                p.feed(std::slice::from_ref(byte));
                assert!(p.terminal() != StreamTerminal::Completed);
            }
            for byte in eol.as_bytes() {
                p.feed(std::slice::from_ref(byte));
            }
            p.finish();
            (
                p.terminal() == StreamTerminal::Completed,
                p.usage().unwrap().total_tokens,
            )
        });
        assert_eq!(observed, [(true, Some(12)); 2]);
    }

    #[test]
    fn responses_bom_is_not_stripped_twice_or_inside_the_stream() {
        let oversized_comment = format!(":{}\n", " ".repeat(MAX_RESPONSES_EVENT_DATA_BYTES + 64));
        for prefix in ["\u{feff}", "\n", ": comment\r\n", &oversized_comment] {
            let mut p = StreamUsageParser::new(Protocol::OpenAiResponses);
            p.feed(prefix.as_bytes());
            p.feed(b"\xef\xbb\xbfdata: {\"type\":\"response.completed\",\"response\":{}}\n\n");
            assert!(p.terminal() != StreamTerminal::Completed);
        }
    }

    #[test]
    fn responses_oversized_leading_bom_data_line_discards_its_event() {
        let success = b"data: {\"type\":\"response.completed\",\"response\":{}}\n\n";
        let line = format!(
            "\u{feff}data: {}\r\n",
            " ".repeat(MAX_RESPONSES_EVENT_DATA_BYTES + 64)
        );
        let observed = [2, line.len()].map(|chunk_size| {
            let mut p = StreamUsageParser::new(Protocol::OpenAiResponses);
            for chunk in line.as_bytes().chunks(chunk_size) {
                p.feed(chunk);
            }
            p.feed(success);
            let discarded = p.terminal() != StreamTerminal::Completed;
            p.feed(success);
            (discarded, p.terminal() == StreamTerminal::Completed)
        });
        assert_eq!(observed, [(true, true); 2]);
    }

    #[test]
    fn responses_leading_bom_does_not_reduce_the_event_data_limit() {
        let data = r#"{"type":"response.completed","response":{}}"#;
        let line = format!(
            "\u{feff}data: {}{data}\r\n\r\n",
            " ".repeat(MAX_RESPONSES_EVENT_DATA_BYTES - data.len())
        );
        let mut p = StreamUsageParser::new(Protocol::OpenAiResponses);
        p.feed(line.as_bytes());
        assert!(p.terminal() == StreamTerminal::Completed);
    }

    #[test]
    fn responses_overflow_discards_only_the_current_event() {
        let success = b"data: {\"type\":\"response.completed\",\"response\":{}}\n";
        for line_size in [600 * 1024, 1024 * 1024] {
            let mut p = StreamUsageParser::new(Protocol::OpenAiResponses);
            // 空白 data 行仅作 JSON 空白；若忽略聚合上限或跳过超限单行，仍可误认成功。
            let line = format!("data: {}\n", " ".repeat(line_size));
            for _ in 0..2 {
                for chunk in line.as_bytes().chunks(8192) {
                    p.feed(chunk);
                }
            }
            p.feed(success);
            p.feed(b"\n");
            assert!(p.terminal() != StreamTerminal::Completed);
            p.feed(success);
            p.feed(b"\n");
            assert!(p.terminal() == StreamTerminal::Completed);
        }
    }

    #[test]
    fn responses_event_at_data_limit_is_accepted() {
        let mut p = StreamUsageParser::new(Protocol::OpenAiResponses);
        let data = br#"{"type":"response.completed","response":{}}"#;
        let line = format!(
            "data: {}{}\r\n\r\n",
            " ".repeat(1024 * 1024 - data.len()),
            std::str::from_utf8(data).unwrap()
        );
        p.feed(line.as_bytes());
        assert!(p.terminal() == StreamTerminal::Completed);
    }

    /// 原生 Responses 直通:`response.completed` 会**回显完整工具表**,整行
    /// 可能超过 256 KiB —— 行上限提到 1 MiB 后,这类**完整**行仍必须解析出
    /// 用量(旧上限按整行跳过 → 用量漏记,统计里少一次请求的 token)。
    #[test]
    fn responses_stream_completed_line_larger_than_256kib_still_yields_usage() {
        let mut p = StreamUsageParser::new(Protocol::OpenAiResponses);
        let padding = "x".repeat(300 * 1024);
        let line = format!(
            "data: {{\"type\":\"response.completed\",\"response\":{{\"tools\":[\"{}\"],\"usage\":{{\"input_tokens\":8,\"output_tokens\":4,\"total_tokens\":12}}}}}}\n\n",
            padding
        );
        assert!(line.len() > 256 * 1024);
        assert!(line.len() < 1024 * 1024);
        p.feed(line.as_bytes());
        p.finish();
        let u = p.usage().expect("超大但完整的完成行必须解析出用量");
        assert_eq!(u.prompt_tokens, Some(8));
        assert_eq!(u.completion_tokens, Some(4));
        assert_eq!(u.total_tokens, Some(12));
    }

    #[test]
    fn responses_incomplete_and_failed_keep_actual_usage() {
        for event in ["response.incomplete", "response.failed"] {
            let mut parser = StreamUsageParser::new(Protocol::OpenAiResponses);
            parser.feed(format!("data: {{\"type\":\"{event}\",\"response\":{{\"usage\":{{\"input_tokens\":31,\"output_tokens\":7,\"total_tokens\":38}}}}}}\n\n").as_bytes());
            assert_eq!(parser.usage().unwrap().total_tokens, Some(38));
            let mut parser = StreamUsageParser::new(Protocol::OpenAiResponses);
            parser.feed(format!("data: {{\"type\":\"{event}\",\"response\":{{}}}}\n\n").as_bytes());
            assert!(parser.usage().is_none(), "不造数");
        }
    }

    #[test]
    fn stream_chunk_split_across_events_is_buffered() {
        let mut p = StreamUsageParser::new(Protocol::OpenAiChat);
        p.feed(b"data: {\"choices\":[],\"usage\":{\"prompt_to");
        assert!(p.usage().is_none());
        p.feed(b"kens\":3,\"completion_tokens\":2,\"total_tokens\":5}}\n\n");
        assert_eq!(p.usage().unwrap().total_tokens, Some(5));
    }

    #[test]
    fn non_stream_extracts_by_protocol() {
        let chat = br#"{"usage":{"prompt_tokens":1,"completion_tokens":2,"total_tokens":3}}"#;
        assert_eq!(
            extract_usage_non_stream(chat, Protocol::OpenAiChat)
                .unwrap()
                .total_tokens,
            Some(3)
        );
        let ant = br#"{"usage":{"input_tokens":4,"output_tokens":6}}"#;
        let u = extract_usage_non_stream(ant, Protocol::Anthropic).unwrap();
        assert_eq!(u.prompt_tokens, Some(4));
        assert_eq!(u.total_tokens, Some(10));
    }

    #[test]
    fn inject_adds_stream_options_only_for_streaming_chat() {
        let streaming = br#"{"model":"m","stream":true,"messages":[]}"#;
        let out = crate::gateway::pipeline::inject_include_usage(streaming);
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(v["stream_options"]["include_usage"], true);
        // 非流式不注入
        let non = br#"{"model":"m","messages":[]}"#;
        let out = crate::gateway::pipeline::inject_include_usage(non);
        assert!(serde_json::from_slice::<serde_json::Value>(&out)
            .unwrap()
            .get("stream_options")
            .is_none());
        // 已有 stream_options 不覆盖
        let has = br#"{"model":"m","stream":true,"stream_options":{"include_usage":false}}"#;
        let out = crate::gateway::pipeline::inject_include_usage(has);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&out).unwrap()["stream_options"]
                ["include_usage"],
            false
        );
    }

    // ── 2026-10-21 实现期补充用例 ────────────────────────────────────────

    /// Anthropic 真实流的 `message_start` 带 `output_tokens` 占位(常为 1),
    /// 真正的输出量在 `message_delta`。占位值**不取**(截断流不许造数),
    /// 真值到达时填进 completion 槽。
    #[test]
    fn anthropic_message_delta_overrides_placeholder_output() {
        let mut p = StreamUsageParser::new(Protocol::Anthropic);
        p.feed(
            b"data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":25,\"output_tokens\":1}}}\n\n",
        );
        // 占位值不得进槽:此刻 completion 仍是 None(不造数,spec §3.6)。
        assert_eq!(p.usage().unwrap().completion_tokens, None);
        p.feed(b"data: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":12}}\n\n");
        let u = p.usage().unwrap();
        assert_eq!(u.completion_tokens, Some(12));
        assert_eq!(u.total_tokens, Some(37));
    }

    /// Anthropic 流被上游截断(只有 `message_start`,没有 `message_delta`)
    /// → 只记 input 侧,completion / total 留空(**不造数**:占位
    /// `output_tokens` 不取)。
    #[test]
    fn anthropic_truncated_stream_does_not_invent_output_tokens() {
        let mut p = StreamUsageParser::new(Protocol::Anthropic);
        p.feed(
            b"data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":25,\"output_tokens\":1}}}\n\n",
        );
        let u = p.usage().unwrap();
        assert_eq!(u.prompt_tokens, Some(25));
        assert_eq!(u.completion_tokens, None);
        assert_eq!(u.total_tokens, None);
    }

    /// 覆盖语义锁:同一协议里**后到的非空 usage 覆盖先到的**(Chat 两个
    /// usage chunk → 后者胜)。
    #[test]
    fn later_usage_chunk_overrides_earlier_one() {
        let mut p = StreamUsageParser::new(Protocol::OpenAiChat);
        p.feed(b"data: {\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":1}}\n\n");
        let u = p.usage().unwrap();
        assert_eq!(u.prompt_tokens, Some(10));
        assert_eq!(u.completion_tokens, Some(1));
        p.feed(
            b"data: {\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":7,\"total_tokens\":17}}\n\n",
        );
        let u = p.usage().unwrap();
        assert_eq!(u.completion_tokens, Some(7), "后到的 usage 必须覆盖先到的");
        assert_eq!(u.total_tokens, Some(17));
    }

    /// SSE 规范允许 `data:` 后不带空格(部分上游这么发)。
    #[test]
    fn data_prefix_without_space_is_accepted() {
        let mut p = StreamUsageParser::new(Protocol::OpenAiChat);
        p.feed(b"data:{\"choices\":[],\"usage\":{\"prompt_tokens\":3,\"total_tokens\":3}}\n\n");
        assert_eq!(p.usage().unwrap().prompt_tokens, Some(3));
    }

    /// 上游没给 usage → None(不造数、不记空事件)。
    #[test]
    fn no_usage_yields_none() {
        let mut p = StreamUsageParser::new(Protocol::OpenAiChat);
        p.feed(b"data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\ndata: [DONE]\n\n");
        assert!(p.usage().is_none());
        assert!(extract_usage_non_stream(br#"{"choices":[]}"#, Protocol::OpenAiChat).is_none());
        assert!(extract_usage_non_stream(br#"{"usage":null}"#, Protocol::OpenAiChat).is_none());
        assert!(extract_usage_non_stream(b"not json", Protocol::OpenAiChat).is_none());
    }

    /// 非流式 Responses 口径(input/output)。
    #[test]
    fn non_stream_responses_uses_input_output_tokens() {
        let body = br#"{"usage":{"input_tokens":7,"output_tokens":5,"total_tokens":12}}"#;
        let u = extract_usage_non_stream(body, Protocol::OpenAiResponses).unwrap();
        assert_eq!(u.prompt_tokens, Some(7));
        assert_eq!(u.completion_tokens, Some(5));
        assert_eq!(u.total_tokens, Some(12));
    }

    #[test]
    fn responses_cancelled_and_error_and_anthropic_error_extract_usage() {
        // Responses response.cancelled with nested /response/usage
        let mut p = StreamUsageParser::new(Protocol::OpenAiResponses);
        p.feed(b"data: {\"type\":\"response.cancelled\",\"response\":{\"usage\":{\"input_tokens\":40,\"output_tokens\":9,\"total_tokens\":49}}}\n\n");
        p.finish();
        assert!(p.terminal() == StreamTerminal::Failed);
        assert_eq!(p.usage().unwrap().total_tokens, Some(49));

        // Responses error with top-level usage
        let mut p = StreamUsageParser::new(Protocol::OpenAiResponses);
        p.feed(b"data: {\"type\":\"error\",\"error\":{\"message\":\"over\"},\"usage\":{\"input_tokens\":100,\"output_tokens\":25,\"total_tokens\":125}}\n\n");
        p.finish();
        assert!(p.terminal() == StreamTerminal::Failed);
        assert_eq!(p.usage().unwrap().total_tokens, Some(125));
        assert_eq!(p.usage().unwrap().prompt_tokens, Some(100));

        // Anthropic error event with top-level usage
        let mut p = StreamUsageParser::new(Protocol::Anthropic);
        p.feed(b"event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\"},\"usage\":{\"input_tokens\":300,\"output_tokens\":50}}\n\n");
        p.finish();
        assert!(p.terminal() == StreamTerminal::Failed);
        let u = p.usage().unwrap();
        assert_eq!(u.prompt_tokens, Some(300));
        assert_eq!(u.completion_tokens, Some(50));
        assert_eq!(u.total_tokens, Some(350));
    }

    #[test]
    fn responses_eof_residual_line_matches_max_responses_line_bytes_and_bom_threshold() {
        let base_data = b"data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":11,\"output_tokens\":7,\"total_tokens\":18}}}";
        assert!(base_data.len() < MAX_USAGE_LINE_BYTES);

        // 首行之后（first_line_seen = true）：
        // - 1 MiB / 1 MiB + 6（"data: " + 1 MiB）/ 1 MiB + 7（含 EOF 尾 `\r`）：残行未超限且 data <= 1 MiB，提取用量。
        for (target_len, trailing_cr) in [
            (MAX_USAGE_LINE_BYTES, false),
            (MAX_USAGE_LINE_BYTES + b"data: ".len(), false),
            (MAX_USAGE_LINE_BYTES + b"data: \r".len(), true),
        ] {
            let mut line = base_data.to_vec();
            let pad_to = if trailing_cr {
                target_len - 1
            } else {
                target_len
            };
            line.resize(pad_to, b' ');
            if trailing_cr {
                line.push(b'\r');
            }
            let mut p = StreamUsageParser::new(Protocol::OpenAiResponses);
            p.feed(b"\n");
            p.feed(&line);
            p.finish();
            assert!(p.terminal() == StreamTerminal::Open, "len={target_len}");
            let u = p
                .usage()
                .unwrap_or_else(|| panic!("len={target_len} must extract usage"));
            assert_eq!(u.prompt_tokens, Some(11));
            assert_eq!(u.completion_tokens, Some(7));
            assert_eq!(u.total_tokens, Some(18));
        }

        // 恰好 1 MiB + 8（MAX_RESPONSES_LINE_BYTES）：
        // - 完整 `\r\n` 行：data = 1 MiB，可提取用量（但 finish 无空行仍 Open）；
        // - 无 `\r\n` 的 1 MiB + 8 残行：data = 1 MiB + 2 > MAX_RESPONSES_EVENT_DATA_BYTES，被事件上限跳过；
        // - 1 MiB + 9 行：超过 line_limit，直接在 feed 被 skip_oversized_line 跳过。
        {
            let mut line = base_data.to_vec();
            line.resize(MAX_USAGE_LINE_BYTES + b"data: ".len(), b' ');
            line.extend_from_slice(b"\r\n");
            assert_eq!(line.len(), MAX_RESPONSES_LINE_BYTES);
            let mut p = StreamUsageParser::new(Protocol::OpenAiResponses);
            p.feed(b"\n");
            p.feed(&line);
            p.finish();
            assert!(p.terminal() == StreamTerminal::Open);
            assert_eq!(p.usage().unwrap().total_tokens, Some(18));
        }
        for over_len in [MAX_RESPONSES_LINE_BYTES, MAX_RESPONSES_LINE_BYTES + 1] {
            let mut line = base_data.to_vec();
            line.resize(over_len, b' ');
            let mut p = StreamUsageParser::new(Protocol::OpenAiResponses);
            p.feed(b"\n");
            p.feed(&line);
            p.finish();
            assert!(p.usage().is_none(), "over_len={over_len}");
        }

        // 首行带 UTF-8 BOM（first_line_seen = false）：line_limit 允许额外 +3 字节 BOM。
        for (target_len, trailing_cr) in [
            (MAX_USAGE_LINE_BYTES + UTF8_BOM.len(), false),
            (
                MAX_USAGE_LINE_BYTES + b"data: ".len() + UTF8_BOM.len(),
                false,
            ),
            (
                MAX_USAGE_LINE_BYTES + b"data: \r".len() + UTF8_BOM.len(),
                true,
            ),
        ] {
            let mut line = Vec::with_capacity(target_len);
            line.extend_from_slice(UTF8_BOM);
            line.extend_from_slice(base_data);
            let pad_to = if trailing_cr {
                target_len - 1
            } else {
                target_len
            };
            line.resize(pad_to, b' ');
            if trailing_cr {
                line.push(b'\r');
            }
            let mut p = StreamUsageParser::new(Protocol::OpenAiResponses);
            p.feed(&line);
            p.finish();
            assert!(p.terminal() == StreamTerminal::Open, "bom len={target_len}");
            let u = p
                .usage()
                .unwrap_or_else(|| panic!("bom len={target_len} must extract usage"));
            assert_eq!(u.total_tokens, Some(18));
        }

        // 带 BOM 恰好 1 MiB + 8 + 3 字节完整 `\r\n` 行可提取；+1 字节超限被丢弃。
        {
            let mut line = Vec::with_capacity(MAX_RESPONSES_LINE_BYTES + UTF8_BOM.len());
            line.extend_from_slice(UTF8_BOM);
            line.extend_from_slice(base_data);
            line.resize(
                MAX_USAGE_LINE_BYTES + b"data: ".len() + UTF8_BOM.len(),
                b' ',
            );
            line.extend_from_slice(b"\r\n");
            assert_eq!(line.len(), MAX_RESPONSES_LINE_BYTES + UTF8_BOM.len());
            let mut p = StreamUsageParser::new(Protocol::OpenAiResponses);
            p.feed(&line);
            p.finish();
            assert!(p.terminal() == StreamTerminal::Open);
            assert_eq!(p.usage().unwrap().total_tokens, Some(18));
        }
        {
            let target_len = MAX_RESPONSES_LINE_BYTES + UTF8_BOM.len() + 1;
            let mut line = Vec::with_capacity(target_len);
            line.extend_from_slice(UTF8_BOM);
            line.extend_from_slice(base_data);
            line.resize(target_len, b' ');
            let mut p = StreamUsageParser::new(Protocol::OpenAiResponses);
            p.feed(&line);
            p.finish();
            assert!(p.usage().is_none());
        }
    }
}
