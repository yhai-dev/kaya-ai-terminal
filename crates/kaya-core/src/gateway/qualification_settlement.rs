//! 合成发送的原始回包证据。与产品用量解析及下游适配分离。

use std::fmt;
use std::marker::PhantomData;
use std::sync::Arc;

use parking_lot::Mutex;
use serde::de::{value::MapAccessDeserializer, IgnoredAny, MapAccess, Visitor};
use serde::{Deserialize, Deserializer};

use super::{
    AttemptTotals, Batch, CloseReason, EventKind, MeteringPrice, SettlementOutcome, SyntheticWire,
    TerminalKind, UnknownDiagnostic, MAX_LIVE_SSE_BYTES, MAX_METERED_BODY_BYTES,
};
use crate::gateway::adapters::responses_to_chat::SseFramer;

pub(crate) struct QualificationAttempt {
    batch: Option<Arc<Mutex<Batch>>>,
    sequence: usize,
    reserved: AttemptTotals,
    wire: SyntheticWire,
    model: Arc<str>,
    price: MeteringPrice,
    sse: Sse,
    /// Task 5K：上游 HTTP status；0 = 无响应（连接错误/超时/未收到）。
    http_status: u16,
}

impl QualificationAttempt {
    pub(super) fn new(
        batch: Arc<Mutex<Batch>>,
        sequence: usize,
        reserved: AttemptTotals,
        wire: SyntheticWire,
        model: Arc<str>,
        price: MeteringPrice,
    ) -> Self {
        Self {
            batch: Some(batch),
            sequence,
            reserved,
            wire,
            model,
            price,
            sse: Sse::default(),
            http_status: 0,
        }
    }

    /// 返回本 attempt 在批次内的单调序号（1-based），供本地 loopback `LiveTap` 精确绑定。
    pub(crate) fn sequence(&self) -> usize {
        self.sequence
    }

    /// Task 5K：记录上游 HTTP status（200 / 非 200 由 server 传入）。
    pub(crate) fn observe_http_status(&mut self, status: u16) {
        self.http_status = status;
    }

    /// Task 5K：上游非 200 的固定收口（状态写入诊断；结算仍为 Unknown）。
    pub(crate) fn close_http_status(mut self, status: u16) {
        self.http_status = status;
        self.close(SettlementOutcome::Unknown, CloseReason::HttpNon2xx);
    }

    /// Task 5K：连接/传输错误的固定收口（无 HTTP 响应，http=0）。
    pub(crate) fn close_transport_error(mut self) {
        self.close(SettlementOutcome::Unknown, CloseReason::TransportError);
    }

    /// Task 5K：等待响应头超时的固定收口（无 HTTP 响应，http=0）。
    pub(crate) fn close_timeout(mut self) {
        self.close(SettlementOutcome::Unknown, CloseReason::Timeout);
    }

    /// Task 5K：feed 解析失败的固定收口（保留已观察到的终局诊断）。
    pub(crate) fn close_feed_invalid(mut self) {
        self.close(SettlementOutcome::Unknown, CloseReason::FeedInvalid);
    }

    pub(crate) fn feed_sse(&mut self, chunk: &[u8]) {
        if self.batch.is_some()
            && self
                .sse
                .feed(chunk, self.wire, &self.model, self.reserved, self.price)
                .is_none()
        {
            self.close(SettlementOutcome::Unknown, CloseReason::FeedInvalid);
            self.sse = Sse::default();
        }
    }

    // 真实 EOF 时已能判否，不能等下游继续 poll；成功仍等适配及还原收尾。
    pub(crate) fn observe_sse_eof(&mut self) {
        if self.sse.terminal_outcome().is_none() {
            self.close(SettlementOutcome::Unknown, CloseReason::Eof);
            self.sse = Sse::default();
        }
    }

    pub(crate) fn finish_sse(mut self) {
        let outcome = self
            .sse
            .terminal_outcome()
            .unwrap_or(SettlementOutcome::Unknown);
        self.close(outcome, CloseReason::Finish);
    }

    pub(crate) fn finish_json(mut self, body: &[u8]) {
        let outcome = self
            .measure_json(body)
            .unwrap_or(SettlementOutcome::Unknown);
        self.close(outcome, CloseReason::Finish);
    }

    fn measure_json(&self, body: &[u8]) -> Option<SettlementOutcome> {
        if body.len() > MAX_METERED_BODY_BYTES {
            return None;
        }
        let text = std::str::from_utf8(body).ok()?;
        match self.wire {
            SyntheticWire::Responses => {
                object::<ResponsesResult>(text)?.measure(&self.model, self.reserved, self.price)
            }
            SyntheticWire::ChatCompletions => {
                let result: ChatResult = object(text)?;
                let mut indices = std::collections::BTreeSet::new();
                if result.object != "chat.completion"
                    || result.model != *self.model
                    || result.error.is_some()
                    || result.choices.is_empty()
                    || result
                        .status
                        .as_deref()
                        .is_some_and(|status| status != "completed")
                    || result.end_turn == Some(false)
                    || result.incomplete_details.is_some()
                    || !result.choices.iter().all(|choice| {
                        let _ = &choice.0.message;
                        indices.insert(choice.0.index)
                            && matches!(
                                choice.0.finish_reason.as_deref(),
                                Some("stop" | "tool_calls" | "function_call")
                            )
                    })
                    || result.kind.as_deref() == Some("error")
                {
                    return None;
                }
                result
                    .usage
                    .0
                    .measure(self.reserved, self.price)
                    .map(SettlementOutcome::Measured)
            }
        }
    }

    fn close(&mut self, outcome: SettlementOutcome, reason: CloseReason) {
        let Some(batch) = self.batch.take() else {
            return;
        };
        let mut batch = batch.lock();
        let row = &mut batch.settlements[self.sequence - 1];
        debug_assert_eq!(row.outcome, SettlementOutcome::Pending);
        row.outcome = outcome;
        if outcome == SettlementOutcome::Unknown {
            let diagnostic = UnknownDiagnostic {
                sequence: self.sequence,
                close: reason,
                terminal: self.sse.terminal_kind,
                event: self.sse.last_event,
                terminal_has_usage: self.sse.terminal_has_usage,
                http_status: self.http_status,
            };
            // Task 5K fix round 2：固定诊断走 **stdout**。Memory fixture 的
            // 控制/结果通道是 stderr（`memory_control::serve_stdio`），写
            // stderr 会污染 `fixture_control_frame`；fixture helper 的
            // stdout 为 null，libtest 在测试中捕获 stdout，均不冲突。
            println!("{}", diagnostic.line());
            row.diagnostic = Some(diagnostic);
            batch.measurement_unknown = true;
        }
    }
}

impl Drop for QualificationAttempt {
    fn drop(&mut self) {
        self.close(SettlementOutcome::Unknown, CloseReason::Drop);
    }
}

/// 按价格口径构造实测 totals 并核对预留：
/// - Synthetic：input 必须逐字等于预留（字节口径），cost 用合成公式；
/// - Live：cost 用冻结单价重算，只要求实测落在预留内（真实 token 数
///   必然不超过字节上界，但绝不假定相等）。
fn measure(
    input: u64,
    output: u64,
    total: Option<u64>,
    reserved: AttemptTotals,
    price: MeteringPrice,
) -> Option<AttemptTotals> {
    if total.is_some_and(|t| input.checked_add(output) != Some(t)) {
        return None;
    }
    let actual = AttemptTotals::metered(input, output, price)?;
    match price {
        MeteringPrice::Synthetic => {
            (input == reserved.input_tokens && actual.fits_within(reserved)).then_some(actual)
        }
        MeteringPrice::Live(_) => actual.fits_within(reserved).then_some(actual),
    }
}

// Serde 派生的 struct 默认也接受位置数组；在每个协议对象上只开放 map。
struct Object<T>(T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Object<T> {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        struct MapOnly<T>(PhantomData<T>);

        impl<'de, T: Deserialize<'de>> Visitor<'de> for MapOnly<T> {
            type Value = Object<T>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a JSON object")
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                T::deserialize(MapAccessDeserializer::new(map)).map(Object)
            }
        }

        de.deserialize_map(MapOnly(PhantomData))
    }
}

fn object<'de, T: Deserialize<'de>>(text: &'de str) -> Option<T> {
    serde_json::from_str::<Object<T>>(text)
        .ok()
        .map(|value| value.0)
}

// total_tokens 可缺省；一旦提供就必须是明确的整数（不能为 null）。
fn present_u64<'de, D: Deserializer<'de>>(de: D) -> Result<Option<u64>, D::Error> {
    u64::deserialize(de).map(Some)
}

#[derive(Deserialize)]
struct ResponsesUsage {
    input_tokens: u64,
    output_tokens: u64,
    #[serde(default, deserialize_with = "present_u64")]
    total_tokens: Option<u64>,
}

#[derive(Deserialize)]
struct ResponsesResult {
    status: String,
    model: String,
    usage: Object<ResponsesUsage>,
    error: Option<IgnoredAny>,
    incomplete_details: Option<IgnoredAny>,
    end_turn: Option<bool>,
}

impl ResponsesResult {
    /// 终局计量：completed → `Measured`；failed 且带 usage → `Failed`
    /// （显式失败终局，真实用量可结算，批次不封闭）。其余形态 None。
    fn measure(
        self,
        model: &str,
        reserved: AttemptTotals,
        price: MeteringPrice,
    ) -> Option<SettlementOutcome> {
        if self.model != model {
            return None;
        }
        let usage = self.usage.0;
        match self.status.as_str() {
            "completed" => {
                if self.error.is_some()
                    || self.incomplete_details.is_some()
                    || self.end_turn == Some(false)
                {
                    return None;
                }
                measure(
                    usage.input_tokens,
                    usage.output_tokens,
                    usage.total_tokens,
                    reserved,
                    price,
                )
                .map(SettlementOutcome::Measured)
            }
            "failed" => {
                // 显式失败：error 详情不回显、不参与计量；usage 必须可解析
                // 且落在预留内才结算为 Failed，否则保持 Unknown（保守）。
                measure(
                    usage.input_tokens,
                    usage.output_tokens,
                    usage.total_tokens,
                    reserved,
                    price,
                )
                .map(SettlementOutcome::Failed)
            }
            _ => None,
        }
    }
}

#[derive(Deserialize)]
struct ChatUsage {
    prompt_tokens: u64,
    completion_tokens: u64,
    #[serde(default, deserialize_with = "present_u64")]
    total_tokens: Option<u64>,
}

impl ChatUsage {
    fn measure(self, reserved: AttemptTotals, price: MeteringPrice) -> Option<AttemptTotals> {
        measure(
            self.prompt_tokens,
            self.completion_tokens,
            self.total_tokens,
            reserved,
            price,
        )
    }
}

#[derive(Deserialize)]
struct ChatResult {
    object: String,
    model: String,
    usage: Object<ChatUsage>,
    choices: Vec<Object<ChatResultChoice>>,
    status: Option<String>,
    end_turn: Option<bool>,
    incomplete_details: Option<IgnoredAny>,
    error: Option<IgnoredAny>,
    #[serde(rename = "type")]
    kind: Option<String>,
}

#[derive(Deserialize)]
struct ChatResultChoice {
    index: u64,
    message: Object<IgnoredAny>,
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
struct ResponsesEvent {
    #[serde(rename = "type")]
    kind: String,
    /// 中性生命周期事件（created/in_progress）的 response 是未完结对象，
    /// 不能要求 completed usage；这里只要求它是 JSON 对象并忽略内容。
    response: Option<Object<IgnoredAny>>,
    delta: Option<String>,
    error: Option<IgnoredAny>,
    end_turn: Option<bool>,
    usage: Option<IgnoredAny>,
}

/// 终局事件单独按完整 `ResponsesResult` 解析：status/model/usage 等
/// 字段仍必须齐备；中性事件不得借此结构放行。
#[derive(Deserialize)]
struct ResponsesTerminalEvent {
    #[serde(rename = "type")]
    kind: String,
    response: Object<ResponsesResult>,
}

#[derive(Deserialize)]
struct ChatChunk {
    object: String,
    model: Option<String>,
    choices: Vec<Object<ChatChoice>>,
    status: Option<String>,
    end_turn: Option<bool>,
    incomplete_details: Option<IgnoredAny>,
    usage: Option<Object<ChatUsage>>,
    error: Option<IgnoredAny>,
    #[serde(rename = "type")]
    kind: Option<String>,
}

#[derive(Deserialize)]
struct ChatChoice {
    index: Option<u64>,
    #[serde(rename = "delta")]
    _delta: Object<IgnoredAny>,
    finish_reason: Option<String>,
}

#[derive(Clone, Copy)]
struct SettlementTerminal {
    totals: AttemptTotals,
    failed: bool,
}

#[derive(Default)]
enum SsePhase {
    #[default]
    Prefix,
    ChatUsage(AttemptTotals),
    Terminal(SettlementTerminal),
}

#[derive(Default)]
struct Sse {
    bytes_seen: usize,
    chat_choices: std::collections::BTreeMap<u64, bool>,
    pending: Vec<u8>,
    framer: SseFramer,
    phase: SsePhase,
    /// Task 5K：已观察到的终局事件类型（只用于 Unknown 诊断）。
    terminal_kind: TerminalKind,
    /// Task 5K：终局 response 是否存在 usage 字段（只看存在，不读值）。
    terminal_has_usage: bool,
    /// Task 5L：最近一个 SSE 事件对应的已知协议事件 token。
    last_event: EventKind,
}

impl Sse {
    fn terminal_outcome(&self) -> Option<SettlementOutcome> {
        match self.phase {
            SsePhase::Terminal(terminal) if self.pending.is_empty() => Some(if terminal.failed {
                SettlementOutcome::Failed(terminal.totals)
            } else {
                SettlementOutcome::Measured(terminal.totals)
            }),
            _ => None,
        }
    }

    fn feed(
        &mut self,
        chunk: &[u8],
        wire: SyntheticWire,
        model: &str,
        reserved: AttemptTotals,
        price: MeteringPrice,
    ) -> Option<()> {
        let max_bytes = match price {
            MeteringPrice::Synthetic => MAX_METERED_BODY_BYTES,
            MeteringPrice::Live(_) => MAX_LIVE_SSE_BYTES,
        };
        if chunk.len() > max_bytes.saturating_sub(self.bytes_seen) {
            return None;
        }
        self.bytes_seen += chunk.len();
        self.pending.extend_from_slice(chunk);
        while let Some(event) = self.framer.take_event(&mut self.pending) {
            let (name, data) = event_fields(&event)?;
            observe_event(name, data, &mut self.last_event);
            observe_terminal(
                name,
                data,
                &mut self.terminal_kind,
                &mut self.terminal_has_usage,
            );
            self.phase = match (&self.phase, wire) {
                (SsePhase::Prefix, SyntheticWire::Responses) => {
                    responses_event(name, data, model, reserved, price)?
                }
                (SsePhase::Prefix, SyntheticWire::ChatCompletions) if name.is_none() => {
                    chat_chunk(data, model, reserved, price, &mut self.chat_choices)?
                }
                (SsePhase::ChatUsage(totals), SyntheticWire::ChatCompletions)
                    if name.is_none() && data == "[DONE]" =>
                {
                    SsePhase::Terminal(SettlementTerminal {
                        totals: *totals,
                        failed: false,
                    })
                }
                _ => return None,
            };
        }
        if matches!(self.phase, SsePhase::Terminal(_)) && !self.pending.is_empty() {
            return None;
        }
        Some(())
    }
}

// 仅合成 framing：一个 data 行，Responses 可带一个同名 event 行。
fn event_fields(raw: &[u8]) -> Option<(Option<&str>, &str)> {
    let text = std::str::from_utf8(raw).ok()?;
    // SseFramer::take_event 保留最后一行自带的行尾换行符；仅接受 LF / CRLF，
    // 剥离末尾单个 \r\n 或 \n，仍严格拒绝事件体内部空行与裸 \r。
    let body = text
        .strip_suffix("\r\n")
        .or_else(|| text.strip_suffix('\n'))?;
    let mut name = None;
    let mut data = None;
    for line in body.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.contains('\r') {
            return None;
        }
        let (field, value) = line.split_once(':')?;
        let value = value.strip_prefix(' ').unwrap_or(value);
        match field {
            "event" if name.is_none() => name = Some(value),
            "data" if data.is_none() => data = Some(value),
            _ => return None,
        }
    }
    Some((name, data?))
}

/// Task 5L：记录最近一个 SSE 事件的已知协议类型（闭集；不读正文）。
fn observe_event(name: Option<&str>, data: &str, event: &mut EventKind) {
    let parsed = serde_json::from_str::<serde_json::Value>(data).ok();
    let type_value = parsed.as_ref().and_then(|value| value.get("type"));
    *event = match type_value {
        Some(serde_json::Value::String(value)) => EventKind::from_wire(Some(value)),
        // 非字符串 type 只折叠为 other，绝不回显原值。
        Some(_) => EventKind::Other,
        // data.type 缺失/不可解析时退回 event 名（仍走同一闭集）。
        None => EventKind::from_wire(name),
    };
}

/// Task 5K：只观察终局事件类型与 response 是否存在 usage 字段（不读值/
/// 正文）；用于 Unknown 结算诊断。未知事件不改诊断状态。
fn observe_terminal(name: Option<&str>, data: &str, kind: &mut TerminalKind, has_usage: &mut bool) {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(data) else {
        return;
    };
    let Some(event_type) = value.get("type").and_then(serde_json::Value::as_str) else {
        return;
    };
    if name.is_some_and(|name| name != event_type) {
        return;
    }
    let observed = match event_type {
        "response.completed" => TerminalKind::Completed,
        "response.failed" => TerminalKind::Failed,
        "response.incomplete" => TerminalKind::Incomplete,
        _ => return,
    };
    let response = value.get("response");
    let status = response
        .and_then(|response| response.get("status"))
        .and_then(serde_json::Value::as_str);
    *kind = match (observed, status) {
        (TerminalKind::Completed, Some("completed")) => TerminalKind::Completed,
        (TerminalKind::Failed, Some("failed")) => TerminalKind::Failed,
        (TerminalKind::Incomplete, Some("incomplete")) => TerminalKind::Incomplete,
        _ => TerminalKind::Other,
    };
    *has_usage = response
        .and_then(serde_json::Value::as_object)
        .is_some_and(|object| object.contains_key("usage"));
}

fn responses_event(
    name: Option<&str>,
    data: &str,
    model: &str,
    reserved: AttemptTotals,
    price: MeteringPrice,
) -> Option<SsePhase> {
    let event: ResponsesEvent = object(data)?;
    if name.is_some_and(|name| name != event.kind)
        || event.error.is_some()
        || event.end_turn == Some(false)
        || event.usage.is_some()
    {
        return None;
    }
    match event.kind.as_str() {
        // Task 5F：真实 provider 流式的最前置生命周期事件；response 是未完结
        // 对象（无 usage），只要求对象形状并保持 Prefix。
        "response.created" | "response.in_progress"
            if event.response.is_some() && event.delta.is_none() =>
        {
            Some(SsePhase::Prefix)
        }
        "response.output_text.delta"
        | "response.reasoning_summary_text.delta"
        | "response.function_call_arguments.delta"
        | "response.reasoning_text.delta"
        | "response.custom_tool_call_input.delta"
        | "response.refusal.delta"
            if event.response.is_none() && event.delta.is_some() =>
        {
            Some(SsePhase::Prefix)
        }
        // 其余真实中性生命周期事件（content/reasoning/tool-args/refusal 与
        // metadata）只校验无 response/delta/错误/usage 的非终局形状。
        "response.content_part.added"
        | "response.content_part.done"
        | "response.output_text.done"
        | "response.reasoning_summary_part.added"
        | "response.reasoning_summary_part.done"
        | "response.reasoning_summary_text.done"
        | "response.function_call_arguments.done"
        | "response.reasoning_text.done"
        | "response.custom_tool_call_input.done"
        | "response.refusal.done"
        | "response.metadata"
            if event.response.is_none() && event.delta.is_none() =>
        {
            Some(SsePhase::Prefix)
        }
        // 真实工具往返的 SSE 必须经 response.output_item.done 下发 function_call
        // （下游只有 streamed done item 会进工具分发）；它对计量是中性的：
        // 仍要求无 response / usage / delta，终局证据仍只能是 completed。
        //
        // Task 4C R1：真实 artifact 只在看到标准的
        // `response.output_item.added` 生命周期事件后才会发出
        // `item/agentMessage/delta`。该事件同样对计量中性（无 response /
        // usage / delta），按同一闭集校验后归入 Prefix；它不改变终局证据
        // 来源（仍只能是 response.completed / response.failed）。
        "response.output_item.done" | "response.output_item.added"
            if event.response.is_none() && event.delta.is_none() && event.usage.is_none() =>
        {
            Some(SsePhase::Prefix)
        }
        "response.completed" if event.delta.is_none() => {
            let terminal: ResponsesTerminalEvent = object(data)?;
            if terminal.kind != event.kind {
                return None;
            }
            let outcome = terminal.response.0.measure(model, reserved, price)?;
            let failed = matches!(outcome, SettlementOutcome::Failed(_));
            let totals = match outcome {
                SettlementOutcome::Measured(totals) | SettlementOutcome::Failed(totals) => totals,
                _ => return None,
            };
            Some(SsePhase::Terminal(SettlementTerminal { totals, failed }))
        }
        "response.failed" if event.delta.is_none() => {
            // 显式失败终局：带可结算 usage 的 failed 响应结算为 Failed；
            // 缺 response / usage 或超预留保持 feed 错误 → Unknown（保守）。
            let terminal: ResponsesTerminalEvent = object(data)?;
            if terminal.kind != event.kind {
                return None;
            }
            match terminal.response.0.measure(model, reserved, price)? {
                SettlementOutcome::Failed(totals) => Some(SsePhase::Terminal(SettlementTerminal {
                    totals,
                    failed: true,
                })),
                _ => None,
            }
        }
        _ => None,
    }
}

fn chat_chunk(
    data: &str,
    model: &str,
    reserved: AttemptTotals,
    price: MeteringPrice,
    choices_seen: &mut std::collections::BTreeMap<u64, bool>,
) -> Option<SsePhase> {
    let chunk: ChatChunk = object(data)?;
    if chunk.object != "chat.completion.chunk"
        || chunk
            .status
            .as_deref()
            .is_some_and(|status| status != "completed")
        || chunk.end_turn == Some(false)
        || chunk.incomplete_details.is_some()
        || chunk.error.is_some()
        || chunk.kind.as_deref() == Some("error")
        || chunk.model.as_deref().is_some_and(|m| m != model)
    {
        return None;
    }
    if chunk.choices.is_empty() {
        chunk.model?;
        if choices_seen.is_empty() || choices_seen.values().any(|finished| !finished) {
            return None;
        }
        Some(SsePhase::ChatUsage(
            chunk.usage?.0.measure(reserved, price)?,
        ))
    } else if chunk.usage.is_none() {
        let mut frame_indices = std::collections::BTreeSet::new();
        for choice in &chunk.choices {
            let index = choice.0.index?;
            if !frame_indices.insert(index) {
                return None;
            }
            if choices_seen.len() >= 1024 && !choices_seen.contains_key(&index) {
                return None;
            }
            let finished = choices_seen.entry(index).or_default();
            if *finished {
                return None;
            }
            match choice.0.finish_reason.as_deref() {
                None => {}
                Some("stop" | "tool_calls" | "function_call") => *finished = true,
                _ => return None,
            }
        }
        Some(SsePhase::Prefix)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const MODEL: &str = "m-real";

    fn reserved() -> AttemptTotals {
        AttemptTotals {
            requests: 1,
            input_tokens: 1_000_000,
            output_tokens: 1_000_000,
            cost_microusd: 10_000_000,
        }
    }

    fn sse(kind: &str, data: serde_json::Value) -> String {
        format!("event: {kind}\ndata: {data}\n\n")
    }

    fn run_with_reserved(events: Vec<String>, input_reserved: u64) -> Option<SettlementOutcome> {
        let mut reserved = reserved();
        // Synthetic metering 要求预留 input 与实测 input 精确一致。
        reserved.input_tokens = input_reserved;
        let mut sse_state = Sse::default();
        for event in events {
            sse_state.feed(
                event.as_bytes(),
                SyntheticWire::Responses,
                MODEL,
                reserved,
                MeteringPrice::Synthetic,
            )?;
        }
        sse_state.terminal_outcome()
    }

    fn run(events: Vec<String>) -> Option<SettlementOutcome> {
        run_with_reserved(events, 10)
    }

    fn measured(input: u64, output: u64) -> SettlementOutcome {
        SettlementOutcome::Measured(AttemptTotals {
            requests: 1,
            input_tokens: input,
            output_tokens: output,
            cost_microusd: 2 * input + 3 * output,
        })
    }

    fn completed(input: u64, output: u64) -> String {
        sse(
            "response.completed",
            json!({
                "type": "response.completed",
                "response": {
                    "id": "resp_test",
                    "status": "completed",
                    "model": MODEL,
                    "output": [],
                    "usage": {
                        "input_tokens": input,
                        "output_tokens": output,
                        "total_tokens": input + output
                    }
                }
            }),
        )
    }

    fn created(kind: &str) -> String {
        sse(
            kind,
            json!({
                "type": kind,
                "response": {
                    "id": "resp_test",
                    "object": "response",
                    "created_at": 1,
                    "status": "in_progress",
                    "model": MODEL,
                    "output": []
                }
            }),
        )
    }

    #[test]
    fn gateway_completion_evidence_chat_stream_requires_positive_consistent_finish_before_usage() {
        fn run_chat(chunks: &[serde_json::Value]) -> Option<SettlementOutcome> {
            let mut state = Sse::default();
            let mut limits = reserved();
            limits.input_tokens = 10;
            for chunk in chunks {
                state.feed(
                    format!("data: {chunk}\n\n").as_bytes(),
                    SyntheticWire::ChatCompletions,
                    MODEL,
                    limits,
                    MeteringPrice::Synthetic,
                )?;
            }
            state.feed(
                b"data: [DONE]\n\n",
                SyntheticWire::ChatCompletions,
                MODEL,
                limits,
                MeteringPrice::Synthetic,
            )?;
            state.terminal_outcome()
        }
        let chunk =
            |choices| json!({"object":"chat.completion.chunk","model":MODEL,"choices":choices});
        let usage = json!({"object":"chat.completion.chunk","model":MODEL,"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":2}});
        let finish = |reason| chunk(json!([{"index":0,"delta":{},"finish_reason":reason}]));
        assert_eq!(
            run_chat(&[finish("stop"), usage.clone()]),
            Some(measured(10, 2))
        );
        for chunks in [
            vec![usage.clone()],
            vec![
                chunk(json!([{"delta":{},"finish_reason":"stop"}])),
                usage.clone(),
            ],
            vec![
                chunk(json!([{"index":0,"delta":{}},{"index":0,"delta":{}}])),
                finish("stop"),
                usage.clone(),
            ],
            vec![finish("length"), usage.clone()],
            vec![finish("stop"), finish("length"), usage.clone()],
            vec![chunk(json!([{"index":0,"delta":{}}])), usage.clone()],
        ] {
            assert_eq!(run_chat(&chunks), None);
        }
    }

    /// Task 5F：DeepSeek 真实流式序列（created/in_progress/reasoning summary/
    /// content part/deltas/done）必须是中性 Prefix；只有 completed 结算
    /// Measured，并核对真实 token/cost。
    #[test]
    fn deepseek_stream_lifecycle_events_settle_measured() {
        let events = vec![
            created("response.created"),
            created("response.in_progress"),
            sse(
                "response.output_item.added",
                json!({
                    "type": "response.output_item.added",
                    "output_index": 0,
                    "item": {"id": "rs_1", "type": "reasoning"}
                }),
            ),
            sse(
                "response.reasoning_summary_part.added",
                json!({
                    "type": "response.reasoning_summary_part.added",
                    "item_id": "rs_1", "output_index": 0, "summary_index": 0,
                    "part": {"type": "summary_text", "text": ""}
                }),
            ),
            sse(
                "response.reasoning_summary_text.delta",
                json!({
                    "type": "response.reasoning_summary_text.delta",
                    "item_id": "rs_1", "output_index": 0, "summary_index": 0,
                    "delta": "think"
                }),
            ),
            sse(
                "response.reasoning_summary_text.delta",
                json!({
                    "type": "response.reasoning_summary_text.delta",
                    "item_id": "rs_1", "output_index": 0, "summary_index": 0,
                    "delta": "ing"
                }),
            ),
            sse(
                "response.output_item.added",
                json!({
                    "type": "response.output_item.added",
                    "output_index": 1,
                    "item": {"id": "msg_1", "type": "message"}
                }),
            ),
            sse(
                "response.content_part.added",
                json!({
                    "type": "response.content_part.added",
                    "item_id": "msg_1", "output_index": 1, "content_index": 0,
                    "part": {"type": "output_text", "text": ""}
                }),
            ),
            sse(
                "response.output_text.delta",
                json!({
                    "type": "response.output_text.delta",
                    "item_id": "msg_1", "output_index": 1, "content_index": 0,
                    "delta": "hi"
                }),
            ),
            sse(
                "response.output_text.delta",
                json!({
                    "type": "response.output_text.delta",
                    "item_id": "msg_1", "output_index": 1, "content_index": 0,
                    "delta": "!"
                }),
            ),
            sse(
                "response.reasoning_summary_text.done",
                json!({
                    "type": "response.reasoning_summary_text.done",
                    "item_id": "rs_1", "output_index": 0, "summary_index": 0,
                    "text": "thinking"
                }),
            ),
            sse(
                "response.reasoning_summary_part.done",
                json!({
                    "type": "response.reasoning_summary_part.done",
                    "item_id": "rs_1", "output_index": 0, "summary_index": 0,
                    "part": {"type": "summary_text", "text": "thinking"}
                }),
            ),
            sse(
                "response.output_item.done",
                json!({
                    "type": "response.output_item.done",
                    "output_index": 0,
                    "item": {"id": "rs_1", "type": "reasoning"}
                }),
            ),
            sse(
                "response.output_text.done",
                json!({
                    "type": "response.output_text.done",
                    "item_id": "msg_1", "output_index": 1, "content_index": 0,
                    "text": "hi!"
                }),
            ),
            sse(
                "response.content_part.done",
                json!({
                    "type": "response.content_part.done",
                    "item_id": "msg_1", "output_index": 1, "content_index": 0,
                    "part": {"type": "output_text", "text": "hi!"}
                }),
            ),
            sse(
                "response.output_item.done",
                json!({
                    "type": "response.output_item.done",
                    "output_index": 1,
                    "item": {"id": "msg_1", "type": "message"}
                }),
            ),
            completed(120, 30),
        ];
        assert_eq!(run_with_reserved(events, 120), Some(measured(120, 30)));
    }

    /// Task 5F：GPT 真实流式序列（content part / deltas / metadata）同样
    /// 不得把中性事件当终局。
    #[test]
    fn gpt_stream_lifecycle_events_settle_measured() {
        let events = vec![
            created("response.created"),
            created("response.in_progress"),
            sse(
                "response.output_item.added",
                json!({
                    "type": "response.output_item.added",
                    "output_index": 0,
                    "item": {"id": "msg_1", "type": "message"}
                }),
            ),
            sse(
                "response.content_part.added",
                json!({
                    "type": "response.content_part.added",
                    "item_id": "msg_1", "output_index": 0, "content_index": 0,
                    "part": {"type": "output_text", "text": ""}
                }),
            ),
            sse(
                "response.output_text.delta",
                json!({
                    "type": "response.output_text.delta",
                    "item_id": "msg_1", "output_index": 0, "content_index": 0,
                    "delta": "hello"
                }),
            ),
            sse(
                "response.output_text.delta",
                json!({
                    "type": "response.output_text.delta",
                    "item_id": "msg_1", "output_index": 0, "content_index": 0,
                    "delta": " world"
                }),
            ),
            sse(
                "response.metadata",
                json!({"type": "response.metadata", "metadata": {"trace": "zero-content"}}),
            ),
            sse(
                "response.output_text.done",
                json!({
                    "type": "response.output_text.done",
                    "item_id": "msg_1", "output_index": 0, "content_index": 0,
                    "text": "hello world"
                }),
            ),
            sse(
                "response.content_part.done",
                json!({
                    "type": "response.content_part.done",
                    "item_id": "msg_1", "output_index": 0, "content_index": 0,
                    "part": {"type": "output_text", "text": "hello world"}
                }),
            ),
            sse(
                "response.output_item.done",
                json!({
                    "type": "response.output_item.done",
                    "output_index": 0,
                    "item": {"id": "msg_1", "type": "message"}
                }),
            ),
            completed(100, 20),
        ];
        assert_eq!(run_with_reserved(events, 100), Some(measured(100, 20)));
    }

    /// Task 5F fix 1（I-1）：证据只有 `response.metadata`；裸 `metadata`
    /// 不得被接受为中性事件，仍按未知事件 Unknown。
    #[test]
    fn bare_metadata_stays_unknown_while_response_metadata_is_neutral() {
        assert_eq!(
            run_with_reserved(
                vec![
                    sse(
                        "metadata",
                        json!({"type": "metadata", "metadata": {"trace": "zero-content"}})
                    ),
                    completed(10, 2),
                ],
                10,
            ),
            None,
            "bare metadata must remain Unknown"
        );
        assert_eq!(
            run_with_reserved(
                vec![
                    sse(
                        "response.metadata",
                        json!({
                            "type": "response.metadata",
                            "metadata": {"trace": "zero-content"}
                        })
                    ),
                    completed(10, 2),
                ],
                10,
            ),
            Some(measured(10, 2)),
            "response.metadata stays a neutral lifecycle event"
        );
    }

    /// 中性生命周期严格边界：缺必要字段/未知事件/中性事件带 usage/无终局
    /// 都不得结算；终局仍必须带完整 response/usage。
    #[test]
    fn stream_lifecycle_events_stay_non_terminal_and_strict() {
        assert_eq!(
            run(vec![sse(
                "response.created",
                json!({"type": "response.created"})
            )]),
            None,
            "created without response must fail closed"
        );
        assert_eq!(
            run(vec![sse(
                "response.created",
                json!({"type": "response.created", "response": []})
            )]),
            None,
            "created response must be an object"
        );
        assert_eq!(
            run(vec![sse(
                "response.reasoning_summary_text.delta",
                json!({"type": "response.reasoning_summary_text.delta"})
            )]),
            None,
            "reasoning delta without delta string must fail closed"
        );
        assert_eq!(
            run(vec![sse(
                "response.in_progress",
                json!({
                    "type": "response.in_progress",
                    "response": {"status": "in_progress"},
                    "usage": {"input_tokens": 1, "output_tokens": 1}
                })
            )]),
            None,
            "neutral lifecycle with usage must fail closed"
        );
        assert_eq!(
            run(vec![sse(
                "response.future_event",
                json!({"type": "response.future_event"})
            )]),
            None,
            "unknown event must fail closed"
        );
        assert_eq!(
            run(vec![sse(
                "response.created",
                json!({
                    "type": "response.created",
                    "response": {"status": "in_progress"},
                    "end_turn": false
                })
            )]),
            None,
            "end_turn=false must fail closed"
        );
        assert_eq!(
            run(vec![
                created("response.created"),
                created("response.in_progress")
            ]),
            None,
            "neutral lifecycle without terminal stays Unknown"
        );
        assert_eq!(
            run(vec![
                completed(10, 2),
                sse(
                    "response.output_item.done",
                    json!({"type": "response.output_item.done"})
                )
            ]),
            None,
            "any frame after terminal must fail closed"
        );
        assert_eq!(
            run(vec![sse(
                "response.completed",
                json!({
                    "type": "response.completed",
                    "response": {"status": "completed", "model": MODEL, "output": []}
                })
            )]),
            None,
            "completed without usage must fail closed"
        );
    }

    /// Task 5M：真实风格 Responses 工具参数/推理正文/自定义工具输入/拒绝增量
    /// 与 done 事件均为中性 Prefix，不阻塞后续 `response.completed` 结算。
    #[test]
    fn responses_neutral_tool_reasoning_custom_and_refusal_streams_settle_measured() {
        let events = vec![
            created("response.created"),
            created("response.in_progress"),
            sse(
                "response.output_item.added",
                json!({
                    "type": "response.output_item.added",
                    "output_index": 0,
                    "item": {"id": "rs_1", "type": "reasoning"}
                }),
            ),
            sse(
                "response.reasoning_text.delta",
                json!({
                    "type": "response.reasoning_text.delta",
                    "item_id": "rs_1", "output_index": 0, "content_index": 0,
                    "delta": "step 1"
                }),
            ),
            sse(
                "response.reasoning_text.done",
                json!({
                    "type": "response.reasoning_text.done",
                    "item_id": "rs_1", "output_index": 0, "content_index": 0,
                    "text": "step 1"
                }),
            ),
            sse(
                "response.output_item.done",
                json!({
                    "type": "response.output_item.done",
                    "output_index": 0,
                    "item": {"id": "rs_1", "type": "reasoning"}
                }),
            ),
            sse(
                "response.output_item.added",
                json!({
                    "type": "response.output_item.added",
                    "output_index": 1,
                    "item": {"id": "fc_1", "type": "function_call", "name": "kaya_probe_function"}
                }),
            ),
            sse(
                "response.function_call_arguments.delta",
                json!({
                    "type": "response.function_call_arguments.delta",
                    "item_id": "fc_1", "output_index": 1,
                    "delta": "{\"word\":\"sam"
                }),
            ),
            sse(
                "response.function_call_arguments.delta",
                json!({
                    "type": "response.function_call_arguments.delta",
                    "item_id": "fc_1", "output_index": 1,
                    "delta": "ple\"}"
                }),
            ),
            sse(
                "response.function_call_arguments.done",
                json!({
                    "type": "response.function_call_arguments.done",
                    "item_id": "fc_1", "output_index": 1,
                    "arguments": "{\"word\":\"sample\"}"
                }),
            ),
            sse(
                "response.output_item.done",
                json!({
                    "type": "response.output_item.done",
                    "output_index": 1,
                    "item": {"id": "fc_1", "type": "function_call", "name": "kaya_probe_function"}
                }),
            ),
            sse(
                "response.output_item.added",
                json!({
                    "type": "response.output_item.added",
                    "output_index": 2,
                    "item": {"id": "ctc_1", "type": "custom_tool_call", "name": "apply_patch"}
                }),
            ),
            sse(
                "response.custom_tool_call_input.delta",
                json!({
                    "type": "response.custom_tool_call_input.delta",
                    "item_id": "ctc_1", "output_index": 2,
                    "delta": "*** Begin Patch"
                }),
            ),
            sse(
                "response.custom_tool_call_input.done",
                json!({
                    "type": "response.custom_tool_call_input.done",
                    "item_id": "ctc_1", "output_index": 2,
                    "input": "*** Begin Patch"
                }),
            ),
            sse(
                "response.output_item.done",
                json!({
                    "type": "response.output_item.done",
                    "output_index": 2,
                    "item": {"id": "ctc_1", "type": "custom_tool_call", "name": "apply_patch"}
                }),
            ),
            sse(
                "response.refusal.delta",
                json!({
                    "type": "response.refusal.delta",
                    "item_id": "msg_1", "output_index": 3, "content_index": 0,
                    "delta": "cannot"
                }),
            ),
            sse(
                "response.refusal.done",
                json!({
                    "type": "response.refusal.done",
                    "item_id": "msg_1", "output_index": 3, "content_index": 0,
                    "refusal": "cannot"
                }),
            ),
            completed(120, 30),
        ];
        assert_eq!(
            run_with_reserved(events.clone(), 120),
            Some(measured(120, 30))
        );
        let live_price = super::super::LiveUnitPrice {
            input_microusd: 2,
            output_microusd: 5,
        };
        let mut live_sse = Sse::default();
        let live_reserved = AttemptTotals {
            requests: 1,
            input_tokens: 500,
            output_tokens: 512,
            cost_microusd: 500 * 2 + 512 * 5,
        };
        for event in &events {
            assert!(
                live_sse
                    .feed(
                        event.as_bytes(),
                        SyntheticWire::Responses,
                        MODEL,
                        live_reserved,
                        MeteringPrice::Live(live_price),
                    )
                    .is_some(),
                "live SSE must accept neutral frame: {event}"
            );
        }
        assert_eq!(
            live_sse.terminal_outcome(),
            Some(SettlementOutcome::Measured(AttemptTotals {
                requests: 1,
                input_tokens: 120,
                output_tokens: 30,
                cost_microusd: 120 * 2 + 30 * 5,
            }))
        );
    }

    /// Task 5M：新增中性事件族仍坚持严格边界（delta 类缺 delta / done 类带 delta /
    /// 携带 usage/error/response/end_turn=false / response.incomplete 一律 Unknown）。
    #[test]
    fn responses_new_neutral_events_enforce_strict_shapes() {
        for kind in [
            "response.function_call_arguments.delta",
            "response.reasoning_text.delta",
            "response.custom_tool_call_input.delta",
            "response.refusal.delta",
        ] {
            assert_eq!(
                run(vec![sse(kind, json!({"type": kind})), completed(10, 2),]),
                None,
                "{kind} missing delta must fail closed"
            );
            assert_eq!(
                run(vec![
                    sse(kind, json!({"type": kind, "delta": null})),
                    completed(10, 2),
                ]),
                None,
                "{kind} null delta must fail closed"
            );
            assert_eq!(
                run(vec![
                    sse(
                        kind,
                        json!({"type": kind, "delta": "x", "usage": {"input_tokens": 1, "output_tokens": 1}})
                    ),
                    completed(10, 2),
                ]),
                None,
                "{kind} with usage must fail closed"
            );
            assert_eq!(
                run(vec![
                    sse(
                        kind,
                        json!({"type": kind, "delta": "x", "response": {"status": "in_progress"}})
                    ),
                    completed(10, 2),
                ]),
                None,
                "{kind} with response must fail closed"
            );
            assert_eq!(
                run(vec![
                    sse(kind, json!({"type": kind, "delta": "x", "end_turn": false})),
                    completed(10, 2),
                ]),
                None,
                "{kind} with end_turn=false must fail closed"
            );
        }

        for kind in [
            "response.function_call_arguments.done",
            "response.reasoning_text.done",
            "response.custom_tool_call_input.done",
            "response.refusal.done",
        ] {
            assert_eq!(
                run(vec![
                    sse(kind, json!({"type": kind, "delta": "x"})),
                    completed(10, 2),
                ]),
                None,
                "{kind} with delta must fail closed"
            );
            assert_eq!(
                run(vec![
                    sse(
                        kind,
                        json!({"type": kind, "usage": {"input_tokens": 1, "output_tokens": 1}})
                    ),
                    completed(10, 2),
                ]),
                None,
                "{kind} with usage must fail closed"
            );
            assert_eq!(
                run(vec![
                    sse(
                        kind,
                        json!({"type": kind, "response": {"status": "in_progress"}})
                    ),
                    completed(10, 2),
                ]),
                None,
                "{kind} with response must fail closed"
            );
            assert_eq!(
                run(vec![
                    sse(kind, json!({"type": kind, "error": {}})),
                    completed(10, 2),
                ]),
                None,
                "{kind} with error must fail closed"
            );
        }

        assert_eq!(
            run(vec![
                format!(
                    "event: response.output_text.delta\ndata: {}\n\n",
                    json!({"type": "response.function_call_arguments.delta", "delta": "x"})
                ),
                completed(10, 2),
            ]),
            None,
            "SSE event name mismatch must fail closed"
        );
        assert_eq!(
            run(vec![sse(
                "response.incomplete",
                json!({
                    "type": "response.incomplete",
                    "response": {
                        "status": "incomplete",
                        "model": MODEL,
                        "usage": {"input_tokens": 10, "output_tokens": 2}
                    }
                })
            ),]),
            None,
            "response.incomplete must stay Unknown"
        );
    }

    #[test]
    fn sse_framer_boundary_handles_crlf_split_and_rejects_bare_cr_empty_and_trailing_bytes() {
        let completed_crlf = completed(10, 2).replace('\n', "\r\n");
        let created_crlf = created("response.created").replace('\n', "\r\n");
        assert_eq!(
            run(vec![created_crlf.clone(), completed_crlf.clone()]),
            Some(measured(10, 2)),
            "CRLF multi-line events must settle measured"
        );

        // 跨 chunk 切在 CRLF 末尾空行的 \r 与 \n 之间：skip_leading_lf 必须吸收孤立 \n。
        let split_head = completed_crlf
            .strip_suffix('\n')
            .expect("completed_crlf ends with LF")
            .to_string();
        assert_eq!(
            run(vec![created_crlf.clone(), split_head.clone(), "\n".into()]),
            Some(measured(10, 2)),
            "CRLF split across chunks before final LF must settle measured"
        );

        // 裸 CR 结束符与行内裸 CR 一律 fail-closed。
        let bare_cr_event = completed(10, 2).replace('\n', "\r");
        assert_eq!(
            run(vec![bare_cr_event]),
            None,
            "bare CR framing must fail closed"
        );
        let inline_cr = completed(10, 2).replace("\"resp_test\"", "\"resp\rtest\"");
        assert_eq!(
            run(vec![inline_cr]),
            None,
            "inline bare CR must fail closed"
        );

        // 空事件（前导空行）一律 fail-closed。
        assert_eq!(
            run(vec!["\n\n".into(), completed(10, 2)]),
            None,
            "empty LF event must fail closed"
        );
        assert_eq!(
            run(vec!["\r\n\r\n".into(), completed_crlf.clone()]),
            None,
            "empty CRLF event must fail closed"
        );

        // Terminal 之后任何多余字节（同 chunk 或跨 chunk）一律 fail-closed。
        assert_eq!(
            run(vec![format!("{completed_crlf}extra")]),
            None,
            "trailing bytes after CRLF terminal must fail closed"
        );
        assert_eq!(
            run(vec![split_head, "\nextra".into()]),
            None,
            "trailing bytes following split final LF after terminal must fail closed"
        );
    }
}
