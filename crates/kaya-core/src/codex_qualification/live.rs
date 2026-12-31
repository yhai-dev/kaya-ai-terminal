//! Task 3 live runner：硬预算门、真实计量、固定 case 驱动与正式证据行。
//!
//! 三个 opt-in（`KAYA_LIVE_AGENT_TESTS=1`、`KAYA_CODEX_P0_LIVE=1` 与既有
//! 真实 binary opt-in 对）缺一即 NOT_RUN；五项上限必填且无默认值
//! （logical_turns ≤ 12、upstream_requests ≤ 48、input/output/cost 为正安全
//! 整数），非法预算 fail-closed，绝不启动进程。真实计量复用 Task 2 的
//! `QualificationBudget`：每次实际 attempt（含重试 / 401 replay / compact /
//! worker）发送前在共享批次预算内原子预留 request/input/output/cost，
//! 真实 usage 只从 provider 终局帧按冻结路由单价结算；显式失败
//! （`response.failed` 带 usage）结算为 `Failed`（批次不封闭），截断 /
//! 无终局结算为 `Unknown` 并封闭批次（后续 case 一律 NOT_RUN，绝不猜 0）。
//!
//! case 闭集固定为 10 个 mandatory + compact/image 各二选一；每个
//! positive/negative 只有一个合格结果，负向拒绝必须零上游。真实凭据只在
//! src-tauri 的 `#[cfg(test)]` seam 经发送期解析进既有 gateway snapshot；
//! 本模块绝不读取 keychain。真实 App Server 驱动复用 Task 1 的私有
//! sidecar/RpcClient/动态工具，不另造协议；synthetic 路径用同一 case
//! 状态机 + 同一 RPC 通道（只是对端换成合成 App Server），生成的证据行
//! 来源恒为 `synthetic`，绝不冒充 `live_model`（`RunKind` 类型层闸）。
//!
//! Task 4C 另有一条独立的真实 binary 正向入口：只跑 compact/image 两个
//! positive case，证据来源是类型层的 `real_binary`。真实 artifact 的每个
//! Responses 请求在预算预留之前由 test-only serving 注入批准
//! `max_output_tokens`（provider 与预算看到同一 body）；两个 case 都必须
//! 真实等待成功终局并用实测 usage 结算，绝不靠外部改标签冒充。

use std::collections::{BTreeMap, HashSet};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::serve::ListenerExt as _;
use serde_json::json;
use tokio::sync::watch;

use super::affinity::RouteIdentity;
use super::evidence::{Evidence, EvidenceSource, Outcome};
#[cfg(test)]
use super::launch::GATEWAY_TOKEN_ENV;
use super::launch::SCHEMA_SHA256;
use super::protocol::{
    RequestId, RpcEvent, RpcNotification, RpcRequest, RpcResponse, ToolCallResult,
};
use super::tracked_serve::{ConnectionRegistry, TrackedListener, TrackedServe, MAX_ACTIVE_CONNS};
use super::transport::{DetailedRpcError, RpcClient, RpcErrorClass, RpcEvents};
use super::ProbeError;
use crate::gateway::pipeline::Protocol;
use crate::gateway::qualification_budget::{
    AttemptSettlement, AttemptTotals, CloseReason, SettlementOutcome, TerminalKind,
};
use crate::gateway::state::GatewayState;
use crate::process::identity::ProcessIdentity;

/// 与证据 wire 一致的安全整数上界。
pub(crate) const MAX_SAFE_COUNT: u64 = 9_007_199_254_740_991;

const FLAG_LIVE_AGENT_TESTS: &str = "KAYA_LIVE_AGENT_TESTS";
const FLAG_CODEX_P0_LIVE: &str = "KAYA_CODEX_P0_LIVE";
const FLAG_CODEX_P0_PRIVATE: &str = "KAYA_CODEX_P0_PRIVATE";
const FLAG_PRIVATE_BIN: &str = "CODEX_P0_PRIVATE_BIN";

const MAX_LOGICAL_TURNS: usize = 12;
const MAX_UPSTREAM_REQUESTS: u64 = 48;
const TURN_DEADLINE: Duration = Duration::from_secs(90);

// ─── 硬预算门 ────────────────────────────────────────────────────────────────

/// 共享批次预算的五项上限：全部必填、无默认值、正安全整数。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProbeLimits {
    pub logical_turns: usize,
    pub upstream_requests: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cost_microusd: u64,
}

impl ProbeLimits {
    pub(crate) fn to_totals(&self) -> AttemptTotals {
        AttemptTotals {
            requests: usize::try_from(self.upstream_requests).unwrap_or(usize::MAX),
            input_tokens: self.input_tokens,
            output_tokens: self.output_tokens,
            cost_microusd: self.cost_microusd,
        }
    }

    /// 五项上限逐项校验：越界/为零即 `live_budget`（fail-closed）。
    fn validate(&self) -> Result<(), ProbeError> {
        if !(1..=MAX_LOGICAL_TURNS).contains(&self.logical_turns)
            || !(1..=MAX_UPSTREAM_REQUESTS).contains(&self.upstream_requests)
            || !(1..=MAX_SAFE_COUNT).contains(&self.input_tokens)
            || !(1..=MAX_SAFE_COUNT).contains(&self.output_tokens)
            || !(1..=MAX_SAFE_COUNT).contains(&self.cost_microusd)
        {
            return Err(ProbeError::LiveBudget);
        }
        Ok(())
    }
}

/// 三个 opt-in 缺一返回 `Ok(false)`（NOT_RUN，不启动进程）；limits 非法
/// 返回 `Err(live_budget)`（授权面错误，绝不启动）。flags 只读取这四个
/// 固定键，缺键与值非 `"1"` 同义。
pub fn evaluate_live_gate(
    flags: &BTreeMap<String, String>,
    limits: &ProbeLimits,
) -> Result<bool, ProbeError> {
    let on = |key: &str| flags.get(key).map(String::as_str) == Some("1");
    if !(on(FLAG_LIVE_AGENT_TESTS) && on(FLAG_CODEX_P0_LIVE) && on(FLAG_CODEX_P0_PRIVATE)) {
        return Ok(false);
    }
    if flags
        .get(FLAG_PRIVATE_BIN)
        .map_or(true, |value| value.is_empty())
    {
        return Ok(false);
    }
    limits.validate()?;
    Ok(true)
}

#[cfg(target_os = "macos")]
fn live_flags_from_env() -> BTreeMap<String, String> {
    [
        FLAG_LIVE_AGENT_TESTS,
        FLAG_CODEX_P0_LIVE,
        FLAG_CODEX_P0_PRIVATE,
        FLAG_PRIVATE_BIN,
    ]
    .into_iter()
    .filter_map(|key| {
        std::env::var(key)
            .ok()
            .map(|value| (key.to_string(), value))
    })
    .collect()
}

// ─── live 套件固定契约常量（engine / 合成 App Server / 合成上游三侧同源） ──

pub const LIVE_Q_SINGLE: &str = "Single turn check: reply briefly with OK. Do not call any tools.";
/// live 工具回合的明确指令（Task 4C R2 / Task 5N）：先做最小算术推理步骤
/// 产出历史 reasoning item 供同 route 回带，再**恰好调用一次**
/// `kaya_probe_function`。真实模型若不调用则如实 FAIL；断言只检查真实
/// 工具调用/应答与 usage，不比对最终回答文本。synthetic / real_binary
/// 开发矩阵使用同一常量（合成上游按该固定问题匹配，行为不变）。
pub const LIVE_Q_TOOL: &str = "First compute 17 * 23 step by step, then call the `kaya_probe_function` tool exactly once with {\"word\":\"sample\"}, and finally reply with both the product and the tool result. Do not call any other tool.";
pub const LIVE_Q_STREAM_OK: &str =
    "Stream check: reply with one short sentence confirming streaming works. Do not call any tools.";
pub const LIVE_Q_STREAM_FAIL: &str =
    "Stream failure check: reply briefly with OK. Do not call any tools.";
pub const LIVE_Q_STREAM_CUT: &str =
    "Stream truncation check: count from 1 to 50 with one number per line. Do not call any tools.";
pub const LIVE_Q_HISTORY_NEXT: &str =
    "History resume check: what tool result did you receive in the previous turn? Reply briefly. Do not call any tools.";
pub const LIVE_Q_CANCEL: &str =
    "Cancel check: list the numbers 1 through 80, one per line with a short word next to each. Do not call any tools.";
pub const LIVE_Q_RECOVER: &str =
    "Recovery check: confirm you can continue this conversation after the earlier interruption. Reply briefly. Do not call any tools.";
pub const LIVE_Q_CONCURRENT_A: &str =
    "Concurrent check A: reply briefly with Alpha. Do not call any tools.";
pub const LIVE_Q_CONCURRENT_B: &str =
    "Concurrent check B: reply briefly with Beta. Do not call any tools.";
pub const LIVE_Q_REASON_REPLAY: &str =
    "Reasoning check: summarize what happened in the previous tool turn in one short sentence. Do not call any tools.";
/// Task 5B：live 的 ToolRoundtrip 与 ReasoningSameRoute 两回合显式发送的
/// reasoning effort（TurnStartParams 顶层可选字段；其他 case 不发送）。
pub(crate) const LIVE_REASONING_EFFORT: &str = "high";
/// Task 4C image 正向：固定的 image 问题正文；同一 user message 必须携带
/// 合法 inline PNG 载体（`input_image` + `data:image/png;base64,`）。
pub const LIVE_Q_IMAGE: &str =
    "Image check: describe briefly what you see in the attached image. Do not call any tools.";
/// Task 4C / #42：32×32 合法 inline PNG data URL（1×1 会被真实 artifact 拒绝并
/// 替换为占位文本，不能作为图片载体证据）。
pub const LIVE_IMAGE_DATA_URL: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAACAAAAAgCAIAAAD8GO2jAAAAJ0lEQVR42u3NsQkAAAjAsP7/tF7hIASyp6lTCQQCgUAgEAgEgi/BAjLD/C5w/SM9AAAAAElFTkSuQmCC";
/// 同 route reasoning 的固定 server-referenced id：签发后必须逐字回带。
pub const LIVE_REASONING_ID: &str = "rs_live";
/// live 请求的可执行 output cap（请求逐字使用）。
/// Task 5N：满足真实 compaction 交接摘要输出需求，仍为预算预留前注入并
/// 实际发送给 provider 的严格每请求上限。
pub const LIVE_OUTPUT_CAP: u64 = 2048;
/// 固定动态工具面（与 Task 1/2 私有 sidecar 闭集逐字一致；cfg(test)
/// tripwire 在 live 测试模块里对 fixture 常量断言相等）。
pub const LIVE_SIDECAR_TOOL: &str = "kaya_probe_function";
pub const LIVE_SIDECAR_ANSWER: &str = "Synthetic answer";
pub const LIVE_SIDECAR_TOOL_RESULT: &str = "Synthetic tool result";

/// 仅本机回环使用的 attempt 序号头：由网关在 live-priced `QualificationAttempt`
/// 出站前附加，由 `LiveTap` 解析后**无条件剥离**，绝不透传给真实上游 peer。
const QUALIFICATION_ATTEMPT_HEADER: &str = "x-kaya-qualification-attempt";
const PNG_DATA_URL_PREFIX: &str = "data:image/png;base64,";
const PNG_MAGIC: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
const MAX_TOOL_ECHO_HASHES: usize = 32;
const MAX_FORWARDED_RECORDS: usize = 256;

fn sha256_bytes(text: &str) -> [u8; 32] {
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    hasher.update(text.as_bytes());
    hasher.finalize().into()
}

fn is_valid_inline_png_data_url(url: &str) -> bool {
    use base64::Engine;
    let Some(b64) = url.strip_prefix(PNG_DATA_URL_PREFIX) else {
        return false;
    };
    let Ok(decoded) = base64::engine::general_purpose::STANDARD.decode(b64) else {
        return false;
    };
    decoded.len() >= 24 && decoded.starts_with(&PNG_MAGIC)
}

fn single_nonempty_header<'a>(headers: &'a axum::http::HeaderMap, name: &str) -> Option<&'a str> {
    let mut values = headers.get_all(name).iter();
    let first = values.next()?;
    if values.next().is_some() {
        return None;
    }
    let text = first.to_str().ok()?.trim();
    (!text.is_empty()).then_some(text)
}

fn parse_qualification_attempt_header(headers: &axum::http::HeaderMap) -> Option<usize> {
    let raw = single_nonempty_header(headers, QUALIFICATION_ATTEMPT_HEADER)?;
    let seq = raw.parse::<usize>().ok()?;
    (seq > 0).then_some(seq)
}

fn turn_id_from_metadata_value(value: &serde_json::Value) -> Option<String> {
    match value {
        serde_json::Value::String(raw) => {
            let parsed = serde_json::from_str::<serde_json::Value>(raw).ok()?;
            parsed
                .get("turn_id")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        }
        serde_json::Value::Object(map) => map
            .get("turn_id")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        _ => None,
    }
}

fn extract_thread_id(
    headers: &axum::http::HeaderMap,
    body: Option<&serde_json::Value>,
) -> Option<String> {
    if let Some(meta) = body
        .and_then(|v| v.get("client_metadata"))
        .and_then(serde_json::Value::as_object)
    {
        if let Some(id) = meta
            .get("thread_id")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(id.to_string());
        }
    }
    for name in ["thread-id", "session-id", "session_id"] {
        if let Some(id) = single_nonempty_header(headers, name) {
            return Some(id.to_string());
        }
    }
    if let Some(meta) = body
        .and_then(|v| v.get("client_metadata"))
        .and_then(serde_json::Value::as_object)
    {
        if let Some(id) = meta
            .get("session_id")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(id.to_string());
        }
    }
    None
}

fn extract_turn_id(
    headers: &axum::http::HeaderMap,
    body: Option<&serde_json::Value>,
) -> Option<String> {
    if let Some(meta) = body
        .and_then(|v| v.get("client_metadata"))
        .and_then(serde_json::Value::as_object)
    {
        if let Some(id) = meta
            .get("turn_id")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(id.to_string());
        }
        if let Some(raw_meta) = meta.get("x-codex-turn-metadata") {
            if let Some(id) = turn_id_from_metadata_value(raw_meta) {
                return Some(id);
            }
        }
    }
    if let Some(raw_header) = single_nonempty_header(headers, "x-codex-turn-metadata") {
        if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(raw_header) {
            if let Some(id) = turn_id_from_metadata_value(&parsed) {
                return Some(id);
            }
        }
    }
    single_nonempty_header(headers, "turn-id").map(str::to_string)
}

fn extract_user_message_text(item: &serde_json::Value) -> Option<&str> {
    if item.get("role").and_then(serde_json::Value::as_str) != Some("user") {
        return None;
    }
    if let Some(kind) = item.get("type").and_then(serde_json::Value::as_str) {
        if kind != "message" {
            return None;
        }
    }
    match item.get("content") {
        Some(serde_json::Value::String(text)) => Some(text.as_str()),
        Some(serde_json::Value::Array(parts)) => parts.iter().find_map(|part| {
            (part.get("type").and_then(serde_json::Value::as_str) == Some("input_text"))
                .then(|| part.get("text").and_then(serde_json::Value::as_str))
                .flatten()
        }),
        _ => None,
    }
}

fn extract_last_user_prompt_hash(body: &serde_json::Value) -> Option<[u8; 32]> {
    match body.get("input") {
        Some(serde_json::Value::Array(items)) => items
            .iter()
            .rev()
            .find_map(extract_user_message_text)
            .map(sha256_bytes),
        Some(serde_json::Value::String(text)) => Some(sha256_bytes(text)),
        _ => None,
    }
}

fn function_call_output_contains_probe_result(output: &serde_json::Value) -> bool {
    match output {
        serde_json::Value::String(text) => text.contains(LIVE_SIDECAR_TOOL_RESULT),
        serde_json::Value::Array(_) | serde_json::Value::Object(_) => serde_json::to_string(output)
            .map(|text| text.contains(LIVE_SIDECAR_TOOL_RESULT))
            .unwrap_or(false),
        _ => false,
    }
}

fn extract_tool_result_echo_call_id_hashes(body: &serde_json::Value) -> Vec<[u8; 32]> {
    let mut hashes = Vec::new();
    let Some(items) = body.get("input").and_then(serde_json::Value::as_array) else {
        return hashes;
    };
    for item in items {
        if item.get("type").and_then(serde_json::Value::as_str) != Some("function_call_output") {
            continue;
        }
        let Some(call_id) = item
            .get("call_id")
            .and_then(serde_json::Value::as_str)
            .filter(|id| !id.trim().is_empty())
        else {
            continue;
        };
        let Some(output) = item.get("output") else {
            continue;
        };
        if function_call_output_contains_probe_result(output) {
            let digest = sha256_bytes(call_id);
            if !hashes.contains(&digest) && hashes.len() < MAX_TOOL_ECHO_HASHES {
                hashes.push(digest);
            }
        }
    }
    hashes
}

fn extract_image_payload_forwarded(body: &serde_json::Value) -> bool {
    let Some(items) = body.get("input").and_then(serde_json::Value::as_array) else {
        return false;
    };
    items.iter().any(|item| {
        if item.get("type").and_then(serde_json::Value::as_str) != Some("message")
            || item.get("role").and_then(serde_json::Value::as_str) != Some("user")
        {
            return false;
        }
        let Some(parts) = item.get("content").and_then(serde_json::Value::as_array) else {
            return false;
        };
        let has_prompt = parts.iter().any(|part| {
            part.get("type").and_then(serde_json::Value::as_str) == Some("input_text")
                && part.get("text").and_then(serde_json::Value::as_str) == Some(LIVE_Q_IMAGE)
        });
        let has_valid_png = parts.iter().any(|part| {
            part.get("type").and_then(serde_json::Value::as_str) == Some("input_image")
                && part
                    .get("image_url")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(is_valid_inline_png_data_url)
        });
        has_prompt && has_valid_png
    })
}

fn extract_reasoning_input_items(body: &serde_json::Value) -> usize {
    body.get("input")
        .and_then(serde_json::Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter(|item| {
                    item.get("type").and_then(serde_json::Value::as_str) == Some("reasoning")
                })
                .count()
        })
        .unwrap_or(0)
}

fn extract_reasoning_effort_high(body: &serde_json::Value) -> bool {
    body.get("reasoning")
        .and_then(|reasoning| reasoning.get("effort"))
        .and_then(serde_json::Value::as_str)
        == Some("high")
}

/// 单次出站请求的瞬时出处投影（仅在 `tap_respond` 内部用于定向匹配与零内容摘要构建，
/// 绝不持久化原始正文/提示/ID）。
struct RequestProvenance {
    path: String,
    attempt_sequence: Option<usize>,
    thread_id_hash: Option<[u8; 32]>,
    turn_id_hash: Option<[u8; 32]>,
    last_user_prompt_hash: Option<[u8; 32]>,
    tool_result_echo_call_id_hashes: Vec<[u8; 32]>,
    image_payload_forwarded: bool,
    reasoning_input_items: usize,
    reasoning_effort_high: bool,
}

fn extract_request_provenance(
    parts: &axum::http::request::Parts,
    bytes: &[u8],
) -> RequestProvenance {
    let path = parts.uri.path().to_string();
    let is_responses_post = parts.method == axum::http::Method::POST && path == LIVE_CAP_PATH;
    let attempt_sequence = parse_qualification_attempt_header(&parts.headers);
    let body = if is_responses_post {
        serde_json::from_slice::<serde_json::Value>(bytes).ok()
    } else {
        None
    };
    let thread_id_hash =
        extract_thread_id(&parts.headers, body.as_ref()).map(|id| sha256_bytes(&id));
    let turn_id_hash = extract_turn_id(&parts.headers, body.as_ref()).map(|id| sha256_bytes(&id));
    let last_user_prompt_hash = body.as_ref().and_then(extract_last_user_prompt_hash);
    let tool_result_echo_call_id_hashes = body
        .as_ref()
        .map(extract_tool_result_echo_call_id_hashes)
        .unwrap_or_default();
    let image_payload_forwarded = body.as_ref().is_some_and(extract_image_payload_forwarded);
    let reasoning_input_items = body
        .as_ref()
        .map(extract_reasoning_input_items)
        .unwrap_or(0);
    let reasoning_effort_high = body.as_ref().is_some_and(extract_reasoning_effort_high);
    RequestProvenance {
        path,
        attempt_sequence,
        thread_id_hash,
        turn_id_hash,
        last_user_prompt_hash,
        tool_result_echo_call_id_hashes,
        image_payload_forwarded,
        reasoning_input_items,
        reasoning_effort_high,
    }
}

/// 单次已真实转发到批准上游并收到 2xx 响应的零内容出处记录。
/// 仅保留 SHA-256 哈希、数值序号/状态码与布尔标记，绝不存原始提示/正文/ID/header。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForwardedAttemptRecord {
    pub request_seq: u64,
    pub attempt_sequence: Option<usize>,
    pub upstream_status: u16,
    pub thread_id_hash: Option<[u8; 32]>,
    pub turn_id_hash: Option<[u8; 32]>,
    pub last_user_prompt_hash: Option<[u8; 32]>,
    pub tool_result_echo_call_id_hashes: Vec<[u8; 32]>,
    pub image_payload_forwarded: bool,
    pub reasoning_input_items: usize,
    pub reasoning_effort_high: bool,
}

// ─── 有界网络故障缝 ──────────────────────────────────────────────────────────

/// 故障缝模式（两种都先把请求真实转发到批准 provider —— F3：转发后
/// 计费不可证明为零，绝不用预留充当 attempt、绝不记零用量）：
/// `FailNext` 转发后不回传真实响应字节（客户端在响应可用前 incomplete）；
/// `TruncateNext` 转发真实响应首帧后、终局前截断。两者结算都是
/// Unknown/预留上界并封闭该批 —— fault case 只出现在独立 terminal 批次。
/// 一次性 armed，仅由满足 `FaultTarget` 的目标上游请求消费；非目标请求透传。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FaultMode {
    FailNext,
    TruncateNext,
}

/// 故障缝定向命中谓词（零内容：静态路径、SHA-256 哈希与单调 attempt 序号下界）。
/// 所有非 `None` 谓词必须同时满足才允许消费该票据；目标字段在 wire 上缺失时
/// fail-closed（绝不误消费），非目标请求保持票据 armed 并原样透传。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FaultTarget {
    pub path: Option<&'static str>,
    pub thread_id_hash: Option<[u8; 32]>,
    pub prompt_hash: Option<[u8; 32]>,
    pub min_attempt_seq: Option<usize>,
}

impl FaultTarget {
    pub const fn any() -> Self {
        Self {
            path: None,
            thread_id_hash: None,
            prompt_hash: None,
            min_attempt_seq: None,
        }
    }

    fn matches(&self, provenance: &RequestProvenance) -> bool {
        if let Some(expected_path) = self.path {
            if provenance.path != expected_path {
                return false;
            }
        }
        if let Some(expected_thread) = self.thread_id_hash {
            if provenance.thread_id_hash != Some(expected_thread) {
                return false;
            }
        }
        if let Some(expected_prompt) = self.prompt_hash {
            if provenance.last_user_prompt_hash != Some(expected_prompt) {
                return false;
            }
        }
        if let Some(min_seq) = self.min_attempt_seq {
            match provenance.attempt_sequence {
                Some(seq) if seq >= min_seq => {}
                _ => return false,
            }
        }
        true
    }
}

/// 故障缝已观测到的阶段（零内容闭集）：用于为 `StreamFailure` / `StreamTruncated`
/// 提供正向实证回执，防止本地/上游前序失败被误判为故障缝生效。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FaultStage {
    /// 已 armed，尚未被任何目标上游请求认领。
    Armed,
    /// 已被目标请求认领，但向批准上游建连/发送失败（未转发）。
    ClaimedSendFailed,
    /// `FailNext`：已真实转发到上游并收到响应，随后扣留全部响应字节并中断流。
    ForwardedWithheld,
    /// `TruncateNext`：已真实转发到上游并收到 2xx 首个非空响应分块，截半后中断流。
    ForwardedTruncated,
    /// `TruncateNext`：已转发到上游，但上游返回非 2xx 或空/错误首块，未发生有效流截断。
    ForwardedNoChunk,
}

/// 单次故障缝 armed 票据的零内容正向回执。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FaultReceipt {
    pub ticket: u64,
    pub mode: FaultMode,
    pub stage: FaultStage,
    pub request_seq: Option<u64>,
    pub forwarded: bool,
    pub upstream_status: Option<u16>,
    pub attempt_sequence: Option<usize>,
    pub thread_id_hash: Option<[u8; 32]>,
    pub turn_id_hash: Option<[u8; 32]>,
    pub prompt_matched: bool,
}

#[derive(Clone, Copy, Debug)]
struct ArmedFault {
    ticket: u64,
    mode: FaultMode,
    target: FaultTarget,
}

/// 故障缝句柄：runner（经 `LiveUpstream::arm_fault_for`）armed，上游包装层
/// （live 入口的 tap relay / 合成夹具）消费。`forwards`、`FaultReceipt` 与
/// `ForwardedAttemptRecord` 共同构成端到端零内容实证。
#[derive(Clone, Debug, Default)]
pub struct FaultSeam {
    inner: Arc<FaultSeamInner>,
}

#[derive(Debug, Default)]
struct FaultSeamInner {
    armed: std::sync::Mutex<Option<ArmedFault>>,
    receipts: std::sync::Mutex<std::collections::HashMap<u64, FaultReceipt>>,
    forwarded: std::sync::Mutex<Vec<ForwardedAttemptRecord>>,
    cancel_responses: std::sync::Mutex<std::collections::BTreeMap<usize, CancelResponseState>>,
    next_ticket: std::sync::atomic::AtomicU64,
    next_request_seq: std::sync::atomic::AtomicU64,
    forwards: std::sync::atomic::AtomicUsize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CancelResponseState {
    Streaming,
    Dropped,
}

/// 本机 relay 丢弃尚未结束的真实响应体时，记录对应的上游 attempt。
/// 只有已交付过正文分片的响应能取得该证据。
struct CancelResponseWatch {
    seam: FaultSeam,
    sequence: usize,
    active: bool,
}

impl CancelResponseWatch {
    fn started(&mut self) {
        if !self.active {
            self.active = true;
            self.seam
                .set_cancel_response(self.sequence, Some(CancelResponseState::Streaming));
        }
    }

    fn finished(&mut self) {
        self.active = false;
        self.seam.set_cancel_response(self.sequence, None);
    }
}

impl Drop for CancelResponseWatch {
    fn drop(&mut self) {
        if self.active {
            self.seam
                .set_cancel_response(self.sequence, Some(CancelResponseState::Dropped));
        }
    }
}

impl FaultSeam {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    fn claim_matching(&self, provenance: &RequestProvenance) -> (u64, Option<ArmedFault>) {
        let seq = self
            .inner
            .next_request_seq
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        let claimed = {
            let mut armed = self.inner.armed.lock().unwrap();
            match *armed {
                Some(current) if current.target.matches(provenance) => armed.take(),
                _ => None,
            }
        };
        if let Some(claimed) = claimed {
            let prompt_matched = claimed
                .target
                .prompt_hash
                .is_some_and(|expected| provenance.last_user_prompt_hash == Some(expected));
            if let Some(receipt) = self.inner.receipts.lock().unwrap().get_mut(&claimed.ticket) {
                receipt.request_seq = Some(seq);
                receipt.attempt_sequence = provenance.attempt_sequence;
                receipt.thread_id_hash = provenance.thread_id_hash;
                receipt.turn_id_hash = provenance.turn_id_hash;
                receipt.prompt_matched = prompt_matched;
            }
        }
        (seq, claimed)
    }

    fn update_receipt(
        &self,
        ticket: u64,
        stage: FaultStage,
        request_seq: u64,
        forwarded: bool,
        upstream_status: Option<u16>,
    ) {
        if let Some(receipt) = self.inner.receipts.lock().unwrap().get_mut(&ticket) {
            receipt.stage = stage;
            receipt.request_seq = Some(request_seq);
            receipt.forwarded = forwarded;
            receipt.upstream_status = upstream_status;
        }
    }

    /// 定向 armed 一次性故障模式并返回单调票据 ID：仅匹配 `target` 全部非 `None` 谓词的请求可消费。
    pub fn arm_targeted(&self, mode: FaultMode, target: FaultTarget) -> u64 {
        let ticket = self
            .inner
            .next_ticket
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        {
            let mut receipts = self.inner.receipts.lock().unwrap();
            if receipts.len() >= 128 {
                if let Some(&oldest) = receipts.keys().min() {
                    receipts.remove(&oldest);
                }
            }
            receipts.insert(
                ticket,
                FaultReceipt {
                    ticket,
                    mode,
                    stage: FaultStage::Armed,
                    request_seq: None,
                    forwarded: false,
                    upstream_status: None,
                    attempt_sequence: None,
                    thread_id_hash: None,
                    turn_id_hash: None,
                    prompt_matched: false,
                },
            );
        }
        *self.inner.armed.lock().unwrap() = Some(ArmedFault {
            ticket,
            mode,
            target,
        });
        ticket
    }

    /// armed 一次性故障模式并返回单调票据 ID（无目标约束；兼容既有低层调用方）。
    pub fn arm_tracked(&self, mode: FaultMode) -> u64 {
        self.arm_targeted(mode, FaultTarget::any())
    }

    /// armed 一次性故障模式（兼容既有调用方；内部委托 `arm_tracked`）。
    pub fn arm(&self, mode: FaultMode) {
        let _ = self.arm_tracked(mode);
    }

    /// 若当前仍挂着指定票据，立即撤防，防止前案早退把故障缝遗留给后续请求。
    pub fn disarm(&self, ticket: u64) {
        let mut armed = self.inner.armed.lock().unwrap();
        if matches!(*armed, Some(current) if current.ticket == ticket) {
            *armed = None;
        }
    }

    /// 查询指定票据的零内容正向回执。
    pub fn receipt(&self, ticket: u64) -> Option<FaultReceipt> {
        self.inner.receipts.lock().unwrap().get(&ticket).copied()
    }

    pub(crate) fn record_forwarded_attempt(&self, record: ForwardedAttemptRecord) {
        let mut forwarded = self.inner.forwarded.lock().unwrap();
        if forwarded.len() >= MAX_FORWARDED_RECORDS {
            forwarded.remove(0);
        }
        forwarded.push(record);
    }

    fn set_cancel_response(&self, sequence: usize, value: Option<CancelResponseState>) {
        let mut states = self.inner.cancel_responses.lock().unwrap();
        if let Some(value) = value {
            if states.len() >= MAX_FORWARDED_RECORDS && !states.contains_key(&sequence) {
                states.pop_first();
            }
            states.insert(sequence, value);
        } else {
            states.remove(&sequence);
        }
    }

    fn cancel_response(&self, sequence: usize) -> Option<CancelResponseState> {
        self.inner
            .cancel_responses
            .lock()
            .unwrap()
            .get(&sequence)
            .copied()
    }

    /// 查询全部已记录的 2xx 转发零内容出处记录。
    pub fn forwarded_attempts(&self) -> Vec<ForwardedAttemptRecord> {
        self.inner.forwarded.lock().unwrap().clone()
    }

    /// 按网关 `attempt_sequence` 精确查找对应的 2xx 转发零内容出处记录。
    pub fn forwarded_attempt(&self, sequence: usize) -> Option<ForwardedAttemptRecord> {
        self.inner
            .forwarded
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|record| record.attempt_sequence == Some(sequence))
            .cloned()
    }

    pub(crate) fn note_forward(&self) {
        self.inner
            .forwards
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    /// 故障缝已真实转发到 provider 的上游请求数（两种故障模式都转发；
    /// 与预留数对账可证明每次预留都是真实 provider attempt）。
    pub fn forwards(&self) -> usize {
        self.inner
            .forwards
            .load(std::sync::atomic::Ordering::SeqCst)
    }
}

// ─── 固定 case 闭集 ──────────────────────────────────────────────────────────

/// live 模型 case 闭集：10 个 mandatory + compact/image 各二选一。
/// case_id 逐字固定，绝不拼接动态后缀。
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub enum LiveCase {
    SingleTurn,
    ToolRoundtrip,
    StreamCompleted,
    StreamFailure,
    StreamTruncated,
    LongHistoryResume,
    Cancel,
    Recover,
    ConcurrentThreads,
    ReasoningSameRoute,
    Compact,
    CompactRejected,
    Image,
    ImageRejected,
}

pub(crate) const CASE_SINGLE_TURN: &str = "model_single_turn";
pub(crate) const CASE_TOOL_ROUNDTRIP: &str = "model_tool_roundtrip";
pub(crate) const CASE_STREAM_COMPLETED: &str = "model_stream_completed";
pub(crate) const CASE_STREAM_FAILURE: &str = "model_stream_failure";
pub(crate) const CASE_STREAM_TRUNCATED: &str = "model_stream_truncated";
pub(crate) const CASE_LONG_HISTORY_RESUME: &str = "model_long_history_resume";
pub(crate) const CASE_CANCEL: &str = "model_cancel";
pub(crate) const CASE_RECOVER: &str = "model_recover";
pub(crate) const CASE_CONCURRENT_THREADS: &str = "model_concurrent_threads";
pub(crate) const CASE_REASONING_SAME_ROUTE: &str = "model_reasoning_same_route";
pub(crate) const CASE_COMPACT: &str = "model_compact";
pub(crate) const CASE_COMPACT_REJECTED: &str = "compact_rejected_unsupported";
pub(crate) const CASE_IMAGE: &str = "model_image";
pub(crate) const CASE_IMAGE_REJECTED: &str = "image_rejected_unsupported";

/// 固定执行顺序：故障/截断类负向形状靠后（截断恒在最后 —— 它的 Unknown
/// 结算会封闭批次）；reasoning 复用 tool case 的 thread（同 route 回带）。
pub(crate) const MANDATORY_ORDER: [LiveCase; 10] = [
    LiveCase::SingleTurn,
    LiveCase::ToolRoundtrip,
    LiveCase::StreamCompleted,
    LiveCase::StreamFailure,
    LiveCase::Recover,
    LiveCase::LongHistoryResume,
    LiveCase::ConcurrentThreads,
    LiveCase::ReasoningSameRoute,
    LiveCase::Cancel,
    LiveCase::StreamTruncated,
];

const COMPACT_PAIR: [LiveCase; 2] = [LiveCase::Compact, LiveCase::CompactRejected];
const IMAGE_PAIR: [LiveCase; 2] = [LiveCase::Image, LiveCase::ImageRejected];

impl LiveCase {
    pub fn case_id(self) -> &'static str {
        match self {
            Self::SingleTurn => CASE_SINGLE_TURN,
            Self::ToolRoundtrip => CASE_TOOL_ROUNDTRIP,
            Self::StreamCompleted => CASE_STREAM_COMPLETED,
            Self::StreamFailure => CASE_STREAM_FAILURE,
            Self::StreamTruncated => CASE_STREAM_TRUNCATED,
            Self::LongHistoryResume => CASE_LONG_HISTORY_RESUME,
            Self::Cancel => CASE_CANCEL,
            Self::Recover => CASE_RECOVER,
            Self::ConcurrentThreads => CASE_CONCURRENT_THREADS,
            Self::ReasoningSameRoute => CASE_REASONING_SAME_ROUTE,
            Self::Compact => CASE_COMPACT,
            Self::CompactRejected => CASE_COMPACT_REJECTED,
            Self::Image => CASE_IMAGE,
            Self::ImageRejected => CASE_IMAGE_REJECTED,
        }
    }

    /// 每个 case 计划发起的逻辑 turn 上限（负向拒绝不发 turn = 0；长历史续聊
    /// 与双并发线程各占 2 个 turn；其余正向/中断/故障 case 各占 1 个 turn）。
    pub(crate) fn planned_logical_turns(self) -> u64 {
        match self {
            Self::LongHistoryResume | Self::ConcurrentThreads => 2,
            Self::CompactRejected | Self::ImageRejected => 0,
            Self::SingleTurn
            | Self::ToolRoundtrip
            | Self::StreamCompleted
            | Self::StreamFailure
            | Self::StreamTruncated
            | Self::Cancel
            | Self::Recover
            | Self::ReasoningSameRoute
            | Self::Compact
            | Self::Image => 1,
        }
    }
}

/// 两个 fault terminal case（F3）：结算恒为 Unknown 并封闭批次，因此
/// 各自只能作为独立 terminal 批次的唯一 case；主批只含可继续 case。
pub const TERMINAL_CASES: [LiveCase; 2] = [LiveCase::StreamFailure, LiveCase::StreamTruncated];

/// 主批闭集 = 10 mandatory − 2 terminal（8 个）+ optional 二选一（2 个）。
/// 主批闭集 = 10 mandatory − 2 terminal（8 个）。顺序即执行顺序：
/// Recover 紧跟 Cancel —— 复用 cancel thread 证明「中断后恢复」。
pub const MAIN_MANDATORY: [LiveCase; 8] = [
    LiveCase::SingleTurn,
    LiveCase::ToolRoundtrip,
    LiveCase::StreamCompleted,
    LiveCase::LongHistoryResume,
    LiveCase::ConcurrentThreads,
    LiveCase::ReasoningSameRoute,
    LiveCase::Cancel,
    LiveCase::Recover,
];

/// 单 run 的形状：完整主批、受控子集（Task 4C R1：真实 artifact 的 cancel
/// 必然以 Unknown 封批，无法与后续 case 同批）或一个 fault terminal case。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunShape {
    Main,
    Subset,
    Terminal(LiveCase),
}

/// 校验单 run 的 case 列表（F3：批准子集）：
/// - 主批 = MAIN_MANDATORY 恰好各一 + optional 各二选一恰好一个；
/// - terminal 批 = 恰好一个 fault case（结算 Unknown 封闭批次，不得与其它
///   case 同批 —— 封闭后绝不允许「未知后仍跑后续 case」）；
/// - positive 分支要求冻结路由能力支持，缺能力不伪填 PASS；
/// - 未知/重复/混排一律 `live_case_list`。
pub fn validate_run_cases(
    cases: &[LiveCase],
    caps: &LiveRouteCaps,
) -> Result<RunShape, ProbeError> {
    let mut present: HashSet<LiveCase> = HashSet::new();
    for case in cases {
        if !present.insert(*case) {
            return Err(ProbeError::LiveCaseList);
        }
    }
    if cases.len() == 1 && TERMINAL_CASES.contains(&cases[0]) {
        return Ok(RunShape::Terminal(cases[0]));
    }
    for terminal in TERMINAL_CASES {
        if present.contains(&terminal) {
            // terminal case 只允许独立成批。
            return Err(ProbeError::LiveCaseList);
        }
    }
    // Task 4C R1：不完整的 mandatory 集合按「受控子集」校验（无 terminal、
    // 无重复、成员全部来自 10 个可继续 case）。真实 artifact 的 cancel 以
    // Unknown 封批，主批必须拆成「子集 + cancel + 跨进程 persisted recover」
    // 三段才能覆盖 12 case。
    if !MAIN_MANDATORY.iter().all(|case| present.contains(case)) {
        return subset_or_reject(cases, &present, caps);
    }
    for pair in [COMPACT_PAIR, IMAGE_PAIR] {
        let chosen = pair.iter().filter(|case| present.contains(case)).count();
        if chosen != 1 {
            return Err(ProbeError::LiveCaseList);
        }
    }
    if present.contains(&LiveCase::Compact) && !caps.compact {
        return Err(ProbeError::LiveCaseList);
    }
    if present.contains(&LiveCase::Image) && !caps.image {
        return Err(ProbeError::LiveCaseList);
    }
    if present.len() != cases.len() || cases.len() != MAIN_MANDATORY.len() + 2 {
        return Err(ProbeError::LiveCaseList);
    }
    Ok(RunShape::Main)
}

/// 受控子集：非空、无重复（调用方已校验）、成员只能是 10 个可继续 case；
/// optional 二选一规则与 positive 能力要求保持不变。
fn subset_or_reject(
    cases: &[LiveCase],
    present: &HashSet<LiveCase>,
    caps: &LiveRouteCaps,
) -> Result<RunShape, ProbeError> {
    if cases.is_empty() {
        return Err(ProbeError::LiveCaseList);
    }
    for case in cases {
        if !MAIN_MANDATORY.contains(case)
            && !COMPACT_PAIR.contains(case)
            && !IMAGE_PAIR.contains(case)
        {
            return Err(ProbeError::LiveCaseList);
        }
    }
    for pair in [COMPACT_PAIR, IMAGE_PAIR] {
        let chosen = pair.iter().filter(|case| present.contains(case)).count();
        if chosen > 1 {
            return Err(ProbeError::LiveCaseList);
        }
    }
    if present.contains(&LiveCase::Compact) && !caps.compact {
        return Err(ProbeError::LiveCaseList);
    }
    if present.contains(&LiveCase::Image) && !caps.image {
        return Err(ProbeError::LiveCaseList);
    }
    Ok(RunShape::Subset)
}

/// 主批固定执行顺序（同 MANDATORY_ORDER 的相对序，optionals 插在
/// cancel/truncated 之前 —— 主批没有 terminal case）。
pub fn canonical_main_order(shape: RunShape, cases: &[LiveCase]) -> Vec<LiveCase> {
    match shape {
        RunShape::Terminal(case) => vec![case],
        RunShape::Subset => {
            let present: HashSet<LiveCase> = cases.iter().copied().collect();
            let mut ordered: Vec<LiveCase> = MAIN_MANDATORY
                .iter()
                .copied()
                .filter(|case| present.contains(case))
                .collect();
            for pair in [COMPACT_PAIR, IMAGE_PAIR] {
                if let Some(case) = pair.iter().find(|case| present.contains(case)) {
                    ordered.push(*case);
                }
            }
            ordered
        }
        RunShape::Main => {
            let present: HashSet<LiveCase> = cases.iter().copied().collect();
            let mut ordered: Vec<LiveCase> = MAIN_MANDATORY.to_vec();
            ordered.push(if present.contains(&LiveCase::Compact) {
                LiveCase::Compact
            } else {
                LiveCase::CompactRejected
            });
            ordered.push(if present.contains(&LiveCase::Image) {
                LiveCase::Image
            } else {
                LiveCase::ImageRejected
            });
            ordered
        }
    }
}

/// 校验完整 12 case 套件（跨 run 批准的汇总覆盖面检查）：10 mandatory
/// 恰好各一 + compact/image 各二选一恰好一个。正式汇总（多 run_id）由
/// evaluator 对全部 run 的行做并集校验。
pub fn canonical_model_cases(
    cases: &[LiveCase],
    caps: &LiveRouteCaps,
) -> Result<Vec<LiveCase>, ProbeError> {
    let mut present: HashSet<LiveCase> = HashSet::new();
    for case in cases {
        if !present.insert(*case) {
            return Err(ProbeError::LiveCaseList);
        }
    }
    for mandatory in MANDATORY_ORDER {
        if !present.contains(&mandatory) {
            return Err(ProbeError::LiveCaseList);
        }
    }
    for pair in [COMPACT_PAIR, IMAGE_PAIR] {
        let chosen = pair.iter().filter(|case| present.contains(case)).count();
        if chosen != 1 {
            return Err(ProbeError::LiveCaseList);
        }
    }
    if present.contains(&LiveCase::Compact) && !caps.compact {
        return Err(ProbeError::LiveCaseList);
    }
    if present.contains(&LiveCase::Image) && !caps.image {
        return Err(ProbeError::LiveCaseList);
    }
    if present.len() != cases.len() || cases.len() != MANDATORY_ORDER.len() + 2 {
        return Err(ProbeError::LiveCaseList);
    }
    // 固定执行顺序：optional 分支排在 cancel/truncated 之前，截断恒在
    // 最后（它的 Unknown 结算封闭批次，之后不许再有 attempt）。
    let mut ordered: Vec<LiveCase> = MANDATORY_ORDER[..8].to_vec();
    ordered.push(if present.contains(&LiveCase::Compact) {
        LiveCase::Compact
    } else {
        LiveCase::CompactRejected
    });
    ordered.push(if present.contains(&LiveCase::Image) {
        LiveCase::Image
    } else {
        LiveCase::ImageRejected
    });
    ordered.extend_from_slice(&MANDATORY_ORDER[8..]);
    Ok(ordered)
}

// ─── 配置与通道 ──────────────────────────────────────────────────────────────

/// 冻结路由能力（来自模型库/目录投影）：决定 compact/image 的分支。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LiveRouteCaps {
    pub compact: bool,
    pub image: bool,
}

/// 既有网关口令通道：env 名钉死为 `GAYA_CODEX_P0_GATEWAY_TOKEN` 通道，
/// consumer token 只经 redacted env 交付子进程，绝不落其它表面。
#[derive(Clone, Debug)]
pub struct GatewayChannel {
    pub endpoint: SocketAddr,
    pub token_env: &'static str,
    pub token: String,
    pub scope_id: String,
}

/// live runner 输入（真实路径）：只接受已验证 launch policy、冻结 route、
/// 固定 case 列表、run 身份、共享批次预算的读句柄、网关口令通道与
/// 既有 gateway state。不接受任意 URL / 脚本 / provider key。
pub struct ModelProbeConfig {
    pub policy: super::launch::LaunchPolicy,
    pub state: Arc<GatewayState>,
    pub route: RouteIdentity,
    pub alias: String,
    pub run_id: String,
    pub code_ref: String,
    pub artifact_sha256: Option<String>,
    pub limits: ProbeLimits,
    pub cases: Vec<LiveCase>,
    pub channel: GatewayChannel,
    pub caps: LiveRouteCaps,
    /// 有界网络故障缝(serve_live_gateway 返回的句柄):stream_failure /
    /// stream_truncated 在真实 live 批次的确定性驱动入口。
    pub fault: FaultSeam,
    /// Task 4C R1：跨进程 recover —— 已持久化（非 ephemeral）的被中断
    /// thread id；本 run 用 `thread/resume` 恢复后继续。其它 run 传 None。
    pub resume_thread_id: Option<String>,
    /// Task 4C R3/R4：serving cap 中间件写入的请求 shape 计数句柄（零内容）。
    pub request_shape: Arc<LiveRequestShape>,
}

/// engine 运行上下文（config 的薄投影；synthetic 路径同样构造它）。
pub(crate) struct ModelRunContext {
    pub(crate) route: RouteIdentity,
    pub(crate) alias: String,
    pub(crate) run_id: String,
    pub(crate) code_ref: String,
    pub(crate) artifact_sha256: Option<String>,
    pub(crate) limits: ProbeLimits,
    pub(crate) cases: Vec<LiveCase>,
    pub(crate) channel: GatewayChannel,
    pub(crate) caps: LiveRouteCaps,
    /// Task 4C R1：跨进程 recover 的 persisted thread id（None = 不使用）。
    pub(crate) resume_thread_id: Option<String>,
}

impl ModelProbeConfig {
    fn run_context(&self) -> ModelRunContext {
        ModelRunContext {
            route: self.route.clone(),
            alias: self.alias.clone(),
            run_id: self.run_id.clone(),
            code_ref: self.code_ref.clone(),
            artifact_sha256: Some(self.policy.evidence_artifact_sha256()),
            limits: self.limits,
            cases: self.cases.clone(),
            channel: self.channel.clone(),
            caps: self.caps,
            resume_thread_id: self.resume_thread_id.clone(),
        }
    }
}

// ─── 上游观察与故障缝 ────────────────────────────────────────────────────────

/// runner 对共享批次/故障缝的只读观察与受控操作。
pub(crate) trait LiveUpstream {
    /// 逐次结算行（case 归属与真实计量证据）。
    fn settlements(&self) -> Vec<AttemptSettlement>;
    /// 定向 armed 故障缝：仅匹配 `target` 全部非 `None` 谓词的目标请求才可消费。
    /// 两种模式都先把请求真实转发到批准 provider，再在响应面失败/截断；
    /// 结算恒为 Unknown（预留上界）并封闭该批。
    fn arm_fault_for(&self, mode: FaultMode, target: FaultTarget) -> u64;
    /// 撤防指定票据（所有早退路径必须调用，防止遗留给后续请求）。
    fn disarm_fault(&self, ticket: u64);
    /// 故障缝累计真实转发到上游的请求数。
    fn fault_forwards(&self) -> usize;
    /// 查询指定票据的零内容正向回执。
    fn fault_receipt(&self, ticket: u64) -> Option<FaultReceipt>;
    /// 按网关 `attempt_sequence` 查询已收到 2xx 响应的零内容转发记录。
    fn forwarded_attempt(&self, sequence: usize) -> Option<ForwardedAttemptRecord>;
    fn cancel_response(&self, _sequence: usize) -> Option<CancelResponseState> {
        None
    }
    /// 仅在对应 attempt 有独立 HTTP 对端观察者时提供状态。
    fn cancel_peer_disconnect(&self, _sequence: usize) -> Option<bool> {
        None
    }
    /// 安装/撤销 consumer grant（同源 route 与目录；进程身份可选）。
    fn install_consumer(&self, token: &str, process: Option<ProcessIdentity>);
    fn revoke_consumer(&self, token: &str);
    /// Task 5C：进入精确 Responses POST 前门的请求累计数（零内容）。
    fn front_door_requests(&self) -> usize;
    /// Task 5C：前门返回状态桶（顺序见 `FRONT_DOOR_STATUS_LABELS`）。
    fn front_door_status_counts(&self) -> [usize; FRONT_DOOR_STATUS_LABELS.len()];
    /// Task 5G：前门最近一次请求的数值 HTTP status（`0` = 没有响应）。
    fn last_front_door_status(&self) -> usize;
    /// Task 5H：标记 SingleTurn 回合起点（下一次前门请求 = 本回合第一次）。
    fn begin_first_front_door_capture(&self);
    /// Task 5H：本回合第一次前门请求的数值 HTTP status（0 = 无请求/无响应）。
    fn first_front_door_status(&self) -> usize;
}

/// 真实路径：consumer grant 装进调用方装配好的既有 gateway state。
struct StateUpstream {
    state: Arc<GatewayState>,
    route: RouteIdentity,
    alias: String,
    endpoint: SocketAddr,
    scope_id: String,
    fault: FaultSeam,
    shape: Arc<LiveRequestShape>,
}

impl LiveUpstream for StateUpstream {
    fn settlements(&self) -> Vec<AttemptSettlement> {
        self.state
            .qualification_budget()
            .map(|budget| budget.settlements())
            .unwrap_or_default()
    }

    fn arm_fault_for(&self, mode: FaultMode, target: FaultTarget) -> u64 {
        self.fault.arm_targeted(mode, target)
    }

    fn disarm_fault(&self, ticket: u64) {
        self.fault.disarm(ticket);
    }

    fn fault_forwards(&self) -> usize {
        self.fault.forwards()
    }

    fn fault_receipt(&self, ticket: u64) -> Option<FaultReceipt> {
        self.fault.receipt(ticket)
    }

    fn forwarded_attempt(&self, sequence: usize) -> Option<ForwardedAttemptRecord> {
        self.fault.forwarded_attempt(sequence)
    }

    fn cancel_response(&self, sequence: usize) -> Option<CancelResponseState> {
        self.fault.cancel_response(sequence)
    }

    fn install_consumer(&self, token: &str, process: Option<ProcessIdentity>) {
        use crate::gateway::consumer_capability as capability;
        let process = process.unwrap_or(ProcessIdentity {
            pid: 0,
            started_at: 0,
        });
        self.state.install_consumer_for_test(
            token,
            capability::ConsumerGrant {
                scope_id: self.scope_id.clone(),
                endpoint: self.endpoint,
                process,
                route: capability::ConsumerRouteIdentity {
                    provider_id: self.route.provider_id.clone(),
                    model_id: self.route.model_id.clone(),
                    protocol: Protocol::OpenAiResponses,
                    alias: self.alias.clone(),
                },
                kind: capability::ConsumerKind::CodexSidecar,
                expires_at: capability::now_unix_secs() + 600,
                revision: 0,
            },
        );
    }

    fn revoke_consumer(&self, token: &str) {
        self.state.revoke_consumer_for_test(token);
    }

    fn front_door_requests(&self) -> usize {
        self.shape.front_door_requests()
    }

    fn front_door_status_counts(&self) -> [usize; FRONT_DOOR_STATUS_LABELS.len()] {
        self.shape.front_door_status_counts()
    }

    fn last_front_door_status(&self) -> usize {
        self.shape.last_front_door_status()
    }

    fn begin_first_front_door_capture(&self) {
        self.shape.begin_first_front_door_capture();
    }

    fn first_front_door_status(&self) -> usize {
        self.shape.first_front_door_status()
    }
}

// ─── 会话（同一 RPC 代码路径，真实/合成只在建链处分叉） ───────────────────────

/// App Server 会话：RpcClient + 事件流 + 单调请求 id。真实与合成路径
/// 共用全部 case 驱动代码，唯一分叉是 `open_process`（真实私有 sidecar
/// 子进程）与 `open_link`（测试期任意传输，如同工 duplex）。
pub(crate) struct ModelSession {
    client: RpcClient,
    events: RpcEvents,
    epoch: u64,
    next_id: i64,
    #[cfg(target_os = "macos")]
    process: Option<super::launch::ProbeProcess>,
}

impl ModelSession {
    fn from_link<S>(io: S, epoch: u64) -> Self
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    {
        let (client, events) = super::transport::connect(io, epoch);
        Self {
            client,
            events,
            epoch,
            next_id: 0,
            #[cfg(target_os = "macos")]
            process: None,
        }
    }

    /// 确定性握手：initialize(experimentalApi) → initialized →
    /// config/read → modelProvider/list，生效 provider 与受控配置闭集
    /// 逐项一致（endpoint 是调用方钉死的前门）。
    async fn handshake(&self, endpoint: SocketAddr) -> Result<(), ProbeError> {
        self.client
            .request(RpcRequest::initialize_with_experimental_api(
                self.epoch,
                RequestId::Int(1),
                "kaya-p0-live-probe",
                "3.3.2",
            ))
            .await?;
        self.client
            .notify(RpcNotification::initialized(self.epoch))
            .await?;
        let config = self
            .client
            .request(RpcRequest::config_read(self.epoch, RequestId::Int(2)))
            .await?;
        let providers = self
            .client
            .request(RpcRequest::model_provider_list(
                self.epoch,
                RequestId::Int(3),
            ))
            .await?;
        super::config_probe::EffectiveProvider::from_responses(&config, &providers, endpoint)?;
        Ok(())
    }

    /// 真实路径：按已验证 launch policy 启动私有 sidecar 子进程并握手。
    #[cfg(target_os = "macos")]
    pub(crate) async fn open_process(
        policy: &super::launch::LaunchPolicy,
        token: &str,
        endpoint: SocketAddr,
    ) -> Result<Self, ProbeError> {
        use super::launch::{ArgvKind, ChildEnv, ProbeProcess, ProgramKind};
        let mut process = ProbeProcess::launch(
            policy,
            ProgramKind::Codex,
            ArgvKind::CodexAppServer,
            true,
            &[ChildEnv::Token(token.to_string())],
        )
        .await?;
        let epoch = process.epoch();
        let (client, events) = super::isolation_probe::codex_connect(&mut process).await?;
        let session = Self {
            client,
            events,
            epoch,
            next_id: 3,
            process: Some(process),
        };
        match tokio::time::timeout(Duration::from_secs(60), session.handshake(endpoint)).await {
            Ok(Ok(())) => Ok(session),
            Ok(Err(code)) => {
                let mut session = session;
                if let Some(process) = session.process.take() {
                    let _ = tokio::time::timeout(Duration::from_secs(20), process.stop()).await;
                }
                Err(code)
            }
            Err(_) => {
                let mut session = session;
                if let Some(process) = session.process.take() {
                    let _ = tokio::time::timeout(Duration::from_secs(20), process.stop()).await;
                }
                Err(ProbeError::TimedOut)
            }
        }
    }

    /// 测试/合成路径：同一握手、同一 case 状态机，只是传输由调用方给出。
    #[cfg(test)]
    pub(crate) async fn open_link<S>(
        io: S,
        epoch: u64,
        endpoint: SocketAddr,
    ) -> Result<Self, ProbeError>
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    {
        let mut session = Self::from_link(io, epoch);
        // `handshake` 固定占用 RequestId::Int(1..=3)；后续请求必须从 4 起递增，避免撞上连接级墓碑。
        session.next_id = 3;
        session.handshake(endpoint).await?;
        Ok(session)
    }

    fn request_id(&mut self) -> RequestId {
        self.next_id += 1;
        RequestId::Int(self.next_id)
    }

    fn process_identity(&self) -> Option<ProcessIdentity> {
        #[cfg(target_os = "macos")]
        {
            self.process.as_ref().map(|process| process.anchor())
        }
        #[cfg(not(target_os = "macos"))]
        {
            None
        }
    }

    /// Task 4C：wire 模型由调用方按公开路由投影给出（`kaya/<slug>`）——
    /// 真实 artifact 的请求必须穿过 consumer / 别名闸，gateway 再把它重写
    /// 成路由模型。`None` 保持既有默认（配置钉死模型 / `SIDECAR_WIRE_MODEL`）。
    async fn start_thread(
        &mut self,
        cwd: &str,
        tools: bool,
        wire_model: Option<&str>,
        persistent: bool,
    ) -> Result<String, ProbeError> {
        let id = self.request_id();
        let response = match (tools, wire_model) {
            (true, Some(model)) => {
                self.client
                    .request(RpcRequest::thread_start_with_tools_model_persistent(
                        self.epoch,
                        id,
                        cwd,
                        model,
                        !persistent,
                    ))
                    .await?
            }
            (true, None) => {
                self.client
                    .request(RpcRequest::thread_start_with_tools(self.epoch, id, cwd))
                    .await?
            }
            (false, Some(model)) => {
                self.client
                    .request(RpcRequest::thread_start_pinned_provider_ephemeral(
                        self.epoch,
                        id,
                        cwd,
                        super::launch::FIXTURE_PROVIDER,
                        model,
                        !persistent,
                    ))
                    .await?
            }
            (false, None) => {
                self.client
                    .request(RpcRequest::thread_start(self.epoch, id, Some(cwd)))
                    .await?
            }
        };
        response["thread"]["id"]
            .as_str()
            .map(str::to_string)
            .ok_or(ProbeError::MalformedFrame)
    }

    async fn resume_thread(&mut self, thread_id: &str) -> Result<String, ProbeError> {
        let id = self.request_id();
        let response = self
            .client
            .request(RpcRequest::thread_resume(self.epoch, id, thread_id))
            .await?;
        response["thread"]["id"]
            .as_str()
            .map(str::to_string)
            .ok_or(ProbeError::MalformedFrame)
    }

    async fn turn_start(
        &mut self,
        thread_id: &str,
        input_text: &str,
    ) -> Result<String, ProbeError> {
        let id = self.request_id();
        let response = self
            .client
            .request(RpcRequest::turn_start(
                self.epoch, id, thread_id, input_text,
            ))
            .await?;
        response["turn"]["id"]
            .as_str()
            .map(str::to_string)
            .ok_or(ProbeError::MalformedFrame)
    }

    /// Task 5B：只在授权 live 的 ToolRoundtrip / ReasoningSameRoute 使用；
    /// `effort` 是 TurnStartParams 顶层可选字段。
    async fn turn_start_with_effort(
        &mut self,
        thread_id: &str,
        input_text: &str,
        effort: &str,
    ) -> Result<String, ProbeError> {
        let id = self.request_id();
        let response = self
            .client
            .request(RpcRequest::turn_start_with_effort(
                self.epoch,
                id,
                thread_id,
                input_text,
                Some(effort),
            ))
            .await?;
        response["turn"]["id"]
            .as_str()
            .map(str::to_string)
            .ok_or(ProbeError::MalformedFrame)
    }

    fn turn_start_image_request(&mut self, thread_id: &str, question: &str) -> RpcRequest {
        let id = self.request_id();
        RpcRequest {
            epoch: self.epoch,
            id,
            method: super::protocol::ClientMethod::TurnStart,
            params: json!({
                "threadId": thread_id,
                "input": [
                    {"type": "text", "text": question},
                    {
                        "type": "image",
                        "url": LIVE_IMAGE_DATA_URL,
                    },
                ],
            }),
        }
    }

    /// image 正向：固定的 image 问题正文 + 形状合法、可被真实 artifact
    /// 处理的 inline PNG（32×32 真实 PNG data URL；1×1 会被 artifact 的
    /// 图像准备阶段拒绝并替换为占位文本，不能作为载体证据）。
    async fn turn_start_image(
        &mut self,
        thread_id: &str,
        question: &str,
    ) -> Result<String, ProbeError> {
        let request = self.turn_start_image_request(thread_id, question);
        let response = self.client.request(request).await?;
        response["turn"]["id"]
            .as_str()
            .map(str::to_string)
            .ok_or(ProbeError::MalformedFrame)
    }

    /// #45：带细粒度 RPC/传输错误分类的 image `turn/start`，用于负向 `ImageRejected`
    /// 区分明确的 unsupported 拒绝与内部错误/超时/断连。
    async fn turn_start_image_detailed(
        &mut self,
        thread_id: &str,
        question: &str,
    ) -> Result<String, DetailedRpcError> {
        let request = self.turn_start_image_request(thread_id, question);
        let response = self.client.request_detailed(request).await?;
        response["turn"]["id"]
            .as_str()
            .map(str::to_string)
            .ok_or(DetailedRpcError::Transport(ProbeError::MalformedFrame))
    }

    async fn turn_interrupt(&mut self, thread_id: &str, turn_id: &str) -> Result<(), ProbeError> {
        let id = self.request_id();
        self.client
            .request(RpcRequest::turn_interrupt(
                self.epoch, id, thread_id, turn_id,
            ))
            .await?;
        Ok(())
    }

    async fn compact(&mut self, thread_id: &str) -> Result<(), ProbeError> {
        let id = self.request_id();
        self.client
            .request(RpcRequest::thread_compact_start(self.epoch, id, thread_id))
            .await?;
        Ok(())
    }

    /// #45：带细粒度 RPC/传输错误分类的 `thread/compact/start`，用于负向 `CompactRejected`
    /// 区分明确的方法不存在/unsupported 拒绝与内部错误/超时/断连。
    async fn compact_detailed(&mut self, thread_id: &str) -> Result<(), DetailedRpcError> {
        let id = self.request_id();
        self.client
            .request_detailed(RpcRequest::thread_compact_start(self.epoch, id, thread_id))
            .await?;
        Ok(())
    }

    async fn next_event(&mut self) -> Result<RpcEvent, ProbeError> {
        self.events.next().await
    }

    async fn answer_probe_tool(
        &self,
        call: &super::protocol::ToolCallRequest,
    ) -> Result<(), ProbeError> {
        self.client
            .respond(RpcResponse::tool_call(
                self.epoch,
                call.id.clone(),
                ToolCallResult::text(true, LIVE_SIDECAR_TOOL_RESULT),
            ))
            .await
    }

    /// #41：对多余/非法/非预期工具调用回复失败结果（不返回 `LIVE_SIDECAR_TOOL_RESULT`），
    /// 避免服务端等待工具响应挂起，同时保证严格工具往返校验 fail-closed。
    async fn answer_probe_tool_error(
        &self,
        call: &super::protocol::ToolCallRequest,
    ) -> Result<(), ProbeError> {
        self.client
            .respond(RpcResponse::tool_call(
                self.epoch,
                call.id.clone(),
                ToolCallResult::text(false, "invalid probe tool call"),
            ))
            .await
    }

    #[cfg(target_os = "macos")]
    async fn close(mut self) -> Result<(), ProbeError> {
        let client_ok = self.client.shutdown().await.is_ok();
        drop(self.events);
        let process_ok = match self.process.take() {
            Some(process) => tokio::time::timeout(Duration::from_secs(20), process.stop())
                .await
                .map(|result| result.is_ok())
                .unwrap_or(false),
            None => true,
        };
        if client_ok && process_ok {
            Ok(())
        } else {
            Err(ProbeError::ReclaimUnconfirmed)
        }
    }

    #[cfg(not(target_os = "macos"))]
    async fn close(self) -> Result<(), ProbeError> {
        let client_ok = self.client.shutdown().await.is_ok();
        drop(self.events);
        if client_ok {
            Ok(())
        } else {
            Err(ProbeError::ReclaimUnconfirmed)
        }
    }
}

// ─── 回合驱动 ────────────────────────────────────────────────────────────────

/// 单 thread 单回合跟踪：身份链、工具应答、拒绝码、delta 拼接与终局状态。
#[derive(Default)]
pub(crate) struct TurnTrace {
    pub(crate) ids_ok: bool,
    pub(crate) status: Option<&'static str>,
    pub(crate) deltas: String,
    pub(crate) probe_answered: bool,
    /// #41：本回合收到的 `LIVE_SIDECAR_TOOL` 调用次数（必须恰好为 1）。
    pub(crate) probe_calls: usize,
    /// #41：本回合收到的非预期工具调用次数（非期望工具回合或非白名单工具名）。
    pub(crate) unexpected_tool_calls: usize,
    /// #41：本回合已观察到的非空 `call_id` 集合，用于检测重复 `call_id`。
    pub(crate) seen_call_ids: HashSet<String>,
    /// #41：是否出现重复 `call_id`。
    pub(crate) duplicate_call_id: bool,
    /// #41：是否出现空/空白 `call_id`。
    pub(crate) empty_call_id: bool,
    /// #41：工具入参是否严格为 `{"word":"sample"}`（无多余键、非字符串化 JSON）。
    pub(crate) probe_args_ok: bool,
    /// #41：唯一合法 probe 调用的 `call_id`，用于核对上游 `function_call_output` 回传。
    pub(crate) probe_call_id: Option<String>,
    pub(crate) denied: Vec<ProbeError>,
    /// 本回合观察到 `contextCompaction` item（compaction 正向证据）。
    pub(crate) context_compaction: bool,
    /// 本回合观察到的 reasoning item 数（只按投影类型计数，无 id/正文/
    /// 加密形态内容；live 推理证据的 shape-only 观测）。
    pub(crate) reasoning_items: usize,
    /// 本回合观察到受控 `error` 通知（失败/可重试错误的身份证据）。
    pub(crate) turn_errors: Vec<bool>,
    /// 本回合 `thread/tokenUsage/updated` 的 `last` 用量（input, output）。
    pub(crate) usage: Option<(u64, u64)>,
}

impl TurnTrace {
    fn new() -> Self {
        Self {
            ids_ok: true,
            ..Self::default()
        }
    }
}

/// #41：严格核验 probe 工具参数恰为单键 JSON 对象 `{"word":"sample"}`。
fn probe_tool_args_valid(arguments: &serde_json::Value) -> bool {
    arguments.as_object().is_some_and(|obj| {
        obj.len() == 1 && obj.get("word").and_then(serde_json::Value::as_str) == Some("sample")
    })
}

/// 消费事件到本回合终局：严格按 `(thread_id, current_turn)` 绑定全部事件，
/// 忽略其它线程或过期 `turn_id` 的迟到 `ToolCall` / `TurnCompleted` / 状态事件，
/// 绝不因旧回合完成提前收口，也绝不应答过期回合的工具调用。
pub(crate) async fn drive_turn(
    session: &mut ModelSession,
    thread_id: &str,
    turn_id: Option<&str>,
    expect_probe_tool: bool,
) -> Result<TurnTrace, ProbeError> {
    let deadline = tokio::time::Instant::now() + TURN_DEADLINE;
    let mut trace = TurnTrace::new();
    let mut current_turn = turn_id.map(str::to_string);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(ProbeError::TimedOut);
        }
        let event = match tokio::time::timeout(remaining, session.next_event()).await {
            Ok(Ok(event)) => event,
            Ok(Err(code)) => return Err(code),
            Err(_) => return Err(ProbeError::TimedOut),
        };
        match event {
            RpcEvent::ThreadStarted { .. } | RpcEvent::ThreadStatusChanged { .. } => {}
            RpcEvent::TurnStarted {
                thread_id: seen_thread,
                turn_id: seen_turn,
            } => {
                if seen_thread == thread_id && current_turn.is_none() {
                    current_turn = Some(seen_turn);
                }
            }
            RpcEvent::ItemStarted { item } | RpcEvent::ItemCompleted { item } => {
                if item.thread_id == thread_id
                    && current_turn
                        .as_deref()
                        .is_some_and(|expected| item.turn_id == expected)
                {
                    if item.item_type == "contextCompaction" {
                        trace.context_compaction = true;
                    }
                    if item.item_type == "reasoning" {
                        trace.reasoning_items += 1;
                    }
                }
            }
            RpcEvent::TurnError {
                thread_id: seen_thread,
                turn_id: seen_turn,
                will_retry,
                ..
            } => {
                if seen_thread == thread_id
                    && current_turn
                        .as_deref()
                        .is_some_and(|expected| seen_turn == expected)
                {
                    trace.turn_errors.push(will_retry);
                }
            }
            RpcEvent::TokenUsage {
                thread_id: seen_thread,
                turn_id: seen_turn,
                input_tokens,
                output_tokens,
            } => {
                if seen_thread == thread_id
                    && current_turn
                        .as_deref()
                        .is_some_and(|expected| seen_turn == expected)
                {
                    trace.usage = Some((input_tokens, output_tokens));
                }
            }
            RpcEvent::AgentMessageDelta {
                thread_id: seen_thread,
                turn_id: seen_turn,
                delta,
                ..
            } => {
                if seen_thread == thread_id
                    && current_turn
                        .as_deref()
                        .is_some_and(|expected| seen_turn == expected)
                {
                    trace.deltas.push_str(&delta.0);
                }
            }
            RpcEvent::ToolCall(call) => {
                if call.thread_id == thread_id
                    && current_turn
                        .as_deref()
                        .is_some_and(|expected| call.turn_id == expected)
                {
                    if !expect_probe_tool || call.tool != LIVE_SIDECAR_TOOL {
                        trace.unexpected_tool_calls += 1;
                        session.answer_probe_tool_error(&call).await?;
                    } else {
                        let is_empty_id = call.call_id.trim().is_empty();
                        if is_empty_id {
                            trace.empty_call_id = true;
                        } else if !trace.seen_call_ids.insert(call.call_id.clone()) {
                            trace.duplicate_call_id = true;
                        }
                        let args_ok = probe_tool_args_valid(&call.arguments);
                        trace.probe_calls += 1;
                        if trace.probe_calls == 1 {
                            trace.probe_args_ok = args_ok;
                        } else {
                            trace.probe_args_ok &= args_ok;
                        }
                        if trace.probe_calls == 1
                            && !is_empty_id
                            && !trace.duplicate_call_id
                            && args_ok
                        {
                            trace.probe_call_id = Some(call.call_id.clone());
                            session.answer_probe_tool(&call).await?;
                            trace.probe_answered = true;
                        } else {
                            session.answer_probe_tool_error(&call).await?;
                        }
                    }
                }
            }
            RpcEvent::TurnCompleted {
                thread_id: seen_thread,
                turn_id: seen_turn,
                status,
                ..
            } => {
                if seen_thread == thread_id
                    && current_turn
                        .as_deref()
                        .is_some_and(|expected| seen_turn == expected)
                {
                    trace.status = Some(status);
                    return Ok(trace);
                }
            }
            RpcEvent::RequestDenied { code } => trace.denied.push(code),
        }
    }
}

/// #41：核验本回合已将 `call_id` 对应的 `LIVE_SIDECAR_TOOL_RESULT` 经某次 Measured 2xx
/// 上游请求实际回传（零内容 SHA-256 比对）。
fn tool_result_echo_verified(
    trace: &TurnTrace,
    settled: &[AttemptSettlement],
    upstream: &dyn LiveUpstream,
) -> bool {
    let Some(ref call_id) = trace.probe_call_id else {
        return false;
    };
    let expected_hash = sha256_bytes(call_id);
    settled.iter().any(|row| {
        let measured_ok = matches!(
            row.outcome,
            SettlementOutcome::Measured(totals)
                if totals.input_tokens > 0 && totals.output_tokens > 0
        );
        if !measured_ok {
            return false;
        }
        upstream.forwarded_attempt(row.sequence).is_some_and(|rec| {
            (200..=299).contains(&rec.upstream_status)
                && rec.tool_result_echo_call_id_hashes.contains(&expected_hash)
        })
    })
}

/// #41：工具往返严格验证（`ToolRoundtrip` 与 `LongHistoryResume` t1 共用）：
/// completed + 身份链完整 + 无拒绝/非预期调用 + 恰好一次非空唯一 call_id 且入参精确 +
/// 真实回传 `function_call_output`（`call_id` + `LIVE_SIDECAR_TOOL_RESULT`）到达 2xx Measured 上游。
fn tool_roundtrip_verified(
    trace: &TurnTrace,
    settled: &[AttemptSettlement],
    upstream: &dyn LiveUpstream,
) -> bool {
    trace.status == Some("completed")
        && trace.ids_ok
        && trace.denied.is_empty()
        && trace.probe_answered
        && trace.probe_calls == 1
        && trace.unexpected_tool_calls == 0
        && !trace.empty_call_id
        && !trace.duplicate_call_id
        && trace.probe_args_ok
        && tool_result_echo_verified(trace, settled, upstream)
}

/// #42：核验 `LiveCase::Image` 目标回合的合法 inline PNG 载荷已通过同一 `(thread, turn)` 的
/// Measured 2xx attempt 真实转发至上游（绝不接受占位文本或跨回合/跨 attempt 污染）。
fn image_payload_verified(
    thread_id: &str,
    turn_id: &str,
    settled: &[AttemptSettlement],
    upstream: &dyn LiveUpstream,
) -> bool {
    let expected_thread = sha256_bytes(thread_id);
    let expected_turn = sha256_bytes(turn_id);
    settled.iter().any(|row| {
        let measured_ok = matches!(
            row.outcome,
            SettlementOutcome::Measured(totals)
                if totals.input_tokens > 0 && totals.output_tokens > 0
        );
        if !measured_ok {
            return false;
        }
        upstream.forwarded_attempt(row.sequence).is_some_and(|rec| {
            (200..=299).contains(&rec.upstream_status)
                && rec.image_payload_forwarded
                && rec.thread_id_hash == Some(expected_thread)
                && rec.turn_id_hash == Some(expected_turn)
        })
    })
}

/// 筛选出本窗口结算行中归属同一 `(thread_id, turn_id)` 的已实测 2xx 上游转发记录（零内容）。
fn measured_forwarded_attempts_for_turn(
    thread_id: &str,
    turn_id: &str,
    settled: &[AttemptSettlement],
    upstream: &dyn LiveUpstream,
) -> Vec<(usize, ForwardedAttemptRecord)> {
    let expected_thread = sha256_bytes(thread_id);
    let expected_turn = sha256_bytes(turn_id);
    settled
        .iter()
        .filter_map(|row| {
            let measured_ok = matches!(
                row.outcome,
                SettlementOutcome::Measured(totals)
                    if totals.input_tokens > 0 && totals.output_tokens > 0
            );
            if !measured_ok {
                return None;
            }
            let rec = upstream.forwarded_attempt(row.sequence)?;
            let matched = (200..=299).contains(&rec.upstream_status)
                && rec.thread_id_hash == Some(expected_thread)
                && rec.turn_id_hash == Some(expected_turn);
            matched.then_some((row.sequence, rec))
        })
        .collect()
}

/// #9：提取归属同一 `(thread_id, turn_id)` 的已实测 2xx 上游 `attempt_sequence` 列表（零内容）。
fn measured_sequences_for_turn(
    thread_id: &str,
    turn_id: &str,
    settled: &[AttemptSettlement],
    upstream: &dyn LiveUpstream,
) -> Vec<usize> {
    measured_forwarded_attempts_for_turn(thread_id, turn_id, settled, upstream)
        .into_iter()
        .map(|(seq, _)| seq)
        .collect()
}

/// #8：绑定到同一 `(thread_id, turn_id)` 的零内容 reasoning 重放实测证据。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ReasoningReplayEvidence {
    /// 同 `(thread_id, turn_id)` 的 Measured 2xx attempt 中携带 `type=reasoning` item 总数。
    request_reasoning_items: usize,
    /// 同 `(thread_id, turn_id)` 的 Measured 2xx attempt 中携带 `reasoning.effort=high` 次数。
    request_effort_high: usize,
    /// 是否存在**单次**归属本 `(thread_id, turn_id)` 的 Measured 2xx attempt 同时满足
    /// `reasoning_input_items >= 1 && reasoning_effort_high`。
    correlated_replay_verified: bool,
}

/// #8：从本窗口结算行与 2xx 转发记录中提取绑定到 `(thread_id, turn_id)` 的 reasoning 重放证据；
/// 仅采信同 `attempt_sequence` 的 Measured (input>0 && output>0) 2xx 转发记录，忽略未鉴权、
/// 前门拒绝、非 2xx、非 Measured 及并发其它线程/回合请求，且要求单次 attempt 同时携带
/// `reasoning_input_items >= 1 && reasoning_effort_high`。
fn reasoning_replay_evidence(
    thread_id: &str,
    turn_id: &str,
    settled: &[AttemptSettlement],
    upstream: &dyn LiveUpstream,
) -> ReasoningReplayEvidence {
    let mut evidence = ReasoningReplayEvidence::default();
    for (_seq, rec) in measured_forwarded_attempts_for_turn(thread_id, turn_id, settled, upstream) {
        evidence.request_reasoning_items = evidence
            .request_reasoning_items
            .saturating_add(rec.reasoning_input_items);
        if rec.reasoning_effort_high {
            evidence.request_effort_high = evidence.request_effort_high.saturating_add(1);
        }
        if rec.reasoning_input_items >= 1 && rec.reasoning_effort_high {
            evidence.correlated_replay_verified = true;
        }
    }
    evidence
}

// ─── case 结果与归属 ─────────────────────────────────────────────────────────

/// 一个 case 的实测计数：turns 只计 completed（与 Task 1 口径一致）；
/// requests/input/output/cost 来自本 case 归属的结算行 —— Measured/Failed
/// 用实测，Unknown/Pending 用预留（保守上界，绝不猜 0）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct CaseCounts {
    pub(crate) logical_turns: u64,
    pub(crate) requests: u64,
    pub(crate) input_tokens: u64,
    pub(crate) output_tokens: u64,
    pub(crate) cost_microusd: u64,
}

/// Task 4C R2：授权 live 的 provider-independent 真实能力合取 —— 非空的
/// completed 输出 + 真实（Measured）usage。绝不包含固定答案 / fixture id。
fn live_capability_ok(deltas: &str, measured: bool) -> bool {
    !deltas.trim().is_empty() && measured
}

/// Task 5A：`model_single_turn` 的固定零内容诊断（四个布尔合取项）。
/// Task 5G：追加本回合最近一次前门请求的数值 HTTP status（`last_status`，
/// `0` = 没有响应）。Task 5H：再追加本回合第一次前门请求的数值状态
/// （`first_status`，不被后续 503 覆盖）。仍只渲染固定字段与数值；不含
/// 正文、ID 原值、header、URL、RPC、密钥或推理。
#[allow(clippy::too_many_arguments)]
pub(crate) fn single_turn_diagnostic_line(
    status_completed: bool,
    ids_ok: bool,
    output_nonempty: bool,
    measured_usage: bool,
    terminal: &str,
    front_door_requests: usize,
    last_status: usize,
    first_status: usize,
    status_counts: &[usize; FRONT_DOOR_STATUS_LABELS.len()],
) -> String {
    let mut line = format!(
        "DIAGNOSTIC {CASE_SINGLE_TURN} status_completed={status_completed} ids_ok={ids_ok} \
         output_nonempty={output_nonempty} measured_usage={measured_usage} terminal={terminal} \
         front_door_requests={front_door_requests} last_status={last_status} \
         first_status={first_status}"
    );
    for (label, count) in FRONT_DOOR_STATUS_LABELS.iter().zip(status_counts) {
        line.push_str(&format!(" status_{label}={count}"));
    }
    line
}

/// Task 5G：把前门最近状态归属到本 SingleTurn 回合。本回合没有前门请求时
/// 返回 0（不得沿用上一回合的陈旧状态）；输出域只允许 `0` 或 `100..=599`，
/// 其它值一律按「没有响应」记 0。
pub(crate) fn turn_last_front_door_status(front_door_requests: usize, last_status: usize) -> usize {
    if front_door_requests > 0 && (100..=599).contains(&last_status) {
        last_status
    } else {
        0
    }
}

/// Task 5H：把本回合第一次前门响应的数值状态归属到 SingleTurn。本回合
/// 没有前门请求时返回 0；输出域只允许 `0` 或 `100..=599`，其它值一律按
/// 「没有响应」记 0。第一次响应本身不被后续 503 覆盖（由
/// `LiveRequestShape` 的回合起点捕获保证）。
pub(crate) fn turn_first_front_door_status(
    front_door_requests: usize,
    first_status: usize,
) -> usize {
    if front_door_requests > 0 && (100..=599).contains(&first_status) {
        first_status
    } else {
        0
    }
}

/// Task 5M：其余 10 个 live case 在 `live && !pass` 时的零内容失败诊断。
/// 只含布尔合取项、计数和闭集 `terminal_status_token`，绝不含文本、
/// delta、ID、路径、URL、header、错误正文或秘密。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LiveCaseFailureDiagnostic<'a> {
    ToolRoundtrip {
        status_completed: bool,
        ids_ok: bool,
        probe_answered: bool,
        probe_calls: usize,
        unexpected_tool_calls: usize,
        probe_args_ok: bool,
        tool_echo_verified: bool,
        output_nonempty: bool,
        measured_usage: bool,
        attempts: usize,
        front_door_requests: usize,
        last_status: usize,
        terminal: Option<&'a str>,
    },
    StreamCompleted {
        status_completed: bool,
        ids_ok: bool,
        output_nonempty: bool,
        measured_usage: bool,
        attempts: usize,
        front_door_requests: usize,
        last_status: usize,
        terminal: Option<&'a str>,
    },
    LongHistoryResume {
        t1_ok: bool,
        t1_status_completed: bool,
        t1_probe_answered: bool,
        t1_probe_calls: usize,
        t1_tool_echo_verified: bool,
        t1_output_nonempty: bool,
        t1_measured_usage: bool,
        resumed_ok: bool,
        t2_status_completed: bool,
        t2_ids_ok: bool,
        t2_output_nonempty: bool,
        t2_measured_usage: bool,
        attempts: usize,
        front_door_requests: usize,
        last_status: usize,
        terminal: Option<&'a str>,
    },
    ConcurrentThreads {
        ids_ok: bool,
        done_a: bool,
        done_b: bool,
        answer_a: bool,
        answer_b: bool,
        measured_a: usize,
        measured_b: usize,
        measured_attempts: usize,
        attempts: usize,
        front_door_requests: usize,
        last_status: usize,
        terminal_a: Option<&'a str>,
        terminal_b: Option<&'a str>,
    },
    Compact {
        status_completed: bool,
        ids_ok: bool,
        context_compaction: bool,
        measured_usage: bool,
        trace_usage: bool,
        attempts: usize,
        front_door_requests: usize,
        last_status: usize,
        terminal: Option<&'a str>,
    },
    Image {
        status_completed: bool,
        ids_ok: bool,
        output_nonempty: bool,
        image_forwarded: bool,
        measured_usage: bool,
        trace_usage_ok: bool,
        attempts: usize,
        front_door_requests: usize,
        last_status: usize,
        terminal: Option<&'a str>,
    },
    Cancel {
        interrupted: bool,
        status_interrupted: bool,
        request_denied: bool,
        attempts: usize,
        front_door_requests: usize,
        last_status: usize,
        terminal: Option<&'a str>,
    },
    Recover {
        resumed_ok: bool,
        status_completed: bool,
        ids_ok: bool,
        output_nonempty: bool,
        measured_usage: bool,
        attempts: usize,
        front_door_requests: usize,
        last_status: usize,
        terminal: Option<&'a str>,
    },
    StreamFailure {
        status_failed: bool,
        ids_ok: bool,
        output_empty: bool,
        settlement_unknown: bool,
        attempts: usize,
        front_door_requests: usize,
        last_status: usize,
        terminal: Option<&'a str>,
    },
    StreamTruncated {
        status_terminal_ok: bool,
        ids_ok: bool,
        settlement_unknown: bool,
        request_denied: bool,
        attempts: usize,
        front_door_requests: usize,
        last_status: usize,
        terminal: Option<&'a str>,
    },
}

fn diagnostic_tail(
    attempts: usize,
    front_door_requests: usize,
    last_status: usize,
    terminal: Option<&str>,
) -> String {
    let last_status = turn_last_front_door_status(front_door_requests, last_status);
    let terminal = terminal_status_token(terminal);
    format!(
        "attempts={attempts} front_door_requests={front_door_requests} \
         last_status={last_status} terminal={terminal}"
    )
}

pub(crate) fn live_case_failure_diagnostic_line(diag: LiveCaseFailureDiagnostic<'_>) -> String {
    match diag {
        LiveCaseFailureDiagnostic::ToolRoundtrip {
            status_completed,
            ids_ok,
            probe_answered,
            probe_calls,
            unexpected_tool_calls,
            probe_args_ok,
            tool_echo_verified,
            output_nonempty,
            measured_usage,
            attempts,
            front_door_requests,
            last_status,
            terminal,
        } => {
            let tail = diagnostic_tail(attempts, front_door_requests, last_status, terminal);
            format!(
                "DIAGNOSTIC {CASE_TOOL_ROUNDTRIP} status_completed={status_completed} \
                 ids_ok={ids_ok} probe_answered={probe_answered} probe_calls={probe_calls} \
                 unexpected_tool_calls={unexpected_tool_calls} probe_args_ok={probe_args_ok} \
                 tool_echo_verified={tool_echo_verified} output_nonempty={output_nonempty} \
                 measured_usage={measured_usage} {tail}"
            )
        }
        LiveCaseFailureDiagnostic::StreamCompleted {
            status_completed,
            ids_ok,
            output_nonempty,
            measured_usage,
            attempts,
            front_door_requests,
            last_status,
            terminal,
        } => {
            let tail = diagnostic_tail(attempts, front_door_requests, last_status, terminal);
            format!(
                "DIAGNOSTIC {CASE_STREAM_COMPLETED} status_completed={status_completed} \
                 ids_ok={ids_ok} output_nonempty={output_nonempty} measured_usage={measured_usage} \
                 {tail}"
            )
        }
        LiveCaseFailureDiagnostic::LongHistoryResume {
            t1_ok,
            t1_status_completed,
            t1_probe_answered,
            t1_probe_calls,
            t1_tool_echo_verified,
            t1_output_nonempty,
            t1_measured_usage,
            resumed_ok,
            t2_status_completed,
            t2_ids_ok,
            t2_output_nonempty,
            t2_measured_usage,
            attempts,
            front_door_requests,
            last_status,
            terminal,
        } => {
            let tail = diagnostic_tail(attempts, front_door_requests, last_status, terminal);
            format!(
                "DIAGNOSTIC {CASE_LONG_HISTORY_RESUME} t1_ok={t1_ok} \
                 t1_status_completed={t1_status_completed} t1_probe_answered={t1_probe_answered} \
                 t1_probe_calls={t1_probe_calls} t1_tool_echo_verified={t1_tool_echo_verified} \
                 t1_output_nonempty={t1_output_nonempty} t1_measured_usage={t1_measured_usage} \
                 resumed_ok={resumed_ok} t2_status_completed={t2_status_completed} \
                 t2_ids_ok={t2_ids_ok} t2_output_nonempty={t2_output_nonempty} \
                 t2_measured_usage={t2_measured_usage} {tail}"
            )
        }
        LiveCaseFailureDiagnostic::ConcurrentThreads {
            ids_ok,
            done_a,
            done_b,
            answer_a,
            answer_b,
            measured_a,
            measured_b,
            measured_attempts,
            attempts,
            front_door_requests,
            last_status,
            terminal_a,
            terminal_b,
        } => {
            let last_status = turn_last_front_door_status(front_door_requests, last_status);
            let terminal_a = terminal_status_token(terminal_a);
            let terminal_b = terminal_status_token(terminal_b);
            format!(
                "DIAGNOSTIC {CASE_CONCURRENT_THREADS} ids_ok={ids_ok} done_a={done_a} \
                 done_b={done_b} answer_a={answer_a} answer_b={answer_b} \
                 measured_a={measured_a} measured_b={measured_b} \
                 measured_attempts={measured_attempts} attempts={attempts} \
                 front_door_requests={front_door_requests} last_status={last_status} \
                 terminal_a={terminal_a} terminal_b={terminal_b}"
            )
        }
        LiveCaseFailureDiagnostic::Compact {
            status_completed,
            ids_ok,
            context_compaction,
            measured_usage,
            trace_usage,
            attempts,
            front_door_requests,
            last_status,
            terminal,
        } => {
            let tail = diagnostic_tail(attempts, front_door_requests, last_status, terminal);
            format!(
                "DIAGNOSTIC {CASE_COMPACT} status_completed={status_completed} ids_ok={ids_ok} \
                 context_compaction={context_compaction} measured_usage={measured_usage} \
                 trace_usage={trace_usage} {tail}"
            )
        }
        LiveCaseFailureDiagnostic::Image {
            status_completed,
            ids_ok,
            output_nonempty,
            image_forwarded,
            measured_usage,
            trace_usage_ok,
            attempts,
            front_door_requests,
            last_status,
            terminal,
        } => {
            let tail = diagnostic_tail(attempts, front_door_requests, last_status, terminal);
            format!(
                "DIAGNOSTIC {CASE_IMAGE} status_completed={status_completed} ids_ok={ids_ok} \
                 output_nonempty={output_nonempty} image_forwarded={image_forwarded} \
                 measured_usage={measured_usage} trace_usage_ok={trace_usage_ok} {tail}"
            )
        }
        LiveCaseFailureDiagnostic::Cancel {
            interrupted,
            status_interrupted,
            request_denied,
            attempts,
            front_door_requests,
            last_status,
            terminal,
        } => {
            let tail = diagnostic_tail(attempts, front_door_requests, last_status, terminal);
            format!(
                "DIAGNOSTIC {CASE_CANCEL} interrupted={interrupted} \
                 status_interrupted={status_interrupted} request_denied={request_denied} {tail}"
            )
        }
        LiveCaseFailureDiagnostic::Recover {
            resumed_ok,
            status_completed,
            ids_ok,
            output_nonempty,
            measured_usage,
            attempts,
            front_door_requests,
            last_status,
            terminal,
        } => {
            let tail = diagnostic_tail(attempts, front_door_requests, last_status, terminal);
            format!(
                "DIAGNOSTIC {CASE_RECOVER} resumed_ok={resumed_ok} \
                 status_completed={status_completed} ids_ok={ids_ok} \
                 output_nonempty={output_nonempty} measured_usage={measured_usage} {tail}"
            )
        }
        LiveCaseFailureDiagnostic::StreamFailure {
            status_failed,
            ids_ok,
            output_empty,
            settlement_unknown,
            attempts,
            front_door_requests,
            last_status,
            terminal,
        } => {
            let tail = diagnostic_tail(attempts, front_door_requests, last_status, terminal);
            format!(
                "DIAGNOSTIC {CASE_STREAM_FAILURE} status_failed={status_failed} ids_ok={ids_ok} \
                 output_empty={output_empty} settlement_unknown={settlement_unknown} {tail}"
            )
        }
        LiveCaseFailureDiagnostic::StreamTruncated {
            status_terminal_ok,
            ids_ok,
            settlement_unknown,
            request_denied,
            attempts,
            front_door_requests,
            last_status,
            terminal,
        } => {
            let tail = diagnostic_tail(attempts, front_door_requests, last_status, terminal);
            format!(
                "DIAGNOSTIC {CASE_STREAM_TRUNCATED} status_terminal_ok={status_terminal_ok} \
                 ids_ok={ids_ok} settlement_unknown={settlement_unknown} \
                 request_denied={request_denied} {tail}"
            )
        }
    }
}

fn front_door_snapshot(upstream: &dyn LiveUpstream, before_front: usize) -> (usize, usize) {
    let requests = upstream.front_door_requests().saturating_sub(before_front);
    let last_status = turn_last_front_door_status(requests, upstream.last_front_door_status());
    (requests, last_status)
}

fn emit_live_failure_diagnostic(live: bool, diag: LiveCaseFailureDiagnostic<'_>) {
    if live {
        eprintln!("{}", live_case_failure_diagnostic_line(diag));
    }
}

/// 本 case 归属的结算行里 Measured（input/output 均 > 0）的条数。
fn measured_attempts(rows: &[AttemptSettlement]) -> usize {
    rows.iter()
        .filter(|row| match row.outcome {
            SettlementOutcome::Measured(totals) => {
                totals.input_tokens > 0 && totals.output_tokens > 0
            }
            _ => false,
        })
        .count()
}

/// 本 case 归属的结算行里第一条 Measured 的 (input, output)；全部非 Measured
/// 或计数为零返回 None（usage 必须真实，不拿预留上界充数）。
fn measured_usage(rows: &[AttemptSettlement]) -> Option<(u64, u64)> {
    rows.iter().find_map(|row| match row.outcome {
        SettlementOutcome::Measured(totals)
            if totals.input_tokens > 0 && totals.output_tokens > 0 =>
        {
            Some((totals.input_tokens, totals.output_tokens))
        }
        _ => None,
    })
}

impl CaseCounts {
    fn aggregate(rows: &[AttemptSettlement]) -> Self {
        let mut counts = Self::default();
        for row in rows {
            counts.requests += 1;
            let totals = match row.outcome {
                SettlementOutcome::Measured(totals) | SettlementOutcome::Failed(totals) => totals,
                SettlementOutcome::Pending | SettlementOutcome::Unknown => row.reserved,
            };
            counts.input_tokens += totals.input_tokens;
            counts.output_tokens += totals.output_tokens;
            counts.cost_microusd += totals.cost_microusd;
        }
        counts
    }

    fn within(&self, limits: &ProbeLimits) -> bool {
        self.logical_turns <= limits.logical_turns as u64
            && self.requests <= limits.upstream_requests
            && self.input_tokens <= limits.input_tokens
            && self.output_tokens <= limits.output_tokens
            && self.cost_microusd <= limits.cost_microusd
    }
}

/// suite 内跨 case 的 thread 句柄（reasoning 复用 tool thread；
/// recover 复用 cancel thread —— 中断后的恢复证据）。
#[derive(Default)]
struct SuiteThreads {
    tool_thread: Option<String>,
    cancel_thread: Option<String>,
    cancel_evidence: Option<CancellationEvidence>,
    /// Task 4C R3：tool 回合观察到的真实 reasoning item 数（live 断言用）。
    tool_reasoning_items: usize,
    /// Task 5B：tool 回合上游请求中实际出现 `reasoning.effort=high` 的次数
    /// （零内容；live 证据用）。
    tool_effort_high: usize,
}

// ─── 证据行 ──────────────────────────────────────────────────────────────────

fn model_row(
    ctx: &ModelRunContext,
    case_id: &str,
    source: EvidenceSource,
    outcome: Outcome,
    reason: &'static str,
    counts: CaseCounts,
) -> Evidence {
    let value = json!({
        "case_id": case_id,
        "run_id": ctx.run_id,
        "code_ref": ctx.code_ref,
        "artifact_sha256": ctx.artifact_sha256,
        "schema_sha256": SCHEMA_SHA256,
        "platform": super::isolation_probe::evidence_platform(),
        "arch": super::isolation_probe::evidence_arch(),
        "os_build": super::launch::platform::os_build(),
        "route_ref": {
            "provider_id": ctx.route.provider_id,
            "model_id": ctx.route.model_id,
            "protocol": ctx.route.protocol,
            "alias": ctx.alias,
        },
        "source": source,
        "outcome": outcome,
        "counts": {
            "logical_turns": counts.logical_turns,
            "upstream_requests": counts.requests,
            "input_tokens": counts.input_tokens,
            "output_tokens": counts.output_tokens,
            "cost_microusd": counts.cost_microusd,
        },
        "reason_code": reason,
    });
    Evidence::from_json(&value.to_string()).expect("live case row must satisfy the r2 wire")
}

fn not_run_row(ctx: &ModelRunContext, case: LiveCase, source: EvidenceSource) -> Evidence {
    model_row(
        ctx,
        case.case_id(),
        source,
        Outcome::NotRun,
        "not_run",
        CaseCounts::default(),
    )
}

// ─── live serving harness（serving gateway + 硬预算 + 故障缝 tap） ──────────

pub use crate::gateway::qualification_budget::LiveUnitPrice;

/// Task 5C：前门响应状态的固定闭集桶（顺序即计数数组下标；`other` 恒为
/// 最后一桶）。不保存 URL/正文/header/ID/密钥。
pub(crate) const FRONT_DOOR_STATUS_LABELS: [&str; 10] = [
    "200", "400", "401", "403", "404", "429", "500", "502", "503", "other",
];

/// Task 5C：前门响应状态映射到固定闭集桶；未知/未登记状态一律
/// `other`（最后一桶），不回显状态文本。
pub(crate) fn front_door_status_index(status: u16) -> usize {
    match status {
        200 => 0,
        400 => 1,
        401 => 2,
        403 => 3,
        404 => 4,
        429 => 5,
        500 => 6,
        502 => 7,
        503 => 8,
        _ => FRONT_DOOR_STATUS_LABELS.len() - 1,
    }
}

/// Task 5C：`turn/completed` 的 terminal status 固定闭集 token；未知值
/// 折叠为 `other`，缺失为 `unknown`，绝不回显自由文本。
pub(crate) fn terminal_status_token(status: Option<&str>) -> &'static str {
    match status {
        Some("completed") => "completed",
        Some("failed") => "failed",
        Some("interrupted") => "interrupted",
        Some("inProgress") => "inProgress",
        Some(_) => "other",
        None => "unknown",
    }
}

/// Task 4C R3/R4：live serving 的上游请求 shape 计数（单调、零内容）。
/// 只统计请求 `input` 里 `type=reasoning` 的 item 数、`reasoning.effort=high`
/// 的请求数、Task 5C 的前门请求/响应状态桶，以及 Task 5G 的前门最近数值
/// 响应状态（`0` = 没有响应）；不保存 id/正文/encrypted_content/URL/
/// header，也不参与预算/body 语义。该计数器属于 live 观察面，**不进入
/// `GatewayState` 的生产布局**（生产构建中仅为惰性零值）。
#[derive(Debug)]
pub struct LiveRequestShape {
    reasoning_items: std::sync::atomic::AtomicUsize,
    /// Task 5B：实际转发的上游请求中 `reasoning.effort=high` 的累计数
    /// （零内容；不保存 effort 以外的字段、正文、ID 或加密内容）。
    reasoning_effort_high: std::sync::atomic::AtomicUsize,
    /// Task 5C：进入精确 Responses POST 前门的请求数。
    front_door_requests: std::sync::atomic::AtomicUsize,
    /// Task 5C：前门返回给 App Server 的 HTTP 状态桶计数。
    front_door_statuses: [std::sync::atomic::AtomicUsize; FRONT_DOOR_STATUS_LABELS.len()],
    /// Task 5G：前门最近一次请求的数值响应状态（`0` = 没有响应）。
    /// 进入前门时先归零，真实响应返回后写入数值状态；零内容 —— 不保存
    /// 正文、header、URL、ID 或错误文本。
    front_door_last_status: std::sync::atomic::AtomicUsize,
    /// Task 5H：本回合第一次前门请求的数值响应状态（`0` = 没有请求或
    /// 没有响应）。只由回合起点后的第一次请求写入，后续 503 不覆盖。
    front_door_first_status: std::sync::atomic::AtomicUsize,
    /// Task 5H：本回合第一次前门请求的票号（`note_front_door_request`
    /// 返回的请求序号）；`0` = 尚未标记回合起点。
    front_door_first_ticket: std::sync::atomic::AtomicUsize,
}

impl Default for LiveRequestShape {
    fn default() -> Self {
        Self {
            reasoning_items: std::sync::atomic::AtomicUsize::new(0),
            reasoning_effort_high: std::sync::atomic::AtomicUsize::new(0),
            front_door_requests: std::sync::atomic::AtomicUsize::new(0),
            front_door_statuses: std::array::from_fn(|_| std::sync::atomic::AtomicUsize::new(0)),
            front_door_last_status: std::sync::atomic::AtomicUsize::new(0),
            front_door_first_status: std::sync::atomic::AtomicUsize::new(0),
            front_door_first_ticket: std::sync::atomic::AtomicUsize::new(0),
        }
    }
}

impl LiveRequestShape {
    pub(crate) fn note_reasoning_items(&self, count: usize) {
        if count > 0 {
            self.reasoning_items
                .fetch_add(count, std::sync::atomic::Ordering::Relaxed);
        }
    }

    pub fn reasoning_items(&self) -> usize {
        self.reasoning_items
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    pub(crate) fn note_reasoning_effort_high(&self, present: bool) {
        if present {
            self.reasoning_effort_high
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }

    pub fn reasoning_effort_high_requests(&self) -> usize {
        self.reasoning_effort_high
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Task 5H：标记 SingleTurn 回合起点；下一次进入精确 Responses POST
    /// 前门的请求就是「本回合第一次请求」，只有它的响应写入
    /// `first_status`。回合内没有请求时保持 0。
    pub(crate) fn begin_first_front_door_capture(&self) {
        self.front_door_first_status
            .store(0, std::sync::atomic::Ordering::Relaxed);
        let first_ticket = self
            .front_door_requests
            .load(std::sync::atomic::Ordering::Relaxed)
            .saturating_add(1);
        self.front_door_first_ticket
            .store(first_ticket, std::sync::atomic::Ordering::Relaxed);
    }

    /// 返回本请求的票号（累加后的请求序号），供 `note_front_door_status`
    /// 判断是否为本回合第一次请求；同时保留 Task 5G 的「进入即无响应」。
    pub(crate) fn note_front_door_request(&self) -> usize {
        self.front_door_last_status
            .store(0, std::sync::atomic::Ordering::Relaxed);
        self.front_door_requests
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            .saturating_add(1)
    }

    pub(crate) fn note_front_door_status(&self, ticket: usize, status: u16) {
        self.front_door_statuses[front_door_status_index(status)]
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.front_door_last_status
            .store(status as usize, std::sync::atomic::Ordering::Relaxed);
        // Task 5H：只有本回合第一次请求的响应可以写 first_status；CAS 保证
        // 只写一次（真实状态恒为 100..=599，0 表示尚未记录）。
        if ticket
            == self
                .front_door_first_ticket
                .load(std::sync::atomic::Ordering::Relaxed)
        {
            let _ = self.front_door_first_status.compare_exchange(
                0,
                status as usize,
                std::sync::atomic::Ordering::Relaxed,
                std::sync::atomic::Ordering::Relaxed,
            );
        }
    }

    pub(crate) fn front_door_requests(&self) -> usize {
        self.front_door_requests
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Task 5G：前门最近一次请求的数值 HTTP status；`0` 表示没有响应
    /// （尚未响应或请求被丢弃）。零内容。
    pub(crate) fn last_front_door_status(&self) -> usize {
        self.front_door_last_status
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Task 5H：本回合第一次前门请求的数值 HTTP status；`0` 表示没有请求
    /// 或第一次请求没有响应。零内容。
    pub(crate) fn first_front_door_status(&self) -> usize {
        self.front_door_first_status
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    pub(crate) fn front_door_status_counts(&self) -> [usize; FRONT_DOOR_STATUS_LABELS.len()] {
        std::array::from_fn(|index| {
            self.front_door_statuses[index].load(std::sync::atomic::Ordering::Relaxed)
        })
    }
}

/// serving 装配输入：src-tauri live seam 的 `LiveRouteAssembly` 逐字段
/// 同源（snapshot 含 bearer 与 scope 路由，base_url = 真实上游；本函数
/// 把它重写成故障缝 tap 并绑定硬预算）。不接受任意 URL —— base_url
/// 只来自 seam 装配的快照。
pub struct LiveServingArgs {
    pub snapshot: crate::gateway::state::RouteSnapshot,
    pub token: String,
    pub scope_id: String,
    pub limits: ProbeLimits,
    pub unit_price: LiveUnitPrice,
    pub model: String,
    /// 目录别名直路的认证入口（x-api-key vault）：token vault 绑定
    /// `qualification-live` agent（route 缺 model 时按目录别名选路）。
    /// 真实批次由 consumer 通道准入；本入口只服务本机测试直路。
    pub token_vault_key: String,
    /// Task 4C 批准的**每请求** output cap：test-only serving 在预算预留
    /// 之前把它注入批准的 Responses 路径（缺省注入、超限/畸形 fail-closed），
    /// provider 与预算看到的是同一个注入后的 body。
    pub output_cap: u64,
}

// ─── 批准 output cap 注入（Task 4C，test-only serving） ─────────────────────

/// 唯一批准的内容路径（本入口只服务 Responses wire）；任何其它 POST 路径
/// 一律 fail-closed，零上游。
const LIVE_CAP_PATH: &str = "/v1/responses";

struct LiveOutputCap {
    cap: u64,
    /// Task 5C/5G/5H：精确 Responses POST 前门请求与响应状态计数（不含 pre-auth reasoning 计数；
    /// reasoning/effort 计数仅在 `LiveTap::tap_respond` 鉴权转发并收到 2xx 上游响应后记录）。
    shape: std::sync::Arc<LiveRequestShape>,
}

fn cap_error(status: axum::http::StatusCode, code: &'static str) -> axum::response::Response {
    use axum::response::IntoResponse;
    (
        status,
        axum::Json(json!({"error": {"type": code, "message": "live qualification output cap"}})),
    )
        .into_response()
}

/// 有界 cap 注入中间件：只处理批准 Responses 路径的 POST；只读有界 body
/// （`MAX_METERED_BODY_BYTES`，与 live 预算的 metered 上限同源），只修改
/// 顶层 `max_output_tokens`，不记录正文。缺省注入批准 cap；已存在且不超过
/// 批准 cap 的值保留；超 cap / 零 / 非整数 / 非法 JSON / 非对象 / 其它
/// POST 路径一律 fail-closed（零上游，无预算预留）。
async fn enforce_live_output_cap(
    axum::extract::State(cap): axum::extract::State<std::sync::Arc<LiveOutputCap>>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::http::{Method, StatusCode};
    if request.method() != Method::POST {
        return next.run(request).await;
    }
    if request.uri().path() != LIVE_CAP_PATH {
        return cap_error(StatusCode::BAD_REQUEST, "kaya_gateway_output_cap_path");
    }
    // Task 5C：精确 Responses POST 前门的进入计数与返回状态桶计数。
    // Task 5H：票号用于只捕获本回合第一次请求的响应状态。
    let ticket = cap.shape.note_front_door_request();
    let response = enforce_live_output_cap_body(&cap, request, next).await;
    cap.shape
        .note_front_door_status(ticket, response.status().as_u16());
    response
}

async fn enforce_live_output_cap_body(
    cap: &LiveOutputCap,
    mut request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::http::{header, StatusCode};
    let limit = crate::gateway::qualification_budget::MAX_METERED_BODY_BYTES;
    let body = std::mem::replace(request.body_mut(), axum::body::Body::empty());
    let Ok(bytes) = axum::body::to_bytes(body, limit).await else {
        return cap_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "kaya_gateway_output_cap_too_large",
        );
    };
    let Ok(mut value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return cap_error(StatusCode::BAD_REQUEST, "kaya_gateway_output_cap_invalid");
    };
    let Some(object) = value.as_object_mut() else {
        return cap_error(StatusCode::BAD_REQUEST, "kaya_gateway_output_cap_invalid");
    };
    match object.get("max_output_tokens") {
        None | Some(serde_json::Value::Null) => {
            object.insert("max_output_tokens".into(), json!(cap.cap));
        }
        Some(existing) => {
            let Some(value) = existing.as_u64() else {
                return cap_error(StatusCode::BAD_REQUEST, "kaya_gateway_output_cap_invalid");
            };
            if value == 0 {
                return cap_error(StatusCode::BAD_REQUEST, "kaya_gateway_output_cap_invalid");
            }
            if value > cap.cap {
                return cap_error(StatusCode::BAD_REQUEST, "kaya_gateway_output_cap_exceeded");
            }
        }
    }
    let Ok(injected) = serde_json::to_vec(&value) else {
        return cap_error(StatusCode::BAD_REQUEST, "kaya_gateway_output_cap_invalid");
    };
    if let Ok(length) = header::HeaderValue::from_str(&injected.len().to_string()) {
        request.headers_mut().insert(header::CONTENT_LENGTH, length);
    }
    *request.body_mut() = axum::body::Body::from(injected);
    next.run(request).await
}

/// serving 句柄：前门、故障缝（含转发计数）、shutdown。state 交给
/// `ModelProbeConfig`；fault 同时进 config（runner 经 StateUpstream
/// 驱动故障缝）。
pub struct LiveServing {
    pub state: Arc<GatewayState>,
    pub front_door: SocketAddr,
    pub fault: FaultSeam,
    /// Task 4C R3/R4：请求 shape 计数句柄（与 cap 中间件共享同一 Arc）。
    pub request_shape: Arc<LiveRequestShape>,
    /// Task 5K：tap 监听地址（测试断言停机后端口关闭）。
    tap_addr: SocketAddr,
    front_server: TrackedServe,
    tap_server: TrackedServe,
}

impl LiveServing {
    /// 两侧 serve 与连接均已收口后才返回，强制收尾或 join 故障阻断 PASS。
    pub async fn shutdown(self) -> Result<(), ProbeError> {
        let (front, tap) = tokio::join!(self.front_server.stop(), self.tap_server.stop());
        front.and(tap)
    }
}

/// 上游故障缝 tap：本机回环反向 relay。正常形态透明转发（字节级，
/// 不解析、不缓存正文）；故障模式（F3）一律**先把请求真实转发到批准
/// provider** 再失败：`FailNext` 不回传真实响应字节（响应可用前
/// incomplete）、`TruncateNext` 转发真实首帧后、终局前截断；两者结算
/// 都是 Unknown/预留上界并封闭该批。不生成模型响应、不替换 provider、
/// 不读取 TLS 正文（TLS 由 reqwest 终结，relay 只搬字节）。
struct LiveTap {
    local_addr: SocketAddr,
    server: TrackedServe,
}

const TAP_REQUEST_LIMIT: usize = 128 * 1024;
const TAP_HEADER_LIMIT: usize = 64;

impl LiveTap {
    async fn start(
        target: &str,
        seam: &FaultSeam,
        shape: Arc<LiveRequestShape>,
    ) -> Result<Self, ProbeError> {
        let target = url::Url::parse(target).map_err(|_| ProbeError::PolicyEndpoint)?;
        if !matches!(target.scheme(), "http" | "https") || target.host().is_none() {
            return Err(ProbeError::PolicyEndpoint);
        }
        // Task 5I：保留批准 base 的完整路径（如 /inference/go/v1）；转发时
        // 由 join_upstream_url 做段对齐拼接，不再退化为 origin。
        let target_base = target.as_str().to_owned();
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .map_err(|_| ProbeError::FixtureStart)?;
        let local_addr = listener
            .local_addr()
            .map_err(|_| ProbeError::FixtureStart)?;
        let client = reqwest::Client::builder()
            .no_proxy()
            .http1_only()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .build()
            .map_err(|_| ProbeError::FixtureStart)?;
        let (stop_tx, stop_rx) = watch::channel(false);
        let seam = seam.clone();
        let registry = ConnectionRegistry::new(MAX_ACTIVE_CONNS);
        let listener = TrackedListener {
            listener,
            registry: Arc::clone(&registry),
            accepted_count: None,
        };
        let join = tokio::spawn(async move {
            let app = axum::Router::new().fallback(move |request: axum::extract::Request| {
                let seam = seam.clone();
                let shape = Arc::clone(&shape);
                let client = client.clone();
                let target_base = target_base.clone();
                async move { tap_respond(request, seam, shape, client, target_base).await }
            });
            axum::serve(
                listener.tap_io(|_| {}),
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .with_graceful_shutdown(async move {
                let mut stop = stop_rx;
                let _ = stop.changed().await;
            })
            .await
        });
        Ok(Self {
            local_addr,
            server: TrackedServe::new(registry, stop_tx, join),
        })
    }
}

fn tap_hop_by_hop(name: &str) -> bool {
    matches!(
        name,
        "host"
            | "connection"
            | "content-length"
            | "transfer-encoding"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailer"
            | "upgrade"
            | "accept-encoding"
    )
}

/// Task 5I：故障缝转发的上游 URL 只由网关既有 `join_upstream_url` 生成
/// （保留批准 base 的完整路径，按段边界去重重复的 `/v1`），不另立规则。
fn tap_upstream_url(target_base: &str, path_and_query: &str) -> String {
    crate::gateway::upstream::join_upstream_url(target_base, path_and_query)
}

#[allow(clippy::too_many_lines)]
async fn tap_respond(
    request: axum::extract::Request,
    seam: FaultSeam,
    shape: Arc<LiveRequestShape>,
    client: reqwest::Client,
    target_base: String,
) -> axum::response::Response {
    use axum::http::{header, StatusCode};
    use axum::response::{IntoResponse, Response};

    let (parts, body) = request.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, TAP_REQUEST_LIMIT).await else {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    };
    if parts.headers.len() > TAP_HEADER_LIMIT {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let provenance = extract_request_provenance(&parts, &bytes);
    let (request_seq, claimed) = seam.claim_matching(&provenance);
    // FailNext 不在此短路：请求必须先真实转发到批准 provider（F3 —
    // 转发后计费不可证明为零，禁止记零用量），转发后的失败形态见下方
    // 响应构造（不回传真实响应字节 → 客户端在响应可用前 incomplete）。
    let path_and_query = parts
        .uri
        .path_and_query()
        .map(|value| value.as_str())
        .unwrap_or("/");
    let upstream_url = tap_upstream_url(&target_base, path_and_query);
    let mut upstream = client.request(parts.method.clone(), upstream_url);
    let mut relayed_headers = 0usize;
    for (name, value) in &parts.headers {
        // 本机回环专用 attempt 序号头无条件剥离，绝不透传至真实上游 peer。
        if tap_hop_by_hop(name.as_str()) || name.as_str() == QUALIFICATION_ATTEMPT_HEADER {
            continue;
        }
        relayed_headers += 1;
        if relayed_headers > TAP_HEADER_LIMIT {
            return StatusCode::BAD_REQUEST.into_response();
        }
        upstream = upstream.header(name, value);
    }
    let upstream = match upstream.body(bytes).send().await {
        Ok(response) => response,
        Err(_error) => {
            // 上游建连/发送失败：记录 ClaimedSendFailed（未转发）并返回 502 Bad Gateway，
            // 绝不伪造 200 text/event-stream 空体。
            if let Some(claimed) = claimed {
                seam.update_receipt(
                    claimed.ticket,
                    FaultStage::ClaimedSendFailed,
                    request_seq,
                    false,
                    None,
                );
            }
            return (StatusCode::BAD_GATEWAY, axum::body::Body::empty()).into_response();
        }
    };
    seam.note_forward();
    let status = upstream.status();
    if status.is_success() {
        seam.record_forwarded_attempt(ForwardedAttemptRecord {
            request_seq,
            attempt_sequence: provenance.attempt_sequence,
            upstream_status: status.as_u16(),
            thread_id_hash: provenance.thread_id_hash,
            turn_id_hash: provenance.turn_id_hash,
            last_user_prompt_hash: provenance.last_user_prompt_hash,
            tool_result_echo_call_id_hashes: provenance.tool_result_echo_call_id_hashes,
            image_payload_forwarded: provenance.image_payload_forwarded,
            reasoning_input_items: provenance.reasoning_input_items,
            reasoning_effort_high: provenance.reasoning_effort_high,
        });
        shape.note_reasoning_items(provenance.reasoning_input_items);
        shape.note_reasoning_effort_high(provenance.reasoning_effort_high);
    }
    // FailNext（转发后失败）：请求已真实到达 provider（转发计数已增），
    // 记录 ForwardedWithheld 正向回执，随后不回传任何真实响应字节。
    if let Some(claimed) = claimed {
        if claimed.mode == FaultMode::FailNext {
            seam.update_receipt(
                claimed.ticket,
                FaultStage::ForwardedWithheld,
                request_seq,
                true,
                Some(status.as_u16()),
            );
            return (
                [(header::CONTENT_TYPE, "text/event-stream")],
                axum::body::Body::from_stream(async_stream::stream! {
                    yield Err::<bytes::Bytes, _>(std::io::Error::other(
                        "bounded fault seam: response withheld",
                    ));
                }),
            )
                .into_response();
        }
    }
    let content_type = upstream
        .headers()
        .get(header::CONTENT_TYPE)
        .cloned()
        .unwrap_or_else(|| header::HeaderValue::from_static("application/octet-stream"));
    let mut stream = Box::pin(upstream.bytes_stream());
    let body = match claimed {
        Some(claimed) if claimed.mode == FaultMode::TruncateNext => {
            // 仅当上游返回 2xx 且成功读到非空首块并截半转发时，才记录 ForwardedTruncated；
            // 否则记录 ForwardedNoChunk（StreamTruncated 不得误判 PASS）。
            let first = stream.next().await;
            let truncated_chunk = if status.is_success() {
                match first {
                    Some(Ok(chunk)) if !chunk.is_empty() => {
                        let cut = (chunk.len() / 2).max(1);
                        Some(chunk.slice(..cut))
                    }
                    _ => None,
                }
            } else {
                None
            };
            let stage = if truncated_chunk.is_some() {
                FaultStage::ForwardedTruncated
            } else {
                FaultStage::ForwardedNoChunk
            };
            seam.update_receipt(
                claimed.ticket,
                stage,
                request_seq,
                true,
                Some(status.as_u16()),
            );
            axum::body::Body::from_stream(async_stream::stream! {
                if let Some(prefix) = truncated_chunk {
                    yield Ok::<_, std::io::Error>(prefix);
                }
            })
        }
        _ if status.is_success()
            && content_type.as_bytes().starts_with(b"text/event-stream")
            && provenance.last_user_prompt_hash == Some(sha256_bytes(LIVE_Q_CANCEL))
            && provenance.attempt_sequence.is_some() =>
        {
            let watch = CancelResponseWatch {
                seam,
                sequence: provenance
                    .attempt_sequence
                    .expect("checked attempt sequence"),
                active: false,
            };
            axum::body::Body::from_stream(async_stream::stream! {
                let mut watch = watch;
                let mut stream = stream;
                while let Some(chunk) = stream.next().await {
                    match &chunk {
                        Ok(bytes) if !bytes.is_empty() => watch.started(),
                        Err(_) => {
                            watch.finished();
                            yield chunk;
                            return;
                        }
                        _ => {}
                    }
                    yield chunk;
                }
                watch.finished();
            })
        }
        _ => axum::body::Body::from_stream(stream),
    };
    let mut response = Response::new(body);
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, content_type);
    response
}

use futures_util::StreamExt;

/// 装配并服务 live gateway：快照 base_url 重指故障缝 tap（tap 目标 =
/// 快照原始上游），绑定 live 硬预算，装入 consumer scope 路由，服务
/// 前门。真实与合成批次共用本入口 —— 差异只在快照里的上游与 bearer。
pub async fn serve_live_gateway(args: LiveServingArgs) -> Result<LiveServing, ProbeError> {
    super::cleanup::fence().await?;
    use crate::gateway::state::{EntryRoute, RouteSnapshot};
    use crate::gateway::tokenize::Tokenizer;

    // Task 5E：qualification live serving 运行在 cargo test 进程里，没有
    // Tauri 启动时的代理运行态初始化；网关远端上游使用 ProxyScope::Gateway，
    // 若保持 Loading 会 fail-closed 成 502。这里仅为该测试装配路径显式发布
    // 进程内 Direct（disabled config，不读 env/PAC），不触碰用户代理配置、
    // 环境变量或生产 app 的运行态。调用方若持有 ProxyRuntimeTestGuard，
    // guard 的 drop 仍恢复 Direct，隔离语义不变。
    crate::net::proxy::install_direct_for_cli();

    if !(1..=MAX_SAFE_COUNT).contains(&args.output_cap) {
        return Err(ProbeError::LiveBudget);
    }
    let mut snapshot: RouteSnapshot = args.snapshot.clone();
    let upstream_base = snapshot
        .catalog
        .values()
        .flat_map(|entry| entry.routes.values())
        .next()
        .ok_or(ProbeError::PolicyEndpoint)?
        .base_url
        .clone();
    let seam = FaultSeam::new();
    let request_shape = Arc::new(LiveRequestShape::default());
    let tap = LiveTap::start(&upstream_base, &seam, Arc::clone(&request_shape)).await?;
    let tap_origin = format!("http://{}", tap.local_addr);

    // 全部上游路由（catalog 切片 + scope 路由）重指 tap；bearer/模型/
    // 协议身份逐字保留（真实 bearer 仍由快照注入发送期鉴权）。
    for entry in snapshot.catalog.values_mut() {
        for route in entry.routes.values_mut() {
            route.base_url = tap_origin.clone();
        }
    }
    for route in snapshot.routes.values_mut() {
        if route.base_url == upstream_base {
            route.base_url = tap_origin.clone();
        }
    }
    // x-api-key 目录直路（feature 形态运行时验证与集成测试用）：
    // token vault 绑定 + agent 路由（空 route → 目录别名选路）。
    snapshot
        .tokens
        .insert(args.token_vault_key.clone(), "qualification-live".into());
    snapshot
        .routes
        .insert("qualification-live".into(), EntryRoute::default());
    // consumer scope 路由（consumer 准入的 scope 面；与目录条目同源）。
    let scope_route = {
        let mut scope = snapshot
            .catalog
            .values()
            .flat_map(|entry| entry.routes.values())
            .next()
            .expect("catalog route presence checked above")
            .clone();
        scope.base_url = tap_origin.clone();
        scope
    };
    snapshot.routes.insert(args.scope_id.clone(), scope_route);

    let budget = crate::gateway::qualification_budget::QualificationBudget::new_live_priced(
        &tap_origin,
        args.limits.to_totals(),
        crate::gateway::qualification_budget::SyntheticWire::Responses,
        &args.model,
        args.unit_price,
    )
    .map_err(|_| ProbeError::LiveBudget)?;
    let state =
        GatewayState::new_with_qualification_budget(Tokenizer::new([9; 32], vec![]), budget);
    state.set_app_log(false);
    state.set_audit(false);
    state.set_usage(false);
    state.set_privacy(false);
    state.set_headers_timeout(Some(std::time::Duration::from_secs(30)));
    state.set_non_stream_timeout(Some(std::time::Duration::from_secs(30)));
    state.swap_snapshot(snapshot);

    let front = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .map_err(|_| ProbeError::FixtureStart)?;
    let front_door = front.local_addr().map_err(|_| ProbeError::FixtureStart)?;
    let app = crate::gateway::server::qualification_test_app(state.clone(), front_door).layer(
        axum::middleware::from_fn_with_state(
            std::sync::Arc::new(LiveOutputCap {
                cap: args.output_cap,
                shape: Arc::clone(&request_shape),
            }),
            enforce_live_output_cap,
        ),
    );
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let registry = ConnectionRegistry::new(MAX_ACTIVE_CONNS);
    let front = TrackedListener {
        listener: front,
        registry: Arc::clone(&registry),
        accepted_count: None,
    };
    let gateway_join = tokio::spawn(async move {
        axum::serve(
            front.tap_io(|_| {}),
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async move {
            let mut stop = shutdown_rx;
            let _ = stop.changed().await;
        })
        .await
    });
    Ok(LiveServing {
        state: Arc::new(state),
        front_door,
        fault: seam,
        request_shape,
        tap_addr: tap.local_addr,
        front_server: TrackedServe::new(registry, shutdown_tx, gateway_join),
        tap_server: tap.server,
    })
}

/// 整个批次的清理范围覆盖 serving 启动、case 以及两侧关闭。
pub async fn with_qualification_cleanup<T>(
    batch: impl std::future::Future<Output = Result<T, ProbeError>>,
) -> Result<T, ProbeError> {
    super::cleanup::checked(batch).await
}

// ─── 运行入口 ────────────────────────────────────────────────────────────────

/// 证据来源闸：真实 attempt 才是 `live_model`；合成路径只能是 synthetic，
/// 类型层隔离 + 行级 tripwire，绝不冒充。`RealBinary` 是真实私有 App Server
/// 的负向入口专用：进程真实、拒绝真实，但零上游（无模型 attempt）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RunKind {
    Live,
    RealBinary,
    #[cfg(test)]
    Synthetic,
}

impl RunKind {
    fn source(self) -> EvidenceSource {
        match self {
            Self::Live => EvidenceSource::LiveModel,
            Self::RealBinary => EvidenceSource::RealBinary,
            #[cfg(test)]
            Self::Synthetic => EvidenceSource::Synthetic,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CancellationProof {
    Proven,
    #[default]
    NotProven,
}

#[derive(Clone, Copy, Debug, Default, serde::Serialize)]
pub struct CancellationEvidence {
    pub local_relay_drop: CancellationProof,
    pub peer_disconnect: CancellationProof,
    pub supplier_generation_stopped: CancellationProof,
    pub supplier_billing_stopped: CancellationProof,
}

/// #43：单次 live / private 批次的执行结果：正式证据行 + 经验证的 cancel 交接 thread id
/// （仅当 `LiveCase::Cancel` 在本批内完整通过且未超限时为 `Some`，否则恒为 `None`）。
#[derive(Clone, Debug)]
pub struct ModelRunOutcome {
    pub rows: Vec<Evidence>,
    pub cancel_thread_id: Option<String>,
    pub cancel_evidence: Option<CancellationEvidence>,
}

/// 真实 live 入口（含交接 thread id，macOS）：三个 opt-in 缺一 → 空行且
/// `cancel_thread_id = None`（调用方按 NOT_RUN 处理），limits 非法 → `Err(live_budget)`。
/// 故障缝必填（config.fault）—— stream_failure / stream_truncated 的确定性驱动依赖它。
#[cfg(target_os = "macos")]
pub async fn run_model_cases_with_handoff(
    config: &ModelProbeConfig,
) -> Result<ModelRunOutcome, ProbeError> {
    super::cleanup::checked(async {
        let flags = live_flags_from_env();
        if !evaluate_live_gate(&flags, &config.limits)? {
            return Ok(ModelRunOutcome {
                rows: Vec::new(),
                cancel_thread_id: None,
                cancel_evidence: None,
            });
        }
        // Task 4C：单 run 只校验本 run 的形状（主批 10 个可继续 case 或一个
        // terminal case）；12 case 的跨 run 覆盖面由 evaluator 汇总校验，
        // 不再要求单个 run 自带两个 terminal 批。
        validate_run_cases(&config.cases, &config.caps)?;
        let ctx = config.run_context();
        if config.artifact_sha256 != ctx.artifact_sha256 {
            return Err(ProbeError::PolicyHash);
        }
        let token = config.channel.token.clone();
        let mut session =
            ModelSession::open_process(&config.policy, &token, config.channel.endpoint).await?;
        let upstream = StateUpstream {
            state: Arc::clone(&config.state),
            route: ctx.route.clone(),
            alias: ctx.alias.clone(),
            endpoint: config.channel.endpoint,
            scope_id: config.channel.scope_id.clone(),
            fault: config.fault.clone(),
            shape: Arc::clone(&config.request_shape),
        };
        let run_res =
            run_model_cases_engine_with_handoff(&ctx, &mut session, &upstream, RunKind::Live).await;
        let close_res = session.close().await;
        let outcome = run_res?;
        close_res?;
        Ok(outcome)
    })
    .await
}

#[cfg(not(target_os = "macos"))]
pub async fn run_model_cases_with_handoff(
    config: &ModelProbeConfig,
) -> Result<ModelRunOutcome, ProbeError> {
    let _ = config;
    Ok(ModelRunOutcome {
        rows: Vec::new(),
        cancel_thread_id: None,
        cancel_evidence: None,
    })
}

/// 真实 live 入口（授权批次专用）：委托 `run_model_cases_with_handoff` 并返回证据行。
pub async fn run_model_cases(config: &ModelProbeConfig) -> Result<Vec<Evidence>, ProbeError> {
    run_model_cases_with_handoff(config)
        .await
        .map(|outcome| outcome.rows)
}

/// 私有 binary 的显式 opt-in（与既有 `real_private_*` 用例同源）：两个
/// 环境键缺一即 NOT_RUN，绝不启动进程。本入口不读取、也不要求任何 live
/// flag —— 上游只是本机合成 fixture，不产生真实供应商流量。
#[cfg(target_os = "macos")]
fn private_gate_from_env() -> bool {
    std::env::var(FLAG_CODEX_P0_PRIVATE).ok().as_deref() == Some("1")
        && std::env::var(FLAG_PRIVATE_BIN)
            .map(|value| !value.is_empty())
            .unwrap_or(false)
}

/// Task 4C：真实私有 App Server 的 compact/image **正向**资格入口（可选分支）。
///
/// 只接受两个固定 positive case（`LiveCase::Compact` / `LiveCase::Image`；
/// positive 分支仍要求批准 route caps）。建链、serving、case 驱动与公开
/// 路由投影与 live 入口同一代码路径，证据来源在类型层固定为 `real_binary`。
/// 真实 artifact 的每个 Responses 请求在预算预留前由 serving 注入批准 cap；
/// 两个 case 都必须真实等待成功终局并用实测 usage 结算。会话收尾失败不改
/// 写已实测的证据行。
#[cfg(target_os = "macos")]
pub async fn run_optional_positive_cases(
    config: &ModelProbeConfig,
) -> Result<Vec<Evidence>, ProbeError> {
    super::cleanup::checked(async {
        if !private_gate_from_env() {
            return Ok(Vec::new());
        }
        let expected: std::collections::HashSet<LiveCase> =
            [LiveCase::Compact, LiveCase::Image].into_iter().collect();
        let requested: std::collections::HashSet<LiveCase> = config.cases.iter().copied().collect();
        // 只允许两个正向 optional；positive 分支要求冻结路由能力支持
        // （缺能力绝不伪填 PASS）。
        if requested != expected || !(config.caps.compact && config.caps.image) {
            return Err(ProbeError::LiveCaseList);
        }
        let token = config.channel.token.clone();
        let mut rows = Vec::new();
        for case in [LiveCase::Compact, LiveCase::Image] {
            // 每个 positive case 独立进程 / 连接：真实 artifact 的 compaction 会
            // 改写 thread 历史，隔离后 image 的载体与 usage 归属不受影响。
            let ctx = ModelRunContext {
                cases: vec![case],
                ..config.run_context()
            };
            let mut session =
                ModelSession::open_process(&config.policy, &token, config.channel.endpoint).await?;
            let upstream = StateUpstream {
                state: Arc::clone(&config.state),
                route: ctx.route.clone(),
                alias: ctx.alias.clone(),
                endpoint: config.channel.endpoint,
                scope_id: config.channel.scope_id.clone(),
                fault: config.fault.clone(),
                shape: Arc::clone(&config.request_shape),
            };
            let run_res = run_ordered_cases(
                &ctx,
                &mut session,
                &upstream,
                RunKind::RealBinary,
                vec![case],
                Some(ctx.alias.as_str()),
            )
            .await;
            let close_res = session.close().await;
            let case_outcome = run_res?;
            close_res?;
            rows.extend(case_outcome.rows);
        }
        Ok(rows)
    })
    .await
}

#[cfg(not(target_os = "macos"))]
pub async fn run_optional_positive_cases(
    config: &ModelProbeConfig,
) -> Result<Vec<Evidence>, ProbeError> {
    let _ = config;
    Ok(Vec::new())
}

/// Task 4C R1 / #43：真实私有 binary 的完整开发矩阵入口（含 cancel 交接 thread id）。
#[cfg(target_os = "macos")]
pub async fn run_private_cases_with_handoff(
    config: &ModelProbeConfig,
) -> Result<ModelRunOutcome, ProbeError> {
    super::cleanup::checked(async {
        if !private_gate_from_env() {
            return Ok(ModelRunOutcome {
                rows: Vec::new(),
                cancel_thread_id: None,
                cancel_evidence: None,
            });
        }
        let token = config.channel.token.clone();
        let ctx = config.run_context();
        let mut session =
            ModelSession::open_process(&config.policy, &token, config.channel.endpoint).await?;
        let upstream = StateUpstream {
            state: Arc::clone(&config.state),
            route: ctx.route.clone(),
            alias: ctx.alias.clone(),
            endpoint: config.channel.endpoint,
            scope_id: config.channel.scope_id.clone(),
            fault: config.fault.clone(),
            shape: Arc::clone(&config.request_shape),
        };
        let run_res =
            run_model_cases_engine_with_handoff(&ctx, &mut session, &upstream, RunKind::RealBinary)
                .await;
        let close_res = session.close().await;
        let outcome = run_res?;
        close_res?;
        Ok(outcome)
    })
    .await
}

#[cfg(not(target_os = "macos"))]
pub async fn run_private_cases_with_handoff(
    config: &ModelProbeConfig,
) -> Result<ModelRunOutcome, ProbeError> {
    let _ = config;
    Ok(ModelRunOutcome {
        rows: Vec::new(),
        cancel_thread_id: None,
        cancel_evidence: None,
    })
}

/// Task 4C R1：真实私有 binary 的完整开发矩阵入口（main 批或 terminal 单批）。
pub async fn run_private_cases(config: &ModelProbeConfig) -> Result<Vec<Evidence>, ProbeError> {
    run_private_cases_with_handoff(config)
        .await
        .map(|outcome| outcome.rows)
}

/// case 驱动引擎（含 cancel 交接 thread id）：真实与合成路径共用。
pub(crate) async fn run_model_cases_engine_with_handoff(
    ctx: &ModelRunContext,
    session: &mut ModelSession,
    upstream: &dyn LiveUpstream,
    kind: RunKind,
) -> Result<ModelRunOutcome, ProbeError> {
    let shape = validate_run_cases(&ctx.cases, &ctx.caps)?;
    let cases = canonical_main_order(shape, &ctx.cases);
    // Task 4C：所有 thread 都钉公开发布别名（`kaya/<slug>`）——真实
    // artifact 的请求必须穿过 consumer / 别名闸；synthetic App Server 忽略
    // thread 模型，行为不变。
    run_ordered_cases(
        ctx,
        session,
        upstream,
        kind,
        cases,
        Some(ctx.alias.as_str()),
    )
    .await
}

/// case 驱动引擎：真实与合成路径共用。结算行按位置差分归属到 case
/// （同一 attempt 只能属于一个 case）；批次封闭（任一 Unknown）后剩余
/// case 一律 NOT_RUN；turn 上界超限 likewise。
pub(crate) async fn run_model_cases_engine(
    ctx: &ModelRunContext,
    session: &mut ModelSession,
    upstream: &dyn LiveUpstream,
    kind: RunKind,
) -> Result<Vec<Evidence>, ProbeError> {
    run_model_cases_engine_with_handoff(ctx, session, upstream, kind)
        .await
        .map(|outcome| outcome.rows)
}

struct CaseExecution {
    outcome: Outcome,
    turns_completed: u64,
    force_close_batch: bool,
}

impl CaseExecution {
    fn normal(pass: bool, turns_completed: u64) -> Self {
        Self {
            outcome: if pass { Outcome::Pass } else { Outcome::Fail },
            turns_completed,
            force_close_batch: false,
        }
    }

    fn blocked(force_close_batch: bool) -> Self {
        Self {
            outcome: Outcome::Blocked,
            turns_completed: 0,
            force_close_batch,
        }
    }

    #[cfg(test)]
    fn is_pass(&self) -> bool {
        matches!(self.outcome, Outcome::Pass)
    }
}

/// 故障缝撤防守卫：无论 `StreamFailure` / `StreamTruncated` 正常收尾还是提前 `?` / 超时，
/// 均在离开作用域时撤防本次票据，防止未消费的故障模式泄漏给后续请求。
struct FaultDisarmGuard<'a> {
    upstream: &'a dyn LiveUpstream,
    ticket: u64,
}

impl Drop for FaultDisarmGuard<'_> {
    fn drop(&mut self) {
        self.upstream.disarm_fault(self.ticket);
    }
}

/// 固定顺序 case 列表的执行主体：安装/撤销 consumer grant、逐 case 差分
/// 归属结算行、批次封闭后剩余 NOT_RUN，并把结果投影成正式证据行与 cancel 交接 thread id。
async fn run_ordered_cases(
    ctx: &ModelRunContext,
    session: &mut ModelSession,
    upstream: &dyn LiveUpstream,
    kind: RunKind,
    cases: Vec<LiveCase>,
    wire_model: Option<&str>,
) -> Result<ModelRunOutcome, ProbeError> {
    let source = kind.source();
    upstream.install_consumer(&ctx.channel.token, session.process_identity());
    let mut rows = Vec::new();
    let mut threads = SuiteThreads::default();
    let mut turns_started: u64 = 0;
    let mut batch_closed = false;
    for case in cases {
        if case == LiveCase::Cancel {
            threads.cancel_evidence = Some(CancellationEvidence::default());
        }
        if let Err(error) = super::cleanup::fence().await {
            upstream.revoke_consumer(&ctx.channel.token);
            return Err(error);
        }
        let required_turns = case.planned_logical_turns();
        let turn_budget_exhausted = if required_turns == 0 {
            turns_started > ctx.limits.logical_turns as u64
        } else {
            turns_started.saturating_add(required_turns) > ctx.limits.logical_turns as u64
        };
        if batch_closed || turn_budget_exhausted {
            rows.push(not_run_row(ctx, case, source.clone()));
            continue;
        }
        let start = upstream.settlements().len();
        let outcome = run_case(
            session,
            upstream,
            case,
            &mut threads,
            &mut turns_started,
            wire_model,
            ctx.resume_thread_id.as_deref(),
            kind,
        )
        .await;
        let attributed = &upstream.settlements()[start..];
        let exec = match outcome {
            Ok(result) => result,
            Err(code) => {
                eprintln!("DIAGNOSTIC {}: case error {}", case.case_id(), code.code());
                CaseExecution::normal(false, 0)
            }
        };
        let mut counts = CaseCounts::aggregate(attributed);
        counts.logical_turns = exec.turns_completed;
        let within_limits = counts.within(&ctx.limits);
        if !within_limits {
            eprintln!(
                "DIAGNOSTIC {}: measured counts exceed the approved batch limits",
                case.case_id()
            );
        }
        let final_outcome = match (exec.outcome, within_limits) {
            (Outcome::Pass, true) => Outcome::Pass,
            (Outcome::Blocked, true) => Outcome::Blocked,
            _ => Outcome::Fail,
        };
        let pass = matches!(final_outcome, Outcome::Pass);
        // #43：Cancel 失败或超限时立即清空交接 thread id，确保只有完整 PASS 的
        // Cancel 才能产出 handoff 线程身份。
        if case == LiveCase::Cancel && !pass {
            threads.cancel_thread = None;
        }
        let reason = match final_outcome {
            Outcome::Pass => "ok",
            Outcome::Blocked => "authorization_missing",
            Outcome::Fail => "assertion_failed",
            Outcome::NotRun => "not_run",
        };
        batch_closed = exec.force_close_batch
            || !within_limits
            || upstream
                .settlements()
                .iter()
                .any(|row| row.outcome == SettlementOutcome::Unknown);
        rows.push(model_row(
            ctx,
            case.case_id(),
            source.clone(),
            final_outcome,
            reason,
            counts,
        ));
    }
    upstream.revoke_consumer(&ctx.channel.token);
    Ok(ModelRunOutcome {
        rows,
        cancel_thread_id: threads.cancel_thread,
        cancel_evidence: threads.cancel_evidence,
    })
}

fn find_streaming_cancel_attempt(
    upstream: &dyn LiveUpstream,
    before: usize,
    thread: &str,
    turn: &str,
) -> Option<usize> {
    let thread = sha256_bytes(thread);
    let turn = sha256_bytes(turn);
    let prompt = sha256_bytes(LIVE_Q_CANCEL);
    let mut attempts = upstream
        .settlements()
        .into_iter()
        .skip(before)
        .filter(|attempt| {
            attempt.outcome == SettlementOutcome::Pending
                && upstream.cancel_response(attempt.sequence)
                    == Some(CancelResponseState::Streaming)
                && upstream
                    .forwarded_attempt(attempt.sequence)
                    .is_some_and(|forwarded| {
                        forwarded.thread_id_hash == Some(thread)
                            && forwarded.turn_id_hash == Some(turn)
                            && forwarded.last_user_prompt_hash == Some(prompt)
                    })
        });
    let sequence = attempts.next()?.sequence;
    attempts.next().is_none().then_some(sequence)
}

async fn wait_cancel_local_drop(
    upstream: &dyn LiveUpstream,
    sequence: usize,
    turn_deadline: tokio::time::Instant,
) -> bool {
    let deadline = turn_deadline.min(tokio::time::Instant::now() + Duration::from_secs(3));
    loop {
        match upstream
            .settlements()
            .iter()
            .find(|attempt| attempt.sequence == sequence)
        {
            Some(attempt) if attempt.outcome == SettlementOutcome::Unknown => {
                let dropped = attempt.diagnostic.is_some_and(|diagnostic| {
                    diagnostic.sequence == sequence
                        && diagnostic.close == CloseReason::Drop
                        && diagnostic.terminal == TerminalKind::None
                });
                if !dropped {
                    return false;
                }
                if upstream.cancel_response(sequence) == Some(CancelResponseState::Dropped) {
                    return true;
                }
            }
            Some(attempt) if attempt.outcome == SettlementOutcome::Pending => {}
            _ => return false,
        }
        if upstream.cancel_response(sequence).is_none() || tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep_until(
            (tokio::time::Instant::now() + Duration::from_millis(15)).min(deadline),
        )
        .await;
    }
}

async fn collect_cancel_evidence(
    upstream: &dyn LiveUpstream,
    sequence: usize,
    deadline: tokio::time::Instant,
) -> CancellationEvidence {
    let mut evidence = CancellationEvidence::default();
    if !wait_cancel_local_drop(upstream, sequence, deadline).await {
        return evidence;
    }
    evidence.local_relay_drop = CancellationProof::Proven;
    let peer_deadline = deadline.min(tokio::time::Instant::now() + Duration::from_secs(1));
    while let Some(disconnected) = upstream.cancel_peer_disconnect(sequence) {
        if disconnected {
            evidence.peer_disconnect = CancellationProof::Proven;
            break;
        }
        let now = tokio::time::Instant::now();
        if now >= peer_deadline {
            break;
        }
        tokio::time::sleep_until((now + Duration::from_millis(15)).min(peer_deadline)).await;
    }
    evidence
}

/// 运行单个 case：返回 `CaseExecution`；`turns_started` 在每次发起
/// `turn/start` / `compact` / `image` **之前**保守扣减预算，防止失败或超时
/// 绕过回合预算上限。
#[allow(clippy::too_many_arguments)]
async fn run_case(
    session: &mut ModelSession,
    upstream: &dyn LiveUpstream,
    case: LiveCase,
    threads: &mut SuiteThreads,
    turns_started: &mut u64,
    wire_model: Option<&str>,
    resume_thread: Option<&str>,
    kind: RunKind,
) -> Result<CaseExecution, ProbeError> {
    let cwd = "/tmp/kaya-p0-live";
    // Task 4C R2：synthetic / real_binary 的合成上游按固定答案与 rs_live
    // 断言；授权 live（真实 provider）只用 provider-independent 的真实能力
    // 断言（completed + 身份 + 真实 usage + 实际工具行为），不要求固定
    // 答案、固定 reasoning id 或 fixture 计数器。
    let live = matches!(kind, RunKind::Live);
    match case {
        LiveCase::SingleTurn => {
            let thread = session.start_thread(cwd, false, wire_model, false).await?;
            let before = upstream.settlements().len();
            let before_front = upstream.front_door_requests();
            let before_statuses = upstream.front_door_status_counts();
            // Task 5H：回合起点必须在第一次前门请求之前；本回合第一次
            // 响应写入 first_status，后续重试 503 不得覆盖。
            upstream.begin_first_front_door_capture();
            *turns_started += 1;
            let turn = session.turn_start(&thread, LIVE_Q_SINGLE).await?;
            let trace = drive_turn(session, &thread, Some(&turn), false).await?;
            let measured = measured_usage(&upstream.settlements()[before..]);
            let status_completed = trace.status == Some("completed");
            let output_nonempty = !trace.deltas.trim().is_empty();
            let measured_usage = measured.is_some();
            let front_door_requests = upstream.front_door_requests().saturating_sub(before_front);
            // Task 5G：数值状态只按本回合的前门请求差值归因；本回合没有
            // 请求时不得沿用上一回合的陈旧状态。
            let last_status =
                turn_last_front_door_status(front_door_requests, upstream.last_front_door_status());
            // Task 5H：第一次前门响应同样按本回合请求差值归因；没有请求或
            // 第一次请求没有响应时为 0。
            let first_status = turn_first_front_door_status(
                front_door_requests,
                upstream.first_front_door_status(),
            );
            let after_statuses = upstream.front_door_status_counts();
            let status_deltas: [usize; FRONT_DOOR_STATUS_LABELS.len()] =
                std::array::from_fn(|index| {
                    after_statuses[index].saturating_sub(before_statuses[index])
                });
            if live {
                eprintln!(
                    "{}",
                    single_turn_diagnostic_line(
                        status_completed,
                        trace.ids_ok,
                        output_nonempty,
                        measured_usage,
                        terminal_status_token(trace.status),
                        front_door_requests,
                        last_status,
                        first_status,
                        &status_deltas,
                    )
                );
            }
            let answer_ok = if live {
                live_capability_ok(&trace.deltas, measured.is_some())
            } else {
                trace.deltas == LIVE_SIDECAR_ANSWER
            };
            let pass = status_completed && trace.ids_ok && answer_ok;
            Ok(CaseExecution::normal(pass, u64::from(pass)))
        }
        LiveCase::ToolRoundtrip => {
            let thread = session.start_thread(cwd, true, wire_model, false).await?;
            let before = upstream.settlements().len();
            let before_front = upstream.front_door_requests();
            *turns_started += 1;
            let turn = if live {
                session
                    .turn_start_with_effort(&thread, LIVE_Q_TOOL, LIVE_REASONING_EFFORT)
                    .await?
            } else {
                session.turn_start(&thread, LIVE_Q_TOOL).await?
            };
            let trace = drive_turn(session, &thread, Some(&turn), true).await?;
            let settled = &upstream.settlements()[before..];
            let tool_evidence = reasoning_replay_evidence(&thread, &turn, settled, upstream);
            threads.tool_thread = Some(thread);
            // reasoning / effort 计数只为后续 ReasoningSameRoute 的证据链保存；
            // tool 回合自身不因「无 reasoning」或 effort 观测而失败（正确的
            // 工具往返必须 PASS）。
            threads.tool_reasoning_items = trace.reasoning_items;
            threads.tool_effort_high = tool_evidence.request_effort_high;
            let measured = measured_usage(settled);
            let status_completed = trace.status == Some("completed");
            let output_nonempty = !trace.deltas.trim().is_empty();
            let tool_echo_verified = tool_result_echo_verified(&trace, settled, upstream);
            let tool_verified = tool_roundtrip_verified(&trace, settled, upstream);
            // #41：严格工具往返验证（恰好一次调用、非空唯一 call_id、精确入参、
            // 上游 2xx Measured 实测回传 function_call_output + 无拒绝/非预期调用）；
            // live 要求非空真实输出与真实 usage，非 live 保持 LIVE_SIDECAR_ANSWER 核验。
            let answer_ok = if live {
                live_capability_ok(&trace.deltas, measured.is_some())
            } else {
                trace.deltas == LIVE_SIDECAR_ANSWER
            };
            let pass = tool_verified && answer_ok;
            if live && !pass {
                let (front_door_requests, last_status) =
                    front_door_snapshot(upstream, before_front);
                emit_live_failure_diagnostic(
                    live,
                    LiveCaseFailureDiagnostic::ToolRoundtrip {
                        status_completed,
                        ids_ok: trace.ids_ok,
                        probe_answered: trace.probe_answered,
                        probe_calls: trace.probe_calls,
                        unexpected_tool_calls: trace.unexpected_tool_calls,
                        probe_args_ok: trace.probe_args_ok,
                        tool_echo_verified,
                        output_nonempty,
                        measured_usage: measured.is_some(),
                        attempts: settled.len(),
                        front_door_requests,
                        last_status,
                        terminal: trace.status,
                    },
                );
            }
            Ok(CaseExecution::normal(pass, u64::from(pass)))
        }
        LiveCase::StreamCompleted => {
            let thread = session.start_thread(cwd, false, wire_model, false).await?;
            let before = upstream.settlements().len();
            let before_front = upstream.front_door_requests();
            *turns_started += 1;
            let turn = session.turn_start(&thread, LIVE_Q_STREAM_OK).await?;
            let trace = drive_turn(session, &thread, Some(&turn), false).await?;
            let settled = &upstream.settlements()[before..];
            let measured = measured_usage(settled);
            let status_completed = trace.status == Some("completed");
            let output_nonempty = !trace.deltas.is_empty();
            let pass = status_completed
                && trace.ids_ok
                && output_nonempty
                && (!live || measured.is_some());
            if live && !pass {
                let (front_door_requests, last_status) =
                    front_door_snapshot(upstream, before_front);
                emit_live_failure_diagnostic(
                    live,
                    LiveCaseFailureDiagnostic::StreamCompleted {
                        status_completed,
                        ids_ok: trace.ids_ok,
                        output_nonempty,
                        measured_usage: measured.is_some(),
                        attempts: settled.len(),
                        front_door_requests,
                        last_status,
                        terminal: trace.status,
                    },
                );
            }
            Ok(CaseExecution::normal(pass, u64::from(pass)))
        }
        LiveCase::StreamFailure => {
            // #44 真实传输故障（terminal 批次）：先 start_thread 获取 thread，再以
            // (path, thread_id_hash, prompt_hash, min_attempt_seq) 定向 armed 故障缝。
            // 非目标辅助请求/旧重试不得消费票据；必须验证回执出处与同一 attempt_sequence 的
            // Unknown 结算。
            let thread = session.start_thread(cwd, false, wire_model, false).await?;
            let before = upstream.settlements().len();
            let before_front = upstream.front_door_requests();
            let before_forwards = upstream.fault_forwards();
            let expected_thread_hash = sha256_bytes(&thread);
            let expected_prompt_hash = sha256_bytes(LIVE_Q_STREAM_FAIL);
            let ticket = upstream.arm_fault_for(
                FaultMode::FailNext,
                FaultTarget {
                    path: Some(LIVE_CAP_PATH),
                    thread_id_hash: Some(expected_thread_hash),
                    prompt_hash: Some(expected_prompt_hash),
                    min_attempt_seq: Some(before + 1),
                },
            );
            let _disarm = FaultDisarmGuard { upstream, ticket };
            *turns_started += 1;
            let turn = session.turn_start(&thread, LIVE_Q_STREAM_FAIL).await?;
            let expected_turn_hash = sha256_bytes(&turn);
            let trace = drive_turn(session, &thread, Some(&turn), false).await?;
            let settled = &upstream.settlements()[before..];
            let forwards_delta = upstream.fault_forwards().saturating_sub(before_forwards);
            let front_delta = upstream.front_door_requests().saturating_sub(before_front);
            let receipt_ok = upstream.fault_receipt(ticket).is_some_and(|receipt| {
                receipt.mode == FaultMode::FailNext
                    && receipt.stage == FaultStage::ForwardedWithheld
                    && receipt.forwarded
                    && receipt.request_seq.is_some()
                    && receipt.prompt_matched
                    && receipt.thread_id_hash == Some(expected_thread_hash)
                    && receipt.turn_id_hash == Some(expected_turn_hash)
                    && receipt.attempt_sequence.is_some_and(|seq| {
                        settled.iter().any(|row| {
                            row.sequence == seq && row.outcome == SettlementOutcome::Unknown
                        })
                    })
            });
            let unknown = settled
                .iter()
                .any(|row| row.outcome == SettlementOutcome::Unknown);
            let positive_proof =
                forwards_delta >= 1 && front_delta >= 1 && !settled.is_empty() && receipt_ok;
            let status_failed = trace.status == Some("failed");
            let output_empty = trace.deltas.is_empty();
            let pass = status_failed
                && trace.ids_ok
                && trace.denied.is_empty()
                && trace.unexpected_tool_calls == 0
                && output_empty
                && positive_proof;
            if live && !pass {
                let (front_door_requests, last_status) =
                    front_door_snapshot(upstream, before_front);
                emit_live_failure_diagnostic(
                    live,
                    LiveCaseFailureDiagnostic::StreamFailure {
                        status_failed,
                        ids_ok: trace.ids_ok,
                        output_empty,
                        settlement_unknown: unknown,
                        attempts: settled.len(),
                        front_door_requests,
                        last_status,
                        terminal: trace.status,
                    },
                );
            }
            Ok(CaseExecution::normal(pass, 0))
        }
        LiveCase::Recover => {
            // 恢复证据 = 被中断 thread 上后续回合正常完成。同 run 的 cancel
            // thread 优先；跨进程 recover（真实 artifact 的 cancel 必然封批）
            // 用 persisted thread id 经 `thread/resume` 恢复并逐字核对身份。
            let before_all = upstream.settlements().len();
            let before_front = upstream.front_door_requests();
            let thread = match (&threads.cancel_thread, resume_thread) {
                (Some(thread), _) => thread.clone(),
                (None, Some(thread)) => {
                    let resumed = session.resume_thread(thread).await?;
                    if resumed != thread {
                        if live {
                            let (front_door_requests, last_status) =
                                front_door_snapshot(upstream, before_front);
                            emit_live_failure_diagnostic(
                                live,
                                LiveCaseFailureDiagnostic::Recover {
                                    resumed_ok: false,
                                    status_completed: false,
                                    ids_ok: false,
                                    output_nonempty: false,
                                    measured_usage: false,
                                    attempts: upstream.settlements()[before_all..].len(),
                                    front_door_requests,
                                    last_status,
                                    terminal: None,
                                },
                            );
                        }
                        return Ok(CaseExecution::normal(false, 0));
                    }
                    resumed
                }
                (None, None) => return Err(ProbeError::LiveCaseList),
            };
            let before = upstream.settlements().len();
            *turns_started += 1;
            let turn = session.turn_start(&thread, LIVE_Q_RECOVER).await?;
            let trace = drive_turn(session, &thread, Some(&turn), false).await?;
            let settled = &upstream.settlements()[before..];
            let measured = measured_usage(settled);
            let status_completed = trace.status == Some("completed");
            let output_nonempty = !trace.deltas.trim().is_empty();
            let answer_ok = if live {
                live_capability_ok(&trace.deltas, measured.is_some())
            } else {
                trace.deltas == LIVE_SIDECAR_ANSWER
            };
            let pass = status_completed && trace.ids_ok && answer_ok;
            if live && !pass {
                let (front_door_requests, last_status) =
                    front_door_snapshot(upstream, before_front);
                emit_live_failure_diagnostic(
                    live,
                    LiveCaseFailureDiagnostic::Recover {
                        resumed_ok: true,
                        status_completed,
                        ids_ok: trace.ids_ok,
                        output_nonempty,
                        measured_usage: measured.is_some(),
                        attempts: settled.len(),
                        front_door_requests,
                        last_status,
                        terminal: trace.status,
                    },
                );
            }
            Ok(CaseExecution::normal(pass, u64::from(pass)))
        }
        LiveCase::LongHistoryResume => {
            // 真实 artifact 的 thread/resume 需要磁盘 rollout（ephemeral 线程
            // 实测 `no rollout found`）；本 case 用非 ephemeral 线程。
            let before_front = upstream.front_door_requests();
            let thread = session.start_thread(cwd, true, wire_model, true).await?;
            // t1：tool 往返（历史含 fc/fco/reasoning/assistant 五项）。
            let before_t1 = upstream.settlements().len();
            *turns_started += 1;
            let turn = session.turn_start(&thread, LIVE_Q_TOOL).await?;
            let trace = drive_turn(session, &thread, Some(&turn), true).await?;
            let t1_settled = &upstream.settlements()[before_t1..];
            let t1_status_completed = trace.status == Some("completed");
            let t1_probe_answered = trace.probe_answered;
            let t1_probe_calls = trace.probe_calls;
            let t1_tool_echo_verified = tool_result_echo_verified(&trace, t1_settled, upstream);
            let t1_output_nonempty = !trace.deltas.trim().is_empty();
            let t1_measured_usage = measured_usage(t1_settled).is_some();
            let t1_answer_ok = if live {
                live_capability_ok(&trace.deltas, t1_measured_usage)
            } else {
                trace.deltas == LIVE_SIDECAR_ANSWER
            };
            let t1_ok = tool_roundtrip_verified(&trace, t1_settled, upstream) && t1_answer_ok;
            if !t1_ok {
                if live {
                    let (front_door_requests, last_status) =
                        front_door_snapshot(upstream, before_front);
                    emit_live_failure_diagnostic(
                        live,
                        LiveCaseFailureDiagnostic::LongHistoryResume {
                            t1_ok,
                            t1_status_completed,
                            t1_probe_answered,
                            t1_probe_calls,
                            t1_tool_echo_verified,
                            t1_output_nonempty,
                            t1_measured_usage,
                            resumed_ok: false,
                            t2_status_completed: false,
                            t2_ids_ok: false,
                            t2_output_nonempty: false,
                            t2_measured_usage: false,
                            attempts: t1_settled.len(),
                            front_door_requests,
                            last_status,
                            terminal: trace.status,
                        },
                    );
                }
                return Ok(CaseExecution::normal(false, 0));
            }
            // resume 必须回带同一 thread id，再跑一轮（上游验证完整重放）。
            let resumed = session.resume_thread(&thread).await?;
            let resumed_ok = resumed == thread;
            let before_t2 = upstream.settlements().len();
            *turns_started += 1;
            let turn = session.turn_start(&thread, LIVE_Q_HISTORY_NEXT).await?;
            let trace = drive_turn(session, &thread, Some(&turn), false).await?;
            let measured = measured_usage(&upstream.settlements()[before_t2..]);
            let t2_status_completed = trace.status == Some("completed");
            let t2_output_nonempty = !trace.deltas.trim().is_empty();
            let answer_ok = if live {
                live_capability_ok(&trace.deltas, measured.is_some())
            } else {
                trace.deltas == LIVE_SIDECAR_ANSWER
            };
            let pass = resumed_ok
                && t2_status_completed
                && trace.ids_ok
                && trace.denied.is_empty()
                && trace.unexpected_tool_calls == 0
                && answer_ok;
            if live && !pass {
                let (front_door_requests, last_status) =
                    front_door_snapshot(upstream, before_front);
                emit_live_failure_diagnostic(
                    live,
                    LiveCaseFailureDiagnostic::LongHistoryResume {
                        t1_ok,
                        t1_status_completed,
                        t1_probe_answered,
                        t1_probe_calls,
                        t1_tool_echo_verified,
                        t1_output_nonempty,
                        t1_measured_usage,
                        resumed_ok,
                        t2_status_completed,
                        t2_ids_ok: trace.ids_ok,
                        t2_output_nonempty,
                        t2_measured_usage: measured.is_some(),
                        attempts: upstream.settlements()[before_t1..].len(),
                        front_door_requests,
                        last_status,
                        terminal: trace.status,
                    },
                );
            }
            Ok(CaseExecution::normal(pass, 1 + u64::from(pass)))
        }
        LiveCase::ConcurrentThreads => {
            let before_front = upstream.front_door_requests();
            let thread_a = session.start_thread(cwd, false, wire_model, false).await?;
            let thread_b = session.start_thread(cwd, false, wire_model, false).await?;
            let before = upstream.settlements().len();
            *turns_started += 1;
            let turn_a = session.turn_start(&thread_a, LIVE_Q_CONCURRENT_A).await?;
            *turns_started += 1;
            let turn_b = session.turn_start(&thread_b, LIVE_Q_CONCURRENT_B).await?;
            // 双回合事件交错：严格按 `(thread_a, turn_a)` / `(thread_b, turn_b)` 绑定，
            // 忽略其它线程或过期 `turn_id` 的迟到事件，绝不误判终局或串扰输出。
            let deadline = tokio::time::Instant::now() + TURN_DEADLINE;
            let mut done_a = false;
            let mut done_b = false;
            let mut ids_ok = true;
            let mut answer_a = false;
            let mut answer_b = false;
            let mut status_a: Option<&'static str> = None;
            let mut status_b: Option<&'static str> = None;
            loop {
                if done_a && done_b {
                    break;
                }
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    return Err(ProbeError::TimedOut);
                }
                let event = match tokio::time::timeout(remaining, session.next_event()).await {
                    Ok(Ok(event)) => event,
                    Ok(Err(code)) => return Err(code),
                    Err(_) => return Err(ProbeError::TimedOut),
                };
                match event {
                    RpcEvent::TurnCompleted {
                        thread_id,
                        turn_id,
                        status,
                        ..
                    } if thread_id == thread_a && turn_id == turn_a => {
                        ids_ok &= status == "completed";
                        status_a = Some(status);
                        done_a = true;
                    }
                    RpcEvent::TurnCompleted {
                        thread_id,
                        turn_id,
                        status,
                        ..
                    } if thread_id == thread_b && turn_id == turn_b => {
                        ids_ok &= status == "completed";
                        status_b = Some(status);
                        done_b = true;
                    }
                    RpcEvent::TurnStarted { .. } => {}
                    RpcEvent::AgentMessageDelta {
                        thread_id,
                        turn_id,
                        delta,
                        ..
                    } => {
                        if thread_id == thread_a && turn_id == turn_a {
                            answer_a |= !delta.0.trim().is_empty();
                        } else if thread_id == thread_b && turn_id == turn_b {
                            answer_b |= !delta.0.trim().is_empty();
                        }
                    }
                    RpcEvent::RequestDenied { .. } => ids_ok = false,
                    _ => {}
                }
            }
            let settled = &upstream.settlements()[before..];
            let measured = measured_attempts(settled);
            let seqs_a = measured_sequences_for_turn(&thread_a, &turn_a, settled, upstream);
            let seqs_b = measured_sequences_for_turn(&thread_b, &turn_b, settled, upstream);
            let measured_a = seqs_a.len();
            let measured_b = seqs_b.len();
            let per_thread_measured_ok = thread_a != thread_b
                && measured_a == 1
                && measured_b == 1
                && seqs_a[0] != seqs_b[0]
                && measured == 2;
            // #9：两个并发线程必须身份互斥、均真实完成、各自非空输出，并在本窗口内分别归属
            // 恰好 1 次不同的 2xx Measured 上游结算（总 Measured == 2，绝不把 A×2+B×0 误判为 PASS）。
            let pass = ids_ok && answer_a && answer_b && per_thread_measured_ok;
            if live && !pass {
                let (front_door_requests, last_status) =
                    front_door_snapshot(upstream, before_front);
                emit_live_failure_diagnostic(
                    live,
                    LiveCaseFailureDiagnostic::ConcurrentThreads {
                        ids_ok,
                        done_a,
                        done_b,
                        answer_a,
                        answer_b,
                        measured_a,
                        measured_b,
                        measured_attempts: measured,
                        attempts: settled.len(),
                        front_door_requests,
                        last_status,
                        terminal_a: status_a,
                        terminal_b: status_b,
                    },
                );
            }
            let completed_turns =
                u64::from(status_a == Some("completed")) + u64::from(status_b == Some("completed"));
            Ok(CaseExecution::normal(pass, completed_turns))
        }
        LiveCase::ReasoningSameRoute => {
            // 复用 tool case 的 thread：其终局已签发 rs_live reasoning；
            // 本回合请求必须逐字回带（fixture 计数 + 泄漏闸 + 绑定到本 (thread, turn)
            // 的单次 Measured 2xx 转发记录是实测证据）。
            let thread = match &threads.tool_thread {
                Some(thread) => thread.clone(),
                None => return Err(ProbeError::LiveCaseList),
            };
            let before = upstream.settlements().len();
            *turns_started += 1;
            let turn = if live {
                session
                    .turn_start_with_effort(&thread, LIVE_Q_REASON_REPLAY, LIVE_REASONING_EFFORT)
                    .await?
            } else {
                session.turn_start(&thread, LIVE_Q_REASON_REPLAY).await?
            };
            let trace = drive_turn(session, &thread, Some(&turn), false).await?;
            let settled = &upstream.settlements()[before..];
            let evidence = reasoning_replay_evidence(&thread, &turn, settled, upstream);
            if live {
                eprintln!(
                    "DIAGNOSTIC {}: live reasoning evidence tool_turn={} request={} projected={} \
                     effort_high={} tool_effort_high={} correlated={}",
                    case.case_id(),
                    threads.tool_reasoning_items,
                    evidence.request_reasoning_items,
                    trace.reasoning_items,
                    evidence.request_effort_high,
                    threads.tool_effort_high,
                    evidence.correlated_replay_verified
                );
            }
            let answer_ok = if live {
                threads.tool_reasoning_items > 0
                    && trace.reasoning_items > 0
                    && evidence.correlated_replay_verified
                    && live_capability_ok(&trace.deltas, evidence.correlated_replay_verified)
            } else {
                trace.deltas == LIVE_SIDECAR_ANSWER
            };
            let pass = trace.status == Some("completed") && trace.ids_ok && answer_ok;
            Ok(CaseExecution::normal(pass, u64::from(pass)))
        }
        LiveCase::Cancel => {
            // 持久线程：中断后的 rollout 供跨进程 recover 的 thread/resume 使用
            // （ephemeral 线程没有 rollout，实测无法 resume）。
            let before = upstream.settlements().len();
            let before_front = upstream.front_door_requests();
            let thread = session.start_thread(cwd, false, wire_model, true).await?;
            *turns_started += 1;
            let turn = session.turn_start(&thread, LIVE_Q_CANCEL).await?;
            // 仅对本 `(thread, turn)` 的首帧 delta 触发 interrupt，且仅凭本 `(thread, turn)`
            // 的 `TurnCompleted` 终止等待（忽略其它线程/过期 turn 的迟到事件）。
            let deadline = tokio::time::Instant::now() + TURN_DEADLINE;
            let require_local_drop = matches!(kind, RunKind::Live | RunKind::RealBinary);
            let mut active_attempt = None;
            let mut interrupted = false;
            let status: Option<&'static str>;
            loop {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    return Err(ProbeError::TimedOut);
                }
                let event = match tokio::time::timeout(remaining, session.next_event()).await {
                    Ok(Ok(event)) => event,
                    Ok(Err(code)) => return Err(code),
                    Err(_) => return Err(ProbeError::TimedOut),
                };
                match event {
                    RpcEvent::AgentMessageDelta {
                        thread_id: seen_thread,
                        turn_id: seen_turn,
                        ..
                    } if !interrupted && seen_thread == thread && seen_turn == turn => {
                        active_attempt =
                            find_streaming_cancel_attempt(upstream, before, &thread, &turn);
                        tokio::time::timeout_at(deadline, session.turn_interrupt(&thread, &turn))
                            .await
                            .map_err(|_| ProbeError::TimedOut)??;
                        interrupted = true;
                    }
                    RpcEvent::TurnCompleted {
                        thread_id: seen_thread,
                        turn_id: seen_turn,
                        status: seen_status,
                        ..
                    } if seen_thread == thread && seen_turn == turn => {
                        status = Some(seen_status);
                        break;
                    }
                    RpcEvent::RequestDenied { .. } => {
                        if live {
                            let (front_door_requests, last_status) =
                                front_door_snapshot(upstream, before_front);
                            emit_live_failure_diagnostic(
                                live,
                                LiveCaseFailureDiagnostic::Cancel {
                                    interrupted,
                                    status_interrupted: false,
                                    request_denied: true,
                                    attempts: upstream.settlements()[before..].len(),
                                    front_door_requests,
                                    last_status,
                                    terminal: None,
                                },
                            );
                        }
                        return Ok(CaseExecution::normal(false, 0));
                    }
                    _ => {}
                }
            }
            let status_interrupted = status == Some("interrupted");
            let mut evidence = CancellationEvidence::default();
            if interrupted && status_interrupted {
                if let Some(sequence) = active_attempt {
                    evidence = collect_cancel_evidence(upstream, sequence, deadline).await;
                }
            }
            threads.cancel_evidence = Some(evidence);
            let pass = interrupted
                && status_interrupted
                && (!require_local_drop || evidence.local_relay_drop == CancellationProof::Proven);
            if pass {
                threads.cancel_thread = Some(thread);
            } else if live {
                let (front_door_requests, last_status) =
                    front_door_snapshot(upstream, before_front);
                emit_live_failure_diagnostic(
                    live,
                    LiveCaseFailureDiagnostic::Cancel {
                        interrupted,
                        status_interrupted,
                        request_denied: false,
                        attempts: upstream.settlements()[before..].len(),
                        front_door_requests,
                        last_status,
                        terminal: status,
                    },
                );
            }
            Ok(CaseExecution::normal(pass, 0))
        }
        LiveCase::StreamTruncated => {
            // #44 真实传输截断（terminal 批次）：先 start_thread 获取 thread，再以
            // (path, thread_id_hash, prompt_hash, min_attempt_seq) 定向 armed 故障缝。
            // 仅目标 2xx 响应首帧截半后断开才记 `ForwardedTruncated`；端到端核验
            // thread/turn/prompt/attempt_sequence 与同一序号的 Unknown 结算。
            let thread = session.start_thread(cwd, false, wire_model, false).await?;
            let before = upstream.settlements().len();
            let before_front = upstream.front_door_requests();
            let before_forwards = upstream.fault_forwards();
            let expected_thread_hash = sha256_bytes(&thread);
            let expected_prompt_hash = sha256_bytes(LIVE_Q_STREAM_CUT);
            let ticket = upstream.arm_fault_for(
                FaultMode::TruncateNext,
                FaultTarget {
                    path: Some(LIVE_CAP_PATH),
                    thread_id_hash: Some(expected_thread_hash),
                    prompt_hash: Some(expected_prompt_hash),
                    min_attempt_seq: Some(before + 1),
                },
            );
            let _disarm = FaultDisarmGuard { upstream, ticket };
            *turns_started += 1;
            let turn = session.turn_start(&thread, LIVE_Q_STREAM_CUT).await?;
            let expected_turn_hash = sha256_bytes(&turn);
            let trace = drive_turn(session, &thread, Some(&turn), false).await?;
            let settled = &upstream.settlements()[before..];
            let forwards_delta = upstream.fault_forwards().saturating_sub(before_forwards);
            let front_delta = upstream.front_door_requests().saturating_sub(before_front);
            let receipt_ok = upstream.fault_receipt(ticket).is_some_and(|receipt| {
                receipt.mode == FaultMode::TruncateNext
                    && receipt.stage == FaultStage::ForwardedTruncated
                    && receipt.forwarded
                    && receipt.request_seq.is_some()
                    && receipt.prompt_matched
                    && receipt.thread_id_hash == Some(expected_thread_hash)
                    && receipt.turn_id_hash == Some(expected_turn_hash)
                    && receipt.attempt_sequence.is_some_and(|seq| {
                        settled.iter().any(|row| {
                            row.sequence == seq && row.outcome == SettlementOutcome::Unknown
                        })
                    })
            });
            let unknown = settled
                .iter()
                .any(|row| row.outcome == SettlementOutcome::Unknown);
            let positive_proof =
                forwards_delta >= 1 && front_delta >= 1 && !settled.is_empty() && receipt_ok;
            let status_terminal_ok = matches!(trace.status, Some("failed" | "interrupted"));
            let request_denied = !trace.denied.is_empty();
            let pass = status_terminal_ok
                && trace.ids_ok
                && !request_denied
                && trace.unexpected_tool_calls == 0
                && positive_proof;
            if live && !pass {
                let (front_door_requests, last_status) =
                    front_door_snapshot(upstream, before_front);
                emit_live_failure_diagnostic(
                    live,
                    LiveCaseFailureDiagnostic::StreamTruncated {
                        status_terminal_ok,
                        ids_ok: trace.ids_ok,
                        settlement_unknown: unknown,
                        request_denied,
                        attempts: settled.len(),
                        front_door_requests,
                        last_status,
                        terminal: trace.status,
                    },
                );
            }
            Ok(CaseExecution::normal(pass, 0))
        }
        LiveCase::Compact => {
            let thread = session.start_thread(cwd, false, wire_model, false).await?;
            let before = upstream.settlements().len();
            let before_front = upstream.front_door_requests();
            *turns_started += 1;
            session.compact(&thread).await?;
            // 真实等待 compaction 终局：turn/completed completed + 观察到
            // contextCompaction item + 本回合 tokenUsage；usage 由本 case
            // 归属的结算行实测（Measured），不能 RPC Ok 就 PASS。
            let trace = drive_turn(session, &thread, None, false).await?;
            let settled = &upstream.settlements()[before..];
            let measured = measured_usage(settled);
            let status_completed = trace.status == Some("completed");
            let pass = status_completed
                && trace.ids_ok
                && trace.context_compaction
                && measured.is_some()
                && trace.usage.is_some();
            if live && !pass {
                let (front_door_requests, last_status) =
                    front_door_snapshot(upstream, before_front);
                emit_live_failure_diagnostic(
                    live,
                    LiveCaseFailureDiagnostic::Compact {
                        status_completed,
                        ids_ok: trace.ids_ok,
                        context_compaction: trace.context_compaction,
                        measured_usage: measured.is_some(),
                        trace_usage: trace.usage.is_some(),
                        attempts: settled.len(),
                        front_door_requests,
                        last_status,
                        terminal: trace.status,
                    },
                );
            }
            Ok(CaseExecution::normal(pass, u64::from(pass)))
        }
        LiveCase::CompactRejected => {
            // #45 负向变体：仅在收到明确的 `MethodNotFound` / `ExplicitUnsupported` RPC 回执
            // 且确认零上游（settlements / front_door / fault_forwards 均无增量）时退回预扣回合
            // 并判 PASS；内部错误/非明确拒绝/已触达上游判 FAIL；超时/断连/畸形帧等未知发送态
            // 判 BLOCKED 并保留预扣回合 + 强制封批。
            let before = upstream.settlements().len();
            let before_front = upstream.front_door_requests();
            let before_forwards = upstream.fault_forwards();
            let thread = session.start_thread(cwd, false, wire_model, false).await?;
            *turns_started += 1;
            let result = session.compact_detailed(&thread).await;
            let zero_upstream = upstream.settlements().len() == before
                && upstream.front_door_requests() == before_front
                && upstream.fault_forwards() == before_forwards;
            match result {
                Err(DetailedRpcError::Rpc(
                    RpcErrorClass::MethodNotFound | RpcErrorClass::ExplicitUnsupported { .. },
                )) if zero_upstream => {
                    *turns_started -= 1;
                    Ok(CaseExecution::normal(true, 0))
                }
                Err(DetailedRpcError::Rpc(_)) => Ok(CaseExecution {
                    outcome: Outcome::Fail,
                    turns_completed: 0,
                    force_close_batch: !zero_upstream,
                }),
                Ok(_) => Ok(CaseExecution {
                    outcome: Outcome::Fail,
                    turns_completed: 0,
                    force_close_batch: true,
                }),
                Err(DetailedRpcError::Transport(_)) => Ok(CaseExecution::blocked(true)),
            }
        }
        LiveCase::Image => {
            let thread = session.start_thread(cwd, false, wire_model, false).await?;
            let before = upstream.settlements().len();
            let before_front = upstream.front_door_requests();
            *turns_started += 1;
            let turn = session.turn_start_image(&thread, LIVE_Q_IMAGE).await?;
            let trace = drive_turn(session, &thread, Some(&turn), false).await?;
            let settled = &upstream.settlements()[before..];
            let measured = measured_usage(settled);
            let status_completed = trace.status == Some("completed");
            let output_nonempty = !trace.deltas.trim().is_empty();
            let trace_usage_ok = trace.usage.is_some_and(|(input, output)| {
                input > 0 && output > 0 && output <= LIVE_OUTPUT_CAP
            });
            let answer_ok = if live {
                live_capability_ok(&trace.deltas, measured.is_some())
            } else {
                trace.deltas == LIVE_SIDECAR_ANSWER && measured.is_some()
            };
            let image_forwarded = image_payload_verified(&thread, &turn, settled, upstream);
            let pass = status_completed
                && trace.ids_ok
                && trace.denied.is_empty()
                && trace.unexpected_tool_calls == 0
                && trace_usage_ok
                && answer_ok
                && image_forwarded;
            if live && !pass {
                let (front_door_requests, last_status) =
                    front_door_snapshot(upstream, before_front);
                emit_live_failure_diagnostic(
                    live,
                    LiveCaseFailureDiagnostic::Image {
                        status_completed,
                        ids_ok: trace.ids_ok,
                        output_nonempty,
                        image_forwarded,
                        measured_usage: measured.is_some(),
                        trace_usage_ok,
                        attempts: settled.len(),
                        front_door_requests,
                        last_status,
                        terminal: trace.status,
                    },
                );
            }
            Ok(CaseExecution::normal(pass, u64::from(pass)))
        }
        LiveCase::ImageRejected => {
            // #45 负向变体：ImageRejected 调用的是 `turn/start`，裸 `-32601 MethodNotFound`
            // 不得算 image 能力被拒；仅 `ExplicitUnsupported` + 零上游可退回预扣回合并判 PASS。
            let before = upstream.settlements().len();
            let before_front = upstream.front_door_requests();
            let before_forwards = upstream.fault_forwards();
            let thread = session.start_thread(cwd, false, wire_model, false).await?;
            *turns_started += 1;
            let result = session
                .turn_start_image_detailed(&thread, LIVE_Q_IMAGE)
                .await;
            let zero_upstream = upstream.settlements().len() == before
                && upstream.front_door_requests() == before_front
                && upstream.fault_forwards() == before_forwards;
            match result {
                Err(DetailedRpcError::Rpc(RpcErrorClass::ExplicitUnsupported { .. }))
                    if zero_upstream =>
                {
                    *turns_started -= 1;
                    Ok(CaseExecution::normal(true, 0))
                }
                Err(DetailedRpcError::Rpc(_)) => Ok(CaseExecution {
                    outcome: Outcome::Fail,
                    turns_completed: 0,
                    force_close_batch: !zero_upstream,
                }),
                Ok(_) => Ok(CaseExecution {
                    outcome: Outcome::Fail,
                    turns_completed: 0,
                    force_close_batch: true,
                }),
                Err(DetailedRpcError::Transport(_)) => Ok(CaseExecution::blocked(true)),
            }
        }
    }
}

// ─── 合成验证（同一引擎代码路径；证据来源恒为 synthetic） ─────────────────────

#[cfg(test)]
mod tests {
    #[cfg(target_os = "macos")]
    use std::collections::HashMap;
    use std::collections::HashSet;
    use std::sync::{Arc, Mutex as StdMutex};

    #[cfg(target_os = "macos")]
    use serde_json::{json, Value};
    #[cfg(target_os = "macos")]
    use tokio::io::{duplex, AsyncReadExt, AsyncWriteExt, DuplexStream};
    #[cfg(target_os = "macos")]
    use tokio::sync::{mpsc, oneshot, watch};

    use super::*;
    #[cfg(target_os = "macos")]
    use crate::codex_qualification::gateway_fixture::{
        self, GatewayFixture, PublicRoute, ALIAS, MODEL, SIDECAR_TOOL,
    };
    #[cfg(target_os = "macos")]
    use crate::gateway::consumer_capability as capability;
    use crate::gateway::qualification_budget::{
        LiveUnitPrice, QualificationBudget, Rejection, SyntheticWire,
    };
    #[cfg(target_os = "macos")]
    use crate::net::proxy_test_support::ProxyRuntimeTestGuard;

    #[test]
    fn single_turn_diagnostic_line_is_fixed_and_zero_content() {
        let counts = [1usize, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        assert_eq!(
            single_turn_diagnostic_line(false, true, true, false, "failed", 2, 200, 200, &counts),
            "DIAGNOSTIC model_single_turn status_completed=false ids_ok=true \
             output_nonempty=true measured_usage=false terminal=failed front_door_requests=2 \
             last_status=200 first_status=200 status_200=1 status_400=0 status_401=0 \
             status_403=0 status_404=0 status_429=0 status_500=0 status_502=0 status_503=0 \
             status_other=0"
        );
        let counts = [0usize, 1, 0, 0, 0, 0, 0, 0, 0, 0];
        assert_eq!(
            single_turn_diagnostic_line(
                true,
                false,
                false,
                true,
                "completed",
                1,
                400,
                400,
                &counts
            ),
            "DIAGNOSTIC model_single_turn status_completed=true ids_ok=false \
             output_nonempty=false measured_usage=true terminal=completed front_door_requests=1 \
             last_status=400 first_status=400 status_200=0 status_400=1 status_401=0 \
             status_403=0 status_404=0 status_429=0 status_500=0 status_502=0 status_503=0 \
             status_other=0"
        );
        // Task 5G：422/504 不是固定桶，仍折叠进 other；诊断行只补数值状态，
        // 不改变桶、计数或 PASS 条件。Task 5H：first_status 独立于 last。
        let other = [0usize, 0, 0, 0, 0, 0, 0, 0, 0, 1];
        assert_eq!(
            single_turn_diagnostic_line(
                false,
                true,
                false,
                false,
                "inProgress",
                3,
                422,
                422,
                &other
            ),
            "DIAGNOSTIC model_single_turn status_completed=false ids_ok=true \
             output_nonempty=false measured_usage=false terminal=inProgress \
             front_door_requests=3 last_status=422 first_status=422 status_200=0 status_400=0 \
             status_401=0 status_403=0 status_404=0 status_429=0 status_500=0 status_502=0 \
             status_503=0 status_other=1"
        );
        assert_eq!(
            single_turn_diagnostic_line(false, true, false, false, "failed", 1, 504, 504, &other),
            "DIAGNOSTIC model_single_turn status_completed=false ids_ok=true \
             output_nonempty=false measured_usage=false terminal=failed \
             front_door_requests=1 last_status=504 first_status=504 status_200=0 status_400=0 \
             status_401=0 status_403=0 status_404=0 status_429=0 status_500=0 status_502=0 \
             status_503=0 status_other=1"
        );
        let zero = [0usize; 10];
        assert_eq!(
            single_turn_diagnostic_line(false, false, false, false, "unknown", 1, 0, 0, &zero),
            "DIAGNOSTIC model_single_turn status_completed=false ids_ok=false \
             output_nonempty=false measured_usage=false terminal=unknown \
             front_door_requests=1 last_status=0 first_status=0 status_200=0 status_400=0 \
             status_401=0 status_403=0 status_404=0 status_429=0 status_500=0 status_502=0 \
             status_503=0 status_other=0"
        );
        // Task 5H 的目标形态：第一次真实响应 422，随后 25 次本地 503。
        let mut mixed = [0usize; 10];
        mixed[8] = 25;
        mixed[9] = 1;
        assert_eq!(
            single_turn_diagnostic_line(false, true, true, false, "failed", 26, 503, 422, &mixed),
            "DIAGNOSTIC model_single_turn status_completed=false ids_ok=true \
             output_nonempty=true measured_usage=false terminal=failed front_door_requests=26 \
             last_status=503 first_status=422 status_200=0 status_400=0 status_401=0 \
             status_403=0 status_404=0 status_429=0 status_500=0 status_502=0 status_503=25 \
             status_other=1"
        );
        for line in [
            single_turn_diagnostic_line(false, false, false, false, "unknown", 0, 0, 0, &zero),
            single_turn_diagnostic_line(true, true, true, true, "completed", 3, 503, 200, &zero),
        ] {
            assert_eq!(line.matches('=').count(), 18);
            for forbidden in [
                "thread=",
                "turn_id=",
                "response_id=",
                "deltas=",
                "content=",
                "body=",
                "header=",
            ] {
                assert!(
                    !line.contains(forbidden),
                    "{line} must not contain {forbidden}"
                );
            }
        }
    }

    #[test]
    fn live_case_failure_diagnostic_line_is_fixed_and_zero_content() {
        let cases = [
            (
                LiveCaseFailureDiagnostic::ToolRoundtrip {
                    status_completed: true,
                    ids_ok: true,
                    probe_answered: false,
                    probe_calls: 0,
                    unexpected_tool_calls: 0,
                    probe_args_ok: false,
                    tool_echo_verified: false,
                    output_nonempty: true,
                    measured_usage: false,
                    attempts: 2,
                    front_door_requests: 2,
                    last_status: 200,
                    terminal: Some("completed"),
                },
                "DIAGNOSTIC model_tool_roundtrip status_completed=true ids_ok=true \
                 probe_answered=false probe_calls=0 unexpected_tool_calls=0 probe_args_ok=false \
                 tool_echo_verified=false output_nonempty=true measured_usage=false attempts=2 \
                 front_door_requests=2 last_status=200 terminal=completed",
            ),
            (
                LiveCaseFailureDiagnostic::StreamCompleted {
                    status_completed: false,
                    ids_ok: true,
                    output_nonempty: false,
                    measured_usage: false,
                    attempts: 1,
                    front_door_requests: 1,
                    last_status: 502,
                    terminal: Some("failed"),
                },
                "DIAGNOSTIC model_stream_completed status_completed=false ids_ok=true \
                 output_nonempty=false measured_usage=false attempts=1 \
                 front_door_requests=1 last_status=502 terminal=failed",
            ),
            (
                LiveCaseFailureDiagnostic::LongHistoryResume {
                    t1_ok: true,
                    t1_status_completed: true,
                    t1_probe_answered: true,
                    t1_probe_calls: 1,
                    t1_tool_echo_verified: true,
                    t1_output_nonempty: true,
                    t1_measured_usage: true,
                    resumed_ok: true,
                    t2_status_completed: false,
                    t2_ids_ok: true,
                    t2_output_nonempty: true,
                    t2_measured_usage: false,
                    attempts: 3,
                    front_door_requests: 3,
                    last_status: 503,
                    terminal: Some("failed"),
                },
                "DIAGNOSTIC model_long_history_resume t1_ok=true t1_status_completed=true \
                 t1_probe_answered=true t1_probe_calls=1 t1_tool_echo_verified=true \
                 t1_output_nonempty=true t1_measured_usage=true \
                 resumed_ok=true t2_status_completed=false t2_ids_ok=true \
                 t2_output_nonempty=true t2_measured_usage=false attempts=3 \
                 front_door_requests=3 last_status=503 terminal=failed",
            ),
            (
                LiveCaseFailureDiagnostic::ConcurrentThreads {
                    ids_ok: true,
                    done_a: true,
                    done_b: true,
                    answer_a: true,
                    answer_b: true,
                    measured_a: 2,
                    measured_b: 0,
                    measured_attempts: 3,
                    attempts: 3,
                    front_door_requests: 3,
                    last_status: 200,
                    terminal_a: Some("completed"),
                    terminal_b: Some("TOP SECRET"),
                },
                "DIAGNOSTIC model_concurrent_threads ids_ok=true done_a=true done_b=true \
                 answer_a=true answer_b=true measured_a=2 measured_b=0 measured_attempts=3 \
                 attempts=3 front_door_requests=3 last_status=200 terminal_a=completed \
                 terminal_b=other",
            ),
            (
                LiveCaseFailureDiagnostic::Compact {
                    status_completed: true,
                    ids_ok: true,
                    context_compaction: false,
                    measured_usage: true,
                    trace_usage: false,
                    attempts: 1,
                    front_door_requests: 1,
                    last_status: 200,
                    terminal: Some("completed"),
                },
                "DIAGNOSTIC model_compact status_completed=true ids_ok=true \
                 context_compaction=false measured_usage=true trace_usage=false attempts=1 \
                 front_door_requests=1 last_status=200 terminal=completed",
            ),
            (
                LiveCaseFailureDiagnostic::Image {
                    status_completed: true,
                    ids_ok: true,
                    output_nonempty: false,
                    image_forwarded: false,
                    measured_usage: false,
                    trace_usage_ok: false,
                    attempts: 1,
                    front_door_requests: 0,
                    last_status: 422,
                    terminal: None,
                },
                "DIAGNOSTIC model_image status_completed=true ids_ok=true \
                 output_nonempty=false image_forwarded=false \
                 measured_usage=false trace_usage_ok=false attempts=1 \
                 front_door_requests=0 last_status=0 terminal=unknown",
            ),
            (
                LiveCaseFailureDiagnostic::Cancel {
                    interrupted: true,
                    status_interrupted: false,
                    request_denied: false,
                    attempts: 1,
                    front_door_requests: 1,
                    last_status: 200,
                    terminal: Some("completed"),
                },
                "DIAGNOSTIC model_cancel interrupted=true status_interrupted=false \
                 request_denied=false attempts=1 front_door_requests=1 last_status=200 \
                 terminal=completed",
            ),
            (
                LiveCaseFailureDiagnostic::Recover {
                    resumed_ok: false,
                    status_completed: false,
                    ids_ok: false,
                    output_nonempty: false,
                    measured_usage: false,
                    attempts: 0,
                    front_door_requests: 0,
                    last_status: 500,
                    terminal: None,
                },
                "DIAGNOSTIC model_recover resumed_ok=false status_completed=false ids_ok=false \
                 output_nonempty=false measured_usage=false attempts=0 \
                 front_door_requests=0 last_status=0 terminal=unknown",
            ),
            (
                LiveCaseFailureDiagnostic::StreamFailure {
                    status_failed: false,
                    ids_ok: true,
                    output_empty: false,
                    settlement_unknown: true,
                    attempts: 1,
                    front_door_requests: 1,
                    last_status: 502,
                    terminal: Some("completed"),
                },
                "DIAGNOSTIC model_stream_failure status_failed=false ids_ok=true \
                 output_empty=false settlement_unknown=true attempts=1 \
                 front_door_requests=1 last_status=502 terminal=completed",
            ),
            (
                LiveCaseFailureDiagnostic::StreamTruncated {
                    status_terminal_ok: false,
                    ids_ok: true,
                    settlement_unknown: false,
                    request_denied: true,
                    attempts: 1,
                    front_door_requests: 1,
                    last_status: 999,
                    terminal: Some("inProgress"),
                },
                "DIAGNOSTIC model_stream_truncated status_terminal_ok=false ids_ok=true \
                 settlement_unknown=false request_denied=true attempts=1 \
                 front_door_requests=1 last_status=0 terminal=inProgress",
            ),
        ];

        for (diag, expected) in cases {
            let line = live_case_failure_diagnostic_line(diag);
            assert_eq!(line, expected);
            for forbidden in [
                "TOP SECRET",
                "thread=",
                "turn_id=",
                "response_id=",
                "deltas=",
                "content=",
                "body=",
                "header=",
                "url=",
                "id=",
            ] {
                assert!(
                    !line.contains(forbidden),
                    "{line} must not contain {forbidden}"
                );
            }
        }
    }

    #[test]
    fn live_probe_prompts_are_distinct_and_forbid_tools() {
        let non_tool = [
            LIVE_Q_SINGLE,
            LIVE_Q_STREAM_OK,
            LIVE_Q_STREAM_FAIL,
            LIVE_Q_STREAM_CUT,
            LIVE_Q_HISTORY_NEXT,
            LIVE_Q_CANCEL,
            LIVE_Q_RECOVER,
            LIVE_Q_CONCURRENT_A,
            LIVE_Q_CONCURRENT_B,
            LIVE_Q_REASON_REPLAY,
            LIVE_Q_IMAGE,
        ];
        let unique: HashSet<&str> = non_tool
            .iter()
            .copied()
            .chain(std::iter::once(LIVE_Q_TOOL))
            .collect();
        assert_eq!(unique.len(), 12, "all 12 LIVE_Q_* prompts must be unique");
        for prompt in non_tool {
            assert!(
                prompt.ends_with("Do not call any tools."),
                "{prompt:?} must explicitly forbid tool calls"
            );
        }
        assert!(LIVE_Q_TOOL.contains("kaya_probe_function"));
    }

    /// Task 5N：compaction 交接摘要需要 >= 2048 output cap，tool 首回合需要
    /// 最小推理前置步骤以产出历史 reasoning item 供同 route 回带。
    #[test]
    fn live_output_cap_and_tool_prompt_support_compaction_and_reasoning() {
        let cap = std::hint::black_box(LIVE_OUTPUT_CAP);
        assert!(
            cap >= 2048 && cap <= 4096,
            "LIVE_OUTPUT_CAP ({cap}) must be within 2048..=4096"
        );
        let tool_prompt = std::hint::black_box(LIVE_Q_TOOL);
        for required in [
            "17 * 23",
            "kaya_probe_function",
            r#"{"word":"sample"}"#,
            "Do not call any other tool.",
        ] {
            assert!(
                tool_prompt.contains(required),
                "LIVE_Q_TOOL must contain {required:?}"
            );
        }
        let all_prompts = [
            LIVE_Q_SINGLE,
            LIVE_Q_TOOL,
            LIVE_Q_STREAM_OK,
            LIVE_Q_STREAM_FAIL,
            LIVE_Q_STREAM_CUT,
            LIVE_Q_HISTORY_NEXT,
            LIVE_Q_CANCEL,
            LIVE_Q_RECOVER,
            LIVE_Q_CONCURRENT_A,
            LIVE_Q_CONCURRENT_B,
            LIVE_Q_REASON_REPLAY,
            LIVE_Q_IMAGE,
        ];
        let unique: HashSet<&str> = all_prompts.into_iter().collect();
        assert_eq!(unique.len(), 12, "all 12 LIVE_Q_* prompts must be distinct");
    }

    /// Task 5G：前门记录每个精确 Responses POST 响应的数值 HTTP status；
    /// 进入前门但尚未响应（或永无响应）记为 0。既有状态桶语义不变。
    #[test]
    fn front_door_last_status_tracks_numeric_status_and_records_zero_without_response() {
        let shape = LiveRequestShape::default();
        assert_eq!(shape.last_front_door_status(), 0);

        let ticket = shape.note_front_door_request();
        assert_eq!(
            shape.last_front_door_status(),
            0,
            "entering the front door without a response must read as 0"
        );
        shape.note_front_door_status(ticket, 200);
        assert_eq!(shape.last_front_door_status(), 200);

        for status in [422u16, 504u16] {
            let ticket = shape.note_front_door_request();
            assert_eq!(
                shape.last_front_door_status(),
                0,
                "a new front-door request must not inherit the previous status"
            );
            shape.note_front_door_status(ticket, status);
            assert_eq!(shape.last_front_door_status(), usize::from(status));
        }

        let _ = shape.note_front_door_request();
        assert_eq!(
            shape.last_front_door_status(),
            0,
            "a request that never responds must read as 0"
        );

        // 既有状态桶不变：200 进 200 桶；422/504 仍折叠进 other 桶。
        let counts = shape.front_door_status_counts();
        assert_eq!(counts[0], 1);
        assert_eq!(counts[9], 2);
        assert_eq!(counts.iter().sum::<usize>(), 3);
        assert_eq!(shape.front_door_requests(), 4);
    }

    /// Task 5H：first_status 只记本回合第一次前门请求的响应，后续 503
    /// 不得覆盖；无请求 / 第一次无响应为 0；新回合可重新捕获。
    #[test]
    fn first_front_door_status_survives_later_503s() {
        let shape = LiveRequestShape::default();
        shape.begin_first_front_door_capture();
        let first = shape.note_front_door_request();
        let retry = shape.note_front_door_request();
        shape.note_front_door_status(first, 422);
        shape.note_front_door_status(retry, 503);
        assert_eq!(shape.first_front_door_status(), 422);
        assert_eq!(shape.last_front_door_status(), 503);
        let counts = shape.front_door_status_counts();
        assert_eq!(counts[9], 1, "422 stays in the other bucket");
        assert_eq!(counts[8], 1, "503 keeps its fixed bucket");

        // 无请求：回合起点后没有任何前门请求。
        shape.begin_first_front_door_capture();
        assert_eq!(shape.first_front_door_status(), 0);

        // 第一次请求没有响应：后续第二次请求的 503 不得冒充 first。
        let first = shape.note_front_door_request();
        let second = shape.note_front_door_request();
        shape.note_front_door_status(second, 503);
        assert_eq!(shape.first_front_door_status(), 0);
        assert_eq!(shape.last_front_door_status(), 503);
        let _ = first;

        // 新回合重新捕获。
        shape.begin_first_front_door_capture();
        let only = shape.note_front_door_request();
        shape.note_front_door_status(only, 200);
        assert_eq!(shape.first_front_door_status(), 200);
    }

    /// Task 5H：`first_status` 只用本回合的前门请求差值归因 —— 本回合没有
    /// 前门请求时不得沿用上一回合的陈旧状态；输出域只允许 0 或 100..=599。
    #[test]
    fn single_turn_first_status_is_attributed_to_the_turn_delta() {
        assert_eq!(turn_first_front_door_status(0, 422), 0);
        assert_eq!(turn_first_front_door_status(1, 422), 422);
        assert_eq!(turn_first_front_door_status(2, 200), 200);
        assert_eq!(turn_first_front_door_status(1, 0), 0);
        for invalid in [1usize, 99, 600, 65_535] {
            assert_eq!(turn_first_front_door_status(1, invalid), 0, "{invalid}");
        }
    }

    /// Task 5G：`last_status` 只用本回合的前门请求差值归因 —— 本回合没有
    /// 前门请求时不得沿用上一回合的陈旧状态；输出域只允许 0 或 100..=599。
    #[test]
    fn single_turn_last_status_is_attributed_to_the_turn_delta() {
        assert_eq!(turn_last_front_door_status(0, 503), 0);
        assert_eq!(turn_last_front_door_status(1, 200), 200);
        assert_eq!(turn_last_front_door_status(1, 422), 422);
        assert_eq!(turn_last_front_door_status(2, 504), 504);
        assert_eq!(turn_last_front_door_status(3, 0), 0);
        for invalid in [1usize, 99, 600, 65_535] {
            assert_eq!(turn_last_front_door_status(1, invalid), 0, "{invalid}");
        }
    }

    #[test]
    fn terminal_status_token_uses_only_the_closed_set() {
        for (status, token) in [
            (Some("completed"), "completed"),
            (Some("failed"), "failed"),
            (Some("interrupted"), "interrupted"),
            (Some("inProgress"), "inProgress"),
        ] {
            assert_eq!(terminal_status_token(status), token);
        }
        for hostile in [
            Some("TOP SECRET"),
            Some("completed\n"),
            Some("paused"),
            Some(""),
        ] {
            assert_eq!(terminal_status_token(hostile), "other", "{hostile:?}");
        }
        assert_eq!(terminal_status_token(None), "unknown");
    }

    #[test]
    fn front_door_status_index_maps_only_the_closed_set() {
        for (index, status) in [200u16, 400, 401, 403, 404, 429, 500, 502, 503]
            .into_iter()
            .enumerate()
        {
            assert_eq!(front_door_status_index(status), index);
        }
        for status in [0, 201, 418, 499, 501, 504, 999, u16::MAX] {
            assert_eq!(front_door_status_index(status), 9, "{status}");
        }
    }

    #[cfg(target_os = "macos")]
    const PEER_FRAME_CAP: usize = 1_048_576;
    #[cfg(target_os = "macos")]
    const LIVE_ROUTE_NATIVE: &str = "qualification-native";

    #[cfg(target_os = "macos")]
    pub(super) fn fixture_route() -> RouteIdentity {
        RouteIdentity {
            provider_id: LIVE_ROUTE_NATIVE.into(),
            model_id: MODEL.into(),
            protocol: super::super::affinity::WireProtocol::Responses,
        }
    }

    pub(super) fn live_limits() -> ProbeLimits {
        ProbeLimits {
            logical_turns: 12,
            upstream_requests: 48,
            input_tokens: 1_000_000,
            output_tokens: 100_000,
            cost_microusd: 50_000_000,
        }
    }

    pub(super) fn live_price() -> LiveUnitPrice {
        LiveUnitPrice {
            input_microusd: 2,
            output_microusd: 5,
        }
    }

    #[cfg(target_os = "macos")]
    pub(super) fn consumer_token() -> String {
        format!(
            "kayap0_{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        )
    }

    // ── 硬预算门 ────────────────────────────────────────────────────────────

    fn all_flags() -> BTreeMap<String, String> {
        [
            (FLAG_LIVE_AGENT_TESTS, "1"),
            (FLAG_CODEX_P0_LIVE, "1"),
            (FLAG_CODEX_P0_PRIVATE, "1"),
            (FLAG_PRIVATE_BIN, "/tmp/codex-p0-private"),
        ]
        .into_iter()
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect()
    }

    #[test]
    fn live_gate_requires_three_flags_and_all_five_limits() {
        let limits = live_limits();
        // 全 opt-in + 合法 limits：门开。
        assert_eq!(evaluate_live_gate(&all_flags(), &limits), Ok(true));
        // 缺任一 flag（含 private binary 为空）：NOT_RUN 且不报错。
        for key in [
            FLAG_LIVE_AGENT_TESTS,
            FLAG_CODEX_P0_LIVE,
            FLAG_CODEX_P0_PRIVATE,
        ] {
            let mut flags = all_flags();
            flags.remove(key);
            assert_eq!(evaluate_live_gate(&flags, &limits), Ok(false));
            let mut flags = all_flags();
            flags.insert(key.to_string(), "0".into());
            assert_eq!(evaluate_live_gate(&flags, &limits), Ok(false));
        }
        let mut flags = all_flags();
        flags.insert(FLAG_PRIVATE_BIN.into(), String::new());
        assert_eq!(evaluate_live_gate(&flags, &limits), Ok(false));
        // 五项 limits 逐项非法：Err(live_budget)（fail-closed，不启动）。
        for bad in [
            ProbeLimits {
                logical_turns: 0,
                ..live_limits()
            },
            ProbeLimits {
                logical_turns: 13,
                ..live_limits()
            },
            ProbeLimits {
                upstream_requests: 0,
                ..live_limits()
            },
            ProbeLimits {
                upstream_requests: 49,
                ..live_limits()
            },
            ProbeLimits {
                input_tokens: 0,
                ..live_limits()
            },
            ProbeLimits {
                input_tokens: MAX_SAFE_COUNT + 1,
                ..live_limits()
            },
            ProbeLimits {
                output_tokens: 0,
                ..live_limits()
            },
            ProbeLimits {
                output_tokens: MAX_SAFE_COUNT + 1,
                ..live_limits()
            },
            ProbeLimits {
                cost_microusd: 0,
                ..live_limits()
            },
            ProbeLimits {
                cost_microusd: MAX_SAFE_COUNT + 1,
                ..live_limits()
            },
        ] {
            assert_eq!(
                evaluate_live_gate(&all_flags(), &bad),
                Err(ProbeError::LiveBudget),
                "limits {bad:?} must fail closed"
            );
        }
        // 缺 flag 与非法 limits 同时存在：flag 优先 NOT_RUN（不启动进程）。
        let mut flags = BTreeMap::new();
        assert_eq!(
            evaluate_live_gate(
                &flags,
                &ProbeLimits {
                    logical_turns: 13,
                    ..live_limits()
                }
            ),
            Ok(false)
        );
        flags.insert(FLAG_LIVE_AGENT_TESTS.into(), "1".into());
        assert_eq!(
            evaluate_live_gate(
                &flags,
                &ProbeLimits {
                    logical_turns: 13,
                    ..live_limits()
                }
            ),
            Ok(false)
        );
    }

    // ── 真实计量：发送前预留 / 未知 usage 停批 / 并发最后额度 ────────────────

    const LIVE_ORIGIN: &str = "http://127.0.0.1:43131";
    const LIVE_TARGET: &str = "http://127.0.0.1:43131/v1/responses";

    fn live_budget(limits: AttemptTotals) -> QualificationBudget {
        QualificationBudget::new_live_priced(
            LIVE_ORIGIN,
            limits,
            SyntheticWire::Responses,
            "m",
            live_price(),
        )
        .unwrap()
    }

    fn live_body(cap: u64) -> Vec<u8> {
        format!(r#"{{"model":"m","max_output_tokens":{cap}}}"#).into_bytes()
    }

    fn live_limits_totals() -> AttemptTotals {
        AttemptTotals {
            requests: 48,
            input_tokens: 1_000_000,
            output_tokens: 100_000,
            cost_microusd: 50_000_000,
        }
    }

    #[test]
    fn every_attempt_is_reserved_before_send_and_unknown_usage_stops_batch() {
        let budget = live_budget(live_limits_totals());
        let body = live_body(512);
        let bytes = body.len() as u64;
        // 重试 / 401 replay / compact / worker 一视同仁：每次实际发送各留一份，
        // 绝不按 body 去重或合并。每个 attempt 都以真实 measured 终局收尾。
        for _ in 0..4 {
            let attempt = budget
                .reserve_for_send(LIVE_TARGET, &axum::http::Method::POST, &body)
                .unwrap()
                .expect("settled live budget must return its guard");
            attempt.finish_json(
                format!(
                    r#"{{"status":"completed","model":"m","usage":{{"input_tokens":{bytes},"output_tokens":2,"total_tokens":{}}}}}"#,
                    bytes + 2
                )
                .as_bytes(),
            );
        }
        let reserved = budget.totals();
        assert_eq!(reserved.requests, 4);
        assert_eq!(reserved.input_tokens, 4 * bytes);
        assert_eq!(reserved.output_tokens, 4 * 512);
        assert_eq!(
            reserved.cost_microusd,
            4 * (bytes * live_price().input_microusd + 512 * live_price().output_microusd)
        );
        // 真实 usage 按冻结单价结算：completed 终局 → Measured。
        let attempt = budget
            .reserve_for_send(LIVE_TARGET, &axum::http::Method::POST, &body)
            .unwrap()
            .unwrap();
        attempt.finish_json(
            format!(
                r#"{{"status":"completed","model":"m","usage":{{"input_tokens":{bytes},"output_tokens":2,"total_tokens":{}}}}}"#,
                bytes + 2
            )
            .as_bytes(),
        );
        assert!(matches!(
            budget.settlements().last().map(|row| row.outcome),
            Some(SettlementOutcome::Measured(_))
        ));
        // 显式失败终局（response.failed 带 usage）→ Failed，批次不封闭。
        let mut attempt = budget
            .reserve_for_send(LIVE_TARGET, &axum::http::Method::POST, &body)
            .unwrap()
            .unwrap();
        let failed = format!(
            "data: {{\"type\":\"response.failed\",\"response\":{{\"id\":\"r\",\"object\":\"response\",\"model\":\"m\",\"status\":\"failed\",\"usage\":{{\"input_tokens\":{bytes},\"output_tokens\":2,\"total_tokens\":{}}}}}}}\n\n",
            bytes + 2
        );
        for chunk in failed.as_bytes().chunks(7) {
            attempt.feed_sse(chunk);
        }
        attempt.finish_sse();
        assert!(matches!(
            budget.settlements().last().map(|row| row.outcome),
            Some(SettlementOutcome::Failed(_))
        ));
        let next = budget
            .reserve_for_send(LIVE_TARGET, &axum::http::Method::POST, &body)
            .unwrap()
            .expect("settled live budget must return its guard");
        next.finish_json(
            format!(
                r#"{{"status":"completed","model":"m","usage":{{"input_tokens":{bytes},"output_tokens":2,"total_tokens":{}}}}}"#,
                bytes + 2
            )
            .as_bytes(),
        );
        // 未知 usage（干净 EOF 无终局）：保留预留、结算 Unknown、封闭批次。
        let mut attempt = budget
            .reserve_for_send(LIVE_TARGET, &axum::http::Method::POST, &body)
            .unwrap()
            .unwrap();
        attempt.feed_sse(b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"x\"}\n\n");
        attempt.finish_sse();
        assert!(matches!(
            budget.settlements().last().map(|row| row.outcome),
            Some(SettlementOutcome::Unknown)
        ));
        assert_eq!(
            budget
                .reserve_for_send(LIVE_TARGET, &axum::http::Method::POST, &body)
                .err(),
            Some(Rejection::MeasurementUnknown),
            "unknown usage must stop the batch without refunding"
        );
        assert_eq!(budget.totals().requests, 8);
        // 超预留的实测 usage 也按 Unknown 保守封闭（绝不结算为 0）。
        let budget = live_budget(AttemptTotals {
            requests: 2,
            ..live_limits_totals()
        });
        let attempt = budget
            .reserve_for_send(LIVE_TARGET, &axum::http::Method::POST, &body)
            .unwrap()
            .unwrap();
        attempt.finish_json(
            format!(
                r#"{{"status":"completed","model":"m","usage":{{"input_tokens":{},"output_tokens":2,"total_tokens":{}}}}}"#,
                bytes + 1,
                bytes + 3
            )
            .as_bytes(),
        );
        assert!(matches!(
            budget.settlements().last().map(|row| row.outcome),
            Some(SettlementOutcome::Unknown)
        ));
    }

    #[test]
    fn concurrent_reserves_race_for_the_last_credit_and_only_one_wins() {
        let bytes = live_body(512).len() as u64;
        let budget = live_budget(AttemptTotals {
            requests: 4,
            input_tokens: (4 * bytes).try_into().unwrap(),
            output_tokens: 4 * 512,
            cost_microusd: 4 * (bytes * 2 + 512 * 5),
        });
        let body = live_body(512);
        let start = std::sync::Barrier::new(9);
        let grants = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    start.wait();
                    let result = budget.reserve_for_send(
                        LIVE_TARGET,
                        &axum::http::Method::POST,
                        &body,
                    );
                    match result {
                        Ok(Some(attempt)) => {
                            grants.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            let bytes = body.len() as u64;
                            attempt.finish_json(
                                format!(
                                    r#"{{"status":"completed","model":"m","usage":{{"input_tokens":{bytes},"output_tokens":2,"total_tokens":{}}}}}"#,
                                    bytes + 2
                                )
                                .as_bytes(),
                            );
                        }
                        Ok(None) => panic!("settled live budget must return its guard"),
                        Err(Rejection::Exhausted) => {}
                        Err(other) => panic!("unexpected rejection {other:?}"),
                    }
                });
            }
            start.wait();
        });
        assert_eq!(
            grants.load(std::sync::atomic::Ordering::Relaxed),
            4,
            "the last credit must have exactly one winner"
        );
        assert_eq!(budget.totals().requests, 4);
    }

    #[test]
    fn live_priced_budget_rejects_missing_cap_unpriced_route_and_bad_price() {
        // 缺可执行 output cap：拒绝 live（Unmetered，零扣账）。
        let budget = live_budget(live_limits_totals());
        let rejected =
            budget.reserve_for_send(LIVE_TARGET, &axum::http::Method::POST, br#"{"model":"m"}"#);
        assert!(matches!(rejected, Err(Rejection::Unmetered)));
        assert_eq!(budget.totals().requests, 0);
        // 非法价格 / 非法 limits：构造期即拒。
        for price in [
            LiveUnitPrice {
                input_microusd: 0,
                output_microusd: 5,
            },
            LiveUnitPrice {
                input_microusd: 5,
                output_microusd: 0,
            },
            LiveUnitPrice {
                input_microusd: MAX_SAFE_COUNT + 1,
                output_microusd: 5,
            },
        ] {
            assert!(
                QualificationBudget::new_live_priced(
                    LIVE_ORIGIN,
                    live_limits_totals(),
                    SyntheticWire::Responses,
                    "m",
                    price,
                )
                .is_err(),
                "price {price:?} must be rejected"
            );
        }
    }

    // ── 固定 case 闭集 ──────────────────────────────────────────────────────

    /// 主批（F3：10 个可继续 case）。Task 4C 起 optional 走正向
    /// compact/image（DeepSeek 公开路由的真实能力），负向只保留为闭集
    /// 变体，不再由任何 run 选择。
    fn main_case_list() -> Vec<LiveCase> {
        let mut cases = MAIN_MANDATORY.to_vec();
        cases.push(LiveCase::Compact);
        cases.push(LiveCase::Image);
        cases
    }

    /// terminal 批（F3：单 fault case，结算 Unknown 封闭该批）。
    fn terminal_case(case: LiveCase) -> Vec<LiveCase> {
        vec![case]
    }

    #[test]
    /// 完整 12 case 套件校验（跨 run 覆盖面）+ F3 run 形状校验。
    fn model_cases_canonical_list_rejects_missing_duplicate_extra_and_bad_optional() {
        // Task 4C：主批的 optional 走正向，需要冻结路由的 compact/image 能力。
        let caps = LiveRouteCaps {
            compact: true,
            image: true,
        };
        let no_caps = LiveRouteCaps {
            compact: false,
            image: false,
        };
        // 完整套件 = 主批 10 + 两个 terminal（跨 run 汇总覆盖面）。
        let mut full = main_case_list();
        full.extend(TERMINAL_CASES);
        assert_eq!(canonical_model_cases(&full, &caps).unwrap().len(), 12);
        for omit in MANDATORY_ORDER {
            let list: Vec<_> = full.iter().copied().filter(|case| *case != omit).collect();
            assert_eq!(
                canonical_model_cases(&list, &caps),
                Err(ProbeError::LiveCaseList),
                "missing {omit:?} must be rejected"
            );
        }
        let mut dup = full.clone();
        dup.push(LiveCase::SingleTurn);
        assert_eq!(
            canonical_model_cases(&dup, &caps),
            Err(ProbeError::LiveCaseList)
        );
        // 正向 optional 在缺能力时必须拒绝；负向变体不需要能力。
        let mut negative = full.clone();
        negative.retain(|case| *case != LiveCase::Compact && *case != LiveCase::Image);
        negative.push(LiveCase::CompactRejected);
        negative.push(LiveCase::ImageRejected);
        assert_eq!(
            canonical_model_cases(&full, &no_caps),
            Err(ProbeError::LiveCaseList)
        );
        assert_eq!(
            canonical_model_cases(&negative, &no_caps).unwrap().len(),
            12
        );
        assert_eq!(canonical_model_cases(&negative, &caps).unwrap().len(), 12);
        let ordered = canonical_model_cases(&full, &caps).unwrap();
        assert_eq!(ordered.last(), Some(&LiveCase::StreamTruncated));
        assert_eq!(ordered.first(), Some(&LiveCase::SingleTurn));

        // ── F3 run 形状：主批 / terminal 单 case / 混排拒绝 ──
        let main = main_case_list();
        assert_eq!(validate_run_cases(&main, &caps).unwrap(), RunShape::Main);
        assert_eq!(canonical_main_order(RunShape::Main, &main).len(), 10);
        for terminal in TERMINAL_CASES {
            let run = vec![terminal];
            assert_eq!(
                validate_run_cases(&run, &caps).unwrap(),
                RunShape::Terminal(terminal)
            );
        }
        // terminal case 混入主批 → 拒绝（封闭后绝不跑后续 case）。
        let mut mixed = main.clone();
        mixed.push(LiveCase::StreamFailure);
        assert_eq!(
            validate_run_cases(&mixed, &caps),
            Err(ProbeError::LiveCaseList)
        );
        // Task 4C R1：不完整 mandatory 集合按受控子集接受（真实 cancel 封批
        // 后，12 case 必须拆成子集 + cancel + 跨进程 recover 三段）。
        let short: Vec<_> = main
            .iter()
            .copied()
            .filter(|c| *c != LiveCase::Cancel && *c != LiveCase::Recover)
            .collect();
        assert_eq!(validate_run_cases(&short, &caps).unwrap(), RunShape::Subset);
        assert_eq!(
            validate_run_cases(&[LiveCase::SingleTurn], &caps).unwrap(),
            RunShape::Subset
        );
        assert_eq!(
            validate_run_cases(&[LiveCase::Cancel], &caps).unwrap(),
            RunShape::Subset
        );
        assert_eq!(
            validate_run_cases(&[LiveCase::Recover], &caps).unwrap(),
            RunShape::Subset
        );
        // 子集仍拒绝：terminal 混入、空集、positive 缺能力、重复。
        let mut subset_terminal = vec![LiveCase::SingleTurn];
        subset_terminal.push(LiveCase::StreamFailure);
        assert_eq!(
            validate_run_cases(&subset_terminal, &caps),
            Err(ProbeError::LiveCaseList)
        );
        assert_eq!(
            validate_run_cases(&[], &caps),
            Err(ProbeError::LiveCaseList)
        );
        assert_eq!(
            validate_run_cases(&[LiveCase::Compact], &no_caps),
            Err(ProbeError::LiveCaseList)
        );
        assert_eq!(
            validate_run_cases(&[LiveCase::SingleTurn, LiveCase::SingleTurn], &caps),
            Err(ProbeError::LiveCaseList)
        );
        assert_eq!(
            validate_run_cases(&TERMINAL_CASES.to_vec(), &caps),
            Err(ProbeError::LiveCaseList)
        );
        // 主批固定顺序：Cancel 紧跟在 Recover 之前（recover 复用 cancel thread）。
        let ordered_main = canonical_main_order(RunShape::Main, &main);
        let cancel_at = ordered_main
            .iter()
            .position(|case| *case == LiveCase::Cancel)
            .unwrap();
        assert_eq!(ordered_main.get(cancel_at + 1), Some(&LiveCase::Recover));
    }

    #[test]
    fn live_assertions_are_provider_independent() {
        // 非空 completed 输出 + 真实 Measured usage 才是 live 的合取；
        // 空/空白输出或缺失 usage 一律不通过（不依赖固定答案或 fixture id）。
        assert!(!live_capability_ok("", false));
        assert!(!live_capability_ok(" \n\t ", true));
        assert!(!live_capability_ok("any real answer", false));
        assert!(live_capability_ok("any real answer", true));
        // live 断言不接受 synthetic 的固定答案常量作为必要条件。
        assert!(live_capability_ok(
            &format!("prefix {} suffix", LIVE_SIDECAR_ANSWER),
            true
        ));
    }

    #[test]
    fn run_kind_pins_evidence_source_at_the_type_level() {
        assert_eq!(format!("{:?}", RunKind::Live.source()), "LiveModel");
        assert_eq!(format!("{:?}", RunKind::RealBinary.source()), "RealBinary");
        assert_eq!(format!("{:?}", RunKind::Synthetic.source()), "Synthetic");
    }

    // ── 合成 App Server（同一 wire 协议；对 engine 透明） ───────────────────

    #[cfg(target_os = "macos")]
    struct ThreadState {
        history: Vec<Value>,
        tools: bool,
    }

    #[cfg(target_os = "macos")]
    struct PeerShared {
        writer: mpsc::Sender<Value>,
        threads: StdMutex<HashMap<String, ThreadState>>,
        next_thread: StdMutex<i64>,
        next_turn: StdMutex<i64>,
        next_item: StdMutex<i64>,
        next_server_id: StdMutex<i64>,
        pending: StdMutex<HashMap<i64, oneshot::Sender<Value>>>,
        interrupted: StdMutex<HashSet<String>>,
        endpoint: SocketAddr,
        token: String,
        /// Task 4C R3：是否投影/持久化 reasoning item（负向测试置 false）。
        emit_reasoning: bool,
        /// Task 5B：合成 App Server 是否把 turn/start 的 `effort` 投影为
        /// 上游请求的 `reasoning.effort`（负向测试置 false）。
        propagate_effort: bool,
        http: reqwest::Client,
    }

    #[cfg(target_os = "macos")]
    pub(super) struct SyntheticAppServer {
        stop: watch::Sender<bool>,
        read_task: tokio::task::JoinHandle<()>,
        write_task: tokio::task::JoinHandle<()>,
    }

    #[cfg(target_os = "macos")]
    impl SyntheticAppServer {
        fn spawn(
            io: DuplexStream,
            endpoint: SocketAddr,
            token: String,
            emit_reasoning: bool,
        ) -> Self {
            Self::spawn_with_modes(io, endpoint, token, emit_reasoning, true)
        }

        /// Task 5B：`propagate_effort=false` 用于「缺 explicit effort 证据不得
        /// PASS」的负向测试；正向与既有调用默认 true。
        fn spawn_with_modes(
            io: DuplexStream,
            endpoint: SocketAddr,
            token: String,
            emit_reasoning: bool,
            propagate_effort: bool,
        ) -> Self {
            let (mut reader, mut writer_io) = tokio::io::split(io);
            let (frame_tx, mut frame_rx) = mpsc::channel::<Value>(64);
            let write_task = tokio::spawn(async move {
                while let Some(frame) = frame_rx.recv().await {
                    let mut bytes = match serde_json::to_vec(&frame) {
                        Ok(bytes) => bytes,
                        Err(_) => break,
                    };
                    bytes.push(b'\n');
                    if writer_io.write_all(&bytes).await.is_err() {
                        break;
                    }
                    if writer_io.flush().await.is_err() {
                        break;
                    }
                }
            });
            let shared = Arc::new(PeerShared {
                writer: frame_tx,
                threads: StdMutex::new(HashMap::new()),
                next_thread: StdMutex::new(0),
                next_turn: StdMutex::new(0),
                next_item: StdMutex::new(0),
                next_server_id: StdMutex::new(1_000_000),
                pending: StdMutex::new(HashMap::new()),
                interrupted: StdMutex::new(HashSet::new()),
                endpoint,
                token,
                emit_reasoning,
                propagate_effort,
                http: reqwest::Client::builder()
                    .no_proxy()
                    .http1_only()
                    .redirect(reqwest::redirect::Policy::none())
                    .retry(reqwest::retry::never())
                    .timeout(std::time::Duration::from_secs(30))
                    .build()
                    .expect("synthetic app server http client"),
            });
            let (stop_tx, mut stop_rx) = watch::channel(false);
            let read_shared = Arc::clone(&shared);
            let read_task = tokio::spawn(async move {
                let mut pending_bytes: Vec<u8> = Vec::new();
                let mut chunk = [0u8; 8192];
                loop {
                    tokio::select! {
                        _ = stop_rx.changed() => break,
                        read = reader.read(&mut chunk) => {
                            let Ok(n) = read else { break };
                            if n == 0 { break; }
                            pending_bytes.extend_from_slice(&chunk[..n]);
                            while let Some(pos) = pending_bytes.iter().position(|byte| *byte == b'\n') {
                                let line: Vec<u8> = pending_bytes.drain(..pos).collect();
                                pending_bytes.drain(..1);
                                if line.is_empty() { continue; }
                                if line.len() > PEER_FRAME_CAP { return; }
                                let Ok(frame) = serde_json::from_slice::<Value>(&line) else { return; };
                                tokio::spawn(dispatch_frame(Arc::clone(&read_shared), frame));
                            }
                            if pending_bytes.len() > PEER_FRAME_CAP { return; }
                        }
                    }
                }
            });
            Self {
                stop: stop_tx,
                read_task,
                write_task,
            }
        }

        async fn shutdown(self) {
            self.stop.send_replace(true);
            let _ = tokio::time::timeout(std::time::Duration::from_secs(5), self.read_task).await;
            self.write_task.abort();
        }
    }

    #[cfg(target_os = "macos")]
    async fn emit(shared: &PeerShared, frame: Value) -> bool {
        shared.writer.send(frame).await.is_ok()
    }

    #[cfg(target_os = "macos")]
    fn next_id(counter: &StdMutex<i64>) -> i64 {
        let mut guard = counter.lock().unwrap();
        *guard += 1;
        *guard
    }

    #[cfg(target_os = "macos")]
    fn notification(method: &str, params: Value) -> Value {
        json!({"method": method, "params": params})
    }

    #[cfg(target_os = "macos")]
    fn thread_frame(thread_id: &str) -> Value {
        json!({
            "cliVersion": "0.169.0", "createdAt": 1, "cwd": "/tmp/kaya-p0-live",
            "ephemeral": true, "id": thread_id, "modelProvider": "p0_fixture",
            "preview": "Synthetic question", "projectId": null, "sessionId": "session-live",
            "source": "appServer", "status": {"type": "idle"}, "turns": [], "updatedAt": 2
        })
    }

    #[cfg(target_os = "macos")]
    async fn respond(shared: &PeerShared, id: Value, result: Value) -> bool {
        emit(shared, json!({"id": id, "result": result})).await
    }

    #[cfg(target_os = "macos")]
    async fn respond_error(shared: &PeerShared, id: Value) -> bool {
        emit(
            shared,
            json!({"id": id, "error": {"code": -32601, "message": "unsupported"}}),
        )
        .await
    }

    #[cfg(target_os = "macos")]
    async fn dispatch_frame(shared: Arc<PeerShared>, frame: Value) {
        let obj = match frame.as_object() {
            Some(obj) => obj,
            None => return,
        };
        if let Some(method) = obj.get("method").and_then(Value::as_str) {
            if let Some(id) = obj.get("id") {
                let id = id.clone();
                let params = obj.get("params").cloned().unwrap_or(Value::Null);
                match method {
                    "initialize" => {
                        respond(&shared, id, json!({"protocolVersion": 1})).await;
                    }
                    "config/read" => {
                        respond(
                            &shared,
                            id,
                            json!({
                                "config": {
                                    "model": super::super::launch::EXPECTED_MODEL,
                                    "model_provider": super::super::launch::FIXTURE_PROVIDER
                                },
                                "origins": {}
                            }),
                        )
                        .await;
                    }
                    "modelProvider/list" => {
                        respond(
                            &shared,
                            id,
                            json!({
                                "canChangeDefault": false,
                                "defaultProviderId": super::super::launch::FIXTURE_PROVIDER,
                                "data": [{
                                    "id": super::super::launch::FIXTURE_PROVIDER,
                                    "name": "P0 Fixture",
                                    "baseUrl": format!("http://{}/v1", shared.endpoint),
                                    "canEdit": false,
                                    "settings": {
                                        "type": "customGateway",
                                        "auth": {"mode": "environmentVariable", "envKey": GATEWAY_TOKEN_ENV}
                                    }
                                }]
                            }),
                        )
                        .await;
                    }
                    "thread/start" => {
                        let tools = params["dynamicTools"].is_array();
                        let thread_id = format!("th-{}", next_id(&shared.next_thread));
                        shared.threads.lock().unwrap().insert(
                            thread_id.clone(),
                            ThreadState {
                                history: Vec::new(),
                                tools,
                            },
                        );
                        emit(
                            &shared,
                            notification(
                                "thread/started",
                                json!({"thread": thread_frame(&thread_id)}),
                            ),
                        )
                        .await;
                        respond(&shared, id, json!({"thread": {"id": thread_id}})).await;
                    }
                    "thread/resume" => {
                        let thread_id = params["threadId"].as_str().unwrap_or("").to_string();
                        emit(
                            &shared,
                            notification(
                                "thread/started",
                                json!({"thread": thread_frame(&thread_id)}),
                            ),
                        )
                        .await;
                        respond(&shared, id, json!({"thread": {"id": thread_id}})).await;
                    }
                    "turn/start" => {
                        let thread_id = params["threadId"].as_str().unwrap_or("").to_string();
                        let input = params["input"].as_array().cloned().unwrap_or_default();
                        let text = input.iter().find_map(|item| item["text"].as_str());
                        // Task 5B：把可选顶层 effort 交给合成回合；真实
                        // artifact 由同一 schema 字段决定上游 reasoning.effort。
                        let effort = params["effort"].as_str().map(str::to_string);
                        // Task 4C：合法 inline image 与 text 同属一个 user
                        // message，原样进入上游（载体由 fixture 核验）。
                        let image = input.iter().find_map(|item| {
                            (item["type"] == "image")
                                .then(|| item["url"].as_str().map(str::to_string))
                                .flatten()
                        });
                        let Some(text) = text else {
                            respond_error(&shared, id).await;
                            return;
                        };
                        let turn_id = format!("turn-{}", next_id(&shared.next_turn));
                        emit(
                            &shared,
                            notification(
                                "turn/started",
                                json!({
                                    "threadId": thread_id,
                                    "turn": {"id": turn_id, "items": [], "status": "inProgress"}
                                }),
                            ),
                        )
                        .await;
                        respond(
                            &shared,
                            id,
                            json!({"turn": {"id": turn_id, "items": [], "status": "inProgress"}}),
                        )
                        .await;
                        tokio::spawn(run_synthetic_turn(
                            Arc::clone(&shared),
                            thread_id,
                            turn_id,
                            text.to_string(),
                            image,
                            effort,
                        ));
                    }
                    "turn/interrupt" => {
                        let turn_id = params["turnId"].as_str().unwrap_or("").to_string();
                        shared.interrupted.lock().unwrap().insert(turn_id);
                        respond(&shared, id, json!({})).await;
                    }
                    "thread/compact/start" => {
                        // Task 4C：正向 compaction —— 真实回合（turn/started
                        // + contextCompaction item + 上游压缩请求 + 成功终局）。
                        let thread_id = params["threadId"].as_str().unwrap_or("").to_string();
                        respond(&shared, id, json!({})).await;
                        tokio::spawn(run_synthetic_compact(Arc::clone(&shared), thread_id));
                    }
                    _ => {
                        respond_error(&shared, id).await;
                    }
                }
            } else {
                // server 只发 request；无 id 的 method 帧忽略（initialized 等）。
            }
        } else if let Some(id) = obj.get("id").and_then(Value::as_i64) {
            // client 对 item/tool/call 的应答：按 server request id 路由。
            if let Some(tx) = shared.pending.lock().unwrap().remove(&id) {
                let _ = tx.send(obj.get("result").cloned().unwrap_or(Value::Null));
            }
        }
    }

    #[cfg(target_os = "macos")]
    async fn run_synthetic_turn(
        shared: Arc<PeerShared>,
        thread_id: String,
        turn_id: String,
        text: String,
        image: Option<String>,
        effort: Option<String>,
    ) {
        let item_id = format!("msg-{}", next_id(&shared.next_item));
        emit(
            &shared,
            notification(
                "item/started",
                json!({
                    "item": {"id": item_id, "type": "agentMessage"},
                    "startedAtMs": 1, "threadId": thread_id, "turnId": turn_id
                }),
            ),
        )
        .await;
        let (history, tools) = {
            let threads = shared.threads.lock().unwrap();
            let state = threads.get(&thread_id);
            (
                state.map(|state| state.history.clone()).unwrap_or_default(),
                state.map(|state| state.tools).unwrap_or(false),
            )
        };
        let mut items = history;
        let mut content = vec![json!({"type": "input_text", "text": text})];
        if let Some(url) = image {
            content.push(json!({"type": "input_image", "image_url": url}));
        }
        items.push(json!({"type": "message", "role": "user", "content": content}));
        let mut assistant_text = String::new();
        let mut usage = Value::Null;
        let mut completed = false;
        for _ in 0..4 {
            let mut body = json!({
                "model": super::super::launch::SIDECAR_WIRE_MODEL,
                "input": items.clone(),
                "stream": true,
                "max_output_tokens": gateway_fixture::LIVE_OUTPUT_CAP,
            });
            if tools {
                body["tools"] = json!([{
                    "type": "function",
                    "name": SIDECAR_TOOL,
                    "description": "P0 fixture echo",
                    "parameters": json!({"type":"object","properties":{"word":{"type":"string"}},"required":["word"]})
                }]);
            }
            if let Some(effort) = effort.as_deref().filter(|_| shared.propagate_effort) {
                body["reasoning"] = json!({"effort": effort});
            }
            let turn_metadata = json!({"turn_id": turn_id}).to_string();
            let response = shared
                .http
                .post(format!("http://{}/v1/responses", shared.endpoint))
                .bearer_auth(&shared.token)
                .header("thread-id", &thread_id)
                .header("x-codex-turn-metadata", &turn_metadata)
                .json(&body)
                .send()
                .await;
            let Ok(response) = response else {
                break;
            };
            if !response.status().is_success() {
                break;
            }
            let mut stream = response.bytes_stream();
            let mut sse = String::new();
            let mut terminal: Option<Value> = None;
            while let Some(chunk) = stream.next().await {
                let Ok(chunk) = chunk else {
                    terminal = Some(json!({"type": "__stream_error__"}));
                    break;
                };
                sse.push_str(&String::from_utf8_lossy(&chunk));
                while let Some(event) = take_sse_data(&mut sse) {
                    let Ok(value) = serde_json::from_str::<Value>(&event) else {
                        continue;
                    };
                    match value["type"].as_str().unwrap_or("") {
                        "response.output_text.delta" => {
                            let delta = value["delta"].as_str().unwrap_or("");
                            assistant_text.push_str(delta);
                            emit(
                                &shared,
                                notification(
                                    "item/agentMessage/delta",
                                    json!({
                                        "delta": delta, "itemId": item_id,
                                        "threadId": thread_id, "turnId": turn_id
                                    }),
                                ),
                            )
                            .await;
                        }
                        "response.completed" | "response.failed" => {
                            terminal = Some(value);
                        }
                        _ => {}
                    }
                }
                if terminal.is_some() {
                    break;
                }
            }
            let Some(terminal) = terminal else {
                break;
            };
            if terminal["type"] == "__stream_error__" {
                break;
            }
            if terminal["type"] == "response.failed" {
                break;
            }
            usage = terminal["response"]["usage"].clone();
            // completed：消费 output 项。
            let output = terminal["response"]["output"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            let mut saw_call = false;
            for item in output {
                match item["type"].as_str().unwrap_or("") {
                    "function_call" => {
                        saw_call = true;
                        let server_id = next_id(&shared.next_server_id);
                        let (tx, rx) = oneshot::channel();
                        shared.pending.lock().unwrap().insert(server_id, tx);
                        // #41：把上游 Responses `function_call.arguments` JSON 字符串解析为对象，
                        // 并原样透传 `item["call_id"]`（与真实 App Server wire 形态一致）。
                        let parsed_arguments = item["arguments"]
                            .as_str()
                            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                            .unwrap_or_else(|| item["arguments"].clone());
                        let call_id = item["call_id"]
                            .as_str()
                            .map(str::to_string)
                            .unwrap_or_default();
                        emit(
                            &shared,
                            json!({
                                "id": server_id,
                                "method": "item/tool/call",
                                "params": {
                                    "arguments": parsed_arguments,
                                    "callId": call_id,
                                    "namespace": "function",
                                    "threadId": thread_id,
                                    "tool": item["name"].clone(),
                                    "turnId": turn_id
                                }
                            }),
                        )
                        .await;
                        let result = tokio::time::timeout(std::time::Duration::from_secs(30), rx)
                            .await
                            .ok()
                            .and_then(|result| result.ok())
                            .unwrap_or(Value::Null);
                        let tool_text = result["contentItems"]
                            .as_array()
                            .and_then(|items| items.first())
                            .and_then(|item| item["text"].as_str())
                            .unwrap_or("")
                            .to_string();
                        items.push(item.clone());
                        items.push(json!({
                            "type": "function_call_output",
                            "call_id": item["call_id"].clone(),
                            "output": tool_text
                        }));
                    }
                    "reasoning" => {
                        // Task 4C R3：真实 artifact 会为 reasoning item 发
                        // item/started + item/completed；合成对端按同一形态
                        // 投影（只投影 id/type，不输正文或加密内容）。负向
                        // 测试关闭投影且不写入历史。
                        if shared.emit_reasoning {
                            let reasoning_id = item["id"]
                                .as_str()
                                .map(str::to_string)
                                .unwrap_or_else(|| format!("rs-{}", next_id(&shared.next_item)));
                            emit(
                                &shared,
                                notification(
                                    "item/started",
                                    json!({
                                        "item": {"id": reasoning_id, "type": "reasoning"},
                                        "startedAtMs": 1, "threadId": thread_id, "turnId": turn_id
                                    }),
                                ),
                            )
                            .await;
                            emit(
                                &shared,
                                notification(
                                    "item/completed",
                                    json!({
                                        "completedAtMs": 2,
                                        "item": {"id": reasoning_id, "type": "reasoning"},
                                        "threadId": thread_id, "turnId": turn_id
                                    }),
                                ),
                            )
                            .await;
                            items.push(item.clone());
                        }
                    }
                    "message" => {
                        items.push(item.clone());
                    }
                    _ => {}
                }
            }
            if saw_call {
                continue;
            }
            completed = true;
            break;
        }
        if completed {
            {
                let mut threads = shared.threads.lock().unwrap();
                if let Some(state) = threads.get_mut(&thread_id) {
                    state.history = items;
                }
            }
            emit(
                &shared,
                notification(
                    "item/completed",
                    json!({
                        "completedAtMs": 2,
                        "item": {"id": item_id, "type": "agentMessage"},
                        "threadId": thread_id, "turnId": turn_id
                    }),
                ),
            )
            .await;
            emit(&shared, token_usage_frame(&thread_id, &turn_id, &usage)).await;
        }
        let interrupted = shared.interrupted.lock().unwrap().contains(&turn_id);
        let status = if !completed {
            "failed"
        } else if interrupted {
            "interrupted"
        } else {
            "completed"
        };
        emit(
            &shared,
            notification(
                "turn/completed",
                json!({
                    "threadId": thread_id,
                    "turn": {"id": turn_id, "items": [], "status": status}
                }),
            ),
        )
        .await;
        let _ = assistant_text;
    }

    /// Task 4C：合成 App Server 的 tokenUsage 簿记帧（形状与真实 artifact
    /// 的 `thread/tokenUsage/updated` 一致；数值取自上游终局 usage）。
    #[cfg(target_os = "macos")]
    fn token_usage_frame(thread_id: &str, turn_id: &str, usage: &Value) -> Value {
        let input = usage["input_tokens"].as_u64().unwrap_or(0);
        let output = usage["output_tokens"].as_u64().unwrap_or(0);
        let totals = json!({
            "totalTokens": input + output,
            "inputTokens": input,
            "cachedInputTokens": 0,
            "cacheWriteInputTokens": 0,
            "outputTokens": output,
            "reasoningOutputTokens": 0
        });
        notification(
            "thread/tokenUsage/updated",
            json!({"threadId": thread_id, "turnId": turn_id, "tokenUsage": {"total": totals, "last": totals}}),
        )
    }

    /// Task 4C：合成 App Server 的正向 compaction：真实回合 + 上游压缩
    /// 请求（固定压缩提示、tools 空 + 注入 cap）+ 成功终局与 tokenUsage。
    #[cfg(target_os = "macos")]
    async fn run_synthetic_compact(shared: Arc<PeerShared>, thread_id: String) {
        let turn_id = format!("turn-{}", next_id(&shared.next_turn));
        let item_id = format!("cmp-{}", next_id(&shared.next_item));
        emit(
            &shared,
            notification(
                "turn/started",
                json!({
                    "threadId": thread_id,
                    "turn": {"id": turn_id, "items": [], "status": "inProgress"}
                }),
            ),
        )
        .await;
        emit(
            &shared,
            notification(
                "item/started",
                json!({
                    "item": {"id": item_id, "type": "contextCompaction"},
                    "startedAtMs": 1, "threadId": thread_id, "turnId": turn_id
                }),
            ),
        )
        .await;
        let body = json!({
            "model": super::super::launch::SIDECAR_WIRE_MODEL,
            "input": [{
                "type": "message",
                "role": "user",
                "content": [{
                    "type": "input_text",
                    "text": format!(
                        "{} Synthetic fixture summary.",
                        gateway_fixture::LIVE_COMPACTION_PROMPT_PREFIX
                    ),
                }],
            }],
            "stream": true,
            "max_output_tokens": gateway_fixture::LIVE_OUTPUT_CAP,
        });
        let mut completed = false;
        let mut usage = Value::Null;
        let turn_metadata = json!({"turn_id": turn_id}).to_string();
        if let Ok(response) = shared
            .http
            .post(format!("http://{}/v1/responses", shared.endpoint))
            .bearer_auth(&shared.token)
            .header("thread-id", &thread_id)
            .header("x-codex-turn-metadata", &turn_metadata)
            .json(&body)
            .send()
            .await
        {
            if response.status().is_success() {
                let mut stream = response.bytes_stream();
                let mut sse = String::new();
                while let Some(chunk) = stream.next().await {
                    let Ok(chunk) = chunk else { break };
                    sse.push_str(&String::from_utf8_lossy(&chunk));
                    while let Some(event) = take_sse_data(&mut sse) {
                        let Ok(value) = serde_json::from_str::<Value>(&event) else {
                            continue;
                        };
                        if value["type"] == "response.completed" {
                            usage = value["response"]["usage"].clone();
                            completed = true;
                        }
                    }
                    if completed {
                        break;
                    }
                }
            }
        }
        emit(
            &shared,
            notification(
                "item/completed",
                json!({
                    "completedAtMs": 2,
                    "item": {"id": item_id, "type": "contextCompaction"},
                    "threadId": thread_id, "turnId": turn_id
                }),
            ),
        )
        .await;
        if completed {
            emit(&shared, token_usage_frame(&thread_id, &turn_id, &usage)).await;
        }
        emit(
            &shared,
            notification(
                "turn/completed",
                json!({
                    "threadId": thread_id,
                    "turn": {"id": turn_id, "items": [], "status": if completed { "completed" } else { "failed" }}
                }),
            ),
        )
        .await;
    }

    /// 有界 SSE data 提取：按空行切事件，取 data: 行拼 payload。
    #[cfg(target_os = "macos")]
    fn take_sse_data(buffer: &mut String) -> Option<String> {
        let split = buffer.find("\n\n")?;
        let event: String = buffer.drain(..split + 2).collect();
        let mut data = String::new();
        for line in event.lines() {
            if let Some(value) = line.strip_prefix("data:") {
                let value = value.strip_prefix(' ').unwrap_or(value);
                if !data.is_empty() {
                    data.push('\n');
                }
                data.push_str(value);
            }
        }
        Some(data)
    }

    #[cfg(target_os = "macos")]
    use futures_util::StreamExt;

    // ── serving 装配（与 src-tauri seam 同一快照形状，synthetic bearer） ─────

    #[cfg(target_os = "macos")]
    pub(super) fn synthetic_snapshot(
        upstream_origin: String,
        bearer: &str,
    ) -> crate::gateway::state::RouteSnapshot {
        use crate::gateway::state::{CatalogEntry, EntryRoute, RouteAuth, RouteSnapshot};
        let route_id = format!("{LIVE_ROUTE_NATIVE}:{MODEL}");
        let entry = EntryRoute {
            base_url: upstream_origin,
            model: MODEL.into(),
            api_key: Some(bearer.to_string()),
            auth: RouteAuth::Bearer,
            oauth_bearer: true,
            provider_id: LIVE_ROUTE_NATIVE.into(),
            protocol: Some(Protocol::OpenAiResponses),
            adapter: None,
            alias: ALIAS.into(),
            route_id: route_id.clone(),
            ..EntryRoute::default()
        };
        let catalog = CatalogEntry {
            provider_id: LIVE_ROUTE_NATIVE.into(),
            model_id: MODEL.into(),
            slug: Some(ALIAS.into()),
            routes: [(Protocol::OpenAiResponses, entry)].into(),
            ..CatalogEntry::default()
        };
        let mut snapshot = RouteSnapshot::default();
        snapshot.catalog = [(route_id, catalog)].into();
        snapshot.strict_unknown = true;
        snapshot
    }

    // ── fixture 上游适配（macOS：consumer 准入按 socket 真实属主绑定） ───────

    #[cfg(target_os = "macos")]
    pub(super) fn test_process_identity() -> ProcessIdentity {
        let pid = std::process::id() as i32;
        ProcessIdentity {
            pid,
            started_at: crate::process::identity::identity_started_at(pid),
        }
    }

    /// 合成批次的上游适配：fixture（结算/计数）+ serving state（consumer
    /// grant 装进 serving 快照的 scope 路由）+ serving 故障缝。
    /// 与真实 `StateUpstream` 走同一 `LiveUpstream` trait 面。
    #[cfg(target_os = "macos")]
    struct HarnessUpstream<'a> {
        state: &'a GatewayState,
        front_door: SocketAddr,
        scope_id: String,
        seam: FaultSeam,
        shape: Arc<LiveRequestShape>,
        peer_disconnect: Option<&'a std::sync::atomic::AtomicBool>,
    }

    #[cfg(target_os = "macos")]
    impl LiveUpstream for HarnessUpstream<'_> {
        fn settlements(&self) -> Vec<AttemptSettlement> {
            // 结算行在 serving gateway 的共享批次预算里（请求不再经过
            // fixture 的前门；fixture 只当合成上游）。
            self.state
                .qualification_budget()
                .expect("serving state always carries the live budget")
                .settlements()
        }

        fn arm_fault_for(&self, mode: FaultMode, target: FaultTarget) -> u64 {
            self.seam.arm_targeted(mode, target)
        }

        fn disarm_fault(&self, ticket: u64) {
            self.seam.disarm(ticket);
        }

        fn fault_forwards(&self) -> usize {
            self.seam.forwards()
        }

        fn fault_receipt(&self, ticket: u64) -> Option<FaultReceipt> {
            self.seam.receipt(ticket)
        }

        fn forwarded_attempt(&self, sequence: usize) -> Option<ForwardedAttemptRecord> {
            self.seam.forwarded_attempt(sequence)
        }

        fn cancel_response(&self, sequence: usize) -> Option<CancelResponseState> {
            self.seam.cancel_response(sequence)
        }

        fn cancel_peer_disconnect(&self, sequence: usize) -> Option<bool> {
            if sequence != 1 {
                return None;
            }
            // 单请求 HTTP fixture 独立观测唯一受控 upstream socket。
            self.peer_disconnect
                .map(|peer| peer.load(std::sync::atomic::Ordering::SeqCst))
        }

        fn install_consumer(&self, token: &str, _process: Option<ProcessIdentity>) {
            // 合成 App Server 与测试同进程：HTTP socket 的真实属主就是
            // 测试进程本身，grant 按它绑定（与真实路径的 anchor 同一语义）。
            // scope 路由已由 serve_live_gateway 装进 serving 快照。
            self.state.install_consumer_for_test(
                token,
                capability::ConsumerGrant {
                    scope_id: self.scope_id.clone(),
                    endpoint: self.front_door,
                    process: test_process_identity(),
                    route: capability::ConsumerRouteIdentity {
                        provider_id: LIVE_ROUTE_NATIVE.into(),
                        model_id: MODEL.into(),
                        protocol: Protocol::OpenAiResponses,
                        alias: ALIAS.into(),
                    },
                    kind: capability::ConsumerKind::CodexSidecar,
                    expires_at: capability::now_unix_secs() + 600,
                    revision: 0,
                },
            );
        }

        fn revoke_consumer(&self, token: &str) {
            self.state.revoke_consumer_for_test(token);
        }

        fn front_door_requests(&self) -> usize {
            self.shape.front_door_requests()
        }

        fn front_door_status_counts(&self) -> [usize; FRONT_DOOR_STATUS_LABELS.len()] {
            self.shape.front_door_status_counts()
        }

        fn last_front_door_status(&self) -> usize {
            self.shape.last_front_door_status()
        }

        fn begin_first_front_door_capture(&self) {
            self.shape.begin_first_front_door_capture();
        }

        fn first_front_door_status(&self) -> usize {
            self.shape.first_front_door_status()
        }
    }

    /// 合成批次的完整真实入口装配：fixture 上游（合成 provider）→ 故障缝
    /// tap → serving gateway（live 硬预算）→ 合成 App Server。与授权批次的
    /// `serve_live_gateway + run_model_cases` 同一代码路径（kind=Synthetic）。
    #[cfg(target_os = "macos")]
    struct LiveHarness {
        fixture: GatewayFixture,
        serving: LiveServing,
        ctx: ModelRunContext,
        token: String,
        scope_id: String,
    }

    #[cfg(target_os = "macos")]
    impl LiveHarness {
        async fn start(cases: Vec<LiveCase>, caps: LiveRouteCaps) -> Self {
            let fixture = GatewayFixture::start_live(
                fixture_route(),
                live_limits().to_totals(),
                live_price(),
            )
            .await
            .expect("live fixture must start");
            let token = consumer_token();
            let scope_id = format!("scope-{}", uuid::Uuid::new_v4().simple());
            let snapshot = synthetic_snapshot(
                format!("http://{}", fixture.upstream_endpoint()),
                gateway_fixture::UPSTREAM_CREDENTIAL,
            );
            let serving = serve_live_gateway(LiveServingArgs {
                snapshot,
                token: token.clone(),
                scope_id: scope_id.clone(),
                limits: live_limits(),
                unit_price: live_price(),
                model: MODEL.into(),
                token_vault_key: format!("kayagw_{}", uuid::Uuid::new_v4().simple()),
                output_cap: LIVE_OUTPUT_CAP,
            })
            .await
            .expect("live serving must start");
            let ctx = ModelRunContext {
                route: fixture_route(),
                alias: format!("kaya/{ALIAS}"),
                run_id: format!("run-{}", uuid::Uuid::new_v4().simple()),
                code_ref: super::super::launch::SOURCE_REVISION.to_string(),
                artifact_sha256: None,
                limits: live_limits(),
                cases,
                channel: GatewayChannel {
                    endpoint: serving.front_door,
                    token_env: GATEWAY_TOKEN_ENV,
                    token: token.clone(),
                    scope_id: scope_id.clone(),
                },
                caps,
                resume_thread_id: None,
            };
            Self {
                fixture,
                serving,
                ctx,
                token,
                scope_id,
            }
        }

        async fn run_suite(&self) -> Vec<Evidence> {
            self.run_suite_with(RunKind::Synthetic, true).await
        }

        /// Task 4C R3：同一 harness 可按 `RunKind::Live` 运行（test-only 分支
        /// 探针，synthetic fixture 只用于测试分支；行只在内存断言，不打印、
        /// 不落盘、不进入任何正式 live 证据）。`emit_reasoning=false` 用于
        /// 「reasoning 缺失不得 PASS」的负向测试。
        async fn run_suite_with(&self, kind: RunKind, emit_reasoning: bool) -> Vec<Evidence> {
            self.run_suite_with_modes(kind, emit_reasoning, true).await
        }

        /// Task 5B：`propagate_effort=false` 用于 explicit effort 证据缺失的
        /// 负向测试；其余行为与 `run_suite_with` 完全一致。
        async fn run_suite_with_modes(
            &self,
            kind: RunKind,
            emit_reasoning: bool,
            propagate_effort: bool,
        ) -> Vec<Evidence> {
            let (client_io, server_io) = duplex(1 << 16);
            let peer = SyntheticAppServer::spawn_with_modes(
                server_io,
                self.serving.front_door,
                self.token.clone(),
                emit_reasoning,
                propagate_effort,
            );
            let upstream = HarnessUpstream {
                state: &self.serving.state,
                front_door: self.serving.front_door,
                scope_id: self.scope_id.clone(),
                seam: self.serving.fault.clone(),
                shape: Arc::clone(&self.serving.request_shape),
                peer_disconnect: None,
            };
            let mut session = ModelSession::open_link(client_io, 7, self.serving.front_door)
                .await
                .expect("synthetic link handshake must succeed");
            let rows = run_model_cases_engine(&self.ctx, &mut session, &upstream, kind)
                .await
                .expect("suite must produce evidence rows");
            session.close().await.expect("session close must succeed");
            peer.shutdown().await;
            rows
        }
    }

    #[cfg(target_os = "macos")]
    fn row_json(row: &Evidence) -> Value {
        serde_json::from_str(&serde_json::to_string(row).unwrap()).unwrap()
    }

    /// F3 三 run 套件（同一引擎/serving 代码路径，synthetic provider/bearer）：
    /// 主批 10 个可继续 case（12 次真实转发，全 Measured）；stream_failure
    /// / stream_truncated 各自独立 terminal 批次（先真实转发，再失败/截断
    /// → Unknown 预留上界诚实入账并封批）。三 run 的 run_id 各自独立，
    /// case 并集恰好覆盖 12 —— 无「未知后仍跑后续 case」，无单批假 12/12。
    #[cfg(target_os = "macos")]
    #[tokio::test(flavor = "current_thread")]
    async fn synthetic_live_suite_drives_all_cases_with_real_attribution() {
        let _guard = ProxyRuntimeTestGuard::new();

        // ── 主批：10 个可继续 case ──
        let main_harness = LiveHarness::start(
            main_case_list(),
            LiveRouteCaps {
                compact: true,
                image: true,
            },
        )
        .await;
        let main_rows = main_harness.run_suite().await;
        super::super::isolation_probe::print_rows(&main_rows);
        assert_eq!(main_rows.len(), 10, "main batch = continuable cases only");
        let main_ordered = validate_run_cases(&main_harness.ctx.cases, &main_harness.ctx.caps)
            .expect("main case list must validate");
        assert_eq!(main_ordered, RunShape::Main);
        let main_expected: [(&str, u64); 10] = [
            (CASE_SINGLE_TURN, 1),
            (CASE_TOOL_ROUNDTRIP, 2),
            (CASE_STREAM_COMPLETED, 1),
            (CASE_LONG_HISTORY_RESUME, 3),
            (CASE_CONCURRENT_THREADS, 2),
            (CASE_REASONING_SAME_ROUTE, 1),
            (CASE_CANCEL, 1),
            (CASE_RECOVER, 1),
            (CASE_COMPACT, 1),
            (CASE_IMAGE, 1),
        ];
        for (index, (case, (name, expected_requests))) in
            canonical_main_order(main_ordered, &main_harness.ctx.cases)
                .iter()
                .zip(main_expected)
                .enumerate()
        {
            let _ = name;
            let row = row_json(&main_rows[index]);
            assert_eq!(row["case_id"], json!(case.case_id()));
            assert_eq!(
                row["outcome"],
                json!("PASS"),
                "case {} must pass: {row}",
                case.case_id()
            );
            assert_eq!(row["source"], json!("synthetic"), "{row}");
            assert_eq!(row["reason_code"], json!("ok"));
            assert_eq!(
                row["counts"]["upstream_requests"].as_u64().unwrap(),
                expected_requests,
                "{} upstream request attribution: {row}",
                case.case_id()
            );
            assert!(
                row["counts"]["input_tokens"].as_u64().unwrap() > 0 || expected_requests == 0,
                "{} must carry real measured input: {row}",
                case.case_id()
            );
        }
        // 主批：14 次预留 == 14 次真实转发（10 个 case + compact/image
        // 各 1 次真实上游），全部 Measured（无 Unknown）。
        let (received, matched) = main_harness.fixture.upstream_seen();
        assert_eq!((received, matched), (14, 14));
        assert_eq!(main_harness.serving.fault.forwards(), 14);
        let main_settlements = main_harness
            .serving
            .state
            .qualification_budget()
            .expect("serving budget")
            .settlements();
        assert_eq!(main_settlements.len(), 14);
        assert!(
            main_settlements
                .iter()
                .all(|row| matches!(row.outcome, SettlementOutcome::Measured(_))),
            "main batch must settle every attempt as measured"
        );
        assert_eq!(
            main_harness.fixture.server_referenced_for_test(),
            1,
            "reasoning replay must be observed exactly once"
        );
        assert_eq!(main_harness.fixture.reasoning_leak_for_test(), 0);
        // 撤销后重放：零新上游（consumer 撤销；主批未封闭，靠撤销闸）。
        let revoked_seen = main_harness.fixture.upstream_seen();
        let revoked_forwards = main_harness.serving.fault.forwards();
        main_harness
            .serving
            .state
            .revoke_consumer_for_test(&main_harness.token);
        let (client_io, server_io) = duplex(1 << 16);
        let peer = SyntheticAppServer::spawn(
            server_io,
            main_harness.serving.front_door,
            main_harness.token.clone(),
            true,
        );
        let mut session = ModelSession::open_link(client_io, 9, main_harness.serving.front_door)
            .await
            .expect("synthetic link handshake must succeed");
        let thread = session
            .start_thread(
                "/tmp/kaya-p0-live",
                false,
                Some(&format!("kaya/{ALIAS}")),
                false,
            )
            .await
            .unwrap();
        let started = session
            .turn_start(&thread, gateway_fixture::LIVE_Q_SINGLE)
            .await;
        drop(started);
        session.close().await.expect("session close must succeed");
        peer.shutdown().await;
        assert_eq!(main_harness.fixture.upstream_seen(), revoked_seen);
        assert_eq!(main_harness.serving.fault.forwards(), revoked_forwards);
        main_harness
            .serving
            .shutdown()
            .await
            .expect("main serving shutdown must succeed");
        main_harness
            .fixture
            .stop()
            .await
            .expect("fixture stop must drain");

        // ── terminal 批：stream_failure（F3 先转发后失败 → Unknown 封批） ──
        let failure_harness = LiveHarness::start(
            terminal_case(LiveCase::StreamFailure),
            LiveRouteCaps {
                compact: false,
                image: false,
            },
        )
        .await;
        assert_eq!(
            validate_run_cases(&failure_harness.ctx.cases, &failure_harness.ctx.caps).unwrap(),
            RunShape::Terminal(LiveCase::StreamFailure)
        );
        let failure_rows = failure_harness.run_suite().await;
        super::super::isolation_probe::print_rows(&failure_rows);
        assert_eq!(failure_rows.len(), 1);
        let failure_row = row_json(&failure_rows[0]);
        assert_eq!(failure_row["case_id"], json!(CASE_STREAM_FAILURE));
        assert_eq!(failure_row["outcome"], json!("PASS"), "{failure_row}");
        assert_eq!(failure_row["source"], json!("synthetic"));
        // F3：attempt 先真实转发到 provider（forwards==1，绝不记零用量）。
        assert_eq!(failure_harness.serving.fault.forwards(), 1);
        assert_eq!(failure_harness.fixture.upstream_seen().0, 1);
        // 结算 Unknown → 行内按预留上界诚实入账（requests=1, output=cap）。
        assert_eq!(
            failure_row["counts"]["upstream_requests"].as_u64().unwrap(),
            1,
            "{failure_row}"
        );
        assert!(
            failure_row["counts"]["input_tokens"].as_u64().unwrap() > 0,
            "unknown usage keeps the reservation, never zero: {failure_row}"
        );
        assert_eq!(
            failure_row["counts"]["output_tokens"].as_u64().unwrap(),
            super::super::gateway_fixture::LIVE_OUTPUT_CAP,
            "unknown usage reports the reserved output cap: {failure_row}"
        );
        assert!(
            failure_row["counts"]["cost_microusd"].as_u64().unwrap() > 0,
            "{failure_row}"
        );
        let failure_settlements = failure_harness
            .serving
            .state
            .qualification_budget()
            .expect("serving budget")
            .settlements();
        assert!(matches!(
            failure_settlements.first().map(|row| row.outcome),
            Some(SettlementOutcome::Unknown)
        ));
        // 封批证明：terminal 批封闭后重放零新上游。
        let closed_seen = failure_harness.fixture.upstream_seen();
        let (client_io, server_io) = duplex(1 << 16);
        let peer = SyntheticAppServer::spawn(
            server_io,
            failure_harness.serving.front_door,
            failure_harness.token.clone(),
            true,
        );
        let mut session =
            ModelSession::open_link(client_io, 11, failure_harness.serving.front_door)
                .await
                .expect("synthetic link handshake must succeed");
        let thread = session
            .start_thread(
                "/tmp/kaya-p0-live",
                false,
                Some(&format!("kaya/{ALIAS}")),
                false,
            )
            .await
            .unwrap();
        let started = session
            .turn_start(&thread, gateway_fixture::LIVE_Q_SINGLE)
            .await;
        drop(started);
        session.close().await.expect("session close must succeed");
        peer.shutdown().await;
        assert_eq!(
            failure_harness.fixture.upstream_seen(),
            closed_seen,
            "a closed terminal batch must send zero new upstream"
        );
        failure_harness
            .serving
            .shutdown()
            .await
            .expect("failure serving shutdown must succeed");
        failure_harness
            .fixture
            .stop()
            .await
            .expect("fixture stop must drain");

        // ── terminal 批：stream_truncated（真实首帧后终局前截断 → Unknown） ──
        let trunc_harness = LiveHarness::start(
            terminal_case(LiveCase::StreamTruncated),
            LiveRouteCaps {
                compact: false,
                image: false,
            },
        )
        .await;
        let trunc_rows = trunc_harness.run_suite().await;
        super::super::isolation_probe::print_rows(&trunc_rows);
        assert_eq!(trunc_rows.len(), 1);
        let trunc_row = row_json(&trunc_rows[0]);
        assert_eq!(trunc_row["case_id"], json!(CASE_STREAM_TRUNCATED));
        assert_eq!(trunc_row["outcome"], json!("PASS"), "{trunc_row}");
        assert_eq!(trunc_row["source"], json!("synthetic"));
        assert_eq!(trunc_harness.serving.fault.forwards(), 1);
        assert_eq!(trunc_harness.fixture.upstream_seen().0, 1);
        assert_eq!(
            trunc_row["counts"]["upstream_requests"].as_u64().unwrap(),
            1,
            "{trunc_row}"
        );
        assert!(
            trunc_row["counts"]["input_tokens"].as_u64().unwrap() > 0,
            "unknown usage keeps the reservation, never zero: {trunc_row}"
        );
        let trunc_settlements = trunc_harness
            .serving
            .state
            .qualification_budget()
            .expect("serving budget")
            .settlements();
        assert!(matches!(
            trunc_settlements.first().map(|row| row.outcome),
            Some(SettlementOutcome::Unknown)
        ));
        trunc_harness
            .serving
            .shutdown()
            .await
            .expect("trunc serving shutdown must succeed");
        trunc_harness
            .fixture
            .stop()
            .await
            .expect("fixture stop must drain");

        // ── 三 run 并集：恰好覆盖 12 个固定 case，run_id 各自独立 ──
        let mut all_rows = main_rows;
        all_rows.extend(failure_rows.iter().cloned());
        all_rows.extend(trunc_rows.iter().cloned());
        let mut case_ids: Vec<String> = all_rows
            .iter()
            .map(|row| row_json(row)["case_id"].as_str().unwrap().to_string())
            .collect();
        case_ids.sort();
        case_ids.dedup();
        assert_eq!(
            case_ids.len(),
            12,
            "three runs must cover 12 cases exactly once: {case_ids:?}"
        );
        let mut run_ids: Vec<String> = all_rows
            .iter()
            .map(|row| row_json(row)["run_id"].as_str().unwrap().to_string())
            .collect();
        run_ids.sort();
        run_ids.dedup();
        assert_eq!(run_ids.len(), 3, "main + two terminal runs: {run_ids:?}");
    }

    // ── Task 4C R3：RunKind::Live 分支的运行时套件（test-only 探针） ─────────

    /// test-only `RunKind::Live` 分支运行时套件：用本机合成 fixture 驱动
    /// single / tool / long-history / reasoning / cancel / recover 的 live
    /// 断言（completed + 身份 + 非空输出 + Measured usage + 实际工具应答 +
    /// 两回合 reasoning 证据）。证据行**只在内存断言**，不打印、不落盘；
    /// synthetic fixture 只服务测试分支，绝不进入正式 live 证据。
    #[cfg(target_os = "macos")]
    #[tokio::test(flavor = "current_thread")]
    async fn live_branch_runtime_suite_uses_provider_independent_assertions() {
        let _guard = ProxyRuntimeTestGuard::new();
        let harness = LiveHarness::start(
            vec![
                LiveCase::SingleTurn,
                LiveCase::ToolRoundtrip,
                LiveCase::LongHistoryResume,
                LiveCase::ReasoningSameRoute,
            ],
            LiveRouteCaps::default(),
        )
        .await;
        let rows = harness.run_suite_with(RunKind::Live, true).await;
        assert_eq!(rows.len(), 4);
        for row in &rows {
            let row = row_json(row);
            assert_eq!(row["source"], json!("live_model"), "{row}");
            assert_eq!(row["outcome"], json!("PASS"), "{row}");
            assert_eq!(row["reason_code"], json!("ok"), "{row}");
            assert!(
                row["counts"]["input_tokens"].as_u64().unwrap_or(0) > 0,
                "live rows must carry real measured input: {row}"
            );
            assert!(
                row["counts"]["output_tokens"].as_u64().unwrap_or(0) > 0,
                "live rows must carry real measured output: {row}"
            );
        }
        // Task 5B：只有 ToolRoundtrip 与 ReasoningSameRoute 两回合发送
        // effort；ToolRoundtrip 的 tool 回合有两次上游 attempt（tool call +
        // 回填后继续），两次都继承该回合 effort，ReasoningSameRoute 一次 ——
        // 恰好 3 次，且没有其他 case 发送。
        assert_eq!(
            harness
                .serving
                .request_shape
                .reasoning_effort_high_requests(),
            3,
            "only the two reasoning turns' attempts may send effort=high"
        );
        harness
            .serving
            .shutdown()
            .await
            .expect("serving shutdown must succeed");
        harness
            .fixture
            .stop()
            .await
            .expect("fixture stop must drain");
    }

    /// 负向：reasoning 缺失时 live `model_reasoning_same_route` 不得 PASS。
    /// 关闭合成对端的 reasoning 投影/历史后，tool 回合无 reasoning 投影、
    /// 第二回合的实际上游请求也不含 `type=reasoning` item，两行都必须 FAIL。
    #[cfg(target_os = "macos")]
    #[tokio::test(flavor = "current_thread")]
    async fn live_reasoning_requires_real_reasoning_projection() {
        let _guard = ProxyRuntimeTestGuard::new();
        let harness = LiveHarness::start(
            vec![LiveCase::ToolRoundtrip, LiveCase::ReasoningSameRoute],
            LiveRouteCaps::default(),
        )
        .await;
        let rows = harness.run_suite_with(RunKind::Live, false).await;
        assert_eq!(rows.len(), 2);
        let tool = row_json(&rows[0]);
        let reasoning = row_json(&rows[1]);
        assert_eq!(tool["case_id"], json!(CASE_TOOL_ROUNDTRIP));
        assert_eq!(tool["source"], json!("live_model"));
        // 工具往返本身是正确的（真实调用/应答 + 非空输出 + Measured），
        // 不因缺少 reasoning 而失败。
        assert_eq!(tool["outcome"], json!("PASS"), "{tool}");
        assert_eq!(reasoning["case_id"], json!(CASE_REASONING_SAME_ROUTE));
        assert_eq!(reasoning["source"], json!("live_model"));
        assert_eq!(
            reasoning["outcome"],
            json!("FAIL"),
            "missing reasoning must never PASS: {reasoning}"
        );
        harness
            .serving
            .shutdown()
            .await
            .expect("serving shutdown must succeed");
        harness
            .fixture
            .stop()
            .await
            .expect("fixture stop must drain");
    }

    /// Task 5B 负向：其余 reasoning 证据齐全（tool 投影、回带 reasoning item、
    /// 本回合投影、非空 completed + Measured），但上游请求缺 explicit
    /// `reasoning.effort=high` 时，`model_reasoning_same_route` 仍必须 FAIL；
    /// tool 往返本身仍 PASS。
    #[cfg(target_os = "macos")]
    #[tokio::test(flavor = "current_thread")]
    async fn live_reasoning_requires_explicit_effort_evidence() {
        let _guard = ProxyRuntimeTestGuard::new();
        let harness = LiveHarness::start(
            vec![LiveCase::ToolRoundtrip, LiveCase::ReasoningSameRoute],
            LiveRouteCaps::default(),
        )
        .await;
        let rows = harness
            .run_suite_with_modes(RunKind::Live, true, false)
            .await;
        assert_eq!(rows.len(), 2);
        let tool = row_json(&rows[0]);
        let reasoning = row_json(&rows[1]);
        assert_eq!(tool["case_id"], json!(CASE_TOOL_ROUNDTRIP));
        assert_eq!(tool["outcome"], json!("PASS"), "{tool}");
        assert_eq!(reasoning["case_id"], json!(CASE_REASONING_SAME_ROUTE));
        assert_eq!(
            reasoning["outcome"],
            json!("FAIL"),
            "missing explicit effort must never PASS: {reasoning}"
        );
        assert_eq!(
            harness
                .serving
                .request_shape
                .reasoning_effort_high_requests(),
            0,
            "disabled propagation must keep the effort count zero"
        );
        harness
            .serving
            .shutdown()
            .await
            .expect("serving shutdown must succeed");
        harness
            .fixture
            .stop()
            .await
            .expect("fixture stop must drain");
    }

    /// Task 5E：qualification live serving 装配必须把进程内代理运行态从
    /// `Loading` 初始化为显式 Direct，使 `ProxyScope::Gateway` 不再 fail-closed；
    /// Direct 不读取 env/PAC。宿主 HTTP(S)_PROXY 设为不可达地址也不影响。
    #[cfg(target_os = "macos")]
    #[tokio::test(flavor = "current_thread")]
    async fn live_serving_installs_direct_gateway_proxy_runtime() {
        struct EnvRestore(Vec<(&'static str, Option<std::ffi::OsString>)>);
        impl Drop for EnvRestore {
            fn drop(&mut self) {
                for (key, value) in self.0.drain(..) {
                    unsafe {
                        match value {
                            Some(value) => std::env::set_var(key, value),
                            None => std::env::remove_var(key),
                        }
                    }
                }
            }
        }
        let _guard = ProxyRuntimeTestGuard::new();
        crate::net::proxy::install_loading();
        assert!(
            crate::net::proxy::current_resolved_for_scope(crate::net::proxy::ProxyScope::Gateway)
                .is_err(),
            "precondition: runtime starts Loading"
        );
        const KEYS: [&str; 3] = ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"];
        let _restore = EnvRestore(
            KEYS.iter()
                .map(|key| (*key, std::env::var_os(key)))
                .collect(),
        );
        for key in KEYS {
            unsafe { std::env::set_var(key, "http://127.0.0.1:1") };
        }
        let harness =
            LiveHarness::start(vec![LiveCase::SingleTurn], LiveRouteCaps::default()).await;
        let resolved =
            crate::net::proxy::current_resolved_for_scope(crate::net::proxy::ProxyScope::Gateway)
                .expect("gateway scope must resolve after live serving");
        assert!(
            !resolved.config().enabled,
            "qualification live serving must install explicit Direct"
        );
        assert!(resolved.config().direct_scopes.is_empty());
        harness
            .serving
            .shutdown()
            .await
            .expect("serving shutdown must succeed");
        harness
            .fixture
            .stop()
            .await
            .expect("fixture stop must drain");
    }

    // ── Task 4C：真实私有 binary 的 compact/image 正向资格 ──────────────────

    /// 公开路由投影的 serving 快照：目录 / scope / grant 同一四元组，
    /// base_url 指向本机合成上游（`serve_live_gateway` 会再重指故障缝 tap）。
    /// catalog slug 是 wire 别名段（`kaya/` 之后），路由 alias 是 consumer
    /// grant 与 scope 路由逐字使用的 wire 别名 —— 与授权 live 的壳层装配
    /// 同一口径，任何意外的上游请求都不会被别名闸 / consumer 闸静默挡掉。
    #[cfg(target_os = "macos")]
    pub(super) fn projected_snapshot(
        public: &PublicRoute,
        upstream_origin: String,
        bearer: &str,
    ) -> crate::gateway::state::RouteSnapshot {
        use crate::gateway::state::{CatalogEntry, EntryRoute, RouteAuth, RouteSnapshot};
        let route_id = format!("{}:{}", public.provider_id(), public.model_id());
        let entry = EntryRoute {
            base_url: upstream_origin,
            model: public.model_id().into(),
            api_key: Some(bearer.to_string()),
            auth: RouteAuth::Bearer,
            oauth_bearer: true,
            provider_id: public.provider_id().into(),
            protocol: Some(Protocol::OpenAiResponses),
            adapter: None,
            alias: public.wire_alias(),
            route_id: route_id.clone(),
            ..EntryRoute::default()
        };
        let catalog = CatalogEntry {
            provider_id: public.provider_id().into(),
            model_id: public.model_id().into(),
            slug: Some(public.alias().into()),
            routes: [(Protocol::OpenAiResponses, entry)].into(),
            ..CatalogEntry::default()
        };
        let mut snapshot = RouteSnapshot::default();
        snapshot.catalog = [(route_id, catalog)].into();
        snapshot.strict_unknown = true;
        snapshot
    }

    // ── Task 4C：批准 output cap 注入（预算预留之前） ──────────────────────

    /// serving-only harness：fixture（LiveModel 场景、真实 usage 回填）→
    /// 故障缝 tap → serving gateway（live 硬预算 + 批准 cap 注入）。
    #[cfg(target_os = "macos")]
    struct CapHarness {
        fixture: GatewayFixture,
        serving: LiveServing,
        token: String,
    }

    #[cfg(target_os = "macos")]
    async fn start_cap_harness() -> CapHarness {
        let fixture =
            GatewayFixture::start_live(fixture_route(), live_limits().to_totals(), live_price())
                .await
                .expect("live fixture must start");
        let token = consumer_token();
        let scope_id = format!("scope-{}", uuid::Uuid::new_v4().simple());
        let serving = serve_live_gateway(LiveServingArgs {
            snapshot: synthetic_snapshot(
                format!("http://{}", fixture.upstream_endpoint()),
                gateway_fixture::UPSTREAM_CREDENTIAL,
            ),
            token: token.clone(),
            scope_id: scope_id.clone(),
            limits: live_limits(),
            unit_price: live_price(),
            model: MODEL.into(),
            token_vault_key: format!("kayagw_{}", uuid::Uuid::new_v4().simple()),
            output_cap: LIVE_OUTPUT_CAP,
        })
        .await
        .expect("live serving must start");
        // 直连 serving 前门的请求方就是测试进程本身：grant 按它绑定
        // （与合成 App Server 同一口径）。
        serving.state.install_consumer_for_test(
            &token,
            capability::ConsumerGrant {
                scope_id: scope_id.clone(),
                endpoint: serving.front_door,
                process: test_process_identity(),
                route: capability::ConsumerRouteIdentity {
                    provider_id: LIVE_ROUTE_NATIVE.into(),
                    model_id: MODEL.into(),
                    protocol: Protocol::OpenAiResponses,
                    alias: ALIAS.into(),
                },
                kind: capability::ConsumerKind::CodexSidecar,
                expires_at: capability::now_unix_secs() + 600,
                revision: 0,
            },
        );
        CapHarness {
            fixture,
            serving,
            token,
        }
    }

    #[cfg(target_os = "macos")]
    async fn post_serving(
        front_door: SocketAddr,
        token: &str,
        path: &str,
        body: &[u8],
    ) -> (reqwest::StatusCode, Vec<u8>) {
        let response = reqwest::Client::builder()
            .no_proxy()
            .http1_only()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .timeout(Duration::from_secs(10))
            .build()
            .expect("serving client")
            .post(format!("http://{front_door}{path}"))
            .bearer_auth(token)
            .header("content-type", "application/json")
            .body(body.to_vec())
            .send()
            .await
            .expect("serving request");
        let status = response.status();
        let bytes = response
            .bytes()
            .await
            .map(|bytes| bytes.to_vec())
            .unwrap_or_default();
        (status, bytes)
    }

    #[cfg(target_os = "macos")]
    fn cap_test_body(question: &str) -> serde_json::Value {
        json!({
            "model": super::super::launch::SIDECAR_WIRE_MODEL,
            "input": [{"type":"message","role":"user","content":[{"type":"input_text","text": question}]}],
            "stream": true,
        })
    }

    /// Task 5K：shutdown 必须显式通知 gateway 与 tap，并在有界窗口内完成；
    /// 不得只打印 `shutdown window expired` 后把 tap / relay 任务留在后台
    ///（r10 的 ~14 分钟空转发生在 artifact 退出后的收尾路径）。
    #[cfg(target_os = "macos")]
    #[tokio::test(flavor = "current_thread")]
    async fn live_serving_shutdown_is_bounded_and_stops_the_tap() {
        let _guard = ProxyRuntimeTestGuard::new();
        let harness = start_cap_harness().await;
        let tap_addr = harness.serving.tap_addr;
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            harness.serving.shutdown(),
        )
        .await
        .expect("serving shutdown must finish inside the bounded window")
        .expect("serving shutdown must return Ok");
        assert!(
            tokio::net::TcpStream::connect(tap_addr).await.is_err(),
            "tap listener must be closed after shutdown"
        );
        harness
            .fixture
            .stop()
            .await
            .expect("fixture stop must drain");
    }

    /// 缺 cap 的请求在**预算预留之前**被注入批准 cap：provider 实际收到
    /// 同一 body（含 cap），预留与结算都按注入后的 body 计算。
    #[cfg(target_os = "macos")]
    #[tokio::test(flavor = "current_thread")]
    async fn live_serving_injects_the_approved_output_cap_before_reservation() {
        let _guard = ProxyRuntimeTestGuard::new();
        let harness = start_cap_harness().await;
        let original = serde_json::to_vec(&cap_test_body(LIVE_Q_SINGLE)).unwrap();
        assert!(
            !String::from_utf8_lossy(&original).contains("max_output_tokens"),
            "test request must start without an output cap"
        );
        let (status, _body) = post_serving(
            harness.serving.front_door,
            &harness.token,
            "/v1/responses",
            &original,
        )
        .await;
        assert_eq!(status, 200);
        assert_eq!(harness.fixture.upstream_seen(), (1, 1));
        assert_eq!(
            harness.fixture.max_output_tokens_seen_for_test(),
            vec![LIVE_OUTPUT_CAP]
        );
        let settlements = harness
            .serving
            .state
            .qualification_budget()
            .expect("serving budget")
            .settlements();
        assert_eq!(settlements.len(), 1);
        let row = &settlements[0];
        assert_eq!(row.reserved.output_tokens, LIVE_OUTPUT_CAP);
        match row.outcome {
            SettlementOutcome::Measured(totals) => {
                assert_eq!(totals.input_tokens, row.reserved.input_tokens);
            }
            ref other => panic!("cap-injected attempt must settle measured: {other:?}"),
        }
        // 预留输入 == provider 实际收到的 body 字节数（同一 body）。
        assert_eq!(
            harness.fixture.last_body_len_for_test() as u64,
            row.reserved.input_tokens
        );
        assert!(
            row.reserved.input_tokens > original.len() as u64,
            "injected body must be larger than the cap-less request"
        );
        harness
            .serving
            .shutdown()
            .await
            .expect("serving shutdown must succeed");
        harness
            .fixture
            .stop()
            .await
            .expect("fixture stop must drain");
    }

    /// Task 5B / #8：只统计鉴权通过并真实 2xx 转发到上游的 `reasoning.effort=high`
    /// （严格字符串）；low/缺失/非字符串都不计。计数发生在 `LiveTap::tap_respond`
    /// 收到 2xx 上游响应之后，零内容、无正文/ID/header 留存。
    #[cfg(target_os = "macos")]
    #[tokio::test(flavor = "current_thread")]
    async fn live_request_shape_counts_reasoning_effort_high_only() {
        let _guard = ProxyRuntimeTestGuard::new();
        let harness = start_cap_harness().await;
        let mut high = cap_test_body(LIVE_Q_SINGLE);
        high["reasoning"] = json!({"effort": "high"});
        let (status, _) = post_serving(
            harness.serving.front_door,
            &harness.token,
            "/v1/responses",
            &serde_json::to_vec(&high).unwrap(),
        )
        .await;
        assert_eq!(status, 200);
        assert_eq!(
            harness
                .serving
                .request_shape
                .reasoning_effort_high_requests(),
            1
        );

        for value in [json!("low"), json!(7), Value::Null] {
            let mut body = cap_test_body(LIVE_Q_SINGLE);
            body["reasoning"] = json!({"effort": value});
            let _ = post_serving(
                harness.serving.front_door,
                &harness.token,
                "/v1/responses",
                &serde_json::to_vec(&body).unwrap(),
            )
            .await;
        }
        let _ = post_serving(
            harness.serving.front_door,
            &harness.token,
            "/v1/responses",
            &serde_json::to_vec(&cap_test_body(LIVE_Q_SINGLE)).unwrap(),
        )
        .await;
        assert_eq!(
            harness
                .serving
                .request_shape
                .reasoning_effort_high_requests(),
            1,
            "only exact reasoning.effort=high may increment"
        );
        harness
            .serving
            .shutdown()
            .await
            .expect("serving shutdown must succeed");
        harness
            .fixture
            .stop()
            .await
            .expect("fixture stop must drain");
    }

    /// Task 5C：前门只对精确 Responses POST 计数，并按返回给 App Server 的
    /// 状态桶计数；非前门路径不计入。证明 SingleTurn 的 App Server 是否
    /// 真的到达前门以及拿到的 HTTP 状态类别。
    #[cfg(target_os = "macos")]
    #[tokio::test(flavor = "current_thread")]
    async fn live_front_door_counts_requests_and_status_buckets() {
        let _guard = ProxyRuntimeTestGuard::new();
        let harness = start_cap_harness().await;
        let good = serde_json::to_vec(&cap_test_body(LIVE_Q_SINGLE)).unwrap();
        harness
            .serving
            .request_shape
            .begin_first_front_door_capture();
        let (status, _) = post_serving(
            harness.serving.front_door,
            &harness.token,
            "/v1/responses",
            &good,
        )
        .await;
        assert_eq!(status, 200);
        assert_eq!(
            harness.serving.request_shape.first_front_door_status(),
            200,
            "the first exact Responses POST response status is captured"
        );
        let over = serde_json::to_vec(&json!({
            "model": super::super::launch::SIDECAR_WIRE_MODEL,
            "input": [{"type":"message","role":"user","content":[{"type":"input_text","text": LIVE_Q_SINGLE}]}],
            "stream": true,
            "max_output_tokens": LIVE_OUTPUT_CAP + 1,
        }))
        .unwrap();
        let (status, _) = post_serving(
            harness.serving.front_door,
            &harness.token,
            "/v1/responses",
            &over,
        )
        .await;
        assert_eq!(status, 400);
        let (status, _) = post_serving(
            harness.serving.front_door,
            &harness.token,
            "/v1/responses",
            b"not json",
        )
        .await;
        assert_eq!(status, 400);
        assert_eq!(
            harness.serving.request_shape.last_front_door_status(),
            400,
            "the latest front-door response status is recorded numerically"
        );
        assert_eq!(
            harness.serving.request_shape.first_front_door_status(),
            200,
            "later front-door 4xx responses must not overwrite first_status"
        );
        // 再来一个成功请求，把数值状态与 400 区分开；随后的非前门
        // 400 不得改写它（非前门响应不计数、也不记录状态）。
        let (status, _) = post_serving(
            harness.serving.front_door,
            &harness.token,
            "/v1/responses",
            &good,
        )
        .await;
        assert_eq!(status, 200);
        assert_eq!(harness.serving.request_shape.last_front_door_status(), 200);
        // 非精确前门路径：返回 400 但不计入前门请求/状态桶。
        let (status, _) = post_serving(
            harness.serving.front_door,
            &harness.token,
            "/v1/chat/completions",
            &good,
        )
        .await;
        assert_eq!(status, 400);
        assert_eq!(
            harness.serving.request_shape.last_front_door_status(),
            200,
            "non-front-door responses must not be recorded"
        );

        let shape = &harness.serving.request_shape;
        assert_eq!(shape.front_door_requests(), 4);
        let counts = shape.front_door_status_counts();
        assert_eq!(counts[0], 2, "200 bucket");
        assert_eq!(counts[1], 2, "400 bucket");
        assert_eq!(counts[9], 0, "other bucket");
        assert_eq!(counts.iter().sum::<usize>(), 4);

        harness
            .serving
            .shutdown()
            .await
            .expect("serving shutdown must succeed");
        harness
            .fixture
            .stop()
            .await
            .expect("fixture stop must drain");
    }

    /// 超 cap / 非法 JSON / 错误路径：400 且零上游零结算；已存在且不超过
    /// 批准 cap 的值保留（不覆盖调用方给定的更小 cap）。
    #[cfg(target_os = "macos")]
    #[tokio::test(flavor = "current_thread")]
    async fn live_serving_rejects_over_cap_malformed_and_wrong_path_with_zero_upstream() {
        let _guard = ProxyRuntimeTestGuard::new();
        let harness = start_cap_harness().await;
        let over = serde_json::to_vec(&json!({
            "model": super::super::launch::SIDECAR_WIRE_MODEL,
            "input": [{"type":"message","role":"user","content":[{"type":"input_text","text": LIVE_Q_SINGLE}]}],
            "stream": true,
            "max_output_tokens": LIVE_OUTPUT_CAP + 1,
        }))
        .unwrap();
        let (status, _) = post_serving(
            harness.serving.front_door,
            &harness.token,
            "/v1/responses",
            &over,
        )
        .await;
        assert_eq!(status, 400, "over-cap request must fail closed");
        let (status, _) = post_serving(
            harness.serving.front_door,
            &harness.token,
            "/v1/responses",
            b"not json",
        )
        .await;
        assert_eq!(status, 400, "malformed body must fail closed");
        let body = serde_json::to_vec(&cap_test_body(LIVE_Q_SINGLE)).unwrap();
        let (status, _) = post_serving(
            harness.serving.front_door,
            &harness.token,
            "/v1/chat/completions",
            &body,
        )
        .await;
        assert_eq!(status, 400, "non-approved path must fail closed");
        assert_eq!(harness.fixture.upstream_seen(), (0, 0));
        assert!(harness
            .serving
            .state
            .qualification_budget()
            .expect("budget")
            .settlements()
            .is_empty());

        // 已存在且 <= 批准 cap 的值保留，并真实发往 provider。
        let smaller = serde_json::to_vec(&json!({
            "model": super::super::launch::SIDECAR_WIRE_MODEL,
            "input": [{"type":"message","role":"user","content":[{"type":"input_text","text": LIVE_Q_SINGLE}]}],
            "stream": true,
            "max_output_tokens": 128,
        }))
        .unwrap();
        let (status, _) = post_serving(
            harness.serving.front_door,
            &harness.token,
            "/v1/responses",
            &smaller,
        )
        .await;
        assert_eq!(status, 200);
        assert_eq!(harness.fixture.upstream_seen(), (1, 1));
        assert_eq!(harness.fixture.max_output_tokens_seen_for_test(), vec![128]);
        let settlements = harness
            .serving
            .state
            .qualification_budget()
            .expect("budget")
            .settlements();
        assert_eq!(settlements.len(), 1);
        assert_eq!(settlements[0].reserved.output_tokens, 128);
        harness
            .serving
            .shutdown()
            .await
            .expect("serving shutdown must succeed");
        harness
            .fixture
            .stop()
            .await
            .expect("fixture stop must drain");
    }

    // ── Task 4C：真实私有 binary 的 compact/image 正向资格 ──────────────────

    /// 真实私有进程（`open_process`）+ 本机合成上游（`LiveModel` 场景，
    /// 真实 usage 回填）。每个 Responses 请求在预算预留前被注入批准 cap，
    /// provider 实际收到同一 body；两行 `real_binary` 证据必须 PASS 并带
    /// 实测 usage。全程只连 127.0.0.1，零真实供应商请求、零 keychain。
    #[cfg(target_os = "macos")]
    #[tokio::test(flavor = "current_thread")]
    #[ignore = "requires KAYA_CODEX_P0_PRIVATE=1 + CODEX_P0_PRIVATE_BIN"]
    async fn real_private_optional_positives() {
        let _guard = ProxyRuntimeTestGuard::new();
        let Some(binary) = super::super::isolation_probe::private_binary() else {
            eprintln!(
                "EVIDENCE {CASE_COMPACT} / {CASE_IMAGE}: NOT_RUN                  (requires KAYA_CODEX_P0_PRIVATE=1 + CODEX_P0_PRIVATE_BIN)"
            );
            return;
        };
        let public = PublicRoute::deepseek_v4_1_flash();
        let fixture = GatewayFixture::start_live_projected(
            public.route_identity(),
            public.clone(),
            live_limits().to_totals(),
            live_price(),
        )
        .await
        .expect("projected live fixture must start");
        let token = consumer_token();
        let scope_id = format!("scope-{}", uuid::Uuid::new_v4().simple());
        let serving = serve_live_gateway(LiveServingArgs {
            snapshot: projected_snapshot(
                &public,
                format!("http://{}", fixture.upstream_endpoint()),
                gateway_fixture::UPSTREAM_CREDENTIAL,
            ),
            token: token.clone(),
            scope_id: scope_id.clone(),
            limits: live_limits(),
            unit_price: live_price(),
            model: public.model_id().into(),
            token_vault_key: format!("kayagw_{}", uuid::Uuid::new_v4().simple()),
            output_cap: LIVE_OUTPUT_CAP,
        })
        .await
        .expect("live serving must start");
        let (_root, policy) =
            super::super::isolation_probe::private_policy(&binary, &[serving.front_door.port()]);
        let artifact = policy.evidence_artifact_sha256();
        let config = ModelProbeConfig {
            policy,
            state: Arc::clone(&serving.state),
            route: public.route_identity(),
            alias: public.wire_alias(),
            run_id: format!("run-{}", uuid::Uuid::new_v4().simple()),
            code_ref: super::super::launch::SOURCE_REVISION.to_string(),
            artifact_sha256: Some(artifact.clone()),
            limits: live_limits(),
            cases: vec![LiveCase::Compact, LiveCase::Image],
            channel: GatewayChannel {
                endpoint: serving.front_door,
                token_env: GATEWAY_TOKEN_ENV,
                token: token.clone(),
                scope_id: scope_id.clone(),
            },
            caps: LiveRouteCaps {
                compact: true,
                image: true,
            },
            fault: serving.fault.clone(),
            resume_thread_id: None,
            request_shape: Arc::clone(&serving.request_shape),
        };
        let rows = run_optional_positive_cases(&config)
            .await
            .expect("real-binary optional positives must produce evidence rows");
        super::super::isolation_probe::print_rows(&rows);
        assert_eq!(rows.len(), 2, "exactly the two optional positive cases");
        for (row, case_id) in rows.iter().zip([CASE_COMPACT, CASE_IMAGE]) {
            let row = row_json(row);
            assert_eq!(row["case_id"], json!(case_id));
            assert_eq!(row["outcome"], json!("PASS"), "{row}");
            assert_eq!(row["source"], json!("real_binary"), "{row}");
            assert_eq!(row["reason_code"], json!("ok"), "{row}");
            assert_eq!(row["artifact_sha256"], json!(artifact), "{row}");
            assert_eq!(
                row["schema_sha256"],
                json!(super::super::launch::SCHEMA_SHA256)
            );
            assert_eq!(row["route_ref"]["provider_id"], json!("p_571181de"));
            assert_eq!(row["route_ref"]["model_id"], json!("deepseek-v4.1-flash"));
            assert_eq!(row["route_ref"]["protocol"], json!("responses"));
            assert_eq!(row["route_ref"]["alias"], json!("kaya/deepseek-v4-1-flash"));
            assert!(
                row["counts"]["upstream_requests"].as_u64().unwrap_or(0) >= 1,
                "each positive case must attempt the provider: {row}"
            );
            assert!(
                row["counts"]["logical_turns"].as_u64().unwrap_or(0) >= 1,
                "each positive case must complete a logical turn: {row}"
            );
            assert!(
                row["counts"]["input_tokens"].as_u64().unwrap_or(0) > 0,
                "measured input usage is required: {row}"
            );
            assert!(
                row["counts"]["output_tokens"].as_u64().unwrap_or(0) > 0,
                "measured output usage is required: {row}"
            );
            assert!(
                row["counts"]["cost_microusd"].as_u64().unwrap_or(0) > 0,
                "measured cost is required: {row}"
            );
        }
        // provider 实收批准 cap；图片载体与 compaction 各一次；全量 matched。
        let seen = fixture.upstream_seen();
        assert_eq!(
            seen.0, 2,
            "compact + image each attempt one provider request"
        );
        assert_eq!(
            seen.0, seen.1,
            "every provider request must match: {seen:?}"
        );
        assert_eq!(
            fixture.max_output_tokens_seen_for_test(),
            vec![LIVE_OUTPUT_CAP; 2],
            "every provider request must carry the approved cap"
        );
        assert_eq!(fixture.image_carrier_for_test(), 1);
        assert_eq!(fixture.compaction_requests_for_test(), 1);
        assert_eq!(serving.fault.forwards(), seen.0);
        let settlements = serving
            .state
            .qualification_budget()
            .expect("serving budget")
            .settlements();
        assert_eq!(settlements.len(), 2);
        assert!(settlements
            .iter()
            .all(|row| matches!(row.outcome, SettlementOutcome::Measured(_))));
        assert!(settlements
            .iter()
            .all(|row| row.reserved.output_tokens == LIVE_OUTPUT_CAP));
        serving
            .shutdown()
            .await
            .expect("serving shutdown must succeed");
        fixture.stop().await.expect("fixture stop must drain");
    }

    // ── Task 4C R1：真实私有 binary 的完整 12-case 开发矩阵 ──────────────────

    #[cfg(target_os = "macos")]
    struct RealMatrixCounters {
        seen: (usize, usize),
        forwards: usize,
        caps: Vec<u64>,
        settlements: Vec<AttemptSettlement>,
        image_carrier: usize,
        compaction_requests: usize,
    }

    /// 单 run 的真实私有 binary 装配：新 serving/fixture（独立预算），
    /// `shared_root` 给出时复用同一 CODEX_HOME（跨进程 persisted recover）。
    #[cfg(target_os = "macos")]
    #[allow(clippy::too_many_arguments)]
    async fn run_real_matrix_run(
        binary: &std::path::Path,
        public: &PublicRoute,
        cases: Vec<LiveCase>,
        caps: LiveRouteCaps,
        resume_thread_id: Option<String>,
        shared_root: Option<&std::path::Path>,
    ) -> (ModelRunOutcome, RealMatrixCounters) {
        let fixture = GatewayFixture::start_live_projected(
            public.route_identity(),
            public.clone(),
            live_limits().to_totals(),
            live_price(),
        )
        .await
        .expect("projected live fixture must start");
        let token = consumer_token();
        let scope_id = format!("scope-{}", uuid::Uuid::new_v4().simple());
        let serving = serve_live_gateway(LiveServingArgs {
            snapshot: projected_snapshot(
                public,
                format!("http://{}", fixture.upstream_endpoint()),
                gateway_fixture::UPSTREAM_CREDENTIAL,
            ),
            token: token.clone(),
            scope_id: scope_id.clone(),
            limits: live_limits(),
            unit_price: live_price(),
            model: public.model_id().into(),
            token_vault_key: format!("kayagw_{}", uuid::Uuid::new_v4().simple()),
            output_cap: LIVE_OUTPUT_CAP,
        })
        .await
        .expect("live serving must start");
        let owned_root = if shared_root.is_some() {
            None
        } else {
            Some(
                tempfile::Builder::new()
                    .prefix("kaya-4c-r1-")
                    .permissions({
                        use std::os::unix::fs::PermissionsExt;
                        std::fs::Permissions::from_mode(0o700)
                    })
                    .tempdir()
                    .expect("private temp root"),
            )
        };
        let root = shared_root
            .map(std::path::Path::to_path_buf)
            .or_else(|| owned_root.as_ref().map(|dir| dir.path().to_path_buf()))
            .expect("root present");
        let policy = super::super::isolation_probe::private_policy_at(
            binary,
            &root,
            &[serving.front_door.port()],
        );
        let artifact = policy.evidence_artifact_sha256();
        let config = ModelProbeConfig {
            policy,
            state: Arc::clone(&serving.state),
            route: public.route_identity(),
            alias: public.wire_alias(),
            run_id: format!("run-{}", uuid::Uuid::new_v4().simple()),
            code_ref: super::super::launch::SOURCE_REVISION.to_string(),
            artifact_sha256: Some(artifact),
            limits: live_limits(),
            cases,
            channel: GatewayChannel {
                endpoint: serving.front_door,
                token_env: GATEWAY_TOKEN_ENV,
                token: token.clone(),
                scope_id: scope_id.clone(),
            },
            caps,
            fault: serving.fault.clone(),
            resume_thread_id,
            request_shape: Arc::clone(&serving.request_shape),
        };
        let outcome = run_private_cases_with_handoff(&config)
            .await
            .expect("real-binary matrix run must produce evidence rows");
        let counters = RealMatrixCounters {
            seen: fixture.upstream_seen(),
            forwards: serving.fault.forwards(),
            caps: fixture.max_output_tokens_seen_for_test(),
            settlements: serving
                .state
                .qualification_budget()
                .expect("serving budget")
                .settlements(),
            image_carrier: fixture.image_carrier_for_test(),
            compaction_requests: fixture.compaction_requests_for_test(),
        };
        serving
            .shutdown()
            .await
            .expect("serving shutdown must succeed");
        fixture.stop().await.expect("fixture stop must drain");
        (outcome, counters)
    }

    /// #43：按 `run_private_cases_with_handoff` 返回的经验证 `expected_thread_id` 唯一匹配
    /// 持久化普通 rollout 文件（经 `symlink_metadata` 忽略符号链接与非普通文件），
    /// 绝不靠排序后 `pop()` 猜文件名。
    #[cfg(target_os = "macos")]
    fn verify_unique_cancel_rollout(
        root: &std::path::Path,
        expected_thread_id: &str,
    ) -> std::path::PathBuf {
        let mut matching: Vec<std::path::PathBuf> = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let Ok(meta) = std::fs::symlink_metadata(&path) else {
                    continue;
                };
                let ft = meta.file_type();
                if ft.is_symlink() {
                    continue;
                }
                if ft.is_dir() {
                    stack.push(path);
                } else if ft.is_file() && path.extension().and_then(|e| e.to_str()) == Some("jsonl")
                {
                    let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                        continue;
                    };
                    let suffix: String = stem
                        .chars()
                        .rev()
                        .take(36)
                        .collect::<String>()
                        .chars()
                        .rev()
                        .collect();
                    if suffix == expected_thread_id {
                        matching.push(path);
                    }
                }
            }
        }
        assert_eq!(
            matching.len(),
            1,
            "cancelled thread must persist exactly one regular rollout matching the verified cancel_thread_id"
        );
        matching.remove(0)
    }

    #[cfg(target_os = "macos")]
    fn assert_real_row(row: &Evidence, expected_requests: u64, artifact: &str) {
        let row = row_json(row);
        assert_eq!(row["source"], json!("real_binary"), "{row}");
        assert_eq!(row["outcome"], json!("PASS"), "{row}");
        assert_eq!(row["reason_code"], json!("ok"), "{row}");
        assert_eq!(row["artifact_sha256"], json!(artifact), "{row}");
        assert_eq!(
            row["schema_sha256"],
            json!(super::super::launch::SCHEMA_SHA256)
        );
        assert_eq!(row["route_ref"]["provider_id"], json!("p_571181de"));
        assert_eq!(row["route_ref"]["model_id"], json!("deepseek-v4.1-flash"));
        assert_eq!(row["route_ref"]["protocol"], json!("responses"));
        assert_eq!(row["route_ref"]["alias"], json!("kaya/deepseek-v4-1-flash"));
        assert_eq!(
            row["counts"]["upstream_requests"],
            json!(expected_requests),
            "{row}"
        );
        assert!(
            row["counts"]["input_tokens"].as_u64().unwrap_or(0) > 0,
            "measured input usage required: {row}"
        );
        assert!(
            row["counts"]["output_tokens"].as_u64().unwrap_or(0) > 0,
            "measured output usage required: {row}"
        );
    }

    /// 真实私有 binary + 本机合成上游跑完整 12-case 开发矩阵。
    ///
    /// Task 4C R1 实测：真实 artifact 的 `turn/interrupt` 会中止上游流 →
    /// cancel 恒以 Unknown 封批，因此主批拆为「8 个可继续 case 的受控子集 +
    /// cancel 独立批 + 跨进程 persisted recover 批」；两个 fault case 各自
    /// 独立 terminal 批。所有请求携带批准 cap，证据来源恒为 `real_binary`。
    #[cfg(target_os = "macos")]
    #[tokio::test(flavor = "current_thread")]
    #[ignore = "requires KAYA_CODEX_P0_PRIVATE=1 + CODEX_P0_PRIVATE_BIN"]
    async fn real_private_full_twelve_case_matrix() {
        let _guard = ProxyRuntimeTestGuard::new();
        let Some(binary) = super::super::isolation_probe::private_binary() else {
            eprintln!(
                "EVIDENCE real_binary full matrix: NOT_RUN \
                 (requires KAYA_CODEX_P0_PRIVATE=1 + CODEX_P0_PRIVATE_BIN)"
            );
            return;
        };
        let public = PublicRoute::deepseek_v4_1_flash();
        let caps = LiveRouteCaps {
            compact: true,
            image: true,
        };
        let artifact =
            super::super::launch::pinned_private_binary_sha256().expect("pinned artifact hash");

        // ── run 1：受控子集（6 mandatory + positive compact/image） ──
        let subset = vec![
            LiveCase::SingleTurn,
            LiveCase::ToolRoundtrip,
            LiveCase::StreamCompleted,
            LiveCase::LongHistoryResume,
            LiveCase::ConcurrentThreads,
            LiveCase::ReasoningSameRoute,
            LiveCase::Compact,
            LiveCase::Image,
        ];
        let (outcome, counters) =
            run_real_matrix_run(&binary, &public, subset, caps, None, None).await;
        let rows = outcome.rows;
        super::super::isolation_probe::print_rows(&rows);
        assert_eq!(rows.len(), 8);
        let expected_requests = [1u64, 2, 1, 3, 2, 1, 1, 1];
        for (row, expected) in rows.iter().zip(expected_requests) {
            assert_real_row(row, expected, &artifact);
        }
        assert_eq!(counters.seen, (12, 12), "subset must forward 12 requests");
        assert_eq!(counters.forwards, 12);
        assert_eq!(counters.caps, vec![LIVE_OUTPUT_CAP; 12]);
        assert_eq!(counters.image_carrier, 1);
        assert_eq!(counters.compaction_requests, 1);
        assert_eq!(counters.settlements.len(), 12);
        assert!(counters
            .settlements
            .iter()
            .all(|row| matches!(row.outcome, SettlementOutcome::Measured(_))));

        // ── run 2：cancel 独立批（真实中止 → Unknown 封批） ──
        let shared_root = tempfile::Builder::new()
            .prefix("kaya-4c-r1-cancel-")
            .permissions({
                use std::os::unix::fs::PermissionsExt;
                std::fs::Permissions::from_mode(0o700)
            })
            .tempdir()
            .expect("shared cancel root");
        let (cancel_outcome, cancel_counters) = run_real_matrix_run(
            &binary,
            &public,
            vec![LiveCase::Cancel],
            LiveRouteCaps::default(),
            None,
            Some(shared_root.path()),
        )
        .await;
        let cancel_rows = cancel_outcome.rows;
        super::super::isolation_probe::print_rows(&cancel_rows);
        assert_eq!(cancel_rows.len(), 1);
        assert_real_row(&cancel_rows[0], 1, &artifact);
        assert_eq!(cancel_counters.seen.0, 1);
        assert_eq!(cancel_counters.forwards, 1);
        assert_eq!(cancel_counters.caps, vec![LIVE_OUTPUT_CAP]);
        assert_eq!(cancel_counters.settlements.len(), 1);
        assert_eq!(
            cancel_counters.settlements[0].outcome,
            SettlementOutcome::Unknown,
            "cancelling a streaming turn aborts upstream -> Unknown"
        );

        // ── run 3：跨进程 persisted recover（同一 CODEX_HOME 恢复被中断 thread） ──
        let interrupted_thread = cancel_outcome
            .cancel_thread_id
            .expect("passed cancel batch must return verified cancel_thread_id");
        let _ = verify_unique_cancel_rollout(shared_root.path(), &interrupted_thread);
        let (recover_outcome, recover_counters) = run_real_matrix_run(
            &binary,
            &public,
            vec![LiveCase::Recover],
            LiveRouteCaps::default(),
            Some(interrupted_thread),
            Some(shared_root.path()),
        )
        .await;
        let recover_rows = recover_outcome.rows;
        super::super::isolation_probe::print_rows(&recover_rows);
        assert_eq!(recover_rows.len(), 1);
        assert_real_row(&recover_rows[0], 1, &artifact);
        assert_eq!(recover_counters.seen, (1, 1));
        assert_eq!(recover_counters.forwards, 1);
        assert_eq!(recover_counters.caps, vec![LIVE_OUTPUT_CAP]);
        assert_eq!(recover_counters.settlements.len(), 1);
        assert!(matches!(
            recover_counters.settlements[0].outcome,
            SettlementOutcome::Measured(_)
        ));

        // ── run 4/5：两个 terminal 单批（真实转发后 Unknown 封批） ──
        for terminal in TERMINAL_CASES {
            let (outcome, counters) = run_real_matrix_run(
                &binary,
                &public,
                vec![terminal],
                LiveRouteCaps::default(),
                None,
                None,
            )
            .await;
            let rows = outcome.rows;
            super::super::isolation_probe::print_rows(&rows);
            assert_eq!(rows.len(), 1);
            let row = row_json(&rows[0]);
            assert_eq!(row["case_id"], json!(terminal.case_id()));
            assert_eq!(row["source"], json!("real_binary"), "{row}");
            assert_eq!(row["outcome"], json!("PASS"), "{row}");
            assert_eq!(row["counts"]["upstream_requests"], json!(1), "{row}");
            assert_eq!(
                row["counts"]["output_tokens"],
                json!(LIVE_OUTPUT_CAP),
                "{row}"
            );
            assert_eq!(
                counters.seen.0, 1,
                "terminal attempt must reach the fixture"
            );
            assert_eq!(counters.forwards, 1, "terminal attempt must be forwarded");
            assert_eq!(counters.caps, vec![LIVE_OUTPUT_CAP]);
            assert_eq!(counters.settlements.len(), 1);
            assert_eq!(
                counters.settlements[0].outcome,
                SettlementOutcome::Unknown,
                "terminal fault must settle Unknown and close the batch"
            );
            assert_eq!(
                counters.settlements[0].reserved.output_tokens,
                LIVE_OUTPUT_CAP
            );
        }
    }

    /// 旧 reasoning / 跨 id 泄漏：fixture 必须 422 且计数（matched 不增）。
    /// 需要 consumer 准入通过（socket 属主 = 测试进程）才能到达形状闸。
    #[cfg(target_os = "macos")]
    #[tokio::test(flavor = "current_thread")]
    async fn live_upstream_rejects_foreign_reasoning_replay() {
        let _guard = ProxyRuntimeTestGuard::new();
        let fixture =
            GatewayFixture::start_live(fixture_route(), live_limits().to_totals(), live_price())
                .await
                .expect("live fixture must start");
        let token = consumer_token();
        let scope_id = fixture.add_consumer_scope_route_for_test();
        fixture.install_consumer_for_test(
            &token,
            capability::ConsumerGrant {
                scope_id,
                endpoint: fixture.endpoint(),
                process: test_process_identity(),
                route: capability::ConsumerRouteIdentity {
                    provider_id: LIVE_ROUTE_NATIVE.into(),
                    model_id: MODEL.into(),
                    protocol: Protocol::OpenAiResponses,
                    alias: ALIAS.into(),
                },
                kind: capability::ConsumerKind::CodexSidecar,
                expires_at: capability::now_unix_secs() + 600,
                revision: 0,
            },
        );
        let body = json!({
            "model": super::super::launch::SIDECAR_WIRE_MODEL,
            "input": [
                json!({"type":"message","role":"user","content":[{"type":"input_text","text": gateway_fixture::LIVE_Q_REASON_REPLAY}]}),
                json!({"type":"reasoning","id":"rs_evil","encrypted_content":"c2VjcmV0","summary":[]})
            ],
            "stream": true,
            "max_output_tokens": 512
        });
        let response = reqwest::Client::builder()
            .no_proxy()
            .http1_only()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .timeout(std::time::Duration::from_secs(10))
            .build()
            .unwrap()
            .post(format!("http://{}/v1/responses", fixture.endpoint()))
            .bearer_auth(&token)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            axum::http::StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(fixture.reasoning_leak_for_test(), 1);
        assert_eq!(fixture.upstream_seen().1, 0, "leaked replay must not match");
        fixture.stop().await.expect("fixture stop must drain");
    }

    /// Task 5I：路径矩阵 —— 完整 base 路径保留、无路径、尾斜杠、/v1 去重、
    /// 段边界与 query 原样；只复用网关 `join_upstream_url` 的语义。
    #[test]
    fn tap_upstream_url_matches_the_gateway_join_semantics() {
        let matrix = [
            (
                "https://opencode.ai/inference/go/v1",
                "/v1/responses?x=1",
                "https://opencode.ai/inference/go/v1/responses?x=1",
            ),
            (
                "https://opencode.ai/inference/go",
                "/v1/responses",
                "https://opencode.ai/inference/go/v1/responses",
            ),
            (
                "https://opencode.ai/inference/go/v1/",
                "/v1/responses",
                "https://opencode.ai/inference/go/v1/responses",
            ),
            (
                "https://api.deepseek.com",
                "/v1/chat/completions",
                "https://api.deepseek.com/v1/chat/completions",
            ),
            (
                "https://api.deepseek.com/v1",
                "/v1/chat/completions",
                "https://api.deepseek.com/v1/chat/completions",
            ),
            (
                "https://api.deepseek.com/v1/",
                "/chat/completions",
                "https://api.deepseek.com/v1/chat/completions",
            ),
            (
                "https://api.deepseek.com/v1",
                "/v10/chat",
                "https://api.deepseek.com/v1/v10/chat",
            ),
            (
                "http://127.0.0.1:15721",
                "/v1/responses?x=1",
                "http://127.0.0.1:15721/v1/responses?x=1",
            ),
        ];
        for (base, path, expected) in matrix {
            assert_eq!(
                tap_upstream_url(base, path),
                expected,
                "base={base} path={path}"
            );
        }
    }

    /// Task 5I：故障缝必须保留批准 base 的完整路径（如 `/inference/go/v1`），
    /// 不能退化为 origin + 字符串拼接；实际转发路径必须与网关
    /// `join_upstream_url` 的段对齐语义一致。
    #[tokio::test(flavor = "current_thread")]
    async fn live_tap_forwards_the_full_approved_base_path() {
        let seen: Arc<StdMutex<Vec<String>>> = Arc::new(StdMutex::new(Vec::new()));
        let recorder = seen.clone();
        let app = axum::Router::new().fallback(move |request: axum::extract::Request| {
            let recorder = recorder.clone();
            async move {
                let path = request
                    .uri()
                    .path_and_query()
                    .map(|value| value.as_str().to_owned())
                    .unwrap_or_default();
                recorder.lock().unwrap().push(path);
                axum::response::Response::builder()
                    .status(axum::http::StatusCode::OK)
                    .body(axum::body::Body::from("ok"))
                    .unwrap()
            }
        });
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("upstream bind");
        let upstream = listener.local_addr().expect("upstream addr");
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let seam = FaultSeam::new();
        let tap = LiveTap::start(
            &format!("http://{upstream}/inference/go/v1"),
            &seam,
            Arc::new(LiveRequestShape::default()),
        )
        .await
        .expect("tap start");
        let client = reqwest::Client::builder()
            .no_proxy()
            .http1_only()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .build()
            .expect("tap client");
        let response = client
            .post(format!("http://{}/v1/responses?x=1", tap.local_addr))
            .body("{}")
            .send()
            .await
            .expect("tap request");
        assert_eq!(response.status(), 200);
        assert_eq!(
            seen.lock().unwrap().as_slice(),
            ["/inference/go/v1/responses?x=1"],
            "the tap must keep the approved base path and dedup the repeated /v1"
        );

        tap.server.stop().await.expect("tap must drain");
        server.abort();
    }

    /// I-2：`Compact` 必须计入 `turns_started` —— `logical_turns = 1` 时跑
    /// `[Compact, Image]`，`Compact` 消耗完唯一 turn 后 `Image` 必须 `NOT_RUN`。
    #[cfg(target_os = "macos")]
    #[tokio::test(flavor = "current_thread")]
    async fn compact_counts_toward_logical_turn_budget_and_blocks_next_case() {
        let _guard = ProxyRuntimeTestGuard::new();
        let mut harness = LiveHarness::start(
            vec![LiveCase::Compact, LiveCase::Image],
            LiveRouteCaps {
                compact: true,
                image: true,
            },
        )
        .await;
        harness.ctx.limits.logical_turns = 1;
        let rows = harness.run_suite().await;
        assert_eq!(rows.len(), 2);
        let compact = row_json(&rows[0]);
        let image = row_json(&rows[1]);
        assert_eq!(compact["case_id"], CASE_COMPACT);
        assert_eq!(compact["outcome"], "PASS");
        assert_eq!(compact["counts"]["logical_turns"], 1);
        assert_eq!(image["case_id"], CASE_IMAGE);
        assert_eq!(
            image["outcome"], "NOT_RUN",
            "Compact consumed the single logical turn; Image must be NOT_RUN"
        );
        assert_eq!(image["reason_code"], "not_run");
        harness
            .serving
            .shutdown()
            .await
            .expect("serving shutdown must succeed");
        harness
            .fixture
            .stop()
            .await
            .expect("fixture stop must drain");
    }

    /// I-2：2-turn 用例（`ConcurrentThreads` / `LongHistoryResume`）必须在进入前
    /// 预检剩余 turn 额度；`logical_turns = 2` 时跑完 1-turn `SingleTurn` 仅剩 1
    /// turn，不得再启动 2-turn `ConcurrentThreads` 造成超限。
    #[cfg(target_os = "macos")]
    #[tokio::test(flavor = "current_thread")]
    async fn multi_turn_case_is_skipped_when_remaining_turn_budget_is_insufficient() {
        let _guard = ProxyRuntimeTestGuard::new();
        let mut harness = LiveHarness::start(
            vec![LiveCase::SingleTurn, LiveCase::ConcurrentThreads],
            LiveRouteCaps::default(),
        )
        .await;
        harness.ctx.limits.logical_turns = 2;
        let rows = harness.run_suite().await;
        assert_eq!(rows.len(), 2);
        let single = row_json(&rows[0]);
        let concurrent = row_json(&rows[1]);
        assert_eq!(single["case_id"], CASE_SINGLE_TURN);
        assert_eq!(single["outcome"], "PASS");
        assert_eq!(concurrent["case_id"], CASE_CONCURRENT_THREADS);
        assert_eq!(
            concurrent["outcome"], "NOT_RUN",
            "2-turn ConcurrentThreads must not start with only 1 logical turn remaining"
        );
        assert_eq!(concurrent["reason_code"], "not_run");
        assert_eq!(concurrent["counts"]["upstream_requests"], 0);
        harness
            .serving
            .shutdown()
            .await
            .expect("serving shutdown must succeed");
        harness
            .fixture
            .stop()
            .await
            .expect("fixture stop must drain");
    }

    /// I-2：单 case 实测计数超出批准 `ctx.limits` 时必须 fail-closed（`FAIL` +
    /// `assertion_failed`）并封闭批次，不能仅打印 DIAGNOSTIC 就记 PASS 继续运行。
    #[cfg(target_os = "macos")]
    #[tokio::test(flavor = "current_thread")]
    async fn case_exceeding_approved_limits_fails_closed_and_closes_batch() {
        let _guard = ProxyRuntimeTestGuard::new();
        let mut harness = LiveHarness::start(
            vec![LiveCase::SingleTurn, LiveCase::StreamCompleted],
            LiveRouteCaps::default(),
        )
        .await;
        harness.ctx.limits.input_tokens = 1;
        let rows = harness.run_suite().await;
        assert_eq!(rows.len(), 2);
        let first = row_json(&rows[0]);
        let second = row_json(&rows[1]);
        assert_eq!(first["case_id"], CASE_SINGLE_TURN);
        assert_eq!(
            first["outcome"], "FAIL",
            "case exceeding ctx.limits must fail closed"
        );
        assert_eq!(first["reason_code"], "assertion_failed");
        assert_eq!(second["case_id"], CASE_STREAM_COMPLETED);
        assert_eq!(
            second["outcome"], "NOT_RUN",
            "batch must close after an over-limit case"
        );
        assert_eq!(second["reason_code"], "not_run");
        harness
            .serving
            .shutdown()
            .await
            .expect("serving shutdown must succeed");
        harness
            .fixture
            .stop()
            .await
            .expect("fixture stop must drain");
    }

    /// I-2：`ConcurrentThreads` 一侧失败时不得硬编码回报 `logical_turns = 2`，
    /// 必须按实际 `completed` 的线程数如实记账。
    #[cfg(target_os = "macos")]
    #[tokio::test(flavor = "current_thread")]
    async fn concurrent_threads_failure_reports_actual_completed_turns() {
        let _guard = ProxyRuntimeTestGuard::new();
        let harness =
            LiveHarness::start(vec![LiveCase::ConcurrentThreads], LiveRouteCaps::default()).await;
        let (client_io, server_io) = duplex(1 << 16);
        let peer_task = tokio::spawn(async move {
            use tokio::io::AsyncBufReadExt;
            let (read_half, mut write_half) = tokio::io::split(server_io);
            let mut reader = tokio::io::BufReader::new(read_half);
            let mut line = String::new();
            let mut thread_seq = 0u64;
            let mut turn_seq = 0u64;
            while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                let frame: Value = serde_json::from_str(line.trim()).expect("valid json");
                line.clear();
                let Some(method) = frame.get("method").and_then(Value::as_str) else {
                    continue;
                };
                let Some(id) = frame.get("id").cloned() else {
                    continue;
                };
                match method {
                    "thread/start" => {
                        thread_seq += 1;
                        let tid = format!("t-{thread_seq}");
                        let resp = json!({"id": id, "result": {"thread": {"id": tid}}});
                        write_half
                            .write_all(format!("{resp}\n").as_bytes())
                            .await
                            .unwrap();
                        write_half.flush().await.unwrap();
                    }
                    "turn/start" => {
                        turn_seq += 1;
                        let tid = frame["params"]["threadId"].as_str().unwrap().to_string();
                        let uid = format!("u-{turn_seq}");
                        let resp = json!({"id": id, "result": {"turn": {"id": uid, "items": [], "status": "inProgress"}}});
                        write_half
                            .write_all(format!("{resp}\n").as_bytes())
                            .await
                            .unwrap();
                        let started = json!({
                            "method": "turn/started",
                            "params": {"threadId": tid, "turn": {"id": uid, "items": [], "status": "inProgress"}}
                        });
                        write_half
                            .write_all(format!("{started}\n").as_bytes())
                            .await
                            .unwrap();
                        let status = if turn_seq == 1 { "completed" } else { "failed" };
                        let done = json!({
                            "method": "turn/completed",
                            "params": {"threadId": tid, "turn": {"id": uid, "items": [], "status": status}}
                        });
                        write_half
                            .write_all(format!("{done}\n").as_bytes())
                            .await
                            .unwrap();
                        write_half.flush().await.unwrap();
                    }
                    _ => {}
                }
            }
        });
        let upstream = HarnessUpstream {
            state: &harness.serving.state,
            front_door: harness.serving.front_door,
            scope_id: harness.scope_id.clone(),
            seam: harness.serving.fault.clone(),
            shape: Arc::clone(&harness.serving.request_shape),
            peer_disconnect: None,
        };
        let mut session = ModelSession::from_link(client_io, 7);
        let rows =
            run_model_cases_engine(&harness.ctx, &mut session, &upstream, RunKind::Synthetic)
                .await
                .expect("run concurrent failure");
        session.close().await.expect("session close must succeed");
        peer_task.abort();
        let row = row_json(&rows[0]);
        assert_eq!(row["case_id"], CASE_CONCURRENT_THREADS);
        assert_eq!(row["outcome"], "FAIL");
        assert_eq!(
            row["counts"]["logical_turns"], 1,
            "only thread A completed; logical_turns must be 1, not hardcoded 2"
        );
        harness
            .serving
            .shutdown()
            .await
            .expect("serving shutdown must succeed");
        harness
            .fixture
            .stop()
            .await
            .expect("fixture stop must drain");
    }

    // ── #33：停机/回收失败必须阻断 PASS 交付 ─────────────────────────────────

    fn dummy_live_serving(
        gateway_join: Option<tokio::task::JoinHandle<std::io::Result<()>>>,
        tap_join: Option<tokio::task::JoinHandle<std::io::Result<()>>>,
    ) -> LiveServing {
        let state = Arc::new(GatewayState::new_with_qualification_budget(
            crate::gateway::tokenize::Tokenizer::new([1; 32], vec![]),
            QualificationBudget::new("http://127.0.0.1:9", 1).unwrap(),
        ));
        fn server(join: Option<tokio::task::JoinHandle<std::io::Result<()>>>) -> TrackedServe {
            let (shutdown, _) = tokio::sync::watch::channel(false);
            TrackedServe::new(
                ConnectionRegistry::new(MAX_ACTIVE_CONNS),
                shutdown,
                join.unwrap_or_else(|| tokio::spawn(async { Ok(()) })),
            )
        }
        let addr = SocketAddr::from(([127, 0, 0, 1], 9));
        LiveServing {
            state,
            front_door: addr,
            fault: FaultSeam::new(),
            request_shape: Arc::new(LiveRequestShape::default()),
            tap_addr: addr,
            front_server: server(gateway_join),
            tap_server: server(tap_join),
        }
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn live_serving_shutdown_returns_err_on_panicked_or_hung_task() {
        // 1) panic 任务 → JoinError → Err(FixtureStop)。
        let panicked = tokio::spawn(async {
            panic!("simulated serving task panic");
        });
        let serving = dummy_live_serving(Some(panicked), None);
        assert_eq!(serving.shutdown().await, Err(ProbeError::FixtureStop));

        // 2) 挂起任务 → 5s 窗口到期后 abort 并 await，最终返回 Err(FixtureStop)。
        let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let dropped_bg = Arc::clone(&dropped);
        struct DropFlag(Arc<std::sync::atomic::AtomicBool>);
        impl Drop for DropFlag {
            fn drop(&mut self) {
                self.0.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let hung = tokio::spawn(async move {
            let _flag = DropFlag(dropped_bg);
            std::future::pending::<std::io::Result<()>>().await
        });
        let serving = dummy_live_serving(None, Some(hung));
        assert_eq!(serving.shutdown().await, Err(ProbeError::FixtureStop));
        assert!(
            dropped.load(std::sync::atomic::Ordering::SeqCst),
            "hung task must be aborted and awaited before shutdown() returns"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn startup_cancellation_after_tap_spawn_blocks_next_batch_until_socket_closes() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        use tokio::net::{TcpListener, TcpStream};

        let (started, ready) = tokio::sync::oneshot::channel();
        let startup = tokio::spawn(with_qualification_cleanup(async move {
            let tap = LiveTap::start(
                "http://127.0.0.1:9/v1",
                &FaultSeam::new(),
                Arc::new(LiveRequestShape::default()),
            )
            .await?;
            let registry = Arc::clone(&tap.server.registry);
            started.send((tap.local_addr, registry)).ok().unwrap();
            // 模拟 tap 已启动但前门尚未绑定时取消批次。
            std::future::pending::<()>().await;
            drop(tap);
            Ok(())
        }));
        let (address, registry) = ready.await.unwrap();
        let mut connection = TcpStream::connect(address).await.unwrap();
        connection
            .write_all(b"POST /v1/responses HTTP/1.1\r\nHost: 127.0.0.1\r\n")
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while registry.active_count() != 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        startup.abort();
        assert!(startup.await.unwrap_err().is_cancelled());
        with_qualification_cleanup(async {
            assert_eq!(registry.active_count(), 0);
            let mut bytes = [0; 8];
            let closed = tokio::time::timeout(Duration::from_secs(2), connection.read(&mut bytes))
                .await
                .unwrap();
            assert!(matches!(closed, Ok(0) | Err(_)));
            drop(connection);
            assert!(TcpListener::bind(address).await.is_ok());
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn model_session_close_returns_err_when_transport_faulted() {
        use tokio::io::{duplex, AsyncWriteExt};
        let (client_io, mut peer_io) = duplex(1 << 16);
        let mut session = ModelSession::from_link(client_io, 7);
        // 注入畸形帧触发传输层致命错误，随后 close() 必须返回 Err(ReclaimUnconfirmed)。
        peer_io.write_all(b"{not-json\n").await.unwrap();
        peer_io.flush().await.unwrap();
        let _ = session.next_event().await;
        assert_eq!(session.close().await, Err(ProbeError::ReclaimUnconfirmed));
    }

    // ── #34：live 事件严格按 (thread_id, turn_id) 绑定 ──────────────────────

    #[tokio::test(flavor = "current_thread")]
    async fn drive_turn_ignores_stale_completed_and_never_answers_stale_tool_call() {
        use serde_json::{json, Value};
        use tokio::io::{duplex, AsyncBufReadExt, AsyncWriteExt, BufReader};

        let (client_io, peer_io) = duplex(1 << 16);
        let mut session = ModelSession::from_link(client_io, 7);
        let answered_ids = Arc::new(StdMutex::new(Vec::<i64>::new()));
        let answered_bg = Arc::clone(&answered_ids);
        let peer = tokio::spawn(async move {
            async fn send_frame(
                w: &mut tokio::io::WriteHalf<tokio::io::DuplexStream>,
                v: serde_json::Value,
            ) {
                w.write_all(format!("{v}\n").as_bytes()).await.unwrap();
                w.flush().await.unwrap();
            }
            let (r, mut w) = tokio::io::split(peer_io);
            let mut lines = BufReader::new(r).lines();
            // 先推送其它线程状态事件、过期 turn 的 ToolCall（id=901）与过期 turn 的 TurnCompleted。
            send_frame(
                &mut w,
                json!({
                    "method": "thread/status/changed",
                    "params": {"threadId": "th-other", "status": {"type": "idle"}}
                }),
            )
            .await;
            send_frame(
                &mut w,
                json!({
                    "id": 901,
                    "method": "item/tool/call",
                    "params": {
                        "arguments": {"word": "stale"},
                        "callId": "call-stale",
                        "namespace": "function",
                        "threadId": "th-1",
                        "tool": LIVE_SIDECAR_TOOL,
                        "turnId": "tu-stale"
                    }
                }),
            )
            .await;
            send_frame(
                &mut w,
                json!({
                    "method": "turn/completed",
                    "params": {
                        "threadId": "th-1",
                        "turn": {"id": "tu-stale", "items": [], "status": "completed"}
                    }
                }),
            )
            .await;
            // 再推送当前回合 (th-1, tu-cur) 的 ToolCall（id=902）、delta 与 TurnCompleted。
            send_frame(
                &mut w,
                json!({
                    "id": 902,
                    "method": "item/tool/call",
                    "params": {
                        "arguments": {"word": "sample"},
                        "callId": "call-cur",
                        "namespace": "function",
                        "threadId": "th-1",
                        "tool": LIVE_SIDECAR_TOOL,
                        "turnId": "tu-cur"
                    }
                }),
            )
            .await;
            let resp_line = lines.next_line().await.unwrap().unwrap();
            let resp: Value = serde_json::from_str(&resp_line).unwrap();
            answered_bg
                .lock()
                .unwrap()
                .push(resp["id"].as_i64().unwrap());
            send_frame(
                &mut w,
                json!({
                    "method": "item/agentMessage/delta",
                    "params": {"delta": LIVE_SIDECAR_ANSWER, "itemId": "m1", "threadId": "th-1", "turnId": "tu-cur"}
                }),
            )
            .await;
            send_frame(
                &mut w,
                json!({
                    "method": "turn/completed",
                    "params": {
                        "threadId": "th-1",
                        "turn": {"id": "tu-cur", "items": [], "status": "completed"}
                    }
                }),
            )
            .await;
            // 保持对端句柄开启直至 session.close() 完成。
            let _ = lines.next_line().await;
        });

        let trace = drive_turn(&mut session, "th-1", Some("tu-cur"), true)
            .await
            .expect("current turn must complete");
        assert_eq!(trace.status, Some("completed"));
        assert!(trace.ids_ok);
        assert!(trace.probe_answered);
        assert_eq!(trace.deltas, LIVE_SIDECAR_ANSWER);
        assert_eq!(
            *answered_ids.lock().unwrap(),
            vec![902],
            "stale turn tool call (901) must never be answered; only current turn (902)"
        );
        session.close().await.expect("clean close");
        let _ = peer.await;
    }

    struct StubUpstream {
        seam: FaultSeam,
        settlements: StdMutex<Vec<AttemptSettlement>>,
        front_requests: std::sync::atomic::AtomicUsize,
    }

    impl StubUpstream {
        fn new() -> Self {
            Self {
                seam: FaultSeam::new(),
                settlements: StdMutex::new(Vec::new()),
                front_requests: std::sync::atomic::AtomicUsize::new(0),
            }
        }
    }

    impl LiveUpstream for StubUpstream {
        fn settlements(&self) -> Vec<AttemptSettlement> {
            self.settlements.lock().unwrap().clone()
        }
        fn arm_fault_for(&self, mode: FaultMode, target: FaultTarget) -> u64 {
            self.seam.arm_targeted(mode, target)
        }
        fn disarm_fault(&self, ticket: u64) {
            self.seam.disarm(ticket);
        }
        fn fault_forwards(&self) -> usize {
            self.seam.forwards()
        }
        fn fault_receipt(&self, ticket: u64) -> Option<FaultReceipt> {
            self.seam.receipt(ticket)
        }
        fn forwarded_attempt(&self, sequence: usize) -> Option<ForwardedAttemptRecord> {
            self.seam.forwarded_attempt(sequence)
        }
        fn cancel_response(&self, sequence: usize) -> Option<CancelResponseState> {
            self.seam.cancel_response(sequence)
        }
        fn install_consumer(&self, _token: &str, _process: Option<ProcessIdentity>) {}
        fn revoke_consumer(&self, _token: &str) {}
        fn front_door_requests(&self) -> usize {
            self.front_requests
                .load(std::sync::atomic::Ordering::SeqCst)
        }
        fn front_door_status_counts(&self) -> [usize; FRONT_DOOR_STATUS_LABELS.len()] {
            [0; FRONT_DOOR_STATUS_LABELS.len()]
        }
        fn last_front_door_status(&self) -> usize {
            0
        }
        fn begin_first_front_door_capture(&self) {}
        fn first_front_door_status(&self) -> usize {
            0
        }
    }

    #[cfg(target_os = "macos")]
    async fn send_loopback_rpc_frame(write: &mut tokio::io::WriteHalf<DuplexStream>, frame: Value) {
        write
            .write_all(format!("{frame}\n").as_bytes())
            .await
            .unwrap();
        write.flush().await.unwrap();
    }

    #[cfg(target_os = "macos")]
    async fn read_loopback_http_request(stream: &mut tokio::net::TcpStream) -> Vec<u8> {
        use tokio::io::{AsyncBufReadExt, BufReader};
        let mut stream = BufReader::new(stream);
        let mut request = Vec::new();
        let mut content_length = None;
        loop {
            let mut line = String::new();
            assert!(stream.read_line(&mut line).await.unwrap() > 0);
            request.extend(line.as_bytes());
            if line == "\r\n" {
                break;
            }
            if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                content_length = Some(value.trim().parse::<usize>().unwrap());
            }
        }
        let mut body = vec![0; content_length.expect("length is set on the local POST")];
        stream.read_exact(&mut body).await.unwrap();
        request.extend(body);
        request
    }

    #[cfg(target_os = "macos")]
    async fn held_cancel_peer(
        rpc: DuplexStream,
        endpoint: SocketAddr,
        token: String,
        peer_disconnected: Arc<std::sync::atomic::AtomicBool>,
    ) {
        use std::sync::atomic::Ordering;
        use tokio::io::{AsyncBufReadExt, BufReader};
        let (read, mut write) = tokio::io::split(rpc);
        let mut lines = BufReader::new(read).lines();
        let http = reqwest::Client::builder()
            .no_proxy()
            .http1_only()
            .build()
            .unwrap();
        let mut stream = None;
        while let Some(line) = lines.next_line().await.unwrap() {
            let message: Value = serde_json::from_str(&line).unwrap();
            let id = message["id"].clone();
            match message["method"].as_str() {
                Some("thread/start") => {
                    send_loopback_rpc_frame(
                        &mut write,
                        json!({"id":id,"result":{"thread":{"id":"th-held"}}}),
                    )
                    .await;
                }
                Some("turn/start") => {
                    send_loopback_rpc_frame(&mut write, json!({"id":id,"result":{"turn":{"id":"tu-held","status":"inProgress","items":[]}}})).await;
                    let response = http
                        .post(format!("http://{endpoint}/v1/responses"))
                        .bearer_auth(&token)
                        .header("thread-id", "th-held")
                        .header("x-codex-turn-metadata", r#"{"turn_id":"tu-held"}"#)
                        .json(&cap_test_body(LIVE_Q_CANCEL))
                        .send()
                        .await
                        .unwrap();
                    assert!(response.status().is_success());
                    let mut response_stream = response.bytes_stream();
                    let chunk = response_stream.next().await.unwrap().unwrap();
                    assert!(String::from_utf8_lossy(&chunk).contains("response.output_text.delta"));
                    assert!(!peer_disconnected.load(Ordering::SeqCst));
                    stream = Some(response_stream);
                    send_loopback_rpc_frame(&mut write, json!({
                        "method":"item/agentMessage/delta",
                        "params":{"threadId":"th-held","turnId":"tu-held","itemId":"i1","delta":"partial"}
                    })).await;
                }
                Some("turn/interrupt") => {
                    assert_eq!(message["params"]["threadId"], "th-held");
                    assert_eq!(message["params"]["turnId"], "tu-held");
                    drop(
                        stream
                            .take()
                            .expect("cancel only after reading the first part"),
                    );
                    send_loopback_rpc_frame(&mut write, json!({"id":id,"result":{}})).await;
                    send_loopback_rpc_frame(&mut write, json!({
                        "method":"turn/completed",
                        "params":{"threadId":"th-held","turn":{"id":"tu-held","status":"interrupted","items":[]}}
                    })).await;
                }
                _ => {}
            }
        }
    }

    #[cfg(target_os = "macos")]
    #[tokio::test(flavor = "current_thread")]
    async fn cancel_loopback_distinguishes_local_drop_from_peer_disconnect() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::net::{TcpListener, TcpStream};

        let _proxy_guard = ProxyRuntimeTestGuard::new();
        for keep_peer_connected in [false, true] {
            let listener = Arc::new(
                TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
                    .await
                    .unwrap(),
            );
            let peer_address = listener.local_addr().unwrap();
            let observed_eof = Arc::new(AtomicBool::new(false));
            let observed_at_peer = Arc::clone(&observed_eof);
            let peer_listener = Arc::clone(&listener);
            let upstream_peer = tokio::spawn(async move {
                let (mut socket, _) = peer_listener.accept().await.unwrap();
                let request = read_loopback_http_request(&mut socket).await;
                assert!(request.starts_with(b"POST /v1/responses HTTP/1.1\r\n"));
                let chunk = concat!(
                    "event: response.output_text.delta\n",
                    r#"data: {"type":"response.output_text.delta","delta":"partial"}"#,
                    "\n\n"
                )
                .as_bytes();
                socket.write_all(format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n",
                    chunk.len()
                ).as_bytes()).await.unwrap();
                socket.write_all(chunk).await.unwrap();
                socket.write_all(b"\r\n").await.unwrap();
                // 保持未终结的 HTTP/1.1 流开启。从发送方的 socket 独立观测 EOF / reset。
                match socket.read_u8().await {
                    Err(error)
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::ConnectionReset
                        ) =>
                    {
                        observed_at_peer.store(true, Ordering::SeqCst);
                    }
                    result => panic!("unexpected loopback peer result: {result:?}"),
                }
            });
            let (target, held_relay) = if keep_peer_connected {
                let relay = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
                    .await
                    .unwrap();
                let target = relay.local_addr().unwrap();
                let task = tokio::spawn(async move {
                    let (mut downstream, _) = relay.accept().await.unwrap();
                    let mut upstream = TcpStream::connect(peer_address).await.unwrap();
                    let request = read_loopback_http_request(&mut downstream).await;
                    upstream.write_all(&request).await.unwrap();
                    // 反例 relay 仅读上游。下游取消时，上游仍保持打开。
                    tokio::io::copy(&mut upstream, &mut downstream)
                        .await
                        .unwrap();
                });
                (target, Some(task))
            } else {
                (peer_address, None)
            };
            let token = consumer_token();
            let scope_id = "scope-cancel-loopback";
            let serving = serve_live_gateway(LiveServingArgs {
                snapshot: synthetic_snapshot(
                    format!("http://{target}"),
                    gateway_fixture::UPSTREAM_CREDENTIAL,
                ),
                token: token.clone(),
                scope_id: scope_id.into(),
                limits: live_limits(),
                unit_price: live_price(),
                model: MODEL.into(),
                token_vault_key: format!("kayagw_{}", uuid::Uuid::new_v4().simple()),
                output_cap: LIVE_OUTPUT_CAP,
            })
            .await
            .unwrap();
            let (client_io, peer_io) = duplex(1 << 16);
            let app = tokio::spawn(held_cancel_peer(
                peer_io,
                serving.front_door,
                token.clone(),
                Arc::clone(&observed_eof),
            ));
            let upstream = HarnessUpstream {
                state: &serving.state,
                front_door: serving.front_door,
                scope_id: scope_id.into(),
                seam: serving.fault.clone(),
                shape: Arc::clone(&serving.request_shape),
                peer_disconnect: Some(&observed_eof),
            };
            let mut ctx = stub_run_context(live_limits(), vec![LiveCase::Cancel]);
            ctx.route = fixture_route();
            ctx.alias = format!("kaya/{ALIAS}");
            ctx.channel.token = token.clone();
            ctx.channel.endpoint = serving.front_door;
            ctx.channel.scope_id = scope_id.into();
            let mut session = ModelSession::from_link(client_io, 7);
            let outcome = tokio::time::timeout(
                Duration::from_secs(8),
                run_model_cases_engine_with_handoff(
                    &ctx,
                    &mut session,
                    &upstream,
                    RunKind::Synthetic,
                ),
            )
            .await
            .unwrap()
            .unwrap();
            if !keep_peer_connected {
                tokio::time::timeout(Duration::from_secs(2), async {
                    while !observed_eof.load(Ordering::SeqCst) {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .expect("the streaming peer observes cancellation");
            }
            assert_eq!(observed_eof.load(Ordering::SeqCst), !keep_peer_connected);
            assert_eq!(row_json(&outcome.rows[0])["outcome"], "PASS");
            assert_eq!(
                upstream.settlements()[0].outcome,
                SettlementOutcome::Unknown
            );
            assert_eq!(
                serving.fault.cancel_response(1),
                Some(CancelResponseState::Dropped)
            );
            assert_eq!(serving.fault.forwards(), 1);
            let (status, _) = post_serving(
                serving.front_door,
                &token,
                "/v1/responses",
                &serde_json::to_vec(&cap_test_body(LIVE_Q_CANCEL)).unwrap(),
            )
            .await;
            assert!(
                matches!(status.as_u16(), 401 | 403),
                "revoked grant: {status}"
            );
            assert_eq!(serving.fault.forwards(), 1);
            assert_eq!(upstream.settlements().len(), 1);
            assert!(
                tokio::time::timeout(Duration::from_millis(100), listener.accept())
                    .await
                    .is_err()
            );
            // 证据在夹具 teardown 之前取得。强制释放负例连接只能帮助收尾。
            let evidence = serde_json::to_value(outcome.cancel_evidence).unwrap();
            assert_eq!(observed_eof.load(Ordering::SeqCst), !keep_peer_connected);
            session.close().await.unwrap();
            app.await.unwrap();
            if let Some(held_relay) = held_relay {
                held_relay.abort();
                let _ = held_relay.await;
            }
            tokio::time::timeout(Duration::from_secs(2), upstream_peer)
                .await
                .unwrap()
                .unwrap();
            serving.shutdown().await.unwrap();
            assert_eq!(
                evidence,
                json!({
                    "local_relay_drop":"proven",
                    "peer_disconnect":if keep_peer_connected {"not_proven"} else {"proven"},
                    "supplier_generation_stopped":"not_proven",
                    "supplier_billing_stopped":"not_proven"
                })
            );
        }
    }

    #[cfg(target_os = "macos")]
    #[tokio::test(flavor = "current_thread")]
    async fn artifact_qualified_context_projects_only_the_policy_verified_sha() {
        let _proxy_guard = ProxyRuntimeTestGuard::new();
        let harness = LiveHarness::start(vec![LiveCase::Cancel], LiveRouteCaps::default()).await;
        let root = tempfile::tempdir().unwrap();
        let executable = std::env::current_exe().unwrap();
        let expected = super::super::launch::sha256_file(&executable).unwrap();
        let policy = super::super::launch::LaunchPolicy::for_verified_program_for_test(
            &executable,
            root.path(),
            Vec::new(),
            &expected,
            None,
        )
        .unwrap();
        let config = ModelProbeConfig {
            policy,
            state: Arc::clone(&harness.serving.state),
            route: harness.ctx.route.clone(),
            alias: harness.ctx.alias.clone(),
            run_id: harness.ctx.run_id.clone(),
            code_ref: harness.ctx.code_ref.clone(),
            artifact_sha256: Some("0".repeat(64)),
            limits: harness.ctx.limits,
            cases: harness.ctx.cases.clone(),
            channel: harness.ctx.channel.clone(),
            caps: harness.ctx.caps,
            resume_thread_id: None,
            fault: harness.serving.fault.clone(),
            request_shape: Arc::clone(&harness.serving.request_shape),
        };
        let effective = config.run_context().artifact_sha256;
        harness.serving.shutdown().await.unwrap();
        harness.fixture.stop().await.unwrap();
        assert_eq!(effective.as_deref(), Some(expected.as_str()));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cancel_proof_requires_the_active_correlated_body_to_drop_and_settle() {
        use crate::gateway::qualification_budget::{EventKind, UnknownDiagnostic};

        let upstream = StubUpstream::new();
        let mut settlement = stub_unknown_settlement(1);
        settlement.outcome = SettlementOutcome::Pending;
        upstream.settlements.lock().unwrap().push(settlement);
        upstream
            .seam
            .record_forwarded_attempt(ForwardedAttemptRecord {
                request_seq: 2,
                attempt_sequence: Some(1),
                upstream_status: 200,
                thread_id_hash: Some(sha256_bytes("current-thread")),
                turn_id_hash: Some(sha256_bytes("current-turn")),
                last_user_prompt_hash: Some(sha256_bytes(LIVE_Q_CANCEL)),
                tool_result_echo_call_id_hashes: Vec::new(),
                image_payload_forwarded: false,
                reasoning_input_items: 0,
                reasoning_effort_high: false,
            });
        let mut watch = CancelResponseWatch {
            seam: upstream.seam.clone(),
            sequence: 1,
            active: false,
        };
        assert!(
            find_streaming_cancel_attempt(&upstream, 0, "current-thread", "current-turn").is_none()
        );
        watch.started();
        assert!(
            find_streaming_cancel_attempt(&upstream, 0, "current-thread", "old-turn").is_none()
        );
        assert_eq!(
            find_streaming_cancel_attempt(&upstream, 0, "current-thread", "current-turn"),
            Some(1)
        );
        drop(watch);

        settlement.outcome = SettlementOutcome::Unknown;
        let mut diagnostic = UnknownDiagnostic {
            sequence: 1,
            close: CloseReason::FeedInvalid,
            terminal: TerminalKind::None,
            event: EventKind::None,
            terminal_has_usage: false,
            http_status: 200,
        };
        settlement.diagnostic = Some(diagnostic);
        upstream.settlements.lock().unwrap()[0] = settlement;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        assert!(!wait_cancel_local_drop(&upstream, 1, deadline).await);
        diagnostic.close = CloseReason::Drop;
        settlement.diagnostic = Some(diagnostic);
        upstream.settlements.lock().unwrap()[0] = settlement;
        assert!(wait_cancel_local_drop(&upstream, 1, deadline).await);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cancel_and_concurrent_ignore_stale_turn_events() {
        use serde_json::{json, Value};
        use tokio::io::{duplex, AsyncBufReadExt, AsyncWriteExt, BufReader};

        let (client_io, peer_io) = duplex(1 << 16);
        let mut session = ModelSession::from_link(client_io, 7);
        let interrupted_turns = Arc::new(StdMutex::new(Vec::<String>::new()));
        let interrupted_bg = Arc::clone(&interrupted_turns);

        let peer = tokio::spawn(async move {
            let (r, mut w) = tokio::io::split(peer_io);
            let mut lines = BufReader::new(r).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let req: Value = serde_json::from_str(&line).unwrap();
                let id = req["id"].clone();
                match req["method"].as_str() {
                    Some("thread/start") => {
                        let resp = json!({"id": id, "result": {"thread": {"id": "th-cancel"}}});
                        w.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
                        w.flush().await.unwrap();
                    }
                    Some("turn/start") => {
                        let resp = json!({"id": id, "result": {"turn": {"id": "tu-live", "items": [], "status": "inProgress"}}});
                        w.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
                        // 先发过期 turn 的 delta 与 completed（同 threadId 但 turnId 不匹配），均应被忽略。
                        let stale_delta = json!({
                            "method": "item/agentMessage/delta",
                            "params": {"delta": "stale", "itemId": "i0", "threadId": "th-cancel", "turnId": "tu-old"}
                        });
                        let stale_done = json!({
                            "method": "turn/completed",
                            "params": {"threadId": "th-cancel", "turn": {"id": "tu-old", "items": [], "status": "completed"}}
                        });
                        let live_delta = json!({
                            "method": "item/agentMessage/delta",
                            "params": {"delta": "live", "itemId": "i1", "threadId": "th-cancel", "turnId": "tu-live"}
                        });
                        for msg in [stale_delta, stale_done, live_delta] {
                            w.write_all(format!("{msg}\n").as_bytes()).await.unwrap();
                        }
                        w.flush().await.unwrap();
                    }
                    Some("turn/interrupt") => {
                        let tid = req["params"]["turnId"].as_str().unwrap().to_string();
                        interrupted_bg.lock().unwrap().push(tid);
                        let resp = json!({"id": id, "result": {}});
                        let done = json!({
                            "method": "turn/completed",
                            "params": {"threadId": "th-cancel", "turn": {"id": "tu-live", "items": [], "status": "interrupted"}}
                        });
                        w.write_all(format!("{resp}\n{done}\n").as_bytes())
                            .await
                            .unwrap();
                        w.flush().await.unwrap();
                    }
                    _ => {}
                }
            }
        });

        let upstream = StubUpstream::new();
        let mut threads = SuiteThreads::default();
        let mut turns_started = 0u64;
        let exec = run_case(
            &mut session,
            &upstream,
            LiveCase::Cancel,
            &mut threads,
            &mut turns_started,
            None,
            None,
            RunKind::Synthetic,
        )
        .await
        .expect("cancel must succeed on current turn");
        assert!(exec.is_pass());
        assert_eq!(turns_started, 1);
        assert_eq!(*interrupted_turns.lock().unwrap(), vec!["tu-live"]);
        session.close().await.expect("clean close");
        peer.abort();
    }

    // ── #35：FaultSeam 正向回执、502 失败语义与无正向证明必 FAIL ────────────

    #[tokio::test(flavor = "current_thread")]
    async fn fault_seam_receipts_and_tap_502_on_upstream_send_failure() {
        // 1) 上游端口已关闭（send 失败）：tap 返回 502（绝不伪造 200），forwards == 0，回执为 ClaimedSendFailed。
        let dead_listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let dead_addr = dead_listener.local_addr().unwrap();
        drop(dead_listener);

        let seam = FaultSeam::new();
        let tap = LiveTap::start(
            &format!("http://{dead_addr}"),
            &seam,
            Arc::new(LiveRequestShape::default()),
        )
        .await
        .expect("tap start");
        let ticket = seam.arm_tracked(FaultMode::FailNext);
        let client = reqwest::Client::builder()
            .no_proxy()
            .http1_only()
            .build()
            .unwrap();
        let resp = client
            .post(format!("http://{}/v1/responses", tap.local_addr))
            .body("{}")
            .send()
            .await
            .expect("tap must answer HTTP 502");
        assert_eq!(
            resp.status(),
            reqwest::StatusCode::BAD_GATEWAY,
            "upstream send failure must return 502 Bad Gateway, never fake 200"
        );
        assert_eq!(seam.forwards(), 0);
        let receipt = seam.receipt(ticket).expect("receipt recorded");
        assert_eq!(receipt.stage, FaultStage::ClaimedSendFailed);
        assert!(!receipt.forwarded);
        assert_eq!(receipt.upstream_status, None);
        assert!(receipt.request_seq.is_some());
        tap.server.stop().await.expect("tap must drain");

        // 2) TruncateNext 面对上游 HTTP 500 空体：回执记 ForwardedNoChunk（绝不记 ForwardedTruncated）。
        let err_listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let err_addr = err_listener.local_addr().unwrap();
        let err_server = tokio::spawn(async move {
            let app = axum::Router::new()
                .fallback(|| async { (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "") });
            let _ = axum::serve(err_listener, app).await;
        });
        let seam2 = FaultSeam::new();
        let tap2 = LiveTap::start(
            &format!("http://{err_addr}"),
            &seam2,
            Arc::new(LiveRequestShape::default()),
        )
        .await
        .expect("tap2 start");
        let ticket2 = seam2.arm_tracked(FaultMode::TruncateNext);
        let resp2 = client
            .post(format!("http://{}/v1/responses", tap2.local_addr))
            .body("{}")
            .send()
            .await
            .expect("tap2 answer");
        assert_eq!(resp2.status(), reqwest::StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(seam2.forwards(), 1);
        let receipt2 = seam2.receipt(ticket2).expect("receipt2");
        assert_eq!(receipt2.stage, FaultStage::ForwardedNoChunk);
        assert!(receipt2.forwarded);
        assert_eq!(receipt2.upstream_status, Some(500));
        assert!(receipt2.request_seq.is_some());

        // 3) disarm 只撤防匹配票据，不误撤后续新票据。
        let t_a = seam2.arm_tracked(FaultMode::FailNext);
        let t_b = seam2.arm_tracked(FaultMode::TruncateNext);
        seam2.disarm(t_a);
        assert!(seam2.inner.armed.lock().unwrap().is_some());
        seam2.disarm(t_b);
        assert!(seam2.inner.armed.lock().unwrap().is_none());

        tap2.server.stop().await.expect("tap must drain");
        err_server.abort();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn stream_failure_without_positive_fault_seam_proof_fails_and_disarms() {
        use serde_json::{json, Value};
        use tokio::io::{duplex, AsyncBufReadExt, AsyncWriteExt, BufReader};

        let (client_io, peer_io) = duplex(1 << 16);
        let mut session = ModelSession::from_link(client_io, 7);
        let peer = tokio::spawn(async move {
            let (r, mut w) = tokio::io::split(peer_io);
            let mut lines = BufReader::new(r).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let req: Value = serde_json::from_str(&line).unwrap();
                let id = req["id"].clone();
                match req["method"].as_str() {
                    Some("thread/start") => {
                        let resp = json!({"id": id, "result": {"thread": {"id": "th-fail"}}});
                        w.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
                        w.flush().await.unwrap();
                    }
                    Some("turn/start") => {
                        let resp = json!({"id": id, "result": {"turn": {"id": "tu-fail", "items": [], "status": "inProgress"}}});
                        // 本地立即失败，完全没有经过前门或故障缝！
                        let done = json!({
                            "method": "turn/completed",
                            "params": {"threadId": "th-fail", "turn": {"id": "tu-fail", "items": [], "status": "failed"}}
                        });
                        w.write_all(format!("{resp}\n{done}\n").as_bytes())
                            .await
                            .unwrap();
                        w.flush().await.unwrap();
                    }
                    _ => {}
                }
            }
        });

        let upstream = StubUpstream::new();
        let mut threads = SuiteThreads::default();
        let mut turns_started = 0u64;
        let exec = run_case(
            &mut session,
            &upstream,
            LiveCase::StreamFailure,
            &mut threads,
            &mut turns_started,
            None,
            None,
            RunKind::Synthetic,
        )
        .await
        .expect("case finishes");
        assert!(
            !exec.is_pass(),
            "missing fault seam receipt/forwards must FAIL, never PASS"
        );
        assert!(
            upstream.seam.inner.armed.lock().unwrap().is_none(),
            "FaultDisarmGuard must disarm unused fault ticket on exit"
        );
        session.close().await.expect("clean close");
        peer.abort();
    }

    // ── #36：发送前保守预扣回合预算；意外接受 Rejected 立即扣减并封批 ──────

    #[tokio::test(flavor = "current_thread")]
    async fn turn_budget_reserved_before_send_and_unexpected_rejected_acceptance_closes_batch() {
        use serde_json::{json, Value};
        use tokio::io::{duplex, AsyncBufReadExt, AsyncWriteExt, BufReader};

        // 1) logical_turns == 1 且 SingleTurn 的 turn/start 返回 RPC error：
        //    因发送前已预扣 turns_started = 1，后续 StreamCompleted 必须直接 NOT_RUN（零二次发送）。
        let (client_io, peer_io) = duplex(1 << 16);
        let mut session = ModelSession::from_link(client_io, 7);
        let turn_starts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let turn_starts_bg = Arc::clone(&turn_starts);
        let peer = tokio::spawn(async move {
            let (r, mut w) = tokio::io::split(peer_io);
            let mut lines = BufReader::new(r).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let req: Value = serde_json::from_str(&line).unwrap();
                let id = req["id"].clone();
                match req["method"].as_str() {
                    Some("thread/start") => {
                        let resp = json!({"id": id, "result": {"thread": {"id": "th-b"}}});
                        w.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
                        w.flush().await.unwrap();
                    }
                    Some("turn/start") => {
                        turn_starts_bg.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        let resp =
                            json!({"id": id, "error": {"code": -32000, "message": "failed"}});
                        w.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
                        w.flush().await.unwrap();
                    }
                    _ => {}
                }
            }
        });

        let ctx = ModelRunContext {
            route: RouteIdentity {
                provider_id: "p_test".into(),
                model_id: "m_test".into(),
                protocol: super::super::affinity::WireProtocol::Responses,
            },
            alias: "kaya/test".into(),
            run_id: "run-budget-1".into(),
            code_ref: super::super::launch::SOURCE_REVISION.into(),
            artifact_sha256: None,
            limits: ProbeLimits {
                logical_turns: 1,
                upstream_requests: 4,
                input_tokens: 1000,
                output_tokens: 1000,
                cost_microusd: 1000,
            },
            cases: vec![LiveCase::SingleTurn, LiveCase::StreamCompleted],
            channel: GatewayChannel {
                endpoint: SocketAddr::from(([127, 0, 0, 1], 9)),
                token_env: GATEWAY_TOKEN_ENV,
                token: "kayap0_1111111111111111111111111111111111111111111111111111111111111111"
                    .into(),
                scope_id: "scope-test".into(),
            },
            caps: LiveRouteCaps {
                compact: false,
                image: false,
            },
            resume_thread_id: None,
        };
        let upstream = StubUpstream::new();
        let rows = run_ordered_cases(
            &ctx,
            &mut session,
            &upstream,
            RunKind::Synthetic,
            vec![LiveCase::SingleTurn, LiveCase::StreamCompleted],
            None,
        )
        .await
        .expect("ordered run")
        .rows;
        assert_eq!(rows.len(), 2);
        assert_eq!(serde_json::to_value(&rows[0]).unwrap()["outcome"], "FAIL");
        assert_eq!(
            serde_json::to_value(&rows[1]).unwrap()["outcome"],
            "NOT_RUN",
            "pre-send budget reservation must prevent second turn after first turn/start failed"
        );
        assert_eq!(turn_starts.load(std::sync::atomic::Ordering::SeqCst), 1);
        session.close().await.expect("clean close");
        peer.abort();

        // 2) CompactRejected 意外被对端接受（Ok({})）：该 case FAIL 且强制封批，后续 SingleTurn 必须 NOT_RUN。
        let (client_io2, peer_io2) = duplex(1 << 16);
        let mut session2 = ModelSession::from_link(client_io2, 8);
        let peer2 = tokio::spawn(async move {
            let (r, mut w) = tokio::io::split(peer_io2);
            let mut lines = BufReader::new(r).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let req: Value = serde_json::from_str(&line).unwrap();
                let id = req["id"].clone();
                match req["method"].as_str() {
                    Some("thread/start") => {
                        let resp = json!({"id": id, "result": {"thread": {"id": "th-c"}}});
                        w.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
                        w.flush().await.unwrap();
                    }
                    Some("thread/compact/start") => {
                        // 意外接受！
                        let resp = json!({"id": id, "result": {}});
                        w.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
                        w.flush().await.unwrap();
                    }
                    _ => {}
                }
            }
        });
        let mut ctx2 = ctx;
        ctx2.limits.logical_turns = 5;
        let rows2 = run_ordered_cases(
            &ctx2,
            &mut session2,
            &upstream,
            RunKind::Synthetic,
            vec![LiveCase::CompactRejected, LiveCase::SingleTurn],
            None,
        )
        .await
        .expect("ordered run 2")
        .rows;
        assert_eq!(rows2.len(), 2);
        assert_eq!(serde_json::to_value(&rows2[0]).unwrap()["outcome"], "FAIL");
        assert_eq!(
            serde_json::to_value(&rows2[1]).unwrap()["outcome"],
            "NOT_RUN",
            "unexpected acceptance of CompactRejected must close the batch immediately"
        );
        session2.close().await.expect("clean close");
        peer2.abort();
    }

    // ── #41 / #42 / #43 / #44 / #45 回归测试（跨平台，macOS / Windows 共用） ──

    fn stub_run_context(limits: ProbeLimits, cases: Vec<LiveCase>) -> ModelRunContext {
        ModelRunContext {
            route: RouteIdentity {
                provider_id: "p_test".into(),
                model_id: "m_test".into(),
                protocol: super::super::affinity::WireProtocol::Responses,
            },
            alias: "kaya/test".into(),
            run_id: "run-pr224-reg".into(),
            code_ref: super::super::launch::SOURCE_REVISION.into(),
            artifact_sha256: None,
            limits,
            cases,
            channel: GatewayChannel {
                endpoint: SocketAddr::from(([127, 0, 0, 1], 9)),
                token_env: GATEWAY_TOKEN_ENV,
                token: "kayap0_1111111111111111111111111111111111111111111111111111111111111111"
                    .into(),
                scope_id: "scope-test".into(),
            },
            caps: LiveRouteCaps {
                compact: true,
                image: true,
            },
            resume_thread_id: None,
        }
    }

    fn stub_measured_settlement(sequence: usize) -> AttemptSettlement {
        let totals = AttemptTotals {
            requests: 1,
            input_tokens: 100,
            output_tokens: 10,
            cost_microusd: 250,
        };
        AttemptSettlement {
            sequence,
            turn_sequence: None,
            reserved: totals,
            outcome: SettlementOutcome::Measured(totals),
            diagnostic: None,
        }
    }

    fn stub_unknown_settlement(sequence: usize) -> AttemptSettlement {
        let totals = AttemptTotals {
            requests: 1,
            input_tokens: 100,
            output_tokens: LIVE_OUTPUT_CAP,
            cost_microusd: 10_440,
        };
        AttemptSettlement {
            sequence,
            turn_sequence: None,
            reserved: totals,
            outcome: SettlementOutcome::Unknown,
            diagnostic: None,
        }
    }

    /// #41：工具往返严格契约（单次调用、非空唯一 call_id、精确入参、无拒绝/非预期调用、
    /// 上游 2xx Measured 回传 `function_call_output`），同时覆盖 `ToolRoundtrip` 与
    /// `LongHistoryResume`。
    #[tokio::test(flavor = "current_thread")]
    async fn tool_roundtrip_strict_contract_verified_on_tool_and_long_history() {
        use serde_json::{json, Value};
        use tokio::io::{duplex, AsyncBufReadExt, AsyncWriteExt, BufReader};

        #[derive(Clone)]
        struct ToolScenario {
            calls: Vec<(i64, String, Value)>,
            send_denied: bool,
            send_unexpected_t2_tool: bool,
            echo_call_id: Option<String>,
            echo_status: u16,
            echo_measured: bool,
            expected_pass: bool,
            label: &'static str,
        }

        let scenarios = vec![
            ToolScenario {
                calls: vec![(901, "call-ok".into(), json!({"word": "sample"}))],
                send_denied: false,
                send_unexpected_t2_tool: false,
                echo_call_id: Some("call-ok".into()),
                echo_status: 200,
                echo_measured: true,
                expected_pass: true,
                label: "valid single call + exact args + echoed output",
            },
            ToolScenario {
                calls: vec![],
                send_denied: false,
                send_unexpected_t2_tool: false,
                echo_call_id: None,
                echo_status: 200,
                echo_measured: true,
                expected_pass: false,
                label: "0 calls must fail",
            },
            ToolScenario {
                calls: vec![
                    (901, "call-dup".into(), json!({"word": "sample"})),
                    (902, "call-dup".into(), json!({"word": "sample"})),
                ],
                send_denied: false,
                send_unexpected_t2_tool: false,
                echo_call_id: Some("call-dup".into()),
                echo_status: 200,
                echo_measured: true,
                expected_pass: false,
                label: "2 calls with same call_id must fail without hanging",
            },
            ToolScenario {
                calls: vec![
                    (901, "call-1".into(), json!({"word": "sample"})),
                    (902, "call-2".into(), json!({"word": "sample"})),
                ],
                send_denied: false,
                send_unexpected_t2_tool: false,
                echo_call_id: Some("call-1".into()),
                echo_status: 200,
                echo_measured: true,
                expected_pass: false,
                label: "2 calls with distinct call_ids must fail without hanging",
            },
            ToolScenario {
                calls: vec![(901, "".into(), json!({"word": "sample"}))],
                send_denied: false,
                send_unexpected_t2_tool: false,
                echo_call_id: Some("".into()),
                echo_status: 200,
                echo_measured: true,
                expected_pass: false,
                label: "empty call_id must fail",
            },
            ToolScenario {
                calls: vec![(901, "   ".into(), json!({"word": "sample"}))],
                send_denied: false,
                send_unexpected_t2_tool: false,
                echo_call_id: Some("   ".into()),
                echo_status: 200,
                echo_measured: true,
                expected_pass: false,
                label: "whitespace call_id must fail",
            },
            ToolScenario {
                calls: vec![(901, "call-wrong-arg".into(), json!({"word": "cur"}))],
                send_denied: false,
                send_unexpected_t2_tool: false,
                echo_call_id: Some("call-wrong-arg".into()),
                echo_status: 200,
                echo_measured: true,
                expected_pass: false,
                label: "wrong arg value must fail",
            },
            ToolScenario {
                calls: vec![(
                    901,
                    "call-extra-arg".into(),
                    json!({"word": "sample", "extra": 1}),
                )],
                send_denied: false,
                send_unexpected_t2_tool: false,
                echo_call_id: Some("call-extra-arg".into()),
                echo_status: 200,
                echo_measured: true,
                expected_pass: false,
                label: "extra arg key must fail",
            },
            ToolScenario {
                calls: vec![(901, "call-str-arg".into(), json!(r#"{"word":"sample"}"#))],
                send_denied: false,
                send_unexpected_t2_tool: false,
                echo_call_id: Some("call-str-arg".into()),
                echo_status: 200,
                echo_measured: true,
                expected_pass: false,
                label: "stringified JSON args must fail",
            },
            ToolScenario {
                calls: vec![(901, "call-denied".into(), json!({"word": "sample"}))],
                send_denied: true,
                send_unexpected_t2_tool: false,
                echo_call_id: Some("call-denied".into()),
                echo_status: 200,
                echo_measured: true,
                expected_pass: false,
                label: "denied server request (shell/unallowlisted) must fail",
            },
            ToolScenario {
                calls: vec![(901, "call-no-echo".into(), json!({"word": "sample"}))],
                send_denied: false,
                send_unexpected_t2_tool: false,
                echo_call_id: None,
                echo_status: 200,
                echo_measured: true,
                expected_pass: false,
                label: "missing function_call_output echo upstream must fail",
            },
            ToolScenario {
                calls: vec![(901, "call-expect".into(), json!({"word": "sample"}))],
                send_denied: false,
                send_unexpected_t2_tool: false,
                echo_call_id: Some("call-different".into()),
                echo_status: 200,
                echo_measured: true,
                expected_pass: false,
                label: "mismatched call_id echoed upstream must fail",
            },
            ToolScenario {
                calls: vec![(901, "call-500".into(), json!({"word": "sample"}))],
                send_denied: false,
                send_unexpected_t2_tool: false,
                echo_call_id: Some("call-500".into()),
                echo_status: 500,
                echo_measured: true,
                expected_pass: false,
                label: "non-2xx echo attempt must fail",
            },
            ToolScenario {
                calls: vec![(901, "call-unmeasured".into(), json!({"word": "sample"}))],
                send_denied: false,
                send_unexpected_t2_tool: false,
                echo_call_id: Some("call-unmeasured".into()),
                echo_status: 200,
                echo_measured: false,
                expected_pass: false,
                label: "non-measured echo attempt must fail",
            },
        ];

        for case in [LiveCase::ToolRoundtrip, LiveCase::LongHistoryResume] {
            let mut case_scenarios = scenarios.clone();
            if case == LiveCase::LongHistoryResume {
                case_scenarios.push(ToolScenario {
                    calls: vec![(901, "call-ok".into(), json!({"word": "sample"}))],
                    send_denied: false,
                    send_unexpected_t2_tool: true,
                    echo_call_id: Some("call-ok".into()),
                    echo_status: 200,
                    echo_measured: true,
                    expected_pass: false,
                    label: "unexpected tool call on non-tool t2 turn must fail",
                });
            }
            for sc in case_scenarios {
                let upstream = Arc::new(StubUpstream::new());
                let upstream_peer = Arc::clone(&upstream);
                let sc_peer = sc.clone();
                let (client_io, peer_io) = duplex(1 << 16);
                let mut session = ModelSession::from_link(client_io, 7);
                let answered_successes = Arc::new(StdMutex::new(Vec::<(i64, bool)>::new()));
                let answered_bg = Arc::clone(&answered_successes);

                let peer = tokio::spawn(async move {
                    let (r, mut w) = tokio::io::split(peer_io);
                    let mut lines = BufReader::new(r).lines();
                    let mut turn_idx = 0usize;
                    while let Ok(Some(line)) = lines.next_line().await {
                        let req: Value = serde_json::from_str(&line).unwrap();
                        let id = req["id"].clone();
                        match req["method"].as_str() {
                            Some("thread/start") => {
                                let resp =
                                    json!({"id": id, "result": {"thread": {"id": "th-tool"}}});
                                w.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
                                w.flush().await.unwrap();
                            }
                            Some("thread/resume") => {
                                let resp =
                                    json!({"id": id, "result": {"thread": {"id": "th-tool"}}});
                                w.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
                                w.flush().await.unwrap();
                            }
                            Some("turn/start") => {
                                turn_idx += 1;
                                let turn_id = format!("tu-{turn_idx}");
                                let resp = json!({
                                    "id": id,
                                    "result": {"turn": {"id": turn_id, "items": [], "status": "inProgress"}}
                                });
                                w.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
                                w.flush().await.unwrap();

                                if turn_idx == 1 {
                                    // attempt 1: initial model request
                                    upstream_peer
                                        .settlements
                                        .lock()
                                        .unwrap()
                                        .push(stub_measured_settlement(1));
                                    if sc_peer.send_denied {
                                        let denied_req = json!({
                                            "id": 990,
                                            "method": "item/tool/call",
                                            "params": {
                                                "arguments": {"command": "echo nope"},
                                                "callId": "call-shell",
                                                "namespace": "shell",
                                                "threadId": "th-tool",
                                                "tool": "exec_command",
                                                "turnId": turn_id
                                            }
                                        });
                                        w.write_all(format!("{denied_req}\n").as_bytes())
                                            .await
                                            .unwrap();
                                        w.flush().await.unwrap();
                                    }
                                    for (srv_id, call_id, args) in &sc_peer.calls {
                                        let tc = json!({
                                            "id": srv_id,
                                            "method": "item/tool/call",
                                            "params": {
                                                "arguments": args,
                                                "callId": call_id,
                                                "namespace": "function",
                                                "threadId": "th-tool",
                                                "tool": LIVE_SIDECAR_TOOL,
                                                "turnId": turn_id
                                            }
                                        });
                                        w.write_all(format!("{tc}\n").as_bytes()).await.unwrap();
                                        w.flush().await.unwrap();
                                        let resp_line = lines.next_line().await.unwrap().unwrap();
                                        let tool_resp: Value =
                                            serde_json::from_str(&resp_line).unwrap();
                                        answered_bg.lock().unwrap().push((
                                            tool_resp["id"].as_i64().unwrap(),
                                            tool_resp["result"]["success"]
                                                .as_bool()
                                                .unwrap_or(false),
                                        ));
                                    }
                                    // attempt 2: echo-back request
                                    let row2 = if sc_peer.echo_measured {
                                        stub_measured_settlement(2)
                                    } else {
                                        stub_unknown_settlement(2)
                                    };
                                    upstream_peer.settlements.lock().unwrap().push(row2);
                                    let echo_hashes = sc_peer
                                        .echo_call_id
                                        .as_deref()
                                        .filter(|id| !id.trim().is_empty())
                                        .map(|id| vec![sha256_bytes(id)])
                                        .unwrap_or_default();
                                    upstream_peer.seam.record_forwarded_attempt(
                                        ForwardedAttemptRecord {
                                            request_seq: 2,
                                            attempt_sequence: Some(2),
                                            upstream_status: sc_peer.echo_status,
                                            thread_id_hash: Some(sha256_bytes("th-tool")),
                                            turn_id_hash: Some(sha256_bytes(&turn_id)),
                                            last_user_prompt_hash: Some(sha256_bytes(LIVE_Q_TOOL)),
                                            tool_result_echo_call_id_hashes: echo_hashes,
                                            image_payload_forwarded: false,
                                            reasoning_input_items: 0,
                                            reasoning_effort_high: false,
                                        },
                                    );
                                } else {
                                    // LongHistoryResume t2
                                    upstream_peer
                                        .settlements
                                        .lock()
                                        .unwrap()
                                        .push(stub_measured_settlement(3));
                                    if sc_peer.send_unexpected_t2_tool {
                                        let tc = json!({
                                            "id": 995,
                                            "method": "item/tool/call",
                                            "params": {
                                                "arguments": {"word": "sample"},
                                                "callId": "call-t2-unexpected",
                                                "namespace": "function",
                                                "threadId": "th-tool",
                                                "tool": LIVE_SIDECAR_TOOL,
                                                "turnId": turn_id
                                            }
                                        });
                                        w.write_all(format!("{tc}\n").as_bytes()).await.unwrap();
                                        w.flush().await.unwrap();
                                        let resp_line = lines.next_line().await.unwrap().unwrap();
                                        let tool_resp: Value =
                                            serde_json::from_str(&resp_line).unwrap();
                                        assert_eq!(
                                            tool_resp["result"]["success"],
                                            json!(false),
                                            "unexpected tool call on t2 must receive failure response"
                                        );
                                    }
                                }

                                let delta = json!({
                                    "method": "item/agentMessage/delta",
                                    "params": {
                                        "delta": LIVE_SIDECAR_ANSWER,
                                        "itemId": format!("m-{turn_idx}"),
                                        "threadId": "th-tool",
                                        "turnId": turn_id
                                    }
                                });
                                let done = json!({
                                    "method": "turn/completed",
                                    "params": {
                                        "threadId": "th-tool",
                                        "turn": {"id": turn_id, "items": [], "status": "completed"}
                                    }
                                });
                                w.write_all(format!("{delta}\n{done}\n").as_bytes())
                                    .await
                                    .unwrap();
                                w.flush().await.unwrap();
                            }
                            _ => {}
                        }
                    }
                });

                let mut threads = SuiteThreads::default();
                let mut turns_started = 0u64;
                let exec = run_case(
                    &mut session,
                    upstream.as_ref(),
                    case,
                    &mut threads,
                    &mut turns_started,
                    None,
                    None,
                    RunKind::Synthetic,
                )
                .await
                .expect("case must finish without hanging");
                assert_eq!(
                    exec.is_pass(),
                    sc.expected_pass,
                    "{:?} / {}: expected pass={}",
                    case,
                    sc.label,
                    sc.expected_pass
                );
                // 非法入参或空 call_id 绝不得应答 success=true。
                if sc.calls.len() == 1
                    && (sc.calls[0].1.trim().is_empty() || !probe_tool_args_valid(&sc.calls[0].2))
                {
                    assert_eq!(
                        *answered_successes.lock().unwrap(),
                        vec![(901, false)],
                        "{}: invalid call must not be answered with success=true",
                        sc.label
                    );
                }
                session.close().await.expect("clean close");
                peer.abort();
            }
        }
    }

    /// #42：Image case 必须提供同 `(thread, turn)` + 同 `attempt_sequence` 的真实 32×32 PNG
    /// 上游转发实证与非空输出 + 正 output usage；占位文本、跨 attempt/跨 turn 污染、空输出或
    /// 零 output usage 一律 FAIL。
    #[tokio::test(flavor = "current_thread")]
    async fn image_case_requires_same_turn_png_upstream_proof_and_nonempty_output() {
        use serde_json::{json, Value};
        use tokio::io::{duplex, AsyncBufReadExt, AsyncWriteExt, BufReader};

        struct ImageScenario {
            kind: RunKind,
            delta: &'static str,
            usage_output: u64,
            seed_prior_image_attempt: bool,
            target_image_forwarded: bool,
            record_thread: &'static str,
            record_turn: &'static str,
            send_denied: bool,
            expected_pass: bool,
            label: &'static str,
        }

        let scenarios = [
            ImageScenario {
                kind: RunKind::Live,
                delta: "A solid 32x32 square image.",
                usage_output: 12,
                seed_prior_image_attempt: false,
                target_image_forwarded: true,
                record_thread: "th-img",
                record_turn: "tu-img",
                send_denied: false,
                expected_pass: true,
                label: "live valid 32x32 PNG + non-empty answer -> PASS",
            },
            ImageScenario {
                kind: RunKind::Synthetic,
                delta: LIVE_SIDECAR_ANSWER,
                usage_output: 12,
                seed_prior_image_attempt: false,
                target_image_forwarded: true,
                record_thread: "th-img",
                record_turn: "tu-img",
                send_denied: false,
                expected_pass: true,
                label: "synthetic valid 32x32 PNG + LIVE_SIDECAR_ANSWER -> PASS",
            },
            ImageScenario {
                kind: RunKind::Live,
                delta: "I see placeholder text.",
                usage_output: 12,
                seed_prior_image_attempt: false,
                target_image_forwarded: false,
                record_thread: "th-img",
                record_turn: "tu-img",
                send_denied: false,
                expected_pass: false,
                label: "placeholder text (no input_image reaching upstream) -> FAIL",
            },
            ImageScenario {
                kind: RunKind::Live,
                delta: "A square image.",
                usage_output: 12,
                seed_prior_image_attempt: true,
                target_image_forwarded: false,
                record_thread: "th-img",
                record_turn: "tu-img",
                send_denied: false,
                expected_pass: false,
                label: "image only on prior attempt before case start -> FAIL",
            },
            ImageScenario {
                kind: RunKind::Live,
                delta: "A square image.",
                usage_output: 12,
                seed_prior_image_attempt: false,
                target_image_forwarded: true,
                record_thread: "th-img",
                record_turn: "tu-different",
                send_denied: false,
                expected_pass: false,
                label: "image forwarded on different turn_id -> FAIL",
            },
            ImageScenario {
                kind: RunKind::Live,
                delta: "A square image.",
                usage_output: 12,
                seed_prior_image_attempt: false,
                target_image_forwarded: true,
                record_thread: "th-other",
                record_turn: "tu-img",
                send_denied: false,
                expected_pass: false,
                label: "image forwarded on different thread_id -> FAIL",
            },
            ImageScenario {
                kind: RunKind::Live,
                delta: "",
                usage_output: 12,
                seed_prior_image_attempt: false,
                target_image_forwarded: true,
                record_thread: "th-img",
                record_turn: "tu-img",
                send_denied: false,
                expected_pass: false,
                label: "empty trace.deltas -> FAIL",
            },
            ImageScenario {
                kind: RunKind::Live,
                delta: "  \n\t ",
                usage_output: 12,
                seed_prior_image_attempt: false,
                target_image_forwarded: true,
                record_thread: "th-img",
                record_turn: "tu-img",
                send_denied: false,
                expected_pass: false,
                label: "whitespace trace.deltas -> FAIL",
            },
            ImageScenario {
                kind: RunKind::Live,
                delta: "A square image.",
                usage_output: 0,
                seed_prior_image_attempt: false,
                target_image_forwarded: true,
                record_thread: "th-img",
                record_turn: "tu-img",
                send_denied: false,
                expected_pass: false,
                label: "zero output usage in trace -> FAIL",
            },
            ImageScenario {
                kind: RunKind::Live,
                delta: "A square image.",
                usage_output: 12,
                seed_prior_image_attempt: false,
                target_image_forwarded: true,
                record_thread: "th-img",
                record_turn: "tu-img",
                send_denied: true,
                expected_pass: false,
                label: "denied request during image turn -> FAIL",
            },
        ];

        for sc in scenarios {
            let upstream = Arc::new(StubUpstream::new());
            if sc.seed_prior_image_attempt {
                upstream
                    .settlements
                    .lock()
                    .unwrap()
                    .push(stub_measured_settlement(1));
                upstream
                    .seam
                    .record_forwarded_attempt(ForwardedAttemptRecord {
                        request_seq: 1,
                        attempt_sequence: Some(1),
                        upstream_status: 200,
                        thread_id_hash: Some(sha256_bytes("th-img")),
                        turn_id_hash: Some(sha256_bytes("tu-img")),
                        last_user_prompt_hash: Some(sha256_bytes(LIVE_Q_IMAGE)),
                        tool_result_echo_call_id_hashes: Vec::new(),
                        image_payload_forwarded: true,
                        reasoning_input_items: 0,
                        reasoning_effort_high: false,
                    });
            }
            let target_seq = if sc.seed_prior_image_attempt { 2 } else { 1 };
            let upstream_peer = Arc::clone(&upstream);
            let (client_io, peer_io) = duplex(1 << 16);
            let mut session = ModelSession::from_link(client_io, 7);
            let delta_text = sc.delta.to_string();
            let usage_output = sc.usage_output;
            let target_image_forwarded = sc.target_image_forwarded;
            let record_thread = sc.record_thread.to_string();
            let record_turn = sc.record_turn.to_string();
            let send_denied = sc.send_denied;

            let peer = tokio::spawn(async move {
                let (r, mut w) = tokio::io::split(peer_io);
                let mut lines = BufReader::new(r).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let req: Value = serde_json::from_str(&line).unwrap();
                    let id = req["id"].clone();
                    match req["method"].as_str() {
                        Some("thread/start") => {
                            let resp = json!({"id": id, "result": {"thread": {"id": "th-img"}}});
                            w.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
                            w.flush().await.unwrap();
                        }
                        Some("turn/start") => {
                            let resp = json!({
                                "id": id,
                                "result": {"turn": {"id": "tu-img", "items": [], "status": "inProgress"}}
                            });
                            w.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
                            upstream_peer
                                .settlements
                                .lock()
                                .unwrap()
                                .push(stub_measured_settlement(target_seq));
                            upstream_peer
                                .seam
                                .record_forwarded_attempt(ForwardedAttemptRecord {
                                    request_seq: target_seq as u64,
                                    attempt_sequence: Some(target_seq),
                                    upstream_status: 200,
                                    thread_id_hash: Some(sha256_bytes(&record_thread)),
                                    turn_id_hash: Some(sha256_bytes(&record_turn)),
                                    last_user_prompt_hash: Some(sha256_bytes(LIVE_Q_IMAGE)),
                                    tool_result_echo_call_id_hashes: Vec::new(),
                                    image_payload_forwarded: target_image_forwarded,
                                    reasoning_input_items: 0,
                                    reasoning_effort_high: false,
                                });
                            if send_denied {
                                let denied = json!({
                                    "id": 991,
                                    "method": "command/exec",
                                    "params": {}
                                });
                                w.write_all(format!("{denied}\n").as_bytes()).await.unwrap();
                            }
                            if !delta_text.is_empty() {
                                let delta = json!({
                                    "method": "item/agentMessage/delta",
                                    "params": {
                                        "delta": delta_text,
                                        "itemId": "m-img",
                                        "threadId": "th-img",
                                        "turnId": "tu-img"
                                    }
                                });
                                w.write_all(format!("{delta}\n").as_bytes()).await.unwrap();
                            }
                            let totals = json!({
                                "totalTokens": 100 + usage_output,
                                "inputTokens": 100,
                                "cachedInputTokens": 0,
                                "cacheWriteInputTokens": 0,
                                "outputTokens": usage_output,
                                "reasoningOutputTokens": 0
                            });
                            let usage = json!({
                                "method": "thread/tokenUsage/updated",
                                "params": {
                                    "threadId": "th-img",
                                    "turnId": "tu-img",
                                    "tokenUsage": {"total": totals, "last": totals}
                                }
                            });
                            let done = json!({
                                "method": "turn/completed",
                                "params": {
                                    "threadId": "th-img",
                                    "turn": {"id": "tu-img", "items": [], "status": "completed"}
                                }
                            });
                            w.write_all(format!("{usage}\n{done}\n").as_bytes())
                                .await
                                .unwrap();
                            w.flush().await.unwrap();
                        }
                        _ => {}
                    }
                }
            });

            let mut threads = SuiteThreads::default();
            let mut turns_started = 0u64;
            let exec = run_case(
                &mut session,
                upstream.as_ref(),
                LiveCase::Image,
                &mut threads,
                &mut turns_started,
                None,
                None,
                sc.kind,
            )
            .await
            .expect("image case finishes");
            assert_eq!(exec.is_pass(), sc.expected_pass, "{}", sc.label);
            session.close().await.expect("clean close");
            peer.abort();
        }
    }

    /// #41 / #42 / #44：`LiveTap` 端到端零内容出处解析、定向故障票据隔离，以及
    /// `x-kaya-qualification-attempt` 无条件剥离（绝不到达上游 peer）。
    #[tokio::test(flavor = "current_thread")]
    async fn live_tap_strips_attempt_header_enforces_fault_target_and_records_provenance() {
        use serde_json::json;

        let saw_attempt_header = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let upstream_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let saw_bg = Arc::clone(&saw_attempt_header);
        let hits_bg = Arc::clone(&upstream_hits);

        let app = axum::Router::new().fallback(move |request: axum::extract::Request| {
            let saw_bg = Arc::clone(&saw_bg);
            let hits_bg = Arc::clone(&hits_bg);
            async move {
                hits_bg.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if request.headers().contains_key(QUALIFICATION_ATTEMPT_HEADER) {
                    saw_bg.store(true, std::sync::atomic::Ordering::SeqCst);
                }
                (
                    axum::http::StatusCode::OK,
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    "data: {\"type\":\"response.completed\"}\n\n",
                )
            }
        });
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("upstream bind");
        let upstream_addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let seam = FaultSeam::new();
        let shape = Arc::new(LiveRequestShape::default());
        let tap = LiveTap::start(
            &format!("http://{upstream_addr}"),
            &seam,
            Arc::clone(&shape),
        )
        .await
        .expect("tap start");
        let client = reqwest::Client::builder()
            .no_proxy()
            .http1_only()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .build()
            .unwrap();

        // 1) 正常 image + tool echo 转发：验证 ForwardedAttemptRecord 记录正确且 attempt 头被剥离。
        let image_body = json!({
            "model": "m",
            "input": [{
                "type": "message",
                "role": "user",
                "content": [
                    {"type": "input_text", "text": LIVE_Q_IMAGE},
                    {"type": "input_image", "image_url": LIVE_IMAGE_DATA_URL}
                ]
            }]
        });
        let r1 = client
            .post(format!("http://{}/v1/responses", tap.local_addr))
            .header(QUALIFICATION_ATTEMPT_HEADER, "1")
            .header("thread-id", "th-img-1")
            .header("x-codex-turn-metadata", r#"{"turn_id":"tu-img-1"}"#)
            .json(&image_body)
            .send()
            .await
            .unwrap();
        assert_eq!(r1.status(), 200);
        let rec1 = seam.forwarded_attempt(1).expect("record for attempt 1");
        assert!(rec1.image_payload_forwarded);
        assert_eq!(rec1.thread_id_hash, Some(sha256_bytes("th-img-1")));
        assert_eq!(rec1.turn_id_hash, Some(sha256_bytes("tu-img-1")));
        assert_eq!(rec1.last_user_prompt_hash, Some(sha256_bytes(LIVE_Q_IMAGE)));

        // 占位文本（无 input_image）与伪造 PNG 字节（非 PNG magic / <24 字节）均不得标为 image_payload_forwarded。
        let placeholder_body = json!({
            "model": "m",
            "input": [{
                "type": "message",
                "role": "user",
                "content": [
                    {"type": "input_text", "text": LIVE_Q_IMAGE},
                    {"type": "input_text", "text": "[image omitted]"}
                ]
            }]
        });
        let r2 = client
            .post(format!("http://{}/v1/responses", tap.local_addr))
            .header(QUALIFICATION_ATTEMPT_HEADER, "2")
            .header("thread-id", "th-img-2")
            .header("turn-id", "tu-img-2")
            .json(&placeholder_body)
            .send()
            .await
            .unwrap();
        assert_eq!(r2.status(), 200);
        assert!(!seam.forwarded_attempt(2).unwrap().image_payload_forwarded);

        // 非 PNG base64 载体：不得标为 image_payload_forwarded。
        let bad_png_body = json!({
            "model": "m",
            "input": [{
                "type": "message",
                "role": "user",
                "content": [
                    {"type": "input_text", "text": LIVE_Q_IMAGE},
                    {"type": "input_image", "image_url": "data:image/png;base64,bm90LWEtcG5n"}
                ]
            }]
        });
        let r3 = client
            .post(format!("http://{}/v1/responses", tap.local_addr))
            .header(QUALIFICATION_ATTEMPT_HEADER, "3")
            .json(&bad_png_body)
            .send()
            .await
            .unwrap();
        assert_eq!(r3.status(), 200);
        assert!(!seam.forwarded_attempt(3).unwrap().image_payload_forwarded);

        // function_call_output 回传解析（client_metadata + echo call_id）。
        let echo_body = json!({
            "model": "m",
            "client_metadata": {"thread_id": "th-tool-1", "turn_id": "tu-tool-1"},
            "input": [
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": LIVE_Q_TOOL}]},
                {"type": "function_call_output", "call_id": "call-wire-7", "output": LIVE_SIDECAR_TOOL_RESULT},
                {"type": "function_call_output", "call_id": "call-wrong-out", "output": "something else"}
            ]
        });
        let r4 = client
            .post(format!("http://{}/v1/responses", tap.local_addr))
            .header(QUALIFICATION_ATTEMPT_HEADER, "4")
            .json(&echo_body)
            .send()
            .await
            .unwrap();
        assert_eq!(r4.status(), 200);
        let rec4 = seam.forwarded_attempt(4).expect("record for attempt 4");
        assert_eq!(rec4.thread_id_hash, Some(sha256_bytes("th-tool-1")));
        assert_eq!(rec4.turn_id_hash, Some(sha256_bytes("tu-tool-1")));
        assert_eq!(
            rec4.tool_result_echo_call_id_hashes,
            vec![sha256_bytes("call-wire-7")]
        );

        // 2) #44 定向故障票据：非目标辅助请求、缺失头、错线程、旧 attempt_sequence 均不得消费票据。
        let ticket = seam.arm_targeted(
            FaultMode::FailNext,
            FaultTarget {
                path: Some(LIVE_CAP_PATH),
                thread_id_hash: Some(sha256_bytes("th-target")),
                prompt_hash: Some(sha256_bytes(LIVE_Q_STREAM_FAIL)),
                min_attempt_seq: Some(6),
            },
        );
        // 辅助路径 GET /v1/models 不消费。
        let aux1 = client
            .get(format!("http://{}/v1/models", tap.local_addr))
            .header(QUALIFICATION_ATTEMPT_HEADER, "6")
            .header("thread-id", "th-target")
            .send()
            .await
            .unwrap();
        assert_eq!(aux1.status(), 200);
        assert_eq!(seam.receipt(ticket).unwrap().stage, FaultStage::Armed);

        // 错 thread-id 不消费。
        let target_body = json!({
            "model": "m",
            "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": LIVE_Q_STREAM_FAIL}]}]
        });
        let aux2 = client
            .post(format!("http://{}/v1/responses", tap.local_addr))
            .header(QUALIFICATION_ATTEMPT_HEADER, "6")
            .header("thread-id", "th-other")
            .json(&target_body)
            .send()
            .await
            .unwrap();
        assert_eq!(aux2.status(), 200);
        assert_eq!(seam.receipt(ticket).unwrap().stage, FaultStage::Armed);

        // 缺失 thread-id（fail-closed）不消费。
        let aux3 = client
            .post(format!("http://{}/v1/responses", tap.local_addr))
            .header(QUALIFICATION_ATTEMPT_HEADER, "6")
            .json(&target_body)
            .send()
            .await
            .unwrap();
        assert_eq!(aux3.status(), 200);
        assert_eq!(seam.receipt(ticket).unwrap().stage, FaultStage::Armed);

        // 旧重试 attempt_sequence <= before（5 < 6）不消费。
        let late_retry = client
            .post(format!("http://{}/v1/responses", tap.local_addr))
            .header(QUALIFICATION_ATTEMPT_HEADER, "5")
            .header("thread-id", "th-target")
            .header("x-codex-turn-metadata", r#"{"turn_id":"tu-old"}"#)
            .json(&target_body)
            .send()
            .await
            .unwrap();
        assert_eq!(late_retry.status(), 200);
        assert_eq!(seam.receipt(ticket).unwrap().stage, FaultStage::Armed);

        // 真正目标请求（attempt_sequence=6, thread=th-target, prompt=LIVE_Q_STREAM_FAIL）消费票据。
        let hit = client
            .post(format!("http://{}/v1/responses", tap.local_addr))
            .header(QUALIFICATION_ATTEMPT_HEADER, "6")
            .header("thread-id", "th-target")
            .header("x-codex-turn-metadata", r#"{"turn_id":"tu-target"}"#)
            .json(&target_body)
            .send()
            .await;
        // FailNext 返回响应头后立即在流中抛错，读正文必失败。
        let body_failed = match hit {
            Ok(resp) => resp.bytes().await.is_err(),
            Err(_) => true,
        };
        assert!(
            body_failed,
            "target request must experience FailNext withheld stream"
        );
        let receipt = seam.receipt(ticket).expect("target receipt");
        assert_eq!(receipt.stage, FaultStage::ForwardedWithheld);
        assert!(receipt.forwarded);
        assert!(receipt.prompt_matched);
        assert_eq!(receipt.attempt_sequence, Some(6));
        assert_eq!(receipt.thread_id_hash, Some(sha256_bytes("th-target")));
        assert_eq!(receipt.turn_id_hash, Some(sha256_bytes("tu-target")));
        assert!(
            !saw_attempt_header.load(std::sync::atomic::Ordering::SeqCst),
            "x-kaya-qualification-attempt must NEVER reach upstream peer"
        );
        assert_eq!(upstream_hits.load(std::sync::atomic::Ordering::SeqCst), 9);

        tap.server.stop().await.expect("tap must drain");
        server.abort();
    }

    /// #44：错 `turn_id` 回执与并发非目标 `Unknown` 封批（目标遭遇 503）绝不得在
    /// `StreamFailure` / `StreamTruncated` 上假 PASS。
    #[tokio::test(flavor = "current_thread")]
    async fn fault_cases_reject_wrong_turn_id_and_concurrent_non_target_unknown() {
        use serde_json::{json, Value};
        use tokio::io::{duplex, AsyncBufReadExt, AsyncWriteExt, BufReader};

        #[derive(Clone, Copy)]
        enum FaultCaseVariant {
            Valid,
            WrongTurnId,
            ConcurrentNonTargetUnknown,
            MismatchedUnknownSequence,
        }

        for case in [LiveCase::StreamFailure, LiveCase::StreamTruncated] {
            let (expected_prompt, expected_stage) = if case == LiveCase::StreamFailure {
                (LIVE_Q_STREAM_FAIL, FaultStage::ForwardedWithheld)
            } else {
                (LIVE_Q_STREAM_CUT, FaultStage::ForwardedTruncated)
            };
            for variant in [
                FaultCaseVariant::Valid,
                FaultCaseVariant::WrongTurnId,
                FaultCaseVariant::ConcurrentNonTargetUnknown,
                FaultCaseVariant::MismatchedUnknownSequence,
            ] {
                let upstream = Arc::new(StubUpstream::new());
                let upstream_peer = Arc::clone(&upstream);
                let (client_io, peer_io) = duplex(1 << 16);
                let mut session = ModelSession::from_link(client_io, 7);

                let peer = tokio::spawn(async move {
                    let (r, mut w) = tokio::io::split(peer_io);
                    let mut lines = BufReader::new(r).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let req: Value = serde_json::from_str(&line).unwrap();
                        let id = req["id"].clone();
                        match req["method"].as_str() {
                            Some("thread/start") => {
                                let resp =
                                    json!({"id": id, "result": {"thread": {"id": "th-fault"}}});
                                w.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
                                w.flush().await.unwrap();
                            }
                            Some("turn/start") => {
                                let resp = json!({
                                    "id": id,
                                    "result": {"turn": {"id": "tu-target", "items": [], "status": "inProgress"}}
                                });
                                w.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
                                upstream_peer
                                    .front_requests
                                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                                upstream_peer.seam.note_forward();

                                match variant {
                                    FaultCaseVariant::Valid => {
                                        let prov = RequestProvenance {
                                            path: LIVE_CAP_PATH.to_string(),
                                            attempt_sequence: Some(1),
                                            thread_id_hash: Some(sha256_bytes("th-fault")),
                                            turn_id_hash: Some(sha256_bytes("tu-target")),
                                            last_user_prompt_hash: Some(sha256_bytes(
                                                expected_prompt,
                                            )),
                                            tool_result_echo_call_id_hashes: Vec::new(),
                                            image_payload_forwarded: false,
                                            reasoning_input_items: 0,
                                            reasoning_effort_high: false,
                                        };
                                        let (seq, claimed) =
                                            upstream_peer.seam.claim_matching(&prov);
                                        let claimed = claimed.expect("target must claim");
                                        upstream_peer.seam.update_receipt(
                                            claimed.ticket,
                                            expected_stage,
                                            seq,
                                            true,
                                            Some(200),
                                        );
                                        upstream_peer
                                            .settlements
                                            .lock()
                                            .unwrap()
                                            .push(stub_unknown_settlement(1));
                                    }
                                    FaultCaseVariant::WrongTurnId => {
                                        let prov = RequestProvenance {
                                            path: LIVE_CAP_PATH.to_string(),
                                            attempt_sequence: Some(1),
                                            thread_id_hash: Some(sha256_bytes("th-fault")),
                                            turn_id_hash: Some(sha256_bytes("tu-wrong")),
                                            last_user_prompt_hash: Some(sha256_bytes(
                                                expected_prompt,
                                            )),
                                            tool_result_echo_call_id_hashes: Vec::new(),
                                            image_payload_forwarded: false,
                                            reasoning_input_items: 0,
                                            reasoning_effort_high: false,
                                        };
                                        let (seq, claimed) =
                                            upstream_peer.seam.claim_matching(&prov);
                                        let claimed = claimed.expect("same thread/prompt claims");
                                        upstream_peer.seam.update_receipt(
                                            claimed.ticket,
                                            expected_stage,
                                            seq,
                                            true,
                                            Some(200),
                                        );
                                        upstream_peer
                                            .settlements
                                            .lock()
                                            .unwrap()
                                            .push(stub_unknown_settlement(1));
                                    }
                                    FaultCaseVariant::ConcurrentNonTargetUnknown => {
                                        // 并发非目标请求产生 Unknown 并封批，目标未消费票据（网关 503）。
                                        let non_target = RequestProvenance {
                                            path: LIVE_CAP_PATH.to_string(),
                                            attempt_sequence: Some(1),
                                            thread_id_hash: Some(sha256_bytes("th-other")),
                                            turn_id_hash: Some(sha256_bytes("tu-other")),
                                            last_user_prompt_hash: Some(sha256_bytes(
                                                LIVE_Q_SINGLE,
                                            )),
                                            tool_result_echo_call_id_hashes: Vec::new(),
                                            image_payload_forwarded: false,
                                            reasoning_input_items: 0,
                                            reasoning_effort_high: false,
                                        };
                                        let (_, claimed) =
                                            upstream_peer.seam.claim_matching(&non_target);
                                        assert!(
                                            claimed.is_none(),
                                            "non-target request must not claim target ticket"
                                        );
                                        upstream_peer
                                            .settlements
                                            .lock()
                                            .unwrap()
                                            .push(stub_unknown_settlement(1));
                                    }
                                    FaultCaseVariant::MismatchedUnknownSequence => {
                                        // 回执绑在 seq=2，但只有 seq=1 是 Unknown（seq=2 是 Measured）。
                                        let prov = RequestProvenance {
                                            path: LIVE_CAP_PATH.to_string(),
                                            attempt_sequence: Some(2),
                                            thread_id_hash: Some(sha256_bytes("th-fault")),
                                            turn_id_hash: Some(sha256_bytes("tu-target")),
                                            last_user_prompt_hash: Some(sha256_bytes(
                                                expected_prompt,
                                            )),
                                            tool_result_echo_call_id_hashes: Vec::new(),
                                            image_payload_forwarded: false,
                                            reasoning_input_items: 0,
                                            reasoning_effort_high: false,
                                        };
                                        let (seq, claimed) =
                                            upstream_peer.seam.claim_matching(&prov);
                                        let claimed = claimed.expect("claims seq=2");
                                        upstream_peer.seam.update_receipt(
                                            claimed.ticket,
                                            expected_stage,
                                            seq,
                                            true,
                                            Some(200),
                                        );
                                        let mut s = upstream_peer.settlements.lock().unwrap();
                                        s.push(stub_unknown_settlement(1));
                                        s.push(stub_measured_settlement(2));
                                    }
                                }

                                let done = json!({
                                    "method": "turn/completed",
                                    "params": {
                                        "threadId": "th-fault",
                                        "turn": {"id": "tu-target", "items": [], "status": "failed"}
                                    }
                                });
                                w.write_all(format!("{done}\n").as_bytes()).await.unwrap();
                                w.flush().await.unwrap();
                            }
                            _ => {}
                        }
                    }
                });

                let mut threads = SuiteThreads::default();
                let mut turns_started = 0u64;
                let exec = run_case(
                    &mut session,
                    upstream.as_ref(),
                    case,
                    &mut threads,
                    &mut turns_started,
                    None,
                    None,
                    RunKind::Synthetic,
                )
                .await
                .expect("fault case finishes");
                assert_eq!(
                    exec.is_pass(),
                    matches!(variant, FaultCaseVariant::Valid),
                    "{case:?} must only pass on Valid provenance"
                );
                assert!(
                    upstream.seam.inner.armed.lock().unwrap().is_none(),
                    "disarm guard must always clear armed ticket"
                );
                session.close().await.expect("clean close");
                peer.abort();
            }
        }
    }

    /// #43：`Cancel` 超出批准限制（`!within_limits`）时必须判 FAIL 并清空 `cancel_thread_id`；
    /// 正常在限内 PASS 时才返回 `Some(cancel_thread_id)`。
    #[tokio::test(flavor = "current_thread")]
    async fn cancel_exceeding_limits_clears_handoff_thread_id() {
        use serde_json::{json, Value};
        use tokio::io::{duplex, AsyncBufReadExt, AsyncWriteExt, BufReader};

        for (input_limit, kind, expect_pass, expect_thread) in [
            (
                10_000u64,
                RunKind::Synthetic,
                true,
                Some("th-cancel-handoff"),
            ),
            (1u64, RunKind::Synthetic, false, None),
            (10_000u64, RunKind::Live, false, None),
        ] {
            let upstream = Arc::new(StubUpstream::new());
            let upstream_peer = Arc::clone(&upstream);
            let (client_io, peer_io) = duplex(1 << 16);
            let mut session = ModelSession::from_link(client_io, 7);

            let peer = tokio::spawn(async move {
                let (r, mut w) = tokio::io::split(peer_io);
                let mut lines = BufReader::new(r).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let req: Value = serde_json::from_str(&line).unwrap();
                    let id = req["id"].clone();
                    match req["method"].as_str() {
                        Some("thread/start") => {
                            let resp = json!({"id": id, "result": {"thread": {"id": "th-cancel-handoff"}}});
                            w.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
                            w.flush().await.unwrap();
                        }
                        Some("turn/start") => {
                            let resp = json!({
                                "id": id,
                                "result": {"turn": {"id": "tu-c", "items": [], "status": "inProgress"}}
                            });
                            let delta = json!({
                                "method": "item/agentMessage/delta",
                                "params": {
                                    "delta": "partial",
                                    "itemId": "m1",
                                    "threadId": "th-cancel-handoff",
                                    "turnId": "tu-c"
                                }
                            });
                            upstream_peer
                                .settlements
                                .lock()
                                .unwrap()
                                .push(stub_unknown_settlement(1));
                            w.write_all(format!("{resp}\n{delta}\n").as_bytes())
                                .await
                                .unwrap();
                            w.flush().await.unwrap();
                        }
                        Some("turn/interrupt") => {
                            let resp = json!({"id": id, "result": {}});
                            let done = json!({
                                "method": "turn/completed",
                                "params": {
                                    "threadId": "th-cancel-handoff",
                                    "turn": {"id": "tu-c", "items": [], "status": "interrupted"}
                                }
                            });
                            w.write_all(format!("{resp}\n{done}\n").as_bytes())
                                .await
                                .unwrap();
                            w.flush().await.unwrap();
                        }
                        _ => {}
                    }
                }
            });

            let limits = ProbeLimits {
                logical_turns: 2,
                upstream_requests: 4,
                input_tokens: input_limit,
                output_tokens: 100_000,
                cost_microusd: 100_000,
            };
            let ctx = stub_run_context(limits, vec![LiveCase::Cancel]);
            let outcome = run_ordered_cases(
                &ctx,
                &mut session,
                upstream.as_ref(),
                kind,
                vec![LiveCase::Cancel],
                None,
            )
            .await
            .expect("cancel ordered run");
            assert_eq!(outcome.rows.len(), 1);
            let row = serde_json::to_value(&outcome.rows[0]).unwrap();
            assert_eq!(row["outcome"], if expect_pass { "PASS" } else { "FAIL" });
            assert_eq!(outcome.cancel_thread_id.as_deref(), expect_thread);
            session.close().await.expect("clean close");
            peer.abort();
        }
    }

    /// #45：`CompactRejected` 与 `ImageRejected` 必须区分明确 unsupported RPC 回执与
    /// 通用内部错误 / 裸 `-32601`（对 `ImageRejected`）/ 非零上游 / 传输层故障（EOF、
    /// 畸形错误信封）。
    #[tokio::test(flavor = "current_thread")]
    async fn negative_capability_cases_require_explicit_unsupported_and_zero_upstream() {
        use serde_json::{json, Value};
        use tokio::io::{duplex, AsyncBufReadExt, AsyncWriteExt, BufReader};

        #[derive(Clone)]
        enum NegReply {
            MethodNotFound,
            ExplicitUnsupported,
            InternalError,
            ServerError,
            UnrelatedInvalidParams,
            MalformedEnvelopeNoResultOrError,
            MalformedErrorMissingCode,
            DisconnectEof,
        }

        struct NegCase {
            case: LiveCase,
            reply: NegReply,
            touch_upstream: bool,
            logical_limit: usize,
            expected_outcome: &'static str,
            expected_next_outcome: &'static str,
            label: &'static str,
        }

        let cases = [
            // CompactRejected：-32601 与 ExplicitUnsupported 且零上游 → PASS，退还预扣回合，后续 case 照常运行。
            NegCase {
                case: LiveCase::CompactRejected,
                reply: NegReply::MethodNotFound,
                touch_upstream: false,
                logical_limit: 1,
                expected_outcome: "PASS",
                expected_next_outcome: "PASS",
                label: "CompactRejected -32601 + zero_upstream -> PASS & refund turn",
            },
            NegCase {
                case: LiveCase::CompactRejected,
                reply: NegReply::ExplicitUnsupported,
                touch_upstream: false,
                logical_limit: 1,
                expected_outcome: "PASS",
                expected_next_outcome: "PASS",
                label: "CompactRejected ExplicitUnsupported + zero_upstream -> PASS & refund turn",
            },
            // ImageRejected：ExplicitUnsupported 且零上游 → PASS；裸 -32601 必须 FAIL！
            NegCase {
                case: LiveCase::ImageRejected,
                reply: NegReply::ExplicitUnsupported,
                touch_upstream: false,
                logical_limit: 1,
                expected_outcome: "PASS",
                expected_next_outcome: "PASS",
                label: "ImageRejected ExplicitUnsupported + zero_upstream -> PASS & refund turn",
            },
            NegCase {
                case: LiveCase::ImageRejected,
                reply: NegReply::MethodNotFound,
                touch_upstream: false,
                logical_limit: 1,
                expected_outcome: "FAIL",
                expected_next_outcome: "NOT_RUN",
                label: "ImageRejected bare -32601 -> FAIL & retain turn",
            },
            // 通用 / 内部错误 / 无关 -32602：一律 FAIL 且保留预扣回合（logical_limit=1 时下一 case NOT_RUN）。
            NegCase {
                case: LiveCase::CompactRejected,
                reply: NegReply::InternalError,
                touch_upstream: false,
                logical_limit: 1,
                expected_outcome: "FAIL",
                expected_next_outcome: "NOT_RUN",
                label: "CompactRejected -32603 -> FAIL & retain turn",
            },
            NegCase {
                case: LiveCase::ImageRejected,
                reply: NegReply::InternalError,
                touch_upstream: false,
                logical_limit: 1,
                expected_outcome: "FAIL",
                expected_next_outcome: "NOT_RUN",
                label: "ImageRejected -32603 -> FAIL & retain turn",
            },
            NegCase {
                case: LiveCase::CompactRejected,
                reply: NegReply::ServerError,
                touch_upstream: false,
                logical_limit: 1,
                expected_outcome: "FAIL",
                expected_next_outcome: "NOT_RUN",
                label: "CompactRejected -32000 -> FAIL & retain turn",
            },
            NegCase {
                case: LiveCase::ImageRejected,
                reply: NegReply::ServerError,
                touch_upstream: false,
                logical_limit: 1,
                expected_outcome: "FAIL",
                expected_next_outcome: "NOT_RUN",
                label: "ImageRejected -32000 -> FAIL & retain turn",
            },
            NegCase {
                case: LiveCase::CompactRejected,
                reply: NegReply::UnrelatedInvalidParams,
                touch_upstream: false,
                logical_limit: 1,
                expected_outcome: "FAIL",
                expected_next_outcome: "NOT_RUN",
                label: "CompactRejected unrelated -32602 -> FAIL & retain turn",
            },
            NegCase {
                case: LiveCase::ImageRejected,
                reply: NegReply::UnrelatedInvalidParams,
                touch_upstream: false,
                logical_limit: 1,
                expected_outcome: "FAIL",
                expected_next_outcome: "NOT_RUN",
                label: "ImageRejected unrelated -32602 -> FAIL & retain turn",
            },
            // 显式 unsupported 但触达上游（!zero_upstream）：即使回合配额充足也必须 FAIL 且强制封批！
            NegCase {
                case: LiveCase::CompactRejected,
                reply: NegReply::ExplicitUnsupported,
                touch_upstream: true,
                logical_limit: 5,
                expected_outcome: "FAIL",
                expected_next_outcome: "NOT_RUN",
                label: "CompactRejected ExplicitUnsupported + !zero_upstream -> FAIL & close batch",
            },
            NegCase {
                case: LiveCase::ImageRejected,
                reply: NegReply::ExplicitUnsupported,
                touch_upstream: true,
                logical_limit: 5,
                expected_outcome: "FAIL",
                expected_next_outcome: "NOT_RUN",
                label: "ImageRejected ExplicitUnsupported + !zero_upstream -> FAIL & close batch",
            },
            // 传输层断开（EOF）与畸形错误信封（未知发送状态）：BLOCKED + 保留回合 + 强制封批！
            NegCase {
                case: LiveCase::CompactRejected,
                reply: NegReply::DisconnectEof,
                touch_upstream: false,
                logical_limit: 5,
                expected_outcome: "BLOCKED",
                expected_next_outcome: "NOT_RUN",
                label: "CompactRejected EOF -> BLOCKED & close batch",
            },
            NegCase {
                case: LiveCase::ImageRejected,
                reply: NegReply::DisconnectEof,
                touch_upstream: false,
                logical_limit: 5,
                expected_outcome: "BLOCKED",
                expected_next_outcome: "NOT_RUN",
                label: "ImageRejected EOF -> BLOCKED & close batch",
            },
            NegCase {
                case: LiveCase::CompactRejected,
                reply: NegReply::MalformedEnvelopeNoResultOrError,
                touch_upstream: false,
                logical_limit: 5,
                expected_outcome: "BLOCKED",
                expected_next_outcome: "NOT_RUN",
                label: "CompactRejected malformed envelope -> BLOCKED & close batch",
            },
            NegCase {
                case: LiveCase::ImageRejected,
                reply: NegReply::MalformedErrorMissingCode,
                touch_upstream: false,
                logical_limit: 5,
                expected_outcome: "BLOCKED",
                expected_next_outcome: "NOT_RUN",
                label: "ImageRejected malformed error missing code -> BLOCKED & close batch",
            },
        ];

        for sc in cases {
            let upstream = Arc::new(StubUpstream::new());
            let upstream_peer = Arc::clone(&upstream);
            let reply_mode = sc.reply.clone();
            let touch_upstream = sc.touch_upstream;
            let is_image_case = sc.case == LiveCase::ImageRejected;
            let (client_io, peer_io) = duplex(1 << 16);
            let mut session = ModelSession::from_link(client_io, 7);

            let peer = tokio::spawn(async move {
                let (r, mut w) = tokio::io::split(peer_io);
                let mut lines = BufReader::new(r).lines();
                let mut thread_seq = 0usize;
                let mut neg_handled = false;
                while let Ok(Some(line)) = lines.next_line().await {
                    let req: Value = serde_json::from_str(&line).unwrap();
                    let id = req["id"].clone();
                    match req["method"].as_str() {
                        Some("thread/start") => {
                            thread_seq += 1;
                            let tid = format!("th-neg-{thread_seq}");
                            let resp = json!({"id": id, "result": {"thread": {"id": tid}}});
                            w.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
                            w.flush().await.unwrap();
                        }
                        Some("thread/compact/start") => {
                            if touch_upstream {
                                upstream_peer
                                    .front_requests
                                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            }
                            match reply_mode {
                                NegReply::DisconnectEof => return,
                                NegReply::MethodNotFound => {
                                    let resp = json!({"id": id, "error": {"code": -32601, "message": "method not found"}});
                                    w.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
                                    w.flush().await.unwrap();
                                }
                                NegReply::ExplicitUnsupported => {
                                    let resp = json!({"id": id, "error": {"code": -32602, "message": "unsupported: thread/compact/start is not supported"}});
                                    w.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
                                    w.flush().await.unwrap();
                                }
                                NegReply::InternalError => {
                                    let resp = json!({"id": id, "error": {"code": -32603, "message": "internal error"}});
                                    w.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
                                    w.flush().await.unwrap();
                                }
                                NegReply::ServerError => {
                                    let resp = json!({"id": id, "error": {"code": -32000, "message": "server error"}});
                                    w.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
                                    w.flush().await.unwrap();
                                }
                                NegReply::UnrelatedInvalidParams => {
                                    let resp = json!({"id": id, "error": {"code": -32602, "message": "invalid params: missing threadId"}});
                                    w.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
                                    w.flush().await.unwrap();
                                }
                                NegReply::MalformedEnvelopeNoResultOrError => {
                                    let resp = json!({"id": id});
                                    w.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
                                    w.flush().await.unwrap();
                                }
                                NegReply::MalformedErrorMissingCode => {
                                    let resp =
                                        json!({"id": id, "error": {"message": "missing code"}});
                                    w.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
                                    w.flush().await.unwrap();
                                }
                            }
                        }
                        Some("turn/start") if is_image_case && !neg_handled => {
                            neg_handled = true;
                            if touch_upstream {
                                upstream_peer
                                    .front_requests
                                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            }
                            match reply_mode {
                                NegReply::DisconnectEof => return,
                                NegReply::MethodNotFound => {
                                    let resp = json!({"id": id, "error": {"code": -32601, "message": "method not found"}});
                                    w.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
                                    w.flush().await.unwrap();
                                }
                                NegReply::ExplicitUnsupported => {
                                    let resp = json!({"id": id, "error": {"code": -32602, "message": "unsupported: image input is not supported"}});
                                    w.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
                                    w.flush().await.unwrap();
                                }
                                NegReply::InternalError => {
                                    let resp = json!({"id": id, "error": {"code": -32603, "message": "internal error"}});
                                    w.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
                                    w.flush().await.unwrap();
                                }
                                NegReply::ServerError => {
                                    let resp = json!({"id": id, "error": {"code": -32000, "message": "server error"}});
                                    w.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
                                    w.flush().await.unwrap();
                                }
                                NegReply::UnrelatedInvalidParams => {
                                    let resp = json!({"id": id, "error": {"code": -32602, "message": "invalid params: missing threadId"}});
                                    w.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
                                    w.flush().await.unwrap();
                                }
                                NegReply::MalformedEnvelopeNoResultOrError => {
                                    let resp = json!({"id": id});
                                    w.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
                                    w.flush().await.unwrap();
                                }
                                NegReply::MalformedErrorMissingCode => {
                                    let resp =
                                        json!({"id": id, "error": {"message": "missing code"}});
                                    w.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
                                    w.flush().await.unwrap();
                                }
                            }
                        }
                        Some("turn/start") => {
                            // 后续 SingleTurn 验证预扣回合退还与批次未封闭。
                            let tid = req["params"]["threadId"].as_str().unwrap().to_string();
                            let resp = json!({
                                "id": id,
                                "result": {"turn": {"id": "tu-next", "items": [], "status": "inProgress"}}
                            });
                            let delta = json!({
                                "method": "item/agentMessage/delta",
                                "params": {
                                    "delta": LIVE_SIDECAR_ANSWER,
                                    "itemId": "m-next",
                                    "threadId": tid,
                                    "turnId": "tu-next"
                                }
                            });
                            let done = json!({
                                "method": "turn/completed",
                                "params": {
                                    "threadId": tid,
                                    "turn": {"id": "tu-next", "items": [], "status": "completed"}
                                }
                            });
                            w.write_all(format!("{resp}\n{delta}\n{done}\n").as_bytes())
                                .await
                                .unwrap();
                            w.flush().await.unwrap();
                        }
                        _ => {}
                    }
                }
            });

            let limits = ProbeLimits {
                logical_turns: sc.logical_limit,
                upstream_requests: 8,
                input_tokens: 100_000,
                output_tokens: 100_000,
                cost_microusd: 100_000,
            };
            let ctx = stub_run_context(limits, vec![sc.case, LiveCase::SingleTurn]);
            let outcome = run_ordered_cases(
                &ctx,
                &mut session,
                upstream.as_ref(),
                RunKind::Synthetic,
                vec![sc.case, LiveCase::SingleTurn],
                None,
            )
            .await
            .expect("negative capability ordered run");
            assert_eq!(outcome.rows.len(), 2, "{}", sc.label);
            let first = serde_json::to_value(&outcome.rows[0]).unwrap();
            let second = serde_json::to_value(&outcome.rows[1]).unwrap();
            assert_eq!(first["outcome"], sc.expected_outcome, "{}", sc.label);
            assert_eq!(
                second["outcome"], sc.expected_next_outcome,
                "{}: follow-up case outcome",
                sc.label
            );
            let _ = session.close().await;
            peer.abort();
        }
    }

    /// #45：`CompactRejected` 与 `ImageRejected` 遇到 RPC `TimedOut`（发送状态未知）时必须
    /// 判 `BLOCKED`（绝不 `PASS`）、保留预扣回合并强制封批（后续 case `NOT_RUN`）。
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn negative_capability_timeout_blocks_and_closes_batch() {
        use serde_json::{json, Value};
        use tokio::io::{duplex, AsyncBufReadExt, AsyncWriteExt, BufReader};

        for case in [LiveCase::CompactRejected, LiveCase::ImageRejected] {
            let upstream = StubUpstream::new();
            let (client_io, peer_io) = duplex(1 << 16);
            let mut session = ModelSession::from_link(client_io, 7);

            let peer = tokio::spawn(async move {
                let (r, mut w) = tokio::io::split(peer_io);
                let mut lines = BufReader::new(r).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let req: Value = serde_json::from_str(&line).unwrap();
                    let id = req["id"].clone();
                    match req["method"].as_str() {
                        Some("thread/start") => {
                            let resp = json!({"id": id, "result": {"thread": {"id": "th-to"}}});
                            w.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
                            w.flush().await.unwrap();
                        }
                        Some("thread/compact/start") | Some("turn/start") => {
                            // 故意不回复，触发 transport 30s TimedOut（start_paused 下瞬间推进）。
                        }
                        _ => {}
                    }
                }
            });

            let limits = ProbeLimits {
                logical_turns: 5,
                upstream_requests: 8,
                input_tokens: 100_000,
                output_tokens: 100_000,
                cost_microusd: 100_000,
            };
            let ctx = stub_run_context(limits, vec![case, LiveCase::SingleTurn]);
            let outcome = run_ordered_cases(
                &ctx,
                &mut session,
                &upstream,
                RunKind::Synthetic,
                vec![case, LiveCase::SingleTurn],
                None,
            )
            .await
            .expect("timeout ordered run");
            assert_eq!(outcome.rows.len(), 2);
            let first = serde_json::to_value(&outcome.rows[0]).unwrap();
            let second = serde_json::to_value(&outcome.rows[1]).unwrap();
            assert_eq!(
                first["outcome"], "BLOCKED",
                "{case:?} timeout must produce BLOCKED, never PASS"
            );
            assert_eq!(
                second["outcome"], "NOT_RUN",
                "{case:?} timeout must close the batch so subsequent cases are NOT_RUN"
            );
            session.close().await.expect("clean close after timeout");
            peer.abort();
        }
    }

    // ── #8 / #9 回归测试（reasoning 证据零污染 & 并发线程分账） ───────────────

    /// #8 负向：前门被拒的 401（坏 bearer）、400（超 cap / 错路径）与已撤销 consumer POST
    /// 即使携带 `type=reasoning` item 与 `reasoning.effort=high`，也绝不得递增
    /// `LiveRequestShape` 计数或写入 `forwarded_attempts`；上游返回非 2xx 时同样不得计入。
    #[cfg(target_os = "macos")]
    #[tokio::test(flavor = "current_thread")]
    async fn live_request_shape_ignores_front_door_rejected_reasoning_requests() {
        let _guard = ProxyRuntimeTestGuard::new();
        let harness = start_cap_harness().await;

        let make_reasoning_body = |extra_cap: Option<u64>| {
            let mut body = json!({
                "model": super::super::launch::SIDECAR_WIRE_MODEL,
                "input": [
                    {"type": "reasoning", "id": "rs_forged", "summary": []},
                    {
                        "type": "message",
                        "role": "user",
                        "content": [{"type": "input_text", "text": LIVE_Q_SINGLE}]
                    }
                ],
                "reasoning": {"effort": "high"},
                "stream": true,
            });
            if let Some(cap) = extra_cap {
                body["max_output_tokens"] = json!(cap);
            }
            serde_json::to_vec(&body).unwrap()
        };

        // 1) 401：非法 bearer token。
        let (status_401, _) = post_serving(
            harness.serving.front_door,
            "kayap0_invalid_token_for_pollution",
            "/v1/responses",
            &make_reasoning_body(None),
        )
        .await;
        assert_eq!(status_401, 401, "invalid bearer must be rejected with 401");

        // 2) 400：超过批准 output cap。
        let (status_400_cap, _) = post_serving(
            harness.serving.front_door,
            &harness.token,
            "/v1/responses",
            &make_reasoning_body(Some(LIVE_OUTPUT_CAP + 1)),
        )
        .await;
        assert_eq!(
            status_400_cap, 400,
            "over-cap request must be rejected with 400"
        );

        // 3) 400：非批准路径。
        let (status_400_path, _) = post_serving(
            harness.serving.front_door,
            &harness.token,
            "/v1/chat/completions",
            &make_reasoning_body(None),
        )
        .await;
        assert_eq!(status_400_path, 400, "wrong path must be rejected with 400");

        // 4) 已撤销 consumer token。
        harness
            .serving
            .state
            .revoke_consumer_for_test(&harness.token);
        let (status_revoked, _) = post_serving(
            harness.serving.front_door,
            &harness.token,
            "/v1/responses",
            &make_reasoning_body(None),
        )
        .await;
        assert!(
            matches!(status_revoked.as_u16(), 401 | 403),
            "revoked consumer must be rejected with 401/403, got {status_revoked}"
        );

        assert_eq!(
            harness.serving.request_shape.reasoning_items(),
            0,
            "front-door rejected requests must leave reasoning_items == 0"
        );
        assert_eq!(
            harness
                .serving
                .request_shape
                .reasoning_effort_high_requests(),
            0,
            "front-door rejected requests must leave reasoning_effort_high == 0"
        );
        assert!(
            harness.serving.fault.forwarded_attempts().is_empty(),
            "front-door rejected requests must leave forwarded_attempts empty"
        );
        assert_eq!(harness.serving.fault.forwards(), 0);
        assert_eq!(harness.fixture.upstream_seen(), (0, 0));

        // 5) 上游返回非 2xx（500）时，`LiveTap` 同样不得写入 `forwarded_attempts` 或递增 shape 计数。
        let err_listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let err_addr = err_listener.local_addr().unwrap();
        let err_server = tokio::spawn(async move {
            let app = axum::Router::new()
                .fallback(|| async { (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "err") });
            let _ = axum::serve(err_listener, app).await;
        });
        let seam = FaultSeam::new();
        let shape = Arc::new(LiveRequestShape::default());
        let tap = LiveTap::start(&format!("http://{err_addr}"), &seam, Arc::clone(&shape))
            .await
            .expect("tap start");
        let client = reqwest::Client::builder()
            .no_proxy()
            .http1_only()
            .build()
            .unwrap();
        let resp = client
            .post(format!("http://{}/v1/responses", tap.local_addr))
            .header(QUALIFICATION_ATTEMPT_HEADER, "1")
            .header("thread-id", "th-500")
            .header("x-codex-turn-metadata", r#"{"turn_id":"tu-500"}"#)
            .header("content-type", "application/json")
            .body(make_reasoning_body(None))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 500);
        assert_eq!(shape.reasoning_items(), 0);
        assert_eq!(shape.reasoning_effort_high_requests(), 0);
        assert!(seam.forwarded_attempts().is_empty());

        tap.server.stop().await.expect("tap must drain");
        err_server.abort();
        harness
            .serving
            .shutdown()
            .await
            .expect("serving shutdown must succeed");
        harness
            .fixture
            .stop()
            .await
            .expect("fixture stop must drain");
    }

    /// #8 负向：前门被拒请求（401 / 400 / revoked，即使伪造同 `thread-id` 与 `turn_id` 且
    /// 携带 `type=reasoning` + `reasoning.effort=high`）绝不得把缺项的 `ReasoningSameRoute`
    /// 污染为 PASS，也不得污染全局 `LiveRequestShape` 计数。
    #[cfg(target_os = "macos")]
    #[tokio::test(flavor = "current_thread")]
    async fn live_reasoning_replay_rejects_front_door_rejected_pollution() {
        use tokio::io::{AsyncBufReadExt, BufReader};

        let _guard = ProxyRuntimeTestGuard::new();

        // 1) 真实 LiveHarness 套件：`emit_reasoning=true, propagate_effort=false`（缺 effort=high），
        // 前门注入 401/400 的 reasoning+effort=high 请求后，`ReasoningSameRoute` 仍必须 FAIL。
        let harness = LiveHarness::start(
            vec![LiveCase::ToolRoundtrip, LiveCase::ReasoningSameRoute],
            LiveRouteCaps::default(),
        )
        .await;
        let polluted_body = serde_json::to_vec(&json!({
            "model": super::super::launch::SIDECAR_WIRE_MODEL,
            "input": [
                {"type": "reasoning", "id": "rs_polluted", "summary": []},
                {
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_text", "text": LIVE_Q_SINGLE}]
                }
            ],
            "reasoning": {"effort": "high"},
            "stream": true,
        }))
        .unwrap();
        let polluted_over_cap = serde_json::to_vec(&json!({
            "model": super::super::launch::SIDECAR_WIRE_MODEL,
            "input": [
                {"type": "reasoning", "id": "rs_polluted", "summary": []},
                {
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_text", "text": LIVE_Q_SINGLE}]
                }
            ],
            "reasoning": {"effort": "high"},
            "max_output_tokens": LIVE_OUTPUT_CAP + 1,
            "stream": true,
        }))
        .unwrap();
        let (st_401, _) = post_serving(
            harness.serving.front_door,
            "kayap0_forged_token",
            "/v1/responses",
            &polluted_body,
        )
        .await;
        assert_eq!(st_401, 401);
        let (st_400, _) = post_serving(
            harness.serving.front_door,
            &harness.token,
            "/v1/responses",
            &polluted_over_cap,
        )
        .await;
        assert_eq!(st_400, 400);

        let rows = harness
            .run_suite_with_modes(RunKind::Live, true, false)
            .await;
        assert_eq!(rows.len(), 2);
        assert_eq!(row_json(&rows[0])["outcome"], json!("PASS"));
        assert_eq!(
            row_json(&rows[1])["outcome"],
            json!("FAIL"),
            "front-door rejected 401/400 pollution must not make ReasoningSameRoute PASS"
        );
        assert_eq!(
            harness
                .serving
                .request_shape
                .reasoning_effort_high_requests(),
            0
        );
        harness
            .serving
            .shutdown()
            .await
            .expect("serving shutdown must succeed");
        harness
            .fixture
            .stop()
            .await
            .expect("fixture stop must drain");

        // 2) 回合窗口内注入同 (thread_id, turn_id) 的 401 / 400 / revoked 污染请求，
        // 同时本回合真实 200 请求只带 effort=high 而不带 `type=reasoning` item → 必须 FAIL。
        let harness2 =
            LiveHarness::start(vec![LiveCase::ReasoningSameRoute], LiveRouteCaps::default()).await;
        let upstream = HarnessUpstream {
            state: &harness2.serving.state,
            front_door: harness2.serving.front_door,
            scope_id: harness2.scope_id.clone(),
            seam: harness2.serving.fault.clone(),
            shape: Arc::clone(&harness2.serving.request_shape),
            peer_disconnect: None,
        };
        upstream.install_consumer(&harness2.token, None);

        let front_door = harness2.serving.front_door;
        let valid_token = harness2.token.clone();
        let state_bg = Arc::clone(&harness2.serving.state);
        let scope_bg = harness2.scope_id.clone();
        let (client_io, peer_io) = duplex(1 << 16);
        let mut session = ModelSession::from_link(client_io, 7);

        let peer = tokio::spawn(async move {
            let http = reqwest::Client::builder()
                .no_proxy()
                .http1_only()
                .redirect(reqwest::redirect::Policy::none())
                .retry(reqwest::retry::never())
                .timeout(Duration::from_secs(10))
                .build()
                .unwrap();
            let (r, mut w) = tokio::io::split(peer_io);
            let mut lines = BufReader::new(r).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let req: Value = serde_json::from_str(&line).unwrap();
                let id = req["id"].clone();
                if req["method"].as_str() == Some("turn/start") {
                    let resp = json!({
                        "id": id,
                        "result": {"turn": {"id": "tu-pollute", "items": [], "status": "inProgress"}}
                    });
                    w.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
                    w.flush().await.unwrap();

                    let turn_meta = r#"{"turn_id":"tu-pollute"}"#;
                    // 回合窗口内发 401（坏 token）+ 400（超 cap）+ revoked token 污染请求（均带同 thread/turn）。
                    let r_401 = http
                        .post(format!("http://{front_door}/v1/responses"))
                        .bearer_auth("kayap0_bad_in_window")
                        .header("content-type", "application/json")
                        .header("thread-id", "th-pollute")
                        .header("x-codex-turn-metadata", turn_meta)
                        .body(polluted_body.clone())
                        .send()
                        .await
                        .unwrap();
                    assert_eq!(r_401.status(), 401);

                    let r_400 = http
                        .post(format!("http://{front_door}/v1/responses"))
                        .bearer_auth(&valid_token)
                        .header("content-type", "application/json")
                        .header("thread-id", "th-pollute")
                        .header("x-codex-turn-metadata", turn_meta)
                        .body(polluted_over_cap.clone())
                        .send()
                        .await
                        .unwrap();
                    assert_eq!(r_400.status(), 400);

                    state_bg.revoke_consumer_for_test(&valid_token);
                    let r_revoked = http
                        .post(format!("http://{front_door}/v1/responses"))
                        .bearer_auth(&valid_token)
                        .header("content-type", "application/json")
                        .header("thread-id", "th-pollute")
                        .header("x-codex-turn-metadata", turn_meta)
                        .body(polluted_body.clone())
                        .send()
                        .await
                        .unwrap();
                    assert!(matches!(r_revoked.status().as_u16(), 401 | 403));

                    // 恢复 consumer grant 后发送真实 200 请求（带 effort=high，但不带 type=reasoning item）。
                    state_bg.install_consumer_for_test(
                        &valid_token,
                        capability::ConsumerGrant {
                            scope_id: scope_bg.clone(),
                            endpoint: front_door,
                            process: test_process_identity(),
                            route: capability::ConsumerRouteIdentity {
                                provider_id: LIVE_ROUTE_NATIVE.into(),
                                model_id: MODEL.into(),
                                protocol: Protocol::OpenAiResponses,
                                alias: ALIAS.into(),
                            },
                            kind: capability::ConsumerKind::CodexSidecar,
                            expires_at: capability::now_unix_secs() + 600,
                            revision: 0,
                        },
                    );
                    let mut clean_body = cap_test_body(LIVE_Q_SINGLE);
                    clean_body["reasoning"] = json!({"effort": "high"});
                    let r_ok = http
                        .post(format!("http://{front_door}/v1/responses"))
                        .bearer_auth(&valid_token)
                        .header("content-type", "application/json")
                        .header("thread-id", "th-pollute")
                        .header("x-codex-turn-metadata", turn_meta)
                        .json(&clean_body)
                        .send()
                        .await
                        .unwrap();
                    assert_eq!(r_ok.status(), 200);
                    let _ = r_ok.bytes().await;

                    let rs_start = json!({
                        "method": "item/started",
                        "params": {
                            "item": {"id": "rs-local", "type": "reasoning"},
                            "startedAtMs": 1, "threadId": "th-pollute", "turnId": "tu-pollute"
                        }
                    });
                    let rs_done = json!({
                        "method": "item/completed",
                        "params": {
                            "completedAtMs": 2,
                            "item": {"id": "rs-local", "type": "reasoning"},
                            "threadId": "th-pollute", "turnId": "tu-pollute"
                        }
                    });
                    let delta = json!({
                        "method": "item/agentMessage/delta",
                        "params": {
                            "delta": "Summary without reasoning input.",
                            "itemId": "m-pollute",
                            "threadId": "th-pollute",
                            "turnId": "tu-pollute"
                        }
                    });
                    let done = json!({
                        "method": "turn/completed",
                        "params": {
                            "threadId": "th-pollute",
                            "turn": {"id": "tu-pollute", "items": [], "status": "completed"}
                        }
                    });
                    for msg in [rs_start, rs_done, delta, done] {
                        w.write_all(format!("{msg}\n").as_bytes()).await.unwrap();
                    }
                    w.flush().await.unwrap();
                }
            }
        });

        let mut threads = SuiteThreads {
            tool_thread: Some("th-pollute".into()),
            tool_reasoning_items: 1,
            ..SuiteThreads::default()
        };
        let mut turns_started = 0u64;
        let exec = run_case(
            &mut session,
            &upstream,
            LiveCase::ReasoningSameRoute,
            &mut threads,
            &mut turns_started,
            None,
            None,
            RunKind::Live,
        )
        .await
        .expect("reasoning case finishes");
        assert!(
            !exec.is_pass(),
            "in-window 401/400/revoked pollution must never make ReasoningSameRoute PASS"
        );
        assert_eq!(harness2.serving.request_shape.reasoning_items(), 0);
        assert_eq!(
            harness2
                .serving
                .request_shape
                .reasoning_effort_high_requests(),
            1
        );
        let forwarded = harness2.serving.fault.forwarded_attempts();
        assert_eq!(forwarded.len(), 1);
        assert_eq!(forwarded[0].reasoning_input_items, 0);
        assert!(forwarded[0].reasoning_effort_high);

        session.close().await.expect("clean close");
        peer.abort();
        upstream.revoke_consumer(&harness2.token);
        harness2
            .serving
            .shutdown()
            .await
            .expect("serving shutdown must succeed");
        harness2
            .fixture
            .stop()
            .await
            .expect("fixture stop must drain");
    }

    /// #8 负向：并发其它线程、同线程其它 `turn_id`、缺失出处哈希或前置窗口的 2xx Measured
    /// reasoning 请求绝不得污染当前 `(thread, turn)` 的 `ReasoningSameRoute` 判定，也不得污染
    /// `ToolRoundtrip` 的 `threads.tool_effort_high`。
    #[tokio::test(flavor = "current_thread")]
    async fn live_reasoning_replay_rejects_concurrent_other_thread_or_turn_pollution() {
        use serde_json::{json, Value};
        use tokio::io::{duplex, AsyncBufReadExt, AsyncWriteExt, BufReader};

        struct PolluteSpec {
            prior_same_turn: bool,
            records: Vec<(
                usize,
                Option<&'static str>,
                Option<&'static str>,
                usize,
                bool,
            )>,
            expected_pass: bool,
            label: &'static str,
        }

        let scenarios = [
            PolluteSpec {
                prior_same_turn: false,
                records: vec![(1, Some("th-reason"), Some("tu-cur"), 1, true)],
                expected_pass: true,
                label: "correlated same (thread, turn) Measured 2xx with both flags -> PASS",
            },
            PolluteSpec {
                prior_same_turn: false,
                records: vec![
                    (1, Some("th-reason"), Some("tu-cur"), 0, false),
                    (2, Some("th-other"), Some("tu-cur"), 2, true),
                ],
                expected_pass: false,
                label: "concurrent other thread carrying reasoning+effort=high -> FAIL",
            },
            PolluteSpec {
                prior_same_turn: false,
                records: vec![
                    (1, Some("th-reason"), Some("tu-cur"), 0, false),
                    (2, Some("th-reason"), Some("tu-other"), 2, true),
                ],
                expected_pass: false,
                label:
                    "concurrent other turn_id on same thread carrying reasoning+effort=high -> FAIL",
            },
            PolluteSpec {
                prior_same_turn: false,
                records: vec![
                    (1, Some("th-reason"), Some("tu-cur"), 0, false),
                    (2, None, Some("tu-cur"), 2, true),
                ],
                expected_pass: false,
                label: "attempt missing thread_id_hash -> FAIL",
            },
            PolluteSpec {
                prior_same_turn: false,
                records: vec![
                    (1, Some("th-reason"), Some("tu-cur"), 0, false),
                    (2, Some("th-reason"), None, 2, true),
                ],
                expected_pass: false,
                label: "attempt missing turn_id_hash -> FAIL",
            },
            PolluteSpec {
                prior_same_turn: true,
                records: vec![(2, Some("th-reason"), Some("tu-cur"), 0, false)],
                expected_pass: false,
                label: "prior-window attempt before case start -> FAIL",
            },
        ];

        for sc in scenarios {
            let upstream = Arc::new(StubUpstream::new());
            if sc.prior_same_turn {
                upstream
                    .settlements
                    .lock()
                    .unwrap()
                    .push(stub_measured_settlement(1));
                upstream
                    .seam
                    .record_forwarded_attempt(ForwardedAttemptRecord {
                        request_seq: 1,
                        attempt_sequence: Some(1),
                        upstream_status: 200,
                        thread_id_hash: Some(sha256_bytes("th-reason")),
                        turn_id_hash: Some(sha256_bytes("tu-cur")),
                        last_user_prompt_hash: Some(sha256_bytes(LIVE_Q_REASON_REPLAY)),
                        tool_result_echo_call_id_hashes: Vec::new(),
                        image_payload_forwarded: false,
                        reasoning_input_items: 2,
                        reasoning_effort_high: true,
                    });
            }
            let upstream_peer = Arc::clone(&upstream);
            let recs = sc.records.clone();
            let (client_io, peer_io) = duplex(1 << 16);
            let mut session = ModelSession::from_link(client_io, 7);

            let peer = tokio::spawn(async move {
                let (r, mut w) = tokio::io::split(peer_io);
                let mut lines = BufReader::new(r).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let req: Value = serde_json::from_str(&line).unwrap();
                    let id = req["id"].clone();
                    if req["method"].as_str() == Some("turn/start") {
                        let resp = json!({
                            "id": id,
                            "result": {"turn": {"id": "tu-cur", "items": [], "status": "inProgress"}}
                        });
                        w.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
                        for (seq, th, tu, r_items, effort_high) in &recs {
                            upstream_peer
                                .settlements
                                .lock()
                                .unwrap()
                                .push(stub_measured_settlement(*seq));
                            upstream_peer
                                .seam
                                .record_forwarded_attempt(ForwardedAttemptRecord {
                                    request_seq: *seq as u64,
                                    attempt_sequence: Some(*seq),
                                    upstream_status: 200,
                                    thread_id_hash: th.map(sha256_bytes),
                                    turn_id_hash: tu.map(sha256_bytes),
                                    last_user_prompt_hash: Some(sha256_bytes(LIVE_Q_REASON_REPLAY)),
                                    tool_result_echo_call_id_hashes: Vec::new(),
                                    image_payload_forwarded: false,
                                    reasoning_input_items: *r_items,
                                    reasoning_effort_high: *effort_high,
                                });
                        }
                        let rs_start = json!({
                            "method": "item/started",
                            "params": {
                                "item": {"id": "rs-1", "type": "reasoning"},
                                "startedAtMs": 1, "threadId": "th-reason", "turnId": "tu-cur"
                            }
                        });
                        let rs_done = json!({
                            "method": "item/completed",
                            "params": {
                                "completedAtMs": 2,
                                "item": {"id": "rs-1", "type": "reasoning"},
                                "threadId": "th-reason", "turnId": "tu-cur"
                            }
                        });
                        let delta = json!({
                            "method": "item/agentMessage/delta",
                            "params": {
                                "delta": "Tool turn summarized.",
                                "itemId": "m-1",
                                "threadId": "th-reason",
                                "turnId": "tu-cur"
                            }
                        });
                        let done = json!({
                            "method": "turn/completed",
                            "params": {
                                "threadId": "th-reason",
                                "turn": {"id": "tu-cur", "items": [], "status": "completed"}
                            }
                        });
                        for msg in [rs_start, rs_done, delta, done] {
                            w.write_all(format!("{msg}\n").as_bytes()).await.unwrap();
                        }
                        w.flush().await.unwrap();
                    }
                }
            });

            let mut threads = SuiteThreads {
                tool_thread: Some("th-reason".into()),
                tool_reasoning_items: 1,
                ..SuiteThreads::default()
            };
            let mut turns_started = 0u64;
            let exec = run_case(
                &mut session,
                upstream.as_ref(),
                LiveCase::ReasoningSameRoute,
                &mut threads,
                &mut turns_started,
                None,
                None,
                RunKind::Live,
            )
            .await
            .expect("reasoning case finishes");
            assert_eq!(exec.is_pass(), sc.expected_pass, "{}", sc.label);
            session.close().await.expect("clean close");
            peer.abort();
        }

        // 同时验证 `ToolRoundtrip` 的 `threads.tool_effort_high` 只统计归属本 (thread, turn)
        // 的 2xx Measured attempt，不被并发其它线程/其它 turn/非 Measured 的 effort=high 污染。
        for (own_effort_high, expected_tool_effort) in [(false, 0usize), (true, 1usize)] {
            let upstream = Arc::new(StubUpstream::new());
            let upstream_peer = Arc::clone(&upstream);
            let (client_io, peer_io) = duplex(1 << 16);
            let mut session = ModelSession::from_link(client_io, 7);

            let peer = tokio::spawn(async move {
                let (r, mut w) = tokio::io::split(peer_io);
                let mut lines = BufReader::new(r).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let req: Value = serde_json::from_str(&line).unwrap();
                    let id = req["id"].clone();
                    match req["method"].as_str() {
                        Some("thread/start") => {
                            let resp =
                                json!({"id": id, "result": {"thread": {"id": "th-tool-iso"}}});
                            w.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
                            w.flush().await.unwrap();
                        }
                        Some("turn/start") => {
                            let resp = json!({
                                "id": id,
                                "result": {"turn": {"id": "tu-tool-iso", "items": [], "status": "inProgress"}}
                            });
                            w.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
                            w.flush().await.unwrap();

                            // seq=1：本回合首次请求（Measured 2xx, effort=false）
                            upstream_peer
                                .settlements
                                .lock()
                                .unwrap()
                                .push(stub_measured_settlement(1));
                            upstream_peer
                                .seam
                                .record_forwarded_attempt(ForwardedAttemptRecord {
                                    request_seq: 1,
                                    attempt_sequence: Some(1),
                                    upstream_status: 200,
                                    thread_id_hash: Some(sha256_bytes("th-tool-iso")),
                                    turn_id_hash: Some(sha256_bytes("tu-tool-iso")),
                                    last_user_prompt_hash: Some(sha256_bytes(LIVE_Q_TOOL)),
                                    tool_result_echo_call_id_hashes: Vec::new(),
                                    image_payload_forwarded: false,
                                    reasoning_input_items: 0,
                                    reasoning_effort_high: false,
                                });
                            // 并发污染：其它线程 / 同线程其它 turn / 同回合 Unknown 均带 effort=high。
                            for (seq, th, tu, is_measured) in [
                                (2usize, "th-other", "tu-tool-iso", true),
                                (3usize, "th-tool-iso", "tu-other", true),
                                (4usize, "th-tool-iso", "tu-tool-iso", false),
                            ] {
                                upstream_peer
                                    .settlements
                                    .lock()
                                    .unwrap()
                                    .push(if is_measured {
                                        stub_measured_settlement(seq)
                                    } else {
                                        stub_unknown_settlement(seq)
                                    });
                                upstream_peer.seam.record_forwarded_attempt(
                                    ForwardedAttemptRecord {
                                        request_seq: seq as u64,
                                        attempt_sequence: Some(seq),
                                        upstream_status: 200,
                                        thread_id_hash: Some(sha256_bytes(th)),
                                        turn_id_hash: Some(sha256_bytes(tu)),
                                        last_user_prompt_hash: Some(sha256_bytes(LIVE_Q_TOOL)),
                                        tool_result_echo_call_id_hashes: Vec::new(),
                                        image_payload_forwarded: false,
                                        reasoning_input_items: 1,
                                        reasoning_effort_high: true,
                                    },
                                );
                            }

                            let tc = json!({
                                "id": 901,
                                "method": "item/tool/call",
                                "params": {
                                    "arguments": {"word": "sample"},
                                    "callId": "call-iso",
                                    "namespace": "function",
                                    "threadId": "th-tool-iso",
                                    "tool": LIVE_SIDECAR_TOOL,
                                    "turnId": "tu-tool-iso"
                                }
                            });
                            w.write_all(format!("{tc}\n").as_bytes()).await.unwrap();
                            w.flush().await.unwrap();
                            let _ = lines.next_line().await.unwrap().unwrap();

                            // seq=5：本回合回填工具结果请求
                            upstream_peer
                                .settlements
                                .lock()
                                .unwrap()
                                .push(stub_measured_settlement(5));
                            upstream_peer
                                .seam
                                .record_forwarded_attempt(ForwardedAttemptRecord {
                                    request_seq: 5,
                                    attempt_sequence: Some(5),
                                    upstream_status: 200,
                                    thread_id_hash: Some(sha256_bytes("th-tool-iso")),
                                    turn_id_hash: Some(sha256_bytes("tu-tool-iso")),
                                    last_user_prompt_hash: Some(sha256_bytes(LIVE_Q_TOOL)),
                                    tool_result_echo_call_id_hashes: vec![sha256_bytes("call-iso")],
                                    image_payload_forwarded: false,
                                    reasoning_input_items: 0,
                                    reasoning_effort_high: own_effort_high,
                                });
                            let delta = json!({
                                "method": "item/agentMessage/delta",
                                "params": {
                                    "delta": "391 and Synthetic tool result",
                                    "itemId": "m-tool",
                                    "threadId": "th-tool-iso",
                                    "turnId": "tu-tool-iso"
                                }
                            });
                            let done = json!({
                                "method": "turn/completed",
                                "params": {
                                    "threadId": "th-tool-iso",
                                    "turn": {"id": "tu-tool-iso", "items": [], "status": "completed"}
                                }
                            });
                            w.write_all(format!("{delta}\n{done}\n").as_bytes())
                                .await
                                .unwrap();
                            w.flush().await.unwrap();
                        }
                        _ => {}
                    }
                }
            });

            let mut threads = SuiteThreads::default();
            let mut turns_started = 0u64;
            let exec = run_case(
                &mut session,
                upstream.as_ref(),
                LiveCase::ToolRoundtrip,
                &mut threads,
                &mut turns_started,
                None,
                None,
                RunKind::Live,
            )
            .await
            .expect("tool roundtrip finishes");
            assert!(exec.is_pass());
            assert_eq!(
                threads.tool_effort_high, expected_tool_effort,
                "threads.tool_effort_high must only count correlated Measured 2xx attempts"
            );
            session.close().await.expect("clean close");
            peer.abort();
        }
    }

    /// #8 负向：同 `(thread, turn)` 内拆分在两次不同 attempt 的 `reasoning_input_items` 与
    /// `reasoning_effort_high`，或落在非 Measured（Unknown / Failed / Pending / 0-token）、
    /// 非 2xx 或缺失 `ForwardedAttemptRecord` 上的证据一律 FAIL。
    #[tokio::test(flavor = "current_thread")]
    async fn live_reasoning_replay_rejects_split_or_non_measured_attempts() {
        use serde_json::{json, Value};
        use tokio::io::{duplex, AsyncBufReadExt, AsyncWriteExt, BufReader};

        #[derive(Clone)]
        enum RowKind {
            Measured(u64, u64),
            Unknown,
            Failed,
            Pending,
        }

        #[derive(Clone)]
        struct AttemptSpec {
            seq: usize,
            kind: RowKind,
            record: Option<(u16, usize, bool)>,
        }

        struct SplitScenario {
            attempts: Vec<AttemptSpec>,
            expected_pass: bool,
            label: &'static str,
        }

        let scenarios = [
            SplitScenario {
                attempts: vec![AttemptSpec {
                    seq: 1,
                    kind: RowKind::Measured(100, 10),
                    record: Some((200, 1, true)),
                }],
                expected_pass: true,
                label: "control: single Measured 2xx attempt with both reasoning item and effort=high -> PASS",
            },
            SplitScenario {
                attempts: vec![
                    AttemptSpec {
                        seq: 1,
                        kind: RowKind::Measured(100, 10),
                        record: Some((200, 1, false)),
                    },
                    AttemptSpec {
                        seq: 2,
                        kind: RowKind::Measured(100, 10),
                        record: Some((200, 0, true)),
                    },
                ],
                expected_pass: false,
                label: "split across two Measured 2xx attempts on same (thread, turn) -> FAIL",
            },
            SplitScenario {
                attempts: vec![
                    AttemptSpec {
                        seq: 1,
                        kind: RowKind::Unknown,
                        record: Some((200, 1, true)),
                    },
                    AttemptSpec {
                        seq: 2,
                        kind: RowKind::Measured(100, 10),
                        record: Some((200, 0, false)),
                    },
                ],
                expected_pass: false,
                label: "Unknown settlement carrying both flags -> FAIL",
            },
            SplitScenario {
                attempts: vec![
                    AttemptSpec {
                        seq: 1,
                        kind: RowKind::Failed,
                        record: Some((200, 1, true)),
                    },
                    AttemptSpec {
                        seq: 2,
                        kind: RowKind::Measured(100, 10),
                        record: Some((200, 0, false)),
                    },
                ],
                expected_pass: false,
                label: "Failed settlement carrying both flags -> FAIL",
            },
            SplitScenario {
                attempts: vec![
                    AttemptSpec {
                        seq: 1,
                        kind: RowKind::Pending,
                        record: Some((200, 1, true)),
                    },
                    AttemptSpec {
                        seq: 2,
                        kind: RowKind::Measured(100, 10),
                        record: Some((200, 0, false)),
                    },
                ],
                expected_pass: false,
                label: "Pending settlement carrying both flags -> FAIL",
            },
            SplitScenario {
                attempts: vec![AttemptSpec {
                    seq: 1,
                    kind: RowKind::Measured(100, 0),
                    record: Some((200, 1, true)),
                }],
                expected_pass: false,
                label: "Measured with zero output_tokens -> FAIL",
            },
            SplitScenario {
                attempts: vec![AttemptSpec {
                    seq: 1,
                    kind: RowKind::Measured(0, 10),
                    record: Some((200, 1, true)),
                }],
                expected_pass: false,
                label: "Measured with zero input_tokens -> FAIL",
            },
            SplitScenario {
                attempts: vec![AttemptSpec {
                    seq: 1,
                    kind: RowKind::Measured(100, 10),
                    record: Some((500, 1, true)),
                }],
                expected_pass: false,
                label: "non-2xx (500) attempt carrying both flags -> FAIL",
            },
            SplitScenario {
                attempts: vec![AttemptSpec {
                    seq: 1,
                    kind: RowKind::Measured(100, 10),
                    record: None,
                }],
                expected_pass: false,
                label: "missing ForwardedAttemptRecord -> FAIL",
            },
        ];

        for sc in scenarios {
            let upstream = Arc::new(StubUpstream::new());
            let upstream_peer = Arc::clone(&upstream);
            let attempts = sc.attempts.clone();
            let (client_io, peer_io) = duplex(1 << 16);
            let mut session = ModelSession::from_link(client_io, 7);

            let peer = tokio::spawn(async move {
                let (r, mut w) = tokio::io::split(peer_io);
                let mut lines = BufReader::new(r).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let req: Value = serde_json::from_str(&line).unwrap();
                    let id = req["id"].clone();
                    if req["method"].as_str() == Some("turn/start") {
                        let resp = json!({
                            "id": id,
                            "result": {"turn": {"id": "tu-split", "items": [], "status": "inProgress"}}
                        });
                        w.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
                        for spec in &attempts {
                            let reserved = AttemptTotals {
                                requests: 1,
                                input_tokens: 100,
                                output_tokens: 10,
                                cost_microusd: 250,
                            };
                            let outcome = match spec.kind {
                                RowKind::Measured(input, output) => {
                                    SettlementOutcome::Measured(AttemptTotals {
                                        requests: 1,
                                        input_tokens: input,
                                        output_tokens: output,
                                        cost_microusd: 250,
                                    })
                                }
                                RowKind::Unknown => SettlementOutcome::Unknown,
                                RowKind::Failed => SettlementOutcome::Failed(reserved),
                                RowKind::Pending => SettlementOutcome::Pending,
                            };
                            upstream_peer
                                .settlements
                                .lock()
                                .unwrap()
                                .push(AttemptSettlement {
                                    sequence: spec.seq,
                                    turn_sequence: None,
                                    reserved,
                                    outcome,
                                    diagnostic: None,
                                });
                            if let Some((status, r_items, effort_high)) = spec.record {
                                upstream_peer.seam.record_forwarded_attempt(
                                    ForwardedAttemptRecord {
                                        request_seq: spec.seq as u64,
                                        attempt_sequence: Some(spec.seq),
                                        upstream_status: status,
                                        thread_id_hash: Some(sha256_bytes("th-split")),
                                        turn_id_hash: Some(sha256_bytes("tu-split")),
                                        last_user_prompt_hash: Some(sha256_bytes(
                                            LIVE_Q_REASON_REPLAY,
                                        )),
                                        tool_result_echo_call_id_hashes: Vec::new(),
                                        image_payload_forwarded: false,
                                        reasoning_input_items: r_items,
                                        reasoning_effort_high: effort_high,
                                    },
                                );
                            }
                        }
                        let rs_start = json!({
                            "method": "item/started",
                            "params": {
                                "item": {"id": "rs-s", "type": "reasoning"},
                                "startedAtMs": 1, "threadId": "th-split", "turnId": "tu-split"
                            }
                        });
                        let rs_done = json!({
                            "method": "item/completed",
                            "params": {
                                "completedAtMs": 2,
                                "item": {"id": "rs-s", "type": "reasoning"},
                                "threadId": "th-split", "turnId": "tu-split"
                            }
                        });
                        let delta = json!({
                            "method": "item/agentMessage/delta",
                            "params": {
                                "delta": "Split test summary.",
                                "itemId": "m-s",
                                "threadId": "th-split",
                                "turnId": "tu-split"
                            }
                        });
                        let done = json!({
                            "method": "turn/completed",
                            "params": {
                                "threadId": "th-split",
                                "turn": {"id": "tu-split", "items": [], "status": "completed"}
                            }
                        });
                        for msg in [rs_start, rs_done, delta, done] {
                            w.write_all(format!("{msg}\n").as_bytes()).await.unwrap();
                        }
                        w.flush().await.unwrap();
                    }
                }
            });

            let mut threads = SuiteThreads {
                tool_thread: Some("th-split".into()),
                tool_reasoning_items: 1,
                ..SuiteThreads::default()
            };
            let mut turns_started = 0u64;
            let exec = run_case(
                &mut session,
                upstream.as_ref(),
                LiveCase::ReasoningSameRoute,
                &mut threads,
                &mut turns_started,
                None,
                None,
                RunKind::Live,
            )
            .await
            .expect("split reasoning case finishes");
            assert_eq!(exec.is_pass(), sc.expected_pass, "{}", sc.label);
            session.close().await.expect("clean close");
            peer.abort();
        }
    }

    /// #9 矩阵测试：`ConcurrentThreads` 必须要求 `thread_a != thread_b` 且 A / B 各自归属
    /// 恰好 1 次不同序号的 2xx Measured 上游结算（`measured == 2`）；覆盖：
    /// A=1+B=1 (PASS)、A=2+B=0 (FAIL)、A=1+B=0+other=1 (FAIL)、A=1+B=Unknown (FAIL)、
    /// 错 `turn_id` (FAIL)、缺失 `forwarded_attempt` (FAIL) 以及同线程/多余 Measured/非 2xx/零输出。
    #[tokio::test(flavor = "current_thread")]
    async fn concurrent_threads_requires_separate_measured_usage_per_thread() {
        use serde_json::{json, Value};
        use tokio::io::{duplex, AsyncBufReadExt, AsyncWriteExt, BufReader};

        #[derive(Clone)]
        enum RowSpec {
            Measured(u64, u64),
            Unknown,
        }

        #[derive(Clone)]
        struct AttemptRow {
            seq: usize,
            row: RowSpec,
            record: Option<(u16, &'static str, &'static str)>,
        }

        struct MatrixCase {
            thread_a: &'static str,
            thread_b: &'static str,
            attempts: Vec<AttemptRow>,
            expected_pass: bool,
            label: &'static str,
        }

        let matrix = [
            MatrixCase {
                thread_a: "th-a",
                thread_b: "th-b",
                attempts: vec![
                    AttemptRow {
                        seq: 1,
                        row: RowSpec::Measured(100, 10),
                        record: Some((200, "th-a", "tu-a")),
                    },
                    AttemptRow {
                        seq: 2,
                        row: RowSpec::Measured(100, 10),
                        record: Some((200, "th-b", "tu-b")),
                    },
                ],
                expected_pass: true,
                label: "A=1 + B=1 distinct Measured 2xx -> PASS",
            },
            MatrixCase {
                thread_a: "th-a",
                thread_b: "th-b",
                attempts: vec![
                    AttemptRow {
                        seq: 1,
                        row: RowSpec::Measured(100, 10),
                        record: Some((200, "th-a", "tu-a")),
                    },
                    AttemptRow {
                        seq: 2,
                        row: RowSpec::Measured(100, 10),
                        record: Some((200, "th-a", "tu-a")),
                    },
                ],
                expected_pass: false,
                label: "A=2 + B=0 (total measured=2) -> FAIL",
            },
            MatrixCase {
                thread_a: "th-a",
                thread_b: "th-b",
                attempts: vec![
                    AttemptRow {
                        seq: 1,
                        row: RowSpec::Measured(100, 10),
                        record: Some((200, "th-a", "tu-a")),
                    },
                    AttemptRow {
                        seq: 2,
                        row: RowSpec::Measured(100, 10),
                        record: Some((200, "th-other", "tu-other")),
                    },
                ],
                expected_pass: false,
                label: "A=1 + B=0 + other=1 (total measured=2) -> FAIL",
            },
            MatrixCase {
                thread_a: "th-a",
                thread_b: "th-b",
                attempts: vec![
                    AttemptRow {
                        seq: 1,
                        row: RowSpec::Measured(100, 10),
                        record: Some((200, "th-a", "tu-a")),
                    },
                    AttemptRow {
                        seq: 2,
                        row: RowSpec::Unknown,
                        record: Some((200, "th-b", "tu-b")),
                    },
                ],
                expected_pass: false,
                label: "A=1 + B=Unknown -> FAIL",
            },
            MatrixCase {
                thread_a: "th-a",
                thread_b: "th-b",
                attempts: vec![
                    AttemptRow {
                        seq: 1,
                        row: RowSpec::Measured(100, 10),
                        record: Some((200, "th-a", "tu-a")),
                    },
                    AttemptRow {
                        seq: 2,
                        row: RowSpec::Measured(100, 10),
                        record: Some((200, "th-b", "tu-wrong")),
                    },
                ],
                expected_pass: false,
                label: "wrong turn_id on thread B -> FAIL",
            },
            MatrixCase {
                thread_a: "th-a",
                thread_b: "th-b",
                attempts: vec![
                    AttemptRow {
                        seq: 1,
                        row: RowSpec::Measured(100, 10),
                        record: Some((200, "th-a", "tu-a")),
                    },
                    AttemptRow {
                        seq: 2,
                        row: RowSpec::Measured(100, 10),
                        record: None,
                    },
                ],
                expected_pass: false,
                label: "missing forwarded_attempt for thread B -> FAIL",
            },
            MatrixCase {
                thread_a: "th-same",
                thread_b: "th-same",
                attempts: vec![
                    AttemptRow {
                        seq: 1,
                        row: RowSpec::Measured(100, 10),
                        record: Some((200, "th-same", "tu-a")),
                    },
                    AttemptRow {
                        seq: 2,
                        row: RowSpec::Measured(100, 10),
                        record: Some((200, "th-same", "tu-b")),
                    },
                ],
                expected_pass: false,
                label: "thread_a == thread_b -> FAIL",
            },
            MatrixCase {
                thread_a: "th-a",
                thread_b: "th-b",
                attempts: vec![
                    AttemptRow {
                        seq: 1,
                        row: RowSpec::Measured(100, 10),
                        record: Some((200, "th-a", "tu-a")),
                    },
                    AttemptRow {
                        seq: 2,
                        row: RowSpec::Measured(100, 10),
                        record: Some((200, "th-b", "tu-b")),
                    },
                    AttemptRow {
                        seq: 3,
                        row: RowSpec::Measured(100, 10),
                        record: Some((200, "th-other", "tu-other")),
                    },
                ],
                expected_pass: false,
                label: "A=1 + B=1 + extra third Measured (measured=3 != 2) -> FAIL",
            },
            MatrixCase {
                thread_a: "th-a",
                thread_b: "th-b",
                attempts: vec![
                    AttemptRow {
                        seq: 1,
                        row: RowSpec::Measured(100, 10),
                        record: Some((200, "th-a", "tu-a")),
                    },
                    AttemptRow {
                        seq: 2,
                        row: RowSpec::Measured(100, 10),
                        record: Some((500, "th-b", "tu-b")),
                    },
                ],
                expected_pass: false,
                label: "thread B non-2xx (500) forwarded_attempt -> FAIL",
            },
            MatrixCase {
                thread_a: "th-a",
                thread_b: "th-b",
                attempts: vec![
                    AttemptRow {
                        seq: 1,
                        row: RowSpec::Measured(100, 10),
                        record: Some((200, "th-a", "tu-a")),
                    },
                    AttemptRow {
                        seq: 2,
                        row: RowSpec::Measured(100, 0),
                        record: Some((200, "th-b", "tu-b")),
                    },
                ],
                expected_pass: false,
                label: "thread B zero output_tokens Measured -> FAIL",
            },
        ];

        for kind in [RunKind::Live, RunKind::Synthetic] {
            for sc in &matrix {
                let upstream = Arc::new(StubUpstream::new());
                let upstream_peer = Arc::clone(&upstream);
                let thread_a = sc.thread_a.to_string();
                let thread_b = sc.thread_b.to_string();
                let attempts = sc.attempts.clone();
                let (client_io, peer_io) = duplex(1 << 16);
                let mut session = ModelSession::from_link(client_io, 7);

                let peer = tokio::spawn(async move {
                    let (r, mut w) = tokio::io::split(peer_io);
                    let mut lines = BufReader::new(r).lines();
                    let mut thread_idx = 0usize;
                    let mut turn_idx = 0usize;
                    while let Ok(Some(line)) = lines.next_line().await {
                        let req: Value = serde_json::from_str(&line).unwrap();
                        let id = req["id"].clone();
                        match req["method"].as_str() {
                            Some("thread/start") => {
                                thread_idx += 1;
                                let tid = if thread_idx == 1 {
                                    thread_a.clone()
                                } else {
                                    thread_b.clone()
                                };
                                let resp = json!({"id": id, "result": {"thread": {"id": tid}}});
                                w.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
                                w.flush().await.unwrap();
                            }
                            Some("turn/start") => {
                                turn_idx += 1;
                                let tid = req["params"]["threadId"].as_str().unwrap().to_string();
                                let turn_id = if turn_idx == 1 { "tu-a" } else { "tu-b" };
                                let resp = json!({
                                    "id": id,
                                    "result": {"turn": {"id": turn_id, "items": [], "status": "inProgress"}}
                                });
                                w.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
                                w.flush().await.unwrap();

                                if turn_idx == 2 {
                                    for item in &attempts {
                                        let reserved = AttemptTotals {
                                            requests: 1,
                                            input_tokens: 100,
                                            output_tokens: 10,
                                            cost_microusd: 250,
                                        };
                                        let outcome = match item.row {
                                            RowSpec::Measured(input, output) => {
                                                SettlementOutcome::Measured(AttemptTotals {
                                                    requests: 1,
                                                    input_tokens: input,
                                                    output_tokens: output,
                                                    cost_microusd: 250,
                                                })
                                            }
                                            RowSpec::Unknown => SettlementOutcome::Unknown,
                                        };
                                        upstream_peer.settlements.lock().unwrap().push(
                                            AttemptSettlement {
                                                sequence: item.seq,
                                                turn_sequence: None,
                                                reserved,
                                                outcome,
                                                diagnostic: None,
                                            },
                                        );
                                        if let Some((status, th, tu)) = item.record {
                                            upstream_peer.seam.record_forwarded_attempt(
                                                ForwardedAttemptRecord {
                                                    request_seq: item.seq as u64,
                                                    attempt_sequence: Some(item.seq),
                                                    upstream_status: status,
                                                    thread_id_hash: Some(sha256_bytes(th)),
                                                    turn_id_hash: Some(sha256_bytes(tu)),
                                                    last_user_prompt_hash: Some(sha256_bytes(
                                                        if tu == "tu-a" {
                                                            LIVE_Q_CONCURRENT_A
                                                        } else {
                                                            LIVE_Q_CONCURRENT_B
                                                        },
                                                    )),
                                                    tool_result_echo_call_id_hashes: Vec::new(),
                                                    image_payload_forwarded: false,
                                                    reasoning_input_items: 0,
                                                    reasoning_effort_high: false,
                                                },
                                            );
                                        }
                                    }
                                    for (th, tu, text) in
                                        [(&thread_a, "tu-a", "Alpha"), (&thread_b, "tu-b", "Beta")]
                                    {
                                        let delta = json!({
                                            "method": "item/agentMessage/delta",
                                            "params": {
                                                "delta": text,
                                                "itemId": format!("m-{tu}"),
                                                "threadId": th,
                                                "turnId": tu
                                            }
                                        });
                                        let done = json!({
                                            "method": "turn/completed",
                                            "params": {
                                                "threadId": th,
                                                "turn": {"id": tu, "items": [], "status": "completed"}
                                            }
                                        });
                                        w.write_all(format!("{delta}\n{done}\n").as_bytes())
                                            .await
                                            .unwrap();
                                    }
                                    w.flush().await.unwrap();
                                } else {
                                    let _ = tid;
                                }
                            }
                            _ => {}
                        }
                    }
                });

                let mut threads = SuiteThreads::default();
                let mut turns_started = 0u64;
                let exec = run_case(
                    &mut session,
                    upstream.as_ref(),
                    LiveCase::ConcurrentThreads,
                    &mut threads,
                    &mut turns_started,
                    None,
                    None,
                    kind,
                )
                .await
                .expect("concurrent threads case finishes");
                assert_eq!(exec.is_pass(), sc.expected_pass, "{kind:?} / {}", sc.label);
                session.close().await.expect("clean close");
                peer.abort();
            }
        }
    }
}
