//! 仅用于合成回环网关资格测试：预留预算及可选逐次结算，不估计真实 token 或费用。
#![cfg_attr(all(feature = "qualification", not(test)), allow(dead_code))]

use std::sync::Arc;
use std::{fmt, net::Ipv4Addr};

use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use url::{Host, Url};
use uuid::Uuid;

use super::pipeline::Protocol;

#[path = "qualification_settlement.rs"]
mod settlement;
pub(crate) use settlement::QualificationAttempt;

#[path = "qualification_turn.rs"]
mod turn_tests;

const MAX_METERED_LIMIT: u64 = 9_007_199_254_740_991;
pub(crate) const MAX_METERED_BODY_BYTES: usize = 65_536;
pub(crate) const MAX_LIVE_SSE_BYTES: usize = 1024 * 1024;
pub(crate) const MAX_LOGICAL_TURNS: usize = 12;
pub(crate) const TURN_HEADER: &str = "x-kaya-qualification-turn";

/// 冻结路由单价（live 计量）：发送前预留与结算都用同一份只读价格，
/// microusd / token。两个分量都必须是正安全整数，缺任一即拒绝 live。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LiveUnitPrice {
    pub input_microusd: u64,
    pub output_microusd: u64,
}

/// 计量价格口径：合成公式（2×input + 3×output）或冻结路由单价。
/// settlement 只按这一份价格构造实测 totals，绝不现场另估。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MeteringPrice {
    Synthetic,
    Live(LiveUnitPrice),
}

impl MeteringPrice {
    pub(crate) fn cost(self, input_tokens: u64, output_tokens: u64) -> Option<u64> {
        match self {
            Self::Synthetic => input_tokens
                .checked_mul(2)?
                .checked_add(output_tokens.checked_mul(3)?),
            Self::Live(price) => input_tokens
                .checked_mul(price.input_microusd)?
                .checked_add(output_tokens.checked_mul(price.output_microusd)?),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct TurnRouteBinding<S = String> {
    pub agent_id: S,
    pub provider_id: S,
    pub route_id: S,
    pub inbound_protocol: Protocol,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct TurnKey {
    pub thread: u64,
    pub turn: u64,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(crate) enum TurnRejection {
    #[serde(rename = "qualification_turn_closed")]
    Closed,
    #[serde(rename = "qualification_turn_conflict")]
    Conflict,
    #[serde(rename = "qualification_turn_limit")]
    Limit,
    #[serde(rename = "qualification_turn_attempt_limit")]
    AttemptLimit,
    #[serde(rename = "qualification_turn_ticket")]
    Ticket,
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct TurnProof(Uuid);

impl fmt::Debug for TurnProof {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

impl Serialize for TurnProof {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&self.0.simple())
    }
}

impl<'de> Deserialize<'de> for TurnProof {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::parse(text.as_bytes()).ok_or_else(|| serde::de::Error::custom("invalid turn proof"))
    }
}

impl TurnProof {
    fn parse(bytes: &[u8]) -> Option<Self> {
        if bytes.len() != 32 || !bytes.iter().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            return None;
        }
        Uuid::try_parse_ascii(bytes).ok().map(Self)
    }

    pub(crate) fn take_header(headers: &mut HeaderMap) -> Option<Self> {
        let all = headers.get_all(TURN_HEADER);
        let mut values = all.iter();
        let proof = match (values.next(), values.next()) {
            (Some(value), None) => Self::parse(value.as_bytes()),
            _ => None,
        };
        headers.remove(TURN_HEADER);
        proof
    }

    pub(crate) fn header_value(&self) -> HeaderValue {
        let mut buffer = Uuid::encode_buffer();
        let mut value = HeaderValue::from_str(self.0.simple().encode_lower(&mut buffer))
            .expect("simple UUID is an HTTP header value");
        value.set_sensitive(true);
        value
    }
}

struct TurnScope {
    logical_limit: usize,
    route: TurnRouteBinding,
}

impl TurnRouteBinding {
    fn borrowed(&self) -> TurnRouteBinding<&str> {
        TurnRouteBinding {
            agent_id: &self.agent_id,
            provider_id: &self.provider_id,
            route_id: &self.route_id,
            inbound_protocol: self.inbound_protocol,
        }
    }
}

struct TurnEntry {
    key: TurnKey,
    proof: TurnProof,
    active: bool,
}

#[must_use = "释放 lease 会关闭对应合成回合"]
pub(crate) struct TurnLease {
    batch: Arc<Mutex<Batch>>,
    ordinal: usize,
    proof: TurnProof,
}

impl TurnLease {
    pub(crate) fn ordinal(&self) -> usize {
        self.ordinal
    }

    pub(crate) fn proof(&self) -> &TurnProof {
        &self.proof
    }
}

impl Drop for TurnLease {
    fn drop(&mut self) {
        self.batch.lock().turns[self.ordinal - 1].active = false;
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct AttemptTotals {
    pub requests: usize,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cost_microusd: u64,
}

impl AttemptTotals {
    fn synthetic(input_tokens: u64, output_tokens: u64) -> Option<Self> {
        Self::metered(input_tokens, output_tokens, MeteringPrice::Synthetic)
    }

    /// 按一份价格口径构造计量 totals；溢出即 None（不可证明 → 拒绝）。
    fn metered(input_tokens: u64, output_tokens: u64, price: MeteringPrice) -> Option<Self> {
        Some(Self {
            requests: 1,
            input_tokens,
            output_tokens,
            cost_microusd: price.cost(input_tokens, output_tokens)?,
        })
    }

    fn checked_add(self, attempt: Self) -> Option<Self> {
        Some(Self {
            requests: self.requests.checked_add(attempt.requests)?,
            input_tokens: self.input_tokens.checked_add(attempt.input_tokens)?,
            output_tokens: self.output_tokens.checked_add(attempt.output_tokens)?,
            cost_microusd: self.cost_microusd.checked_add(attempt.cost_microusd)?,
        })
    }

    fn fits_within(self, limits: Self) -> bool {
        self.requests <= limits.requests
            && self.input_tokens <= limits.input_tokens
            && self.output_tokens <= limits.output_tokens
            && self.cost_microusd <= limits.cost_microusd
    }

    fn has_headroom(self, limits: Self) -> bool {
        self.requests < limits.requests
            && self.input_tokens < limits.input_tokens
            && self.output_tokens < limits.output_tokens
            && self.cost_microusd < limits.cost_microusd
    }
}

#[derive(Clone, Copy)]
pub(crate) enum SyntheticWire {
    Responses,
    ChatCompletions,
}

impl SyntheticWire {
    fn path(&self) -> &'static str {
        match self {
            Self::Responses => "/v1/responses",
            Self::ChatCompletions => "/v1/chat/completions",
        }
    }
}

enum MissingOutputCap {
    RequireRequestCap,
    ReserveBatchOutputLimit(u64),
    /// 每次 attempt 固定预留给定输出上限（与批总预算独立）：Memory Phase 2 的
    /// 真实工具往返单回合两次 attempt，批预算按 attempt 数放大而每次预留不变。
    ReserveFixedAttemptCap(u64),
}

struct SyntheticMetering {
    wire: SyntheticWire,
    model: Arc<str>,
    settle: bool,
    price: MeteringPrice,
    missing_output_cap: MissingOutputCap,
}

fn present_metered_value<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<serde_json::Value>, D::Error> {
    serde_json::Value::deserialize(deserializer).map(Some)
}

#[derive(Deserialize)]
struct MeteredBody {
    model: String,
    #[serde(default, deserialize_with = "present_metered_value")]
    max_output_tokens: Option<serde_json::Value>,
    #[serde(default, deserialize_with = "present_metered_value")]
    max_tokens: Option<serde_json::Value>,
    #[serde(default, deserialize_with = "present_metered_value")]
    max_completion_tokens: Option<serde_json::Value>,
}

impl SyntheticMetering {
    fn measure(&self, body: &[u8]) -> Option<AttemptTotals> {
        // serde 的结构体也可从序列反序列化；这里只允许 JSON 对象。
        if body.len() > MAX_METERED_BODY_BYTES || !body.trim_ascii_start().starts_with(b"{") {
            return None;
        }
        // 忽略字段时 serde_json 不检查原始 UTF-8，先验证整个有界 body。
        let json = std::str::from_utf8(body).ok()?;
        // 未知字段只校验 JSON 语法，不构造成 Value；计量仍使用全部原始字节。
        let parsed: MeteredBody = serde_json::from_str(json).ok()?;
        let (cap, other_cap) = match self.wire {
            SyntheticWire::Responses => (parsed.max_output_tokens, parsed.max_tokens),
            SyntheticWire::ChatCompletions => (parsed.max_tokens, parsed.max_output_tokens),
        };
        if parsed.model != *self.model
            || other_cap.is_some_and(|cap| !cap.is_null())
            || parsed
                .max_completion_tokens
                .is_some_and(|cap| !cap.is_null())
        {
            return None;
        }
        let output_tokens = match cap {
            Some(cap) => match cap.as_u64() {
                Some(cap) if cap > 0 => cap,
                _ => return None,
            },
            None => match self.missing_output_cap {
                MissingOutputCap::RequireRequestCap => return None,
                MissingOutputCap::ReserveBatchOutputLimit(limit) => limit,
                MissingOutputCap::ReserveFixedAttemptCap(cap) => cap,
            },
        };
        AttemptTotals::metered(body.len() as u64, output_tokens, self.price)
    }
}

pub(crate) struct QualificationBudget {
    port: u16,
    limits: AttemptTotals,
    metering: Option<SyntheticMetering>,
    turn_scope: Option<TurnScope>,
    batch: Arc<Mutex<Batch>>,
}

#[derive(Default)]
struct Batch {
    totals: AttemptTotals,
    canceled: bool,
    measurement_unknown: bool,
    settlements: Vec<AttemptSettlement>,
    turns: Vec<TurnEntry>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AttemptSettlement {
    pub sequence: usize,
    pub turn_sequence: Option<usize>,
    pub reserved: AttemptTotals,
    pub outcome: SettlementOutcome,
    /// Task 5K：仅 Unknown 时存在的固定零内容诊断。
    pub diagnostic: Option<UnknownDiagnostic>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SettlementOutcome {
    Pending,
    Measured(AttemptTotals),
    /// 显式失败终局（`response.failed` 带 usage）：真实 provider attempt
    /// 失败但用量可计量；保留预留、批次不封闭。
    Failed(AttemptTotals),
    Unknown,
}

/// Task 5K：Unknown 结算的关闭原因固定闭集（零内容；不含正文/URL/ID/错误文本）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CloseReason {
    /// SSE feed 解析失败（未知/畸形/重复终局，或明确拒绝的终局形态）。
    FeedInvalid,
    /// 上游 EOF 时尚未看到可结算终局。
    Eof,
    /// 正常 finish（SSE/JSON）仍未得到可结算终局。
    Finish,
    /// attempt 被 drop（客户端断开/relay 收尾等）。
    Drop,
    /// 上游返回非 200；具体状态见 `http_status`。
    HttpNon2xx,
    /// 连接/传输错误（无 HTTP 响应）。
    TransportError,
    /// 等待响应头超时（无 HTTP 响应）。
    Timeout,
}

impl CloseReason {
    pub(crate) fn token(self) -> &'static str {
        match self {
            Self::FeedInvalid => "feed_invalid",
            Self::Eof => "eof",
            Self::Finish => "finish",
            Self::Drop => "drop",
            Self::HttpNon2xx => "http_non_2xx",
            Self::TransportError => "transport_error",
            Self::Timeout => "timeout",
        }
    }
}

/// Task 5K：终局事件类型固定闭集（零内容；只看事件名与 response.status，
/// 不读正文）。`None` = 未观察到终局事件。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum TerminalKind {
    #[default]
    None,
    Completed,
    Failed,
    Incomplete,
    Other,
}

impl TerminalKind {
    pub(crate) fn token(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Incomplete => "incomplete",
            Self::Other => "other",
        }
    }
}

/// Task 5L：本 attempt 最近一个 SSE 事件对应的**已知 Responses 协议事件**
/// 固定闭集（只存事件名 token，不存 data/delta/ID/正文）。
/// `None` = 尚未观察到事件；`Other` = 闭集外 / 非字符串 / 无法识别。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum EventKind {
    #[default]
    None,
    Created,
    InProgress,
    OutputItemAdded,
    OutputItemDone,
    ContentPartAdded,
    ContentPartDone,
    OutputTextDelta,
    OutputTextDone,
    ReasoningSummaryPartAdded,
    ReasoningSummaryPartDone,
    ReasoningSummaryTextDelta,
    ReasoningSummaryTextDone,
    ReasoningTextDelta,
    ReasoningTextDone,
    FunctionCallArgumentsDelta,
    FunctionCallArgumentsDone,
    CustomToolCallInputDelta,
    CustomToolCallInputDone,
    RefusalDelta,
    RefusalDone,
    Completed,
    Failed,
    Incomplete,
    Metadata,
    Other,
}

impl EventKind {
    pub(crate) fn token(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Created => "response.created",
            Self::InProgress => "response.in_progress",
            Self::OutputItemAdded => "response.output_item.added",
            Self::OutputItemDone => "response.output_item.done",
            Self::ContentPartAdded => "response.content_part.added",
            Self::ContentPartDone => "response.content_part.done",
            Self::OutputTextDelta => "response.output_text.delta",
            Self::OutputTextDone => "response.output_text.done",
            Self::ReasoningSummaryPartAdded => "response.reasoning_summary_part.added",
            Self::ReasoningSummaryPartDone => "response.reasoning_summary_part.done",
            Self::ReasoningSummaryTextDelta => "response.reasoning_summary_text.delta",
            Self::ReasoningSummaryTextDone => "response.reasoning_summary_text.done",
            Self::ReasoningTextDelta => "response.reasoning_text.delta",
            Self::ReasoningTextDone => "response.reasoning_text.done",
            Self::FunctionCallArgumentsDelta => "response.function_call_arguments.delta",
            Self::FunctionCallArgumentsDone => "response.function_call_arguments.done",
            Self::CustomToolCallInputDelta => "response.custom_tool_call_input.delta",
            Self::CustomToolCallInputDone => "response.custom_tool_call_input.done",
            Self::RefusalDelta => "response.refusal.delta",
            Self::RefusalDone => "response.refusal.done",
            Self::Completed => "response.completed",
            Self::Failed => "response.failed",
            Self::Incomplete => "response.incomplete",
            Self::Metadata => "response.metadata",
            Self::Other => "other",
        }
    }

    /// 显式闭集映射：闭集外 / 非字符串（调用方传 None）/ 恶意自由文本
    /// 一律 `Other`，绝不回显原值。
    pub(crate) fn from_wire(value: Option<&str>) -> Self {
        match value {
            Some("response.created") => Self::Created,
            Some("response.in_progress") => Self::InProgress,
            Some("response.output_item.added") => Self::OutputItemAdded,
            Some("response.output_item.done") => Self::OutputItemDone,
            Some("response.content_part.added") => Self::ContentPartAdded,
            Some("response.content_part.done") => Self::ContentPartDone,
            Some("response.output_text.delta") => Self::OutputTextDelta,
            Some("response.output_text.done") => Self::OutputTextDone,
            Some("response.reasoning_summary_part.added") => Self::ReasoningSummaryPartAdded,
            Some("response.reasoning_summary_part.done") => Self::ReasoningSummaryPartDone,
            Some("response.reasoning_summary_text.delta") => Self::ReasoningSummaryTextDelta,
            Some("response.reasoning_summary_text.done") => Self::ReasoningSummaryTextDone,
            Some("response.reasoning_text.delta") => Self::ReasoningTextDelta,
            Some("response.reasoning_text.done") => Self::ReasoningTextDone,
            Some("response.function_call_arguments.delta") => Self::FunctionCallArgumentsDelta,
            Some("response.function_call_arguments.done") => Self::FunctionCallArgumentsDone,
            Some("response.custom_tool_call_input.delta") => Self::CustomToolCallInputDelta,
            Some("response.custom_tool_call_input.done") => Self::CustomToolCallInputDone,
            Some("response.refusal.delta") => Self::RefusalDelta,
            Some("response.refusal.done") => Self::RefusalDone,
            Some("response.completed") => Self::Completed,
            Some("response.failed") => Self::Failed,
            Some("response.incomplete") => Self::Incomplete,
            Some("response.metadata") => Self::Metadata,
            _ => Self::Other,
        }
    }
}

/// Task 5K：Unknown 结算的固定零内容诊断（只在 Unknown 时填充）。
/// Task 5L：增加最近 SSE 事件的固定 token（`event`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct UnknownDiagnostic {
    pub sequence: usize,
    pub close: CloseReason,
    pub terminal: TerminalKind,
    /// Task 5L：最近一个 SSE 事件对应的已知 Responses 协议事件 token；
    /// 无事件为 `none`，闭集外/非字符串为 `other`。
    pub event: EventKind,
    /// 终局 response 是否**存在** usage 字段（不读数值/正文）。
    pub terminal_has_usage: bool,
    /// 上游 HTTP status；0 = 未知（无响应/连接错误/超时）。
    pub http_status: u16,
}

impl UnknownDiagnostic {
    /// 固定字段与固定闭集 token；零内容。
    pub(crate) fn line(&self) -> String {
        format!(
            "DIAGNOSTIC settlement: sequence={} close={} terminal={} event={} usage={} http={}",
            self.sequence,
            self.close.token(),
            self.terminal.token(),
            self.event.token(),
            self.terminal_has_usage,
            self.http_status
        )
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Rejection {
    Exhausted,
    Canceled,
    Target,
    Unmetered,
    MeasurementUnknown,
    TurnRequired,
}

impl Rejection {
    pub(crate) fn status_and_code(self) -> (StatusCode, &'static str) {
        match self {
            Self::Exhausted => (
                StatusCode::TOO_MANY_REQUESTS,
                "kaya_gateway_qualification_budget_exhausted",
            ),
            Self::Canceled => (
                StatusCode::SERVICE_UNAVAILABLE,
                "kaya_gateway_qualification_budget_canceled",
            ),
            Self::Target => (
                StatusCode::BAD_GATEWAY,
                "kaya_gateway_qualification_budget_target",
            ),
            Self::Unmetered => (
                StatusCode::BAD_GATEWAY,
                "kaya_gateway_qualification_budget_unmetered",
            ),
            Self::MeasurementUnknown => (
                StatusCode::SERVICE_UNAVAILABLE,
                "kaya_gateway_qualification_budget_measurement_unknown",
            ),
            Self::TurnRequired => (
                StatusCode::FORBIDDEN,
                "kaya_gateway_qualification_turn_required",
            ),
        }
    }
}

fn loopback_port(url: &Url) -> Option<u16> {
    if url.scheme() != "http"
        || url.host() != Some(Host::Ipv4(Ipv4Addr::LOCALHOST))
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    url.port().filter(|port| *port != 0)
}

impl QualificationBudget {
    pub(crate) fn new(origin: &str, limit: usize) -> Result<Self, &'static str> {
        if !(1..=48).contains(&limit) {
            return Err("qualification budget limit must be 1..=48");
        }
        let origin = Url::parse(origin).map_err(|_| "invalid qualification origin")?;
        let port = loopback_port(&origin)
            .filter(|_| {
                origin.path() == "/" && origin.query().is_none() && origin.fragment().is_none()
            })
            .ok_or("invalid qualification origin")?;
        Ok(Self {
            port,
            limits: AttemptTotals {
                requests: limit,
                ..AttemptTotals::default()
            },
            metering: None,
            turn_scope: None,
            batch: Arc::default(),
        })
    }

    pub(crate) fn new_synthetic_metered(
        origin: &str,
        limits: AttemptTotals,
        wire: SyntheticWire,
        model: &str,
    ) -> Result<Self, &'static str> {
        let mut budget = Self::new(origin, limits.requests)?;
        if ![
            limits.input_tokens,
            limits.output_tokens,
            limits.cost_microusd,
        ]
        .into_iter()
        .all(|limit| (1..=MAX_METERED_LIMIT).contains(&limit))
        {
            return Err("invalid synthetic qualification metering limits");
        }
        if model.is_empty() {
            return Err("missing synthetic qualification model");
        }
        budget.limits = limits;
        budget.metering = Some(SyntheticMetering {
            wire,
            model: Arc::from(model),
            settle: false,
            price: MeteringPrice::Synthetic,
            missing_output_cap: MissingOutputCap::RequireRequestCap,
        });
        Ok(budget)
    }

    /// live 计量专用：冻结路由单价 + 必 settle。每个请求必须自带可执行
    /// output cap（RequireRequestCap）；input 上界 = 有界请求字节数，
    /// cost 预留 = bytes×input 价 + cap×output 价（checked，溢出即拒绝）。
    /// 真实 usage 必须在终局帧按同一价格结算；显式失败（`response.failed`
    /// 带 usage）结算为 `Failed`，截断/无终局结算为 `Unknown` 并封闭批次。
    pub(crate) fn new_live_priced(
        origin: &str,
        limits: AttemptTotals,
        wire: SyntheticWire,
        model: &str,
        price: LiveUnitPrice,
    ) -> Result<Self, &'static str> {
        let mut budget = Self::new_synthetic_metered(origin, limits, wire, model)?;
        if ![price.input_microusd, price.output_microusd]
            .into_iter()
            .all(|component| (1..=MAX_METERED_LIMIT).contains(&component))
        {
            return Err("invalid live qualification unit price");
        }
        let metering = budget.metering.as_mut().expect("metered budget");
        metering.price = MeteringPrice::Live(price);
        metering.settle = true;
        Ok(budget)
    }

    pub(crate) fn totals(&self) -> AttemptTotals {
        self.batch.lock().totals
    }

    pub(crate) fn new_synthetic_settled(
        origin: &str,
        limits: AttemptTotals,
        wire: SyntheticWire,
        model: &str,
    ) -> Result<Self, &'static str> {
        let mut budget = Self::new_synthetic_metered(origin, limits, wire, model)?;
        budget.metering.as_mut().unwrap().settle = true;
        Ok(budget)
    }

    pub(crate) fn new_synthetic_turn_scoped(
        origin: &str,
        limits: AttemptTotals,
        wire: SyntheticWire,
        model: &str,
        logical_limit: usize,
        route_binding: TurnRouteBinding,
    ) -> Result<Self, &'static str> {
        if !(1..=MAX_LOGICAL_TURNS).contains(&logical_limit) {
            return Err("invalid synthetic qualification logical limit");
        }
        let mut budget = Self::new_synthetic_settled(origin, limits, wire, model)?;
        budget.turn_scope = Some(TurnScope {
            logical_limit,
            route: route_binding,
        });
        Ok(budget)
    }

    pub(crate) fn new_synthetic_memory_turn_scoped(
        origin: &str,
        limits: AttemptTotals,
        wire: SyntheticWire,
        model: &str,
        logical_limit: usize,
        route_binding: TurnRouteBinding,
    ) -> Result<Self, &'static str> {
        let mut budget = Self::new_synthetic_turn_scoped(
            origin,
            limits,
            wire,
            model,
            logical_limit,
            route_binding,
        )?;
        budget.metering.as_mut().unwrap().missing_output_cap =
            MissingOutputCap::ReserveBatchOutputLimit(limits.output_tokens);
        Ok(budget)
    }

    /// Memory Phase 2 专用：批输出预算按 attempt 数放大（调用方负责），但每次
    /// attempt 固定只预留单 attempt 输出上限，与批总预算解耦。
    pub(crate) fn new_synthetic_memory_phase2_turn_scoped(
        origin: &str,
        limits: AttemptTotals,
        wire: SyntheticWire,
        model: &str,
        logical_limit: usize,
        route_binding: TurnRouteBinding,
        attempt_output_cap: u64,
    ) -> Result<Self, &'static str> {
        let mut budget = Self::new_synthetic_turn_scoped(
            origin,
            limits,
            wire,
            model,
            logical_limit,
            route_binding,
        )?;
        budget.metering.as_mut().unwrap().missing_output_cap =
            MissingOutputCap::ReserveFixedAttemptCap(attempt_output_cap);
        Ok(budget)
    }

    fn check_turn_admission(&self, batch: &Batch, key: TurnKey) -> Result<(), TurnRejection> {
        let scope = self.turn_scope.as_ref().ok_or(TurnRejection::Closed)?;
        if batch.canceled || batch.measurement_unknown {
            return Err(TurnRejection::Closed);
        }
        if batch
            .turns
            .iter()
            .any(|entry| entry.key == key || (entry.active && entry.key.thread == key.thread))
        {
            return Err(TurnRejection::Conflict);
        }
        if batch.turns.len() >= scope.logical_limit {
            return Err(TurnRejection::Limit);
        }
        if !batch.totals.has_headroom(self.limits) {
            return Err(TurnRejection::AttemptLimit);
        }
        if key.thread == 0 || key.turn == 0 {
            return Err(TurnRejection::Ticket);
        }
        Ok(())
    }

    pub(crate) fn begin_turn(&self, key: TurnKey) -> Result<TurnLease, TurnRejection> {
        let mut batch = self.batch.lock();
        self.check_turn_admission(&batch, key)?;
        let proof = TurnProof(Uuid::new_v4());
        if batch.turns.iter().any(|entry| entry.proof == proof) {
            return Err(TurnRejection::Ticket);
        }
        batch.turns.push(TurnEntry {
            key,
            proof: proof.clone(),
            active: true,
        });
        Ok(TurnLease {
            batch: Arc::clone(&self.batch),
            ordinal: batch.turns.len(),
            proof,
        })
    }

    fn logical_turns(&self) -> Option<usize> {
        self.turn_scope
            .as_ref()
            .map(|_| self.batch.lock().turns.len())
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn control_snapshot(
        &self,
    ) -> (Option<usize>, AttemptTotals, Vec<AttemptSettlement>) {
        let batch = self.batch.lock();
        (
            self.turn_scope.as_ref().map(|_| batch.turns.len()),
            batch.totals,
            batch.settlements.clone(),
        )
    }

    pub(crate) fn settlements(&self) -> Vec<AttemptSettlement> {
        self.batch.lock().settlements.clone()
    }

    pub(crate) fn reserve_for_send(
        &self,
        target: &str,
        method: &Method,
        body: &[u8],
    ) -> Result<Option<QualificationAttempt>, Rejection> {
        self.reserve_for_send_scoped(target, method, body, None, None)
    }

    pub(crate) fn reserve_for_send_scoped(
        &self,
        target: &str,
        method: &Method,
        body: &[u8],
        proof: Option<&TurnProof>,
        route: Option<TurnRouteBinding<&str>>,
    ) -> Result<Option<QualificationAttempt>, Rejection> {
        let mut batch = self.batch.lock();
        if batch.canceled {
            return Err(Rejection::Canceled);
        }
        if batch.measurement_unknown {
            return Err(Rejection::MeasurementUnknown);
        }
        // 与 R38 四维预留共用锁；只认该批次的活票，不在回程重新找回合。
        let turn_sequence = if let Some(scope) = &self.turn_scope {
            if route != Some(scope.route.borrowed()) {
                return Err(Rejection::TurnRequired);
            }
            let proof = proof.ok_or(Rejection::TurnRequired)?;
            let offset = batch
                .turns
                .iter()
                .position(|entry| entry.active && &entry.proof == proof)
                .ok_or(Rejection::TurnRequired)?;
            Some(offset + 1)
        } else {
            None
        };
        let url = Url::parse(target)
            .ok()
            .filter(|url| loopback_port(url) == Some(self.port))
            .ok_or(Rejection::Target)?;
        let attempt = if let Some(metering) = &self.metering {
            // Uri 保留原始路径，避免 Url 归一化后把其他路径当成精确端点。
            if method != Method::POST
                || url.query().is_some()
                || url.fragment().is_some()
                || !target
                    .parse::<Uri>()
                    .is_ok_and(|uri| uri.path() == metering.wire.path())
            {
                return Err(Rejection::Target);
            }
            metering.measure(body).ok_or(Rejection::Unmetered)?
        } else {
            AttemptTotals {
                requests: 1,
                ..AttemptTotals::default()
            }
        };
        let next = batch
            .totals
            .checked_add(attempt)
            .filter(|next| next.fits_within(self.limits))
            .ok_or(Rejection::Exhausted)?;
        // 四维一起提交，与取消共用此锁；发送结果不归还额度。
        batch.totals = next;
        Ok(self.metering.as_ref().filter(|m| m.settle).map(|m| {
            let sequence = next.requests;
            batch.settlements.push(AttemptSettlement {
                sequence,
                turn_sequence,
                reserved: attempt,
                outcome: SettlementOutcome::Pending,
                diagnostic: None,
            });
            QualificationAttempt::new(
                Arc::clone(&self.batch),
                sequence,
                attempt,
                m.wire,
                Arc::clone(&m.model),
                m.price,
            )
        }))
    }

    fn reserve(&self, target: &str, method: &Method, body: &[u8]) -> Result<(), Rejection> {
        assert!(!self.metering.as_ref().is_some_and(|m| m.settle));
        self.reserve_for_send(target, method, body).map(|_| ())
    }

    pub(crate) fn cancel(&self) {
        self.batch.lock().canceled = true;
    }

    pub(crate) fn reserved(&self) -> usize {
        self.totals().requests
    }
}

#[test]
fn qualification_budget_accepts_only_exact_parsed_loopback_origin_and_bounded_limits() {
    let origin = "http://127.0.0.1:43123";
    for limit in [0, 49] {
        assert!(QualificationBudget::new(origin, limit).is_err());
    }
    assert!(QualificationBudget::new(origin, 48).is_ok());
    let budget = QualificationBudget::new(origin, 1).unwrap();
    for invalid in [
        "https://127.0.0.1:43123",
        "http://127.0.0.1:43124",
        "http://127.0.0.1:0",
        "http://127.0.0.1",
        "http://127.0.0.1.example:43123",
        "http://127.0.0.2:43123",
        "http://localhost:43123",
        "http://[::1]:43123",
        "http://user@127.0.0.1:43123",
        "http://:password@127.0.0.1:43123",
    ] {
        assert_eq!(
            budget.reserve(invalid, &Method::POST, b""),
            Err(Rejection::Target)
        );
    }
    for invalid in [
        "http://127.0.0.1:43123/path",
        "http://127.0.0.1:43123/?query",
        "http://127.0.0.1:43123/#fragment",
        "http://user@127.0.0.1:43123",
        "http://127.0.0.1:0",
    ] {
        assert!(QualificationBudget::new(invalid, 1).is_err());
    }
    assert_eq!(budget.reserved(), 0);
    assert_eq!(
        budget.reserve(
            "http://127.0.0.1:43123/v1/responses?synthetic=true",
            &Method::GET,
            b""
        ),
        Ok(())
    );
    assert_eq!(budget.reserved(), 1);
    assert_eq!(
        budget.reserve(origin, &Method::POST, b""),
        Err(Rejection::Exhausted)
    );
    budget.cancel();
    assert_eq!(
        budget.reserve(origin, &Method::POST, b""),
        Err(Rejection::Canceled)
    );
    assert_eq!(budget.reserved(), 1);
}

const METERED_ORIGIN: &str = "http://127.0.0.1:43123";
const RESPONSES_TARGET: &str = "http://127.0.0.1:43123/v1/responses";
const CHAT_TARGET: &str = "http://127.0.0.1:43123/v1/chat/completions";
const RESPONSES_BODY: &[u8] = br#"{"model":"m","max_output_tokens":7}"#;
const MAX_LIMIT: u64 = 9_007_199_254_740_991;
const METERED_LIMITS: AttemptTotals = AttemptTotals {
    requests: 48,
    input_tokens: MAX_LIMIT,
    output_tokens: MAX_LIMIT,
    cost_microusd: MAX_LIMIT,
};

fn responses_budget(limits: AttemptTotals) -> QualificationBudget {
    QualificationBudget::new_synthetic_metered(
        METERED_ORIGIN,
        limits,
        SyntheticWire::Responses,
        "m",
    )
    .unwrap()
}

#[test]
fn metered_constructor_rejects_invalid_limits_and_empty_model() {
    for invalid in [
        AttemptTotals {
            requests: 0,
            ..METERED_LIMITS
        },
        AttemptTotals {
            requests: 49,
            ..METERED_LIMITS
        },
        AttemptTotals {
            input_tokens: 0,
            ..METERED_LIMITS
        },
        AttemptTotals {
            input_tokens: MAX_LIMIT + 1,
            ..METERED_LIMITS
        },
        AttemptTotals {
            output_tokens: 0,
            ..METERED_LIMITS
        },
        AttemptTotals {
            output_tokens: MAX_LIMIT + 1,
            ..METERED_LIMITS
        },
        AttemptTotals {
            cost_microusd: 0,
            ..METERED_LIMITS
        },
        AttemptTotals {
            cost_microusd: MAX_LIMIT + 1,
            ..METERED_LIMITS
        },
    ] {
        assert!(QualificationBudget::new_synthetic_metered(
            METERED_ORIGIN,
            invalid,
            SyntheticWire::Responses,
            "m"
        )
        .is_err());
    }
    assert!(QualificationBudget::new_synthetic_metered(
        METERED_ORIGIN,
        METERED_LIMITS,
        SyntheticWire::Responses,
        ""
    )
    .is_err());
    assert_eq!(
        responses_budget(METERED_LIMITS).totals(),
        AttemptTotals::default()
    );
}

#[test]
fn metered_each_dimension_can_reject_without_partial_debit() {
    let bytes = RESPONSES_BODY.len() as u64;
    let one = AttemptTotals {
        requests: 1,
        input_tokens: bytes,
        output_tokens: 7,
        cost_microusd: 2 * bytes + 21,
    };
    let two = AttemptTotals {
        requests: 2,
        input_tokens: 2 * bytes,
        output_tokens: 14,
        cost_microusd: 4 * bytes + 42,
    };
    for limits in [
        AttemptTotals { requests: 1, ..two },
        AttemptTotals {
            input_tokens: two.input_tokens - 1,
            ..two
        },
        AttemptTotals {
            output_tokens: 13,
            ..two
        },
        AttemptTotals {
            cost_microusd: two.cost_microusd - 1,
            ..two
        },
    ] {
        let budget = responses_budget(limits);
        assert_eq!(
            budget.reserve(RESPONSES_TARGET, &Method::POST, RESPONSES_BODY),
            Ok(())
        );
        assert_eq!(
            budget.reserve(RESPONSES_TARGET, &Method::POST, RESPONSES_BODY),
            Err(Rejection::Exhausted)
        );
        assert_eq!(budget.totals(), one);
    }
}

#[test]
fn metered_exact_boundary_survives_an_initial_denial_and_cancel_does_not_refund() {
    let bytes = RESPONSES_BODY.len() as u64;
    let exact = AttemptTotals {
        requests: 1,
        input_tokens: bytes,
        output_tokens: 7,
        cost_microusd: 2 * bytes + 21,
    };
    let budget = responses_budget(exact);
    assert_eq!(
        budget.reserve(
            RESPONSES_TARGET,
            &Method::POST,
            br#"{"model":"m","max_output_tokens":8}"#
        ),
        Err(Rejection::Exhausted)
    );
    assert_eq!(budget.totals(), AttemptTotals::default());
    assert_eq!(
        budget.reserve(RESPONSES_TARGET, &Method::POST, RESPONSES_BODY),
        Ok(())
    );
    assert_eq!(budget.totals(), exact);
    budget.cancel();
    assert_eq!(
        budget.reserve("not-a-target", &Method::GET, b""),
        Err(Rejection::Canceled)
    );
    assert_eq!(budget.totals(), exact);
}

#[test]
fn metered_targets_are_exact_for_each_wire() {
    let budget = responses_budget(METERED_LIMITS);
    for (target, method) in [
        (RESPONSES_TARGET, Method::GET),
        (CHAT_TARGET, Method::POST),
        ("http://127.0.0.1:43124/v1/responses", Method::POST),
        ("http://127.0.0.1:43123/v1/responses/extra", Method::POST),
        ("http://127.0.0.1:43123/v1//../responses", Method::POST),
        ("http://127.0.0.1:43123/v1/responses?", Method::POST),
        ("http://127.0.0.1:43123/v1/responses#", Method::POST),
    ] {
        assert_eq!(
            budget.reserve(target, &method, RESPONSES_BODY),
            Err(Rejection::Target)
        );
    }
    assert_eq!(budget.totals(), AttemptTotals::default());

    let chat = QualificationBudget::new_synthetic_metered(
        METERED_ORIGIN,
        METERED_LIMITS,
        SyntheticWire::ChatCompletions,
        "m",
    )
    .unwrap();
    assert_eq!(
        chat.reserve(RESPONSES_TARGET, &Method::POST, RESPONSES_BODY),
        Err(Rejection::Target)
    );
    assert_eq!(
        chat.reserve(CHAT_TARGET, &Method::POST, RESPONSES_BODY),
        Err(Rejection::Unmetered)
    );
    let body = br#"{"max_tokens":11,"model":"\u006d","max_output_tokens":null,"max_completion_tokens":null,"messages":[]}"#;
    assert_eq!(chat.reserve(CHAT_TARGET, &Method::POST, body), Ok(()));
    assert_eq!(
        chat.totals(),
        AttemptTotals {
            requests: 1,
            input_tokens: body.len() as u64,
            output_tokens: 11,
            cost_microusd: 2 * body.len() as u64 + 33,
        }
    );
}

#[test]
fn metered_rejects_unproven_json_without_debit() {
    let budget = responses_budget(METERED_LIMITS);
    let invalid: &[&[u8]] = &[
        b"",
        b"{",
        br#"["m",7,null,null]"#,
        br#"{"model":"m","max_output_tokens":7} {}"#,
        br#"{"model":"wrong","max_output_tokens":7}"#,
        br#"{"model":"m","model":"m","max_output_tokens":7}"#,
        br#"{"model":"m","max_output_tokens":7,"max_output_\u0074okens":7}"#,
        br#"{"model":"m","max_output_tokens":7,"max_tokens":null,"max_tokens":null}"#,
        br#"{"model":"m","max_output_tokens":7,"max_tokens":1}"#,
        br#"{"model":"m","max_output_tokens":7,"max_completion_tokens":1}"#,
        br#"{"max_output_tokens":7}"#,
        br#"{"model":"m"}"#,
        br#"{"model":"m","max_output_tokens":null}"#,
        br#"{"model":"m","max_output_tokens":"7"}"#,
        br#"{"model":"m","max_output_tokens":0}"#,
        br#"{"model":"m","max_output_tokens":-1}"#,
        br#"{"model":"m","max_output_tokens":7.0}"#,
        br#"{"model":"m","max_output_tokens":18446744073709551616}"#,
        br#"{"model":"m","max_output_tokens":18446744073709551615}"#,
    ];
    for body in invalid {
        assert_eq!(
            budget.reserve(RESPONSES_TARGET, &Method::POST, body),
            Err(Rejection::Unmetered)
        );
        assert_eq!(budget.totals(), AttemptTotals::default());
    }
}

#[test]
fn metered_ignores_unknown_number_range_but_checks_json_syntax() {
    let budget = responses_budget(METERED_LIMITS);
    let body = br#"{"model":"m","max_output_tokens":7,"extra":1e400}"#;
    let bytes = body.len() as u64;
    let expected = AttemptTotals {
        requests: 1,
        input_tokens: bytes,
        output_tokens: 7,
        cost_microusd: 2 * bytes + 21,
    };
    assert_eq!(
        budget.reserve(RESPONSES_TARGET, &Method::POST, body),
        Ok(())
    );
    assert_eq!(budget.totals(), expected);

    let malformed = br#"{"model":"m","max_output_tokens":7,"extra":1e+}"#;
    assert_eq!(
        budget.reserve(RESPONSES_TARGET, &Method::POST, malformed),
        Err(Rejection::Unmetered)
    );
    assert_eq!(budget.totals(), expected);
}

#[test]
fn metered_rejects_invalid_utf8_in_ignored_json_without_debit() {
    let bodies: [&[u8]; 2] = [
        b"{\"model\":\"m\",\"max_output_tokens\":7,\"extra\":\"\xFF\"}",
        b"{\"model\":\"m\",\"max_output_tokens\":7,\"extra\":{\"\xFF\":0}}",
    ];
    let actual = bodies.map(|body| {
        let budget = responses_budget(METERED_LIMITS);
        let result = budget.reserve(RESPONSES_TARGET, &Method::POST, body);
        (result, budget.totals())
    });
    let zero = AttemptTotals::default();
    assert_eq!(
        actual,
        [
            (Err(Rejection::Unmetered), zero),
            (Err(Rejection::Unmetered), zero),
        ]
    );
}

#[test]
fn metered_counts_every_byte_and_bounds_the_body() {
    let budget = responses_budget(METERED_LIMITS);
    let mut body = r#"{"model":"m","max_output_tokens":7,"extra":{"max_tokens":99,"text":"合成"}}"#
        .as_bytes()
        .to_vec();
    body.resize(65_537, b' ');
    assert_eq!(
        budget.reserve(RESPONSES_TARGET, &Method::POST, &body),
        Err(Rejection::Unmetered)
    );
    assert_eq!(budget.totals(), AttemptTotals::default());
    assert_eq!(
        budget.reserve(RESPONSES_TARGET, &Method::POST, &body[..65_536]),
        Ok(())
    );
    assert_eq!(
        budget.totals(),
        AttemptTotals {
            requests: 1,
            input_tokens: 65_536,
            output_tokens: 7,
            cost_microusd: 131_093,
        }
    );
}

const MEMORY_ROUTE: TurnRouteBinding<&str> = TurnRouteBinding {
    agent_id: "qualification",
    provider_id: "qualification-native",
    route_id: "qualification-native:m",
    inbound_protocol: Protocol::OpenAiResponses,
};
const MEMORY_UNCAPPED_BODY: &[u8] = br#"{"model":"m"}"#;

fn memory_scoped_budget(limits: AttemptTotals) -> QualificationBudget {
    QualificationBudget::new_synthetic_memory_turn_scoped(
        METERED_ORIGIN,
        limits,
        SyntheticWire::Responses,
        "m",
        1,
        TurnRouteBinding {
            agent_id: MEMORY_ROUTE.agent_id.into(),
            provider_id: MEMORY_ROUTE.provider_id.into(),
            route_id: MEMORY_ROUTE.route_id.into(),
            inbound_protocol: MEMORY_ROUTE.inbound_protocol,
        },
    )
    .unwrap()
}

fn reserve_memory(
    budget: &QualificationBudget,
    body: &[u8],
) -> Result<Option<QualificationAttempt>, Rejection> {
    let turn = budget.begin_turn(TurnKey { thread: 1, turn: 1 }).unwrap();
    budget.reserve_for_send_scoped(
        RESPONSES_TARGET,
        &Method::POST,
        body,
        Some(turn.proof()),
        Some(MEMORY_ROUTE),
    )
}

#[test]
fn memory_r42f_missing_output_cap_reserves_batch_limit_and_settles_actual_usage() {
    let limits = AttemptTotals {
        output_tokens: 64,
        ..METERED_LIMITS
    };
    let budget = memory_scoped_budget(limits);
    let attempt = reserve_memory(&budget, MEMORY_UNCAPPED_BODY)
        .unwrap()
        .unwrap();
    let reserved = AttemptTotals::synthetic(MEMORY_UNCAPPED_BODY.len() as u64, 64).unwrap();
    assert_eq!(budget.totals(), reserved);
    assert_eq!(
        budget.settlements().as_slice(),
        &[AttemptSettlement {
            sequence: 1,
            turn_sequence: Some(1),
            reserved,
            outcome: SettlementOutcome::Pending,
            diagnostic: None,
        }]
    );
    let input = MEMORY_UNCAPPED_BODY.len();
    attempt.finish_json(
        format!(
            r#"{{"status":"completed","model":"m","usage":{{"input_tokens":{input},"output_tokens":2,"total_tokens":{}}}}}"#,
            input + 2
        )
        .as_bytes(),
    );
    assert_eq!(
        budget.settlements()[0].outcome,
        SettlementOutcome::Measured(AttemptTotals::synthetic(input as u64, 2).unwrap())
    );
    assert_eq!(budget.totals(), reserved);
    assert_eq!(budget.logical_turns(), Some(1));
}

#[test]
fn memory_r42f_explicit_output_cap_still_reserves_request_value() {
    let budget = memory_scoped_budget(METERED_LIMITS);
    let attempt = reserve_memory(&budget, RESPONSES_BODY).unwrap().unwrap();
    let reserved = AttemptTotals::synthetic(RESPONSES_BODY.len() as u64, 7).unwrap();
    assert_eq!(budget.settlements()[0].reserved, reserved);
    let input = RESPONSES_BODY.len();
    attempt.finish_json(
        &serde_json::to_vec(&serde_json::json!({
            "status": "completed", "model": "m",
            "usage": {"input_tokens": input, "output_tokens": 2}
        }))
        .unwrap(),
    );
    assert_eq!(
        budget.settlements()[0].outcome,
        SettlementOutcome::Measured(AttemptTotals::synthetic(input as u64, 2).unwrap())
    );
    assert_eq!(budget.totals(), reserved);
}

#[test]
fn memory_r42f_only_memory_constructor_reserves_a_missing_output_cap() {
    for budget in [
        responses_budget(METERED_LIMITS),
        settled_budget(SyntheticWire::Responses),
        QualificationBudget::new_synthetic_turn_scoped(
            METERED_ORIGIN,
            METERED_LIMITS,
            SyntheticWire::Responses,
            "m",
            1,
            TurnRouteBinding {
                agent_id: MEMORY_ROUTE.agent_id.into(),
                provider_id: MEMORY_ROUTE.provider_id.into(),
                route_id: MEMORY_ROUTE.route_id.into(),
                inbound_protocol: MEMORY_ROUTE.inbound_protocol,
            },
        )
        .unwrap(),
    ] {
        let result = if budget.turn_scope.is_some() {
            reserve_memory(&budget, MEMORY_UNCAPPED_BODY)
        } else {
            budget.reserve_for_send(RESPONSES_TARGET, &Method::POST, MEMORY_UNCAPPED_BODY)
        };
        assert_eq!(result.err(), Some(Rejection::Unmetered));
        assert_eq!(budget.totals(), AttemptTotals::default());
        assert!(budget.settlements().is_empty());
    }
}

#[test]
fn memory_r42f_unproven_or_excess_output_caps_never_debit() {
    let invalid: &[&[u8]] = &[
        br#"{"model":"m","max_output_tokens":0}"#,
        br#"{"model":"m","max_output_tokens":null}"#,
        br#"{"model":"m","max_tokens":7}"#,
        br#"{"model":"m","max_completion_tokens":7}"#,
        br#"{"model":"wrong"}"#,
        br#"{"model":"m""#,
    ];
    for body in invalid {
        let budget = memory_scoped_budget(METERED_LIMITS);
        assert_eq!(
            reserve_memory(&budget, body).err(),
            Some(Rejection::Unmetered)
        );
        assert_eq!(budget.totals(), AttemptTotals::default());
        assert!(budget.settlements().is_empty());
    }
    let mut oversized = br#"{"model":"m"}"#.to_vec();
    oversized.resize(MAX_METERED_BODY_BYTES + 1, b' ');
    let budget = memory_scoped_budget(METERED_LIMITS);
    assert_eq!(
        reserve_memory(&budget, &oversized).err(),
        Some(Rejection::Unmetered)
    );
    assert_eq!(budget.totals(), AttemptTotals::default());

    let budget = memory_scoped_budget(AttemptTotals {
        output_tokens: 64,
        ..METERED_LIMITS
    });
    assert_eq!(
        reserve_memory(&budget, br#"{"model":"m","max_output_tokens":65}"#).err(),
        Some(Rejection::Exhausted)
    );
    assert_eq!(budget.totals(), AttemptTotals::default());
    assert!(budget.settlements().is_empty());
}

#[test]
fn memory_r42f_output_usage_above_batch_reservation_is_unknown_and_closes_the_batch() {
    let budget = memory_scoped_budget(AttemptTotals {
        requests: 2,
        output_tokens: 64,
        ..METERED_LIMITS
    });
    let turn = budget.begin_turn(TurnKey { thread: 1, turn: 1 }).unwrap();
    let attempt = budget
        .reserve_for_send_scoped(
            RESPONSES_TARGET,
            &Method::POST,
            MEMORY_UNCAPPED_BODY,
            Some(turn.proof()),
            Some(MEMORY_ROUTE),
        )
        .unwrap()
        .unwrap();
    let input = MEMORY_UNCAPPED_BODY.len();
    attempt.finish_json(
        format!(
            r#"{{"status":"completed","model":"m","usage":{{"input_tokens":{input},"output_tokens":65,"total_tokens":{}}}}}"#,
            input + 65
        )
        .as_bytes(),
    );
    assert_eq!(budget.settlements()[0].outcome, SettlementOutcome::Unknown);
    assert_eq!(budget.settlements().len(), 1);
    assert_eq!(
        budget
            .reserve_for_send_scoped(
                RESPONSES_TARGET,
                &Method::POST,
                MEMORY_UNCAPPED_BODY,
                Some(turn.proof()),
                Some(MEMORY_ROUTE),
            )
            .err(),
        Some(Rejection::MeasurementUnknown)
    );
    assert_eq!(budget.totals().output_tokens, 64);
}

#[test]
fn memory_r42f_interrupted_or_clean_eof_without_terminal_is_unknown() {
    let streams = [
        ("", CloseReason::Finish, TerminalKind::None, false),
        (
            "data: {\"type\":\"response.incomplete\",\"response\":{\"status\":\"incomplete\",\"model\":\"m\",\"usage\":{\"input_tokens\":13,\"output_tokens\":2}}}\n\n",
            CloseReason::FeedInvalid,
            TerminalKind::Incomplete,
            true,
        ),
    ];
    for (stream, close, terminal, has_usage) in streams {
        let budget = memory_scoped_budget(AttemptTotals {
            output_tokens: 64,
            ..METERED_LIMITS
        });
        let mut attempt = reserve_memory(&budget, MEMORY_UNCAPPED_BODY)
            .unwrap()
            .unwrap();
        for chunk in stream.as_bytes().chunks(3) {
            attempt.feed_sse(chunk);
        }
        attempt.finish_sse();
        let rows = budget.settlements();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].outcome, SettlementOutcome::Unknown);
        let diagnostic = rows[0].diagnostic.expect("Unknown must carry a diagnostic");
        assert_eq!(diagnostic.sequence, 1);
        assert_eq!(diagnostic.close, close);
        assert_eq!(diagnostic.terminal, terminal);
        assert_eq!(diagnostic.terminal_has_usage, has_usage);
        assert_eq!(diagnostic.http_status, 0);
        let line = diagnostic.line();
        for forbidden in ["url=", "data=", "delta=", "body=", "id=", "thread="] {
            assert!(
                !line.contains(forbidden),
                "{line} must not contain {forbidden}"
            );
        }
    }
}

#[test]
fn settlement_transport_error_has_fixed_diagnostic() {
    let budget = settled_budget(SyntheticWire::Responses);
    settled_attempt(&budget, SyntheticWire::Responses).close_transport_error();
    let rows = budget.settlements();
    let diagnostic = rows[0]
        .diagnostic
        .expect("transport error must carry a diagnostic");
    assert_eq!(diagnostic.close, CloseReason::TransportError);
    assert_eq!(diagnostic.terminal, TerminalKind::None);
    assert_eq!(diagnostic.event, EventKind::None);
    assert!(!diagnostic.terminal_has_usage);
    assert_eq!(diagnostic.http_status, 0);
    assert!(diagnostic.line().contains("close=transport_error"));
}

/// Task 5M：被拒绝的官方 Responses 事件（`response.incomplete`）仍结算
/// Unknown，且诊断必须指出最近事件类型与终局状态（不含正文）。
#[test]
fn unknown_diagnostic_identifies_rejected_event_type() {
    let budget = settled_budget(SyntheticWire::Responses);
    let mut attempt = settled_attempt(&budget, SyntheticWire::Responses);
    let event = serde_json::json!({
        "type": "response.incomplete",
        "response": {
            "status": "incomplete",
            "model": "m",
            "incomplete_details": {"reason": "SENTINEL-DELTA"}
        }
    });
    attempt.feed_sse(format!("event: response.incomplete\ndata: {event}\n\n").as_bytes());
    let rows = budget.settlements();
    assert_eq!(rows[0].outcome, SettlementOutcome::Unknown);
    let diagnostic = rows[0]
        .diagnostic
        .expect("rejected official event must carry a diagnostic");
    assert_eq!(diagnostic.close, CloseReason::FeedInvalid);
    assert_eq!(diagnostic.terminal, TerminalKind::Incomplete);
    assert_eq!(diagnostic.event, EventKind::Incomplete);
    let line = diagnostic.line();
    assert!(line.contains("event=response.incomplete"), "{line}");
    assert!(!line.contains("SENTINEL-DELTA"), "{line}");
}

/// Task 5L：闭集外 / 非字符串 / 恶意自由文本的 type 只能折叠为 `other`，
/// 不得回显原文。
#[test]
fn unknown_diagnostic_never_echoes_unknown_or_non_string_event_types() {
    let malicious = "TOP SECRET response.fake";
    for event in [
        serde_json::json!({"type": malicious, "delta": "SECRET-DELTA"}),
        serde_json::json!({"type": 42, "delta": "SECRET-DELTA"}),
        serde_json::json!({"delta": "SECRET-DELTA"}),
    ] {
        let budget = settled_budget(SyntheticWire::Responses);
        let mut attempt = settled_attempt(&budget, SyntheticWire::Responses);
        let frame = format!("event: {malicious}\ndata: {event}\n\n");
        attempt.feed_sse(frame.as_bytes());
        let rows = budget.settlements();
        let diagnostic = rows[0]
            .diagnostic
            .expect("malformed/unknown event must carry a diagnostic");
        assert_eq!(diagnostic.event, EventKind::Other, "{event}");
        let line = diagnostic.line();
        assert!(line.contains("event=other"), "{line}");
        assert!(!line.contains("TOP SECRET"), "{line}");
        assert!(!line.contains("SECRET-DELTA"), "{line}");
    }
}

/// Task 5L：事件闭集必须覆盖已接受与常见官方 Responses 事件；token 与
/// 映射一一对应，闭集外一律 `other`。
#[test]
fn event_kind_closed_set_covers_official_responses_events() {
    let closed = [
        EventKind::Created,
        EventKind::InProgress,
        EventKind::OutputItemAdded,
        EventKind::OutputItemDone,
        EventKind::ContentPartAdded,
        EventKind::ContentPartDone,
        EventKind::OutputTextDelta,
        EventKind::OutputTextDone,
        EventKind::ReasoningSummaryPartAdded,
        EventKind::ReasoningSummaryPartDone,
        EventKind::ReasoningSummaryTextDelta,
        EventKind::ReasoningSummaryTextDone,
        EventKind::ReasoningTextDelta,
        EventKind::ReasoningTextDone,
        EventKind::FunctionCallArgumentsDelta,
        EventKind::FunctionCallArgumentsDone,
        EventKind::CustomToolCallInputDelta,
        EventKind::CustomToolCallInputDone,
        EventKind::RefusalDelta,
        EventKind::RefusalDone,
        EventKind::Completed,
        EventKind::Failed,
        EventKind::Incomplete,
        EventKind::Metadata,
    ];
    for kind in closed {
        let token = kind.token();
        assert!(token.starts_with("response."), "{token}");
        assert_eq!(EventKind::from_wire(Some(token)), kind, "{token}");
    }
    for unknown in [None, Some("response.unknown"), Some("TOP SECRET")] {
        assert_eq!(EventKind::from_wire(unknown), EventKind::Other);
    }
}

/// Task 5K fix round 2：子进程入口，产生一条 Unknown 结算诊断。
#[test]
#[ignore]
fn unknown_diagnostic_child() {
    let budget = settled_budget(SyntheticWire::Responses);
    settled_attempt(&budget, SyntheticWire::Responses).close_transport_error();
}

/// Task 5K fix round 2：Unknown 诊断必须走 stdout，绝不写 stderr —— Memory
/// fixture 把 stderr 当作控制/结果通道。进程捕获同时锁定行格式与输出通道。
#[test]
fn unknown_diagnostic_uses_stdout_not_stderr() {
    let exe = std::env::current_exe().expect("current test executable");
    let output = std::process::Command::new(exe)
        .args([
            "--exact",
            "gateway::qualification_budget::unknown_diagnostic_child",
            "--ignored",
            "--nocapture",
        ])
        .output()
        .expect("spawn diagnostic child");
    assert!(output.status.success(), "child failed: {:?}", output.status);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let expected = "DIAGNOSTIC settlement: sequence=1 close=transport_error \
                    terminal=none event=none usage=false http=0";
    assert!(
        stdout.contains(expected),
        "stdout missing fixed diagnostic line: {stdout}"
    );
    assert!(
        !stderr.contains("DIAGNOSTIC settlement:"),
        "stderr must not carry the settlement diagnostic: {stderr}"
    );
}

fn settled_budget(wire: SyntheticWire) -> QualificationBudget {
    QualificationBudget::new_synthetic_settled(METERED_ORIGIN, METERED_LIMITS, wire, "m").unwrap()
}

fn settled_attempt(budget: &QualificationBudget, wire: SyntheticWire) -> QualificationAttempt {
    let (target, body) = match wire {
        SyntheticWire::Responses => (RESPONSES_TARGET, RESPONSES_BODY),
        SyntheticWire::ChatCompletions => {
            (CHAT_TARGET, br#"{"model":"m","max_tokens":7}"#.as_slice())
        }
    };
    budget
        .reserve_for_send(target, &Method::POST, body)
        .unwrap()
        .expect("settled send must return its guard")
}

#[test]
fn settlement_json_requires_unambiguous_fields_in_objects() {
    let wire = SyntheticWire::Responses;
    let prefix = r#"{"status":"completed","model":"m","usage":"#;
    let input = RESPONSES_BODY.len();
    for suffix in [
        format!(r#"{{"input_tokens":{input},"input_\u0074okens":{input},"output_tokens":2}}}}"#),
        format!(r#"{{"input_tokens":{input},"output_tokens":2.0}}}}"#),
        format!(r#"{{"input_tokens":{input},"output_tokens":-1}}}}"#),
        format!(r#"{{"input_tokens":{input},"output_tokens":18446744073709551616}}}}"#),
        format!(r#"{{"input_tokens":{input},"output_tokens":2,"total_tokens":null}}}}"#),
        format!(r#"{{"input_tokens":{input},"output_tokens":2,"total_tokens":{input}}}}}"#),
        format!(r#"{{"input_tokens":{input},"output_tokens":2}},"error":{{}}}}"#),
        format!(r#"{{"input_tokens":{input},"output_tokens":2}},"end_turn":false}}"#),
        format!(r#"{{"input_tokens":{input},"output_tokens":2}},"status":"completed"}}"#),
        format!(r#"[{input},2,{}]}}"#, input + 2),
    ] {
        let budget = settled_budget(wire);
        let attempt = settled_attempt(&budget, wire);
        attempt.finish_json(format!("{prefix}{suffix}").as_bytes());
        assert_eq!(
            budget.settlements().first().map(|row| row.outcome),
            Some(SettlementOutcome::Unknown),
        );
        assert_eq!(budget.reserved(), 1);
    }
}

#[test]
fn settlement_sse_requires_one_terminal_and_never_combines_usage() {
    let responses = SyntheticWire::Responses;
    let chat = SyntheticWire::ChatCompletions;
    let input = RESPONSES_BODY.len();
    let terminal = format!(
        "data: {{\"type\":\"response.completed\",\"response\":{{\"status\":\"completed\",\"model\":\"m\",\"usage\":{{\"input_tokens\":{input},\"output_tokens\":2}}}}}}\n\n"
    );
    let chat_input = br#"{"model":"m","max_tokens":7}"#.len();
    let usage = format!(
        "data: {{\"object\":\"chat.completion.chunk\",\"choices\":[],\"model\":\"m\",\"usage\":{{\"prompt_tokens\":{chat_input},\"completion_tokens\":2}}}}\n\n"
    );
    let delta = "data: {\"object\":\"chat.completion.chunk\",\"choices\":[{\"delta\":{}}]}\n\n";
    let done = "data: [DONE]\n\n";
    for (wire, stream) in [
        (responses, format!("{terminal}{terminal}")),
        (responses, format!("event: response.incomplete\n{terminal}")),
        (responses, format!("{terminal}data: {{\"type\":\"response.failed\"}}\n\n")),
        (responses, format!("{terminal}data: {{")),
        (responses, format!("data: {{\"type\":\"response.output_text.delta\",\"usage\":{{\"input_tokens\":{input}}}}}\n\n{}", terminal.replace(&format!("\"input_tokens\":{input},"), ""))),
        (chat, done.into()),
        (chat, format!("{usage}{usage}{done}")),
        (chat, format!("{usage}{delta}{done}")),
        (chat, format!("{usage}{done}{done}")),
        (chat, format!("{}{done}", usage.replace("\"completion_tokens\":2", "\"completion_tokens\":null"))),
    ] {
        let budget = settled_budget(wire);
        let mut attempt = settled_attempt(&budget, wire);
        for chunk in stream.as_bytes().chunks(3) {
            attempt.feed_sse(chunk);
        }
        attempt.finish_sse();
        assert_eq!(
            budget.settlements().first().map(|row| row.outcome),
            Some(SettlementOutcome::Unknown),
        );
    }
}

#[test]
fn settlement_sse_explicit_failure_stops_authorization_before_eof() {
    let wire = SyntheticWire::Responses;
    let budget = settled_budget(wire);
    let mut attempt = settled_attempt(&budget, wire);
    attempt.feed_sse(b"event: response.failed\r\ndata: {\"type\":\"response.failed\"}\r\n\r\n");
    assert_eq!(
        budget.settlements().first().map(|row| row.outcome),
        Some(SettlementOutcome::Unknown),
        "a committed failure must already be terminal while transport is still open",
    );
    assert!(budget
        .reserve_for_send(RESPONSES_TARGET, &Method::POST, RESPONSES_BODY)
        .is_err());
    budget.cancel();
    assert!(matches!(
        budget.reserve_for_send("not-a-target", &Method::GET, b""),
        Err(Rejection::Canceled)
    ));
    drop(attempt);
    assert_eq!(budget.reserved(), 1);
}

#[test]
fn settlement_exact_response_byte_bound_and_explicit_zero_output_are_valid() {
    let wire = SyntheticWire::Responses;
    let input = RESPONSES_BODY.len() as u64;
    let json = format!(
        r#"{{"status":"completed","model":"m","error":null,"usage":{{"input_tokens":{input},"output_tokens":0,"total_tokens":{input}}}}}"#
    );
    for sse in [false, true] {
        let budget = settled_budget(wire);
        let mut attempt = settled_attempt(&budget, wire);
        if sse {
            let mut body = format!("data: {{\"type\":\"response.completed\",\"response\":{json}}}")
                .into_bytes();
            body.resize(65_534, b' ');
            body.extend_from_slice(b"\n\n");
            for chunk in body.chunks(1023) {
                attempt.feed_sse(chunk);
            }
            attempt.finish_sse();
        } else {
            let mut body = json.as_bytes().to_vec();
            body.resize(65_536, b' ');
            attempt.finish_json(&body);
        }
        let rows = budget.settlements();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].outcome,
            SettlementOutcome::Measured(AttemptTotals {
                requests: 1,
                input_tokens: input,
                output_tokens: 0,
                cost_microusd: 2 * input,
            })
        );
        assert_eq!(rows[0].reserved, budget.totals());
    }
}

/// Task 5M：MeteringPrice::Live 允许最大 1 MiB SSE 响应流（覆盖 65,536
/// 以上的长推理流），超过 1 MiB 仍 fail-closed（Unknown + FeedInvalid）；
/// Synthetic SSE 与非流式 JSON 响应仍严格保持 MAX_METERED_BODY_BYTES（65,536）。
#[test]
fn live_sse_stream_allows_up_to_one_mib_while_synthetic_stays_at_64kib() {
    let price = LiveUnitPrice {
        input_microusd: 2,
        output_microusd: 5,
    };
    let live_limits = AttemptTotals {
        requests: 4,
        input_tokens: 1_000_000,
        output_tokens: 100_000,
        cost_microusd: 50_000_000,
    };
    let req_body = br#"{"model":"m","max_output_tokens":512}"#;
    let req_bytes = req_body.len() as u64;
    let delta_frame =
        b"event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"0123456789abcdef0123456789abcdef\"}\n\n";
    let completed_frame = format!(
        "event: response.completed\ndata: {{\"type\":\"response.completed\",\"response\":{{\"status\":\"completed\",\"model\":\"m\",\"usage\":{{\"input_tokens\":{req_bytes},\"output_tokens\":200,\"total_tokens\":{}}}}}}}\n\n",
        req_bytes + 200
    );

    // 1) Live SSE ~80 KiB (> 65,536, <= 1 MiB) -> Measured
    let budget = QualificationBudget::new_live_priced(
        METERED_ORIGIN,
        live_limits,
        SyntheticWire::Responses,
        "m",
        price,
    )
    .unwrap();
    let mut attempt = budget
        .reserve_for_send(RESPONSES_TARGET, &Method::POST, req_body)
        .unwrap()
        .unwrap();
    let mut sse_80k = Vec::new();
    while sse_80k.len() < 80 * 1024 {
        sse_80k.extend_from_slice(delta_frame);
    }
    sse_80k.extend_from_slice(completed_frame.as_bytes());
    assert!(sse_80k.len() > MAX_METERED_BODY_BYTES);
    assert!(sse_80k.len() <= MAX_LIVE_SSE_BYTES);
    for chunk in sse_80k.chunks(4096) {
        attempt.feed_sse(chunk);
    }
    attempt.finish_sse();
    let expected_totals = AttemptTotals {
        requests: 1,
        input_tokens: req_bytes,
        output_tokens: 200,
        cost_microusd: req_bytes * 2 + 200 * 5,
    };
    assert_eq!(
        budget.settlements()[0].outcome,
        SettlementOutcome::Measured(expected_totals),
        "live SSE around 80 KiB must settle Measured"
    );

    // 2) Live SSE exact 1 MiB boundary -> Measured
    let mut exact_1mib = Vec::new();
    while exact_1mib.len() + completed_frame.len() + delta_frame.len() <= MAX_LIVE_SSE_BYTES {
        exact_1mib.extend_from_slice(delta_frame);
    }
    let mut padded_completed = format!(
        "event: response.completed\ndata: {{\"type\":\"response.completed\",\"response\":{{\"status\":\"completed\",\"model\":\"m\",\"usage\":{{\"input_tokens\":{req_bytes},\"output_tokens\":200,\"total_tokens\":{}}}}}}}",
        req_bytes + 200
    )
    .into_bytes();
    let target_len = MAX_LIVE_SSE_BYTES - exact_1mib.len() - 2;
    assert!(padded_completed.len() <= target_len);
    padded_completed.resize(target_len, b' ');
    padded_completed.extend_from_slice(b"\n\n");
    exact_1mib.extend_from_slice(&padded_completed);
    assert_eq!(exact_1mib.len(), MAX_LIVE_SSE_BYTES);

    let mut attempt = budget
        .reserve_for_send(RESPONSES_TARGET, &Method::POST, req_body)
        .unwrap()
        .unwrap();
    for chunk in exact_1mib.chunks(8192) {
        attempt.feed_sse(chunk);
    }
    attempt.finish_sse();
    assert_eq!(
        budget.settlements()[1].outcome,
        SettlementOutcome::Measured(expected_totals),
        "live SSE at exact 1 MiB boundary must settle Measured"
    );

    // 3) Live SSE > 1 MiB -> Unknown + CloseReason::FeedInvalid
    let mut over_1mib = exact_1mib;
    over_1mib.extend_from_slice(b" ");
    assert_eq!(over_1mib.len(), MAX_LIVE_SSE_BYTES + 1);
    let mut attempt = budget
        .reserve_for_send(RESPONSES_TARGET, &Method::POST, req_body)
        .unwrap()
        .unwrap();
    for chunk in over_1mib.chunks(8192) {
        attempt.feed_sse(chunk);
    }
    attempt.finish_sse();
    let over_row = budget.settlements()[2];
    assert_eq!(over_row.outcome, SettlementOutcome::Unknown);
    assert_eq!(
        over_row.diagnostic.expect("diagnostic").close,
        CloseReason::FeedInvalid
    );

    // 4) Live non-streaming JSON response > 65,536 -> still Unknown + Finish
    let json_budget = QualificationBudget::new_live_priced(
        METERED_ORIGIN,
        live_limits,
        SyntheticWire::Responses,
        "m",
        price,
    )
    .unwrap();
    let json_attempt = json_budget
        .reserve_for_send(RESPONSES_TARGET, &Method::POST, req_body)
        .unwrap()
        .unwrap();
    let mut oversized_json = format!(
        r#"{{"status":"completed","model":"m","usage":{{"input_tokens":{req_bytes},"output_tokens":200,"total_tokens":{}}}}}"#,
        req_bytes + 200
    )
    .into_bytes();
    oversized_json.resize(MAX_METERED_BODY_BYTES + 1, b' ');
    json_attempt.finish_json(&oversized_json);
    assert_eq!(
        json_budget.settlements()[0].outcome,
        SettlementOutcome::Unknown
    );

    // 5) Synthetic SSE > 65,536 -> still Unknown + CloseReason::FeedInvalid
    let syn_budget = settled_budget(SyntheticWire::Responses);
    let mut syn_attempt = settled_attempt(&syn_budget, SyntheticWire::Responses);
    let syn_input = RESPONSES_BODY.len() as u64;
    let syn_completed = format!(
        "event: response.completed\ndata: {{\"type\":\"response.completed\",\"response\":{{\"status\":\"completed\",\"model\":\"m\",\"usage\":{{\"input_tokens\":{syn_input},\"output_tokens\":2,\"total_tokens\":{}}}}}}}\n\n",
        syn_input + 2
    );
    let mut syn_over = Vec::new();
    while syn_over.len() + syn_completed.len() <= MAX_METERED_BODY_BYTES {
        syn_over.extend_from_slice(delta_frame);
    }
    syn_over.extend_from_slice(syn_completed.as_bytes());
    assert!(syn_over.len() > MAX_METERED_BODY_BYTES);
    for chunk in syn_over.chunks(4096) {
        syn_attempt.feed_sse(chunk);
    }
    syn_attempt.finish_sse();
    let syn_row = syn_budget.settlements()[0];
    assert_eq!(syn_row.outcome, SettlementOutcome::Unknown);
    assert_eq!(
        syn_row.diagnostic.expect("diagnostic").close,
        CloseReason::FeedInvalid
    );
}
