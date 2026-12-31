//! device↔device peer v2 协议定义（单脑 + 远程节点）。
//! 信封：`AppFrame.payload = {"kind":"peer","v":2,"stream_id":...,"stream_seq":"...","frame":{"type":...}}`。
//! 与 SPA 的 `DownPayload`/`UpPayload` 命名空间刻意隔离，接收端先判 `kind == "peer"` 与 `v == 2`。

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::agents::observation::{
    BackgroundCompleteness, BindingCompatibility, CapabilityEvidenceWire, NativeActivity,
    NativeObservation, ObservationCapability, ObservationHealth, PendingKind, PendingState,
    TurnObservation, CAPABILITY_REASON_INVALID_IDENTIFIER, CAPABILITY_REASON_INVALID_PAYLOAD,
    CAPABILITY_REASON_REJECTED, CAPABILITY_REASON_TOO_LARGE, CAPABILITY_REASON_UNSUPPORTED,
};
use crate::agents::state_projection::{
    AgentStateProjection, EvidenceHealth, ProjectedActivity, ProjectedTurn, ProjectionConfidence,
    ProjectionSource,
};
use crate::pty::interaction_watch::{AgentUiStatus, MenuOption};

pub const PEER_PROTOCOL_VERSION: u32 = 2;
pub const PEER_ENVELOPE_KIND: &str = "peer";
pub const PEER_ID_MAX: usize = 64;
pub(crate) const PEER_DEVICE_NAME_MAX_CHARS: usize = 128;
pub const PEER_SCREEN_MAX_BYTES: usize = 8 * 1024;
pub const PEER_REPORT_DEFAULT_KB: u64 = 32;
pub const PEER_REPORT_MAX_BYTES: usize = 64 * 1024;
/// B 端 `PeerReadOp::Report` 在基线缺失、基线后无新增字节或清洗后为空时返回的统一提示，
/// 引导调用方改用 `terminal_read` 查看远端实时屏幕。长度恒 < 1024 字节且在 Strict 档下零脱敏。
pub const PEER_REPORT_EMPTY_HINT: &str =
    "[host] No new scrollback output for this remote agent instance since baseline yet; use terminal_read to inspect the live screen.";
pub const PEER_WRITE_TEXT_MAX_BYTES: usize = 4 * 1024;
pub const PEER_PREVIEW_MAX_BYTES: usize = 500;

pub type PeerMenuOption = MenuOption;

/// 跨机 `u64` 序号统一编码为十进制 ASCII 字符串，避免经 JS Number 往返丢精度。
pub mod u64_str {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(value: &u64, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&value.to_string())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
        let raw = String::deserialize(deserializer)?;
        if raw.is_empty()
            || raw.len() > 20
            || !raw.bytes().all(|b| b.is_ascii_digit())
            || (raw.len() > 1 && raw.starts_with('0'))
        {
            return Err(serde::de::Error::custom(
                "stream_seq must be a canonical unsigned decimal integer string",
            ));
        }
        raw.parse::<u64>().map_err(serde::de::Error::custom)
    }
}

/// 强校验对端设备 ID / request_id / stream_id / grant_id 形状（`^[A-Za-z0-9_-]{1,64}$`），
/// 防止路径穿越或控制字符注入。
pub fn is_valid_peer_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= PEER_ID_MAX
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// 实例代际是有界不透明 ASCII，不允许控制符或空白。
pub fn is_valid_peer_generation(generation: &str) -> bool {
    !generation.is_empty()
        && generation.len() <= 128
        && generation.bytes().all(|b| b.is_ascii_graphic())
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PeerAccessMode {
    #[default]
    Off,
    Observe,
    Control,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PeerByeReason {
    Shutdown,
    Disabled,
    Logout,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PeerAgentEventKind {
    Appeared,
    Busy,
    Idle,
    Waiting,
    Resolved,
    StatusUpdate,
    Exited,
}

impl PeerAgentEventKind {
    /// 关键边沿事件走高优队列（P1），高频状态心跳走可合并遥测队列（P2）。
    pub fn is_priority_edge(self) -> bool {
        matches!(
            self,
            Self::Appeared | Self::Waiting | Self::Resolved | Self::Exited
        )
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Appeared => "appeared",
            Self::Busy => "busy",
            Self::Idle => "idle",
            Self::Waiting => "waiting",
            Self::Resolved => "resolved",
            Self::StatusUpdate => "status_update",
            Self::Exited => "exited",
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PeerReadOp {
    Screen,
    Report,
    StateSnapshot,
}

impl PeerReadOp {
    pub fn max_bytes(self) -> usize {
        match self {
            Self::Screen | Self::StateSnapshot => PEER_SCREEN_MAX_BYTES,
            Self::Report => PEER_REPORT_MAX_BYTES,
        }
    }

    /// 按请求参数 `tail_kb` 计算与执行端（B 端）一致的响应正文上限（字节）。
    pub fn max_bytes_for(self, tail_kb: Option<u64>) -> usize {
        match self {
            Self::Screen => {
                let kb = tail_kb.unwrap_or(8).clamp(1, 8) as usize;
                kb.saturating_mul(1024).min(PEER_SCREEN_MAX_BYTES)
            }
            Self::Report => {
                let kb = tail_kb.unwrap_or(PEER_REPORT_DEFAULT_KB).clamp(1, 64) as usize;
                kb.saturating_mul(1024).min(PEER_REPORT_MAX_BYTES)
            }
            Self::StateSnapshot => 0,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PeerErrorCode {
    AccessDenied,
    OutOfScope,
    StaleInstance,
    Busy,
    BadRequest,
    Ambiguous,
    Internal,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum PeerGrantResolution {
    Approved,
    ApprovedAndExecuted,
    Denied,
    Expired,
    WriteFailed { code: PeerErrorCode },
}

/// 跨设备只读原生摘要：只传枚举与有界计数，不传 native IDs、正文或暂停控制票。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PeerNativeObservation {
    pub activity: NativeActivity,
    pub last_turn_observation: TurnObservation,
    pub observation_health: ObservationHealth,
    pub pending_permission_count: u16,
    pub pending_input_count: u16,
    pub background_count: u16,
    pub background_completeness: BackgroundCompleteness,
    pub observed_at_ms: Option<u64>,
}

impl From<&NativeObservation> for PeerNativeObservation {
    fn from(value: &NativeObservation) -> Self {
        let count = |kind| {
            value
                .pending_requests
                .iter()
                .filter(|r| r.kind == kind && r.state != PendingState::Resolved)
                .count()
                .min(128) as u16
        };
        Self {
            activity: value.activity,
            last_turn_observation: value.last_turn_observation,
            observation_health: value.observation_health,
            pending_permission_count: count(PendingKind::Permission),
            pending_input_count: count(PendingKind::Input),
            background_count: value.background_tasks.len().min(128) as u16,
            background_completeness: value.background_completeness,
            observed_at_ms: value
                .observed_at_ms
                .filter(|t| *t <= PEER_TIMESTAMP_SAFE_MAX),
        }
    }
}

fn deserialize_peer_native<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<PeerNativeObservation>, D::Error> {
    let raw = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(raw
        .and_then(|value| serde_json::from_value::<PeerNativeObservation>(value).ok())
        .filter(|native| {
            native.pending_permission_count <= PEER_STATE_PROJECTION_COUNT_MAX
                && native.pending_input_count <= PEER_STATE_PROJECTION_COUNT_MAX
                && native.background_count <= PEER_STATE_PROJECTION_COUNT_MAX
                && native
                    .observed_at_ms
                    .is_none_or(|t| t <= PEER_TIMESTAMP_SAFE_MAX)
        }))
}

/// 跨设备统一投影最小摘要：只含枚举、有界计数、来源 / 置信度 / 健康与已白名单的逐能力证据。
/// 不含 runtime 字段值、identity / writer_epoch / generation、原生 ID、屏幕正文或 env。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PeerStateProjection {
    pub activity: ProjectedActivity,
    pub turn: ProjectedTurn,
    pub pending_permission_count: u16,
    pub pending_input_count: u16,
    pub pending_permission_state: PendingState,
    pub pending_input_state: PendingState,
    pub pending_conflict: bool,
    pub background_count: u16,
    pub background_completeness: BackgroundCompleteness,
    pub background_health: EvidenceHealth,
    /// 兼容性状态；没有绑定证据时缺省（绝不伪造 stable）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compatibility_state: Option<BindingCompatibility>,
    /// 十进制字符串（u64 epoch 不经 JS Number 往返）；缺省不序列化。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compatibility_epoch: Option<String>,
    /// 逐能力证据行（已白名单的 CapabilityEvidenceWire）；缺省不序列化。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capability_evidence: Option<BTreeMap<ObservationCapability, CapabilityEvidenceWire>>,
    pub channel_screen: EvidenceHealth,
    pub channel_native_hook: EvidenceHealth,
    pub activity_source: Option<ProjectionSource>,
    pub activity_confidence: Option<ProjectionConfidence>,
    pub activity_health: EvidenceHealth,
    pub activity_conflict: bool,
    pub activity_observed_at_ms: Option<u64>,
}

const PEER_STATE_PROJECTION_COUNT_MAX: u16 = 128;
const PEER_TIMESTAMP_SAFE_MAX: u64 = 9_007_199_254_740_991;
const CAPABILITY_REASON_ALLOWLIST: [&str; 5] = [
    CAPABILITY_REASON_UNSUPPORTED,
    CAPABILITY_REASON_INVALID_IDENTIFIER,
    CAPABILITY_REASON_INVALID_PAYLOAD,
    CAPABILITY_REASON_TOO_LARGE,
    CAPABILITY_REASON_REJECTED,
];

fn is_valid_capability_evidence_map(
    evidence: &BTreeMap<ObservationCapability, CapabilityEvidenceWire>,
) -> bool {
    evidence.len() <= ObservationCapability::ALL.len()
        && evidence.values().all(|row| {
            row.last_observed_at_ms
                .is_none_or(|t| t <= PEER_TIMESTAMP_SAFE_MAX)
                && row
                    .reason_code
                    .as_deref()
                    .is_none_or(|code| CAPABILITY_REASON_ALLOWLIST.contains(&code))
        })
}

impl PeerStateProjection {
    fn capped_count(count: u32) -> u16 {
        count.min(PEER_STATE_PROJECTION_COUNT_MAX as u32) as u16
    }

    fn capped_timestamp(value: Option<u64>) -> Option<u64> {
        value.filter(|v| *v <= PEER_TIMESTAMP_SAFE_MAX)
    }
}

impl From<&AgentStateProjection> for PeerStateProjection {
    fn from(value: &AgentStateProjection) -> Self {
        Self {
            activity: value.activity.effective_value,
            turn: value.turn,
            pending_permission_count: Self::capped_count(value.pending.permission.count),
            pending_input_count: Self::capped_count(value.pending.input.count),
            pending_permission_state: value.pending.permission.state,
            pending_input_state: value.pending.input.state,
            pending_conflict: value.pending.conflict,
            background_count: Self::capped_count(value.background.known_count),
            background_completeness: value.background.completeness,
            background_health: value.background.health,
            compatibility_state: value.compatibility.as_ref().map(|c| c.state),
            compatibility_epoch: value
                .compatibility
                .as_ref()
                .map(|c| c.compatibility_epoch.clone()),
            capability_evidence: value.compatibility.as_ref().map(|c| c.capabilities.clone()),
            channel_screen: value.channel_health.screen,
            channel_native_hook: value.channel_health.native_hook,
            activity_source: value.activity.source,
            activity_confidence: value.activity.confidence,
            activity_health: value.activity.health,
            activity_conflict: value.activity.conflict,
            activity_observed_at_ms: Self::capped_timestamp(value.activity.observed_at_ms),
        }
    }
}

fn deserialize_peer_state<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<PeerStateProjection>, D::Error> {
    let raw = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(raw
        .filter(|value| {
            !matches!(
                value.get("capability_evidence"),
                Some(serde_json::Value::Object(map))
                    if map.len() > ObservationCapability::ALL.len()
            )
        })
        .and_then(|value| serde_json::from_value::<PeerStateProjection>(value).ok())
        .filter(|state| {
            state.pending_permission_count <= PEER_STATE_PROJECTION_COUNT_MAX
                && state.pending_input_count <= PEER_STATE_PROJECTION_COUNT_MAX
                && state.background_count <= PEER_STATE_PROJECTION_COUNT_MAX
                && state
                    .activity_observed_at_ms
                    .is_none_or(|t| t <= PEER_TIMESTAMP_SAFE_MAX)
                && state.compatibility_epoch.as_ref().is_none_or(|epoch| {
                    !epoch.is_empty()
                        && epoch.len() <= 20
                        && epoch.bytes().all(|b| b.is_ascii_digit())
                })
                && state
                    .capability_evidence
                    .as_ref()
                    .is_none_or(is_valid_capability_evidence_map)
        }))
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PeerEnvelopeV2 {
    pub kind: String, // "peer"
    pub v: u32,       // 2
    pub stream_id: String,
    #[serde(with = "crate::remote::peer_protocol::u64_str")]
    pub stream_seq: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sig: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enc: Option<String>,
    pub frame: PeerFrameV2,
}

impl PeerEnvelopeV2 {
    pub fn new(stream_id: impl Into<String>, stream_seq: u64, frame: PeerFrameV2) -> Self {
        Self {
            kind: PEER_ENVELOPE_KIND.to_owned(),
            v: PEER_PROTOCOL_VERSION,
            stream_id: stream_id.into(),
            stream_seq,
            sig: None,
            enc: None,
            frame,
        }
    }
}

/// v2 节点协议 8 个正交强类型帧。
/// 注意：`#[serde(tag = "type")]` 要求任意子结构体内部均不得出现同名字段 `type`。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PeerFrameV2 {
    Hello(PeerHelloV2),
    Bye(PeerByeV2),
    AgentEvent(PeerAgentEventV2),
    ReadRequest(PeerReadRequest),
    ReadReply(PeerReadReply),
    WriteRequest(PeerWriteRequest),
    WriteReply(PeerWriteReply),
    GrantSync(PeerGrantSync),
}

impl PeerFrameV2 {
    pub fn frame_type_name(&self) -> &'static str {
        match self {
            Self::Hello(_) => "hello",
            Self::Bye(_) => "bye",
            Self::AgentEvent(_) => "agent_event",
            Self::ReadRequest(_) => "read_request",
            Self::ReadReply(_) => "read_reply",
            Self::WriteRequest(_) => "write_request",
            Self::WriteReply(_) => "write_reply",
            Self::GrantSync(_) => "grant_sync",
        }
    }

    pub fn pane_id(&self) -> Option<&str> {
        match self {
            Self::AgentEvent(ev) => Some(ev.pane_id.as_str()),
            Self::ReadRequest(req) => Some(req.pane_id.as_str()),
            Self::WriteRequest(req) => Some(req.pane_id.as_str()),
            Self::GrantSync(gs) => Some(gs.pane_id.as_str()),
            Self::Hello(_) | Self::Bye(_) | Self::ReadReply(_) | Self::WriteReply(_) => None,
        }
    }

    pub fn request_id(&self) -> Option<&str> {
        match self {
            Self::ReadRequest(req) => Some(req.request_id.as_str()),
            Self::ReadReply(rep) => Some(rep.request_id.as_str()),
            Self::WriteRequest(req) => Some(req.request_id.as_str()),
            Self::WriteReply(rep) => Some(rep.request_id.as_str()),
            Self::Hello(_) | Self::Bye(_) | Self::AgentEvent(_) | Self::GrantSync(_) => None,
        }
    }

    pub fn grant_id(&self) -> Option<&str> {
        match self {
            Self::GrantSync(gs) => Some(gs.grant_id.as_str()),
            Self::WriteReply(PeerWriteReply {
                result: PeerWriteResult::NeedGrant { grant_id, .. },
                ..
            }) => Some(grant_id.as_str()),
            _ => None,
        }
    }
}

pub(crate) fn is_valid_peer_device_name(name: &str) -> bool {
    name.chars().nth(PEER_DEVICE_NAME_MAX_CHARS).is_none()
        && !name
            .chars()
            .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
}

fn deserialize_peer_device_name<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<String, D::Error> {
    let name = String::deserialize(deserializer)?;
    if !is_valid_peer_device_name(&name) {
        return Err(serde::de::Error::custom("invalid peer device name"));
    }
    Ok(name)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PeerHelloV2 {
    #[serde(deserialize_with = "deserialize_peer_device_name")]
    pub device_name: String,
    pub protocol_v: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub challenge_nonce: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ack_nonce: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PeerByeV2 {
    pub reason: PeerByeReason,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PeerAgentEventV2 {
    pub pane_id: String,
    pub agent_id: String,
    pub generation: String,
    pub event_kind: PeerAgentEventKind,
    pub access_mode: PeerAccessMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_number: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub excerpt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// 2026-11-30(项目维度侧栏归组):经本机 OS 核验 cwd 探测并脱敏归一化后的
    /// Git 仓库键（如 `github.com/org/kaya`）与分支名，仅供对端侧栏展示归组，
    /// 不参与路由或授权；键缺失按 `None` 处理。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_branch: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<PeerMenuOption>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<AgentUiStatus>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_peer_native"
    )]
    pub native_observation: Option<PeerNativeObservation>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_peer_state"
    )]
    pub state_projection: Option<PeerStateProjection>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PeerReadRequest {
    pub request_id: String,
    pub pane_id: String,
    pub agent_id: String,
    pub generation: String,
    pub op: PeerReadOp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tail_kb: Option<u64>,
    #[serde(default)]
    pub strict_scrub: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum PeerReadResult {
    Ok {
        text: String,
        #[serde(default)]
        truncated: bool,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "deserialize_peer_state"
        )]
        state: Option<PeerStateProjection>,
    },
    Err {
        code: PeerErrorCode,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PeerReadReply {
    pub request_id: String,
    pub result: PeerReadResult,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum PeerWriteOp {
    Input {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        key: Option<String>,
        #[serde(default)]
        submit: bool,
        #[serde(default)]
        queue_on_grant: bool,
        #[serde(default)]
        require_existing_grant: bool,
    },
    MenuAnswer {
        key: String,
        waiting_token: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PeerWriteRequest {
    pub request_id: String,
    pub pane_id: String,
    pub agent_id: String,
    pub generation: String,
    pub op: PeerWriteOp,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum PeerWriteResult {
    Ok {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duplicate_warning: Option<String>,
    },
    NeedGrant {
        grant_id: String,
        preview: String,
    },
    Err {
        code: PeerErrorCode,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PeerWriteReply {
    pub request_id: String,
    pub result: PeerWriteResult,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum PeerGrantAction {
    Decision { approved: bool },
    Resolved(PeerGrantResolution),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PeerGrantSync {
    pub grant_id: String,
    pub pane_id: String,
    pub agent_id: String,
    pub generation: String,
    pub action: PeerGrantAction,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PeerDecodeOutcome {
    Valid(PeerEnvelopeV2),
    IncompatibleVersion { v: u32 },
    NotPeer,
    Malformed,
}

pub fn encode_peer_envelope(
    envelope: &PeerEnvelopeV2,
) -> Result<serde_json::Value, serde_json::Error> {
    serde_json::to_value(envelope)
}

/// 解码 peer v2 信封，显式区分非 peer 载荷、`v != 2` 版本不兼容与结构畸形。
pub fn decode_peer_envelope(payload: &serde_json::Value) -> PeerDecodeOutcome {
    if payload.get("kind").and_then(|v| v.as_str()) != Some(PEER_ENVELOPE_KIND) {
        return PeerDecodeOutcome::NotPeer;
    }
    let Some(v_raw) = payload.get("v").and_then(|v| v.as_u64()) else {
        return PeerDecodeOutcome::Malformed;
    };
    let Ok(v) = u32::try_from(v_raw) else {
        return PeerDecodeOutcome::Malformed;
    };
    if v != PEER_PROTOCOL_VERSION {
        return PeerDecodeOutcome::IncompatibleVersion { v };
    }
    let Ok(envelope) = serde_json::from_value::<PeerEnvelopeV2>(payload.clone()) else {
        return PeerDecodeOutcome::Malformed;
    };
    if envelope.kind != PEER_ENVELOPE_KIND
        || envelope.v != PEER_PROTOCOL_VERSION
        || !is_valid_peer_id(&envelope.stream_id)
    {
        return PeerDecodeOutcome::Malformed;
    }
    if let PeerFrameV2::ReadReply(ref reply) = envelope.frame {
        if let PeerReadResult::Ok { ref text, .. } = reply.result {
            if text.len() > PEER_REPORT_MAX_BYTES {
                return PeerDecodeOutcome::Malformed;
            }
        }
    }
    PeerDecodeOutcome::Valid(envelope)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_state_projection() -> PeerStateProjection {
        PeerStateProjection {
            activity: ProjectedActivity::IdleCandidate,
            turn: ProjectedTurn::Unknown,
            pending_permission_count: 0,
            pending_input_count: 0,
            pending_permission_state: PendingState::Unknown,
            pending_input_state: PendingState::Unknown,
            pending_conflict: false,
            background_count: 0,
            background_completeness: BackgroundCompleteness::Unknown,
            background_health: EvidenceHealth::Fresh,
            compatibility_state: None,
            compatibility_epoch: None,
            capability_evidence: None,
            channel_screen: EvidenceHealth::Fresh,
            channel_native_hook: EvidenceHealth::Unknown,
            activity_source: Some(ProjectionSource::Screen),
            activity_confidence: None,
            activity_health: EvidenceHealth::Fresh,
            activity_conflict: false,
            activity_observed_at_ms: Some(PEER_TIMESTAMP_SAFE_MAX),
        }
    }

    #[test]
    fn wire_roundtrip_all_eight_frames_and_tag_tripwire() {
        let frames = vec![
            (
                "hello",
                PeerFrameV2::Hello(PeerHelloV2 {
                    device_name: "家里 MacBook".into(),
                    protocol_v: PEER_PROTOCOL_VERSION,
                    challenge_nonce: Some("nonce-1".into()),
                    ack_nonce: Some("ack-1".into()),
                }),
            ),
            (
                "bye",
                PeerFrameV2::Bye(PeerByeV2 {
                    reason: PeerByeReason::Logout,
                }),
            ),
            (
                "agent_event",
                PeerFrameV2::AgentEvent(PeerAgentEventV2 {
                    pane_id: "pane-1".into(),
                    agent_id: "codex".into(),
                    generation: "42:1".into(),
                    event_kind: PeerAgentEventKind::Waiting,
                    access_mode: PeerAccessMode::Control,
                    instance_number: Some(2),
                    excerpt: Some("Approve command?".into()),
                    cwd: Some("~/work".into()),
                    project: Some("kaya".into()),
                    repo_key: Some("github.com/yunhou/kaya".into()),
                    git_branch: Some("feat/project-list".into()),
                    options: vec![PeerMenuOption {
                        key: "1".into(),
                        label: "Yes".into(),
                    }],
                    waiting_token: Some("wt-1".into()),
                    status: Some(AgentUiStatus {
                        model: Some("gpt-5".into()),
                        ..AgentUiStatus::default()
                    }),
                    native_observation: Some(PeerNativeObservation {
                        activity: NativeActivity::WaitingPermission,
                        last_turn_observation: TurnObservation::Unknown,
                        observation_health: ObservationHealth::Observed,
                        pending_permission_count: 1,
                        pending_input_count: 0,
                        background_count: 2,
                        background_completeness: BackgroundCompleteness::Snapshot,
                        observed_at_ms: Some(12345),
                    }),
                    state_projection: Some(sample_state_projection()),
                }),
            ),
            (
                "read_request",
                PeerFrameV2::ReadRequest(PeerReadRequest {
                    request_id: "req-r1".into(),
                    pane_id: "pane-1".into(),
                    agent_id: "claude-code".into(),
                    generation: "10:1".into(),
                    op: PeerReadOp::Report,
                    tail_kb: Some(32),
                    strict_scrub: true,
                }),
            ),
            (
                "read_reply",
                PeerFrameV2::ReadReply(PeerReadReply {
                    request_id: "req-r1".into(),
                    result: PeerReadResult::Ok {
                        text: "ok tail".into(),
                        truncated: true,
                        state: Some(sample_state_projection()),
                    },
                }),
            ),
            (
                "read_reply",
                PeerFrameV2::ReadReply(PeerReadReply {
                    request_id: "req-r2".into(),
                    result: PeerReadResult::Err {
                        code: PeerErrorCode::OutOfScope,
                    },
                }),
            ),
            (
                "write_request",
                PeerFrameV2::WriteRequest(PeerWriteRequest {
                    request_id: "req-w1".into(),
                    pane_id: "pane-1".into(),
                    agent_id: "codex".into(),
                    generation: "42:1".into(),
                    op: PeerWriteOp::Input {
                        text: Some("cargo test".into()),
                        key: None,
                        submit: true,
                        queue_on_grant: true,
                        require_existing_grant: false,
                    },
                }),
            ),
            (
                "write_request",
                PeerFrameV2::WriteRequest(PeerWriteRequest {
                    request_id: "req-w2".into(),
                    pane_id: "pane-1".into(),
                    agent_id: "codex".into(),
                    generation: "42:1".into(),
                    op: PeerWriteOp::MenuAnswer {
                        key: "1".into(),
                        waiting_token: "wt-1".into(),
                    },
                }),
            ),
            (
                "write_reply",
                PeerFrameV2::WriteReply(PeerWriteReply {
                    request_id: "req-w1".into(),
                    result: PeerWriteResult::NeedGrant {
                        grant_id: "g-1".into(),
                        preview: "cargo test".into(),
                    },
                }),
            ),
            (
                "write_reply",
                PeerFrameV2::WriteReply(PeerWriteReply {
                    request_id: "req-w2".into(),
                    result: PeerWriteResult::Ok {
                        duplicate_warning: Some("dup".into()),
                    },
                }),
            ),
            (
                "grant_sync",
                PeerFrameV2::GrantSync(PeerGrantSync {
                    grant_id: "g-1".into(),
                    pane_id: "pane-1".into(),
                    agent_id: "codex".into(),
                    generation: "42:1".into(),
                    action: PeerGrantAction::Decision { approved: true },
                }),
            ),
            (
                "grant_sync",
                PeerFrameV2::GrantSync(PeerGrantSync {
                    grant_id: "g-1".into(),
                    pane_id: "pane-1".into(),
                    agent_id: "codex".into(),
                    generation: "42:1".into(),
                    action: PeerGrantAction::Resolved(PeerGrantResolution::ApprovedAndExecuted),
                }),
            ),
            (
                "grant_sync",
                PeerFrameV2::GrantSync(PeerGrantSync {
                    grant_id: "g-2".into(),
                    pane_id: "pane-1".into(),
                    agent_id: "codex".into(),
                    generation: "42:1".into(),
                    action: PeerGrantAction::Resolved(PeerGrantResolution::WriteFailed {
                        code: PeerErrorCode::StaleInstance,
                    }),
                }),
            ),
        ];

        for (expected_tag, frame) in frames {
            assert_eq!(frame.frame_type_name(), expected_tag);
            let env = PeerEnvelopeV2::new("stream-abc", u64::MAX - 1, frame);
            let val = encode_peer_envelope(&env).expect("encode envelope");
            assert_eq!(val["kind"], "peer");
            assert_eq!(val["v"], 2);
            assert_eq!(val["stream_id"], "stream-abc");
            assert_eq!(val["stream_seq"], (u64::MAX - 1).to_string());
            assert!(val["stream_seq"].is_string(), "stream_seq 必须字符串化");
            assert_eq!(
                val["frame"]["type"].as_str(),
                Some(expected_tag),
                "内层字段不得覆盖 PeerFrameV2 的 type tag: {val}"
            );
            let text = serde_json::to_string(&val).unwrap();
            let reparsed: serde_json::Value = serde_json::from_str(&text).unwrap();
            assert_eq!(
                decode_peer_envelope(&reparsed),
                PeerDecodeOutcome::Valid(env)
            );
        }
    }

    #[test]
    fn decode_hello_accepts_only_bounded_single_line_names() {
        let mut wire = serde_json::json!({
            "kind": "peer", "v": 2, "stream_id": "s1", "stream_seq": "1",
            "frame": { "type": "hello", "device_name": "机".repeat(128), "protocol_v": 2 }
        });
        assert!(matches!(
            decode_peer_envelope(&wire),
            PeerDecodeOutcome::Valid(_)
        ));

        wire["frame"]["device_name"] = format!("{} ", "机".repeat(128)).into();
        assert_eq!(decode_peer_envelope(&wire), PeerDecodeOutcome::Malformed);

        wire["frame"]["device_name"] = "Studio Mac\nAPI_TOKEN=fixture".into();
        assert_eq!(decode_peer_envelope(&wire), PeerDecodeOutcome::Malformed);
    }

    #[test]
    fn decode_distinguishes_incompatible_version_not_peer_and_malformed() {
        let legacy_v1 = serde_json::json!({
            "kind": "peer",
            "v": 1,
            "frame": { "kind": "hello", "device_name": "old", "agents": [] }
        });
        assert_eq!(
            decode_peer_envelope(&legacy_v1),
            PeerDecodeOutcome::IncompatibleVersion { v: 1 }
        );

        let future_v3 = serde_json::json!({
            "kind": "peer",
            "v": 3,
            "stream_id": "s1",
            "stream_seq": "1",
            "frame": { "type": "bye", "reason": "shutdown" }
        });
        assert_eq!(
            decode_peer_envelope(&future_v3),
            PeerDecodeOutcome::IncompatibleVersion { v: 3 }
        );

        let v0 = serde_json::json!({
            "kind": "peer",
            "v": 0,
            "frame": {}
        });
        assert_eq!(
            decode_peer_envelope(&v0),
            PeerDecodeOutcome::IncompatibleVersion { v: 0 }
        );

        let spa_payload = serde_json::json!({
            "kind": "down",
            "payload": { "type": "hello" }
        });
        assert_eq!(
            decode_peer_envelope(&spa_payload),
            PeerDecodeOutcome::NotPeer
        );

        let missing_stream = serde_json::json!({
            "kind": "peer",
            "v": 2,
            "stream_id": "../escape",
            "stream_seq": "1",
            "frame": { "type": "bye", "reason": "shutdown" }
        });
        assert_eq!(
            decode_peer_envelope(&missing_stream),
            PeerDecodeOutcome::Malformed
        );

        let numeric_seq = serde_json::json!({
            "kind": "peer",
            "v": 2,
            "stream_id": "s1",
            "stream_seq": 1,
            "frame": { "type": "bye", "reason": "shutdown" }
        });
        assert_eq!(
            decode_peer_envelope(&numeric_seq),
            PeerDecodeOutcome::Malformed
        );
    }

    #[test]
    fn peer_state_projection_narrows_full_projection_to_safe_summary() {
        use crate::agents::state_projection::{
            ActivityProjection, AgentProjectionIdentity, AgentStateProjection,
            BackgroundProjection, ChannelHealth, CompatibilityProjection, ContextUsage,
            EvidenceHealth, FieldFact, PendingProjection, PendingSlotProjection, ProjectedActivity,
            ProjectedTurn, ProjectionConfidence, ProjectionSource, RuntimeProjection,
            ScreenActivity,
        };
        let secret_fact = |value: &str| {
            FieldFact::known(
                value.to_owned(),
                ProjectionSource::Screen,
                ProjectionConfidence::Observed,
                1,
                None,
                Some("must-not-leave-generation".into()),
                EvidenceHealth::Fresh,
            )
        };
        let projection = AgentStateProjection {
            identity: AgentProjectionIdentity {
                agent_id: "codex".into(),
                pane_id: "pane-1".into(),
                generation: Some("must-not-leave-generation".into()),
                writer_epoch: Some("must-not-leave-writer-epoch".into()),
            },
            activity: ActivityProjection {
                effective_value: ProjectedActivity::Running,
                native_activity: Some(NativeActivity::Running),
                screen_activity: ScreenActivity::Active,
                source: Some(ProjectionSource::Screen),
                confidence: Some(ProjectionConfidence::Observed),
                observed_at_ms: Some(1),
                health: EvidenceHealth::Fresh,
                conflict: false,
            },
            turn: ProjectedTurn::Running,
            pending: PendingProjection {
                permission: PendingSlotProjection {
                    count: 200,
                    state: PendingState::ReportedPending,
                    health: EvidenceHealth::Fresh,
                    observed_at_ms: Some(2),
                },
                input: PendingSlotProjection {
                    count: 0,
                    state: PendingState::Unknown,
                    health: EvidenceHealth::Unknown,
                    observed_at_ms: None,
                },
                conflict: false,
            },
            background: BackgroundProjection {
                known_count: 300,
                completeness: BackgroundCompleteness::Snapshot,
                health: EvidenceHealth::Fresh,
                observed_at_ms: Some(3),
            },
            runtime: RuntimeProjection {
                model: secret_fact("Authorization: Bearer RUNTIME_SECRET_MODEL"),
                thinking: secret_fact("RUNTIME_SECRET_THINKING"),
                permission: secret_fact("RUNTIME_SECRET_PERMISSION"),
                context: FieldFact::known(
                    ContextUsage {
                        pct: 42,
                        detail: Some("RUNTIME_SECRET_DETAIL".into()),
                    },
                    ProjectionSource::Screen,
                    ProjectionConfidence::Observed,
                    1,
                    None,
                    None,
                    EvidenceHealth::Fresh,
                ),
            },
            compatibility: Some(CompatibilityProjection {
                state: BindingCompatibility::Stable,
                compatibility_epoch: "9007199254740993".into(),
                capabilities: BTreeMap::new(),
            }),
            channel_health: ChannelHealth {
                screen: EvidenceHealth::Fresh,
                native_hook: EvidenceHealth::Unknown,
            },
            pattern_health: Vec::new(),
        };
        let narrow = PeerStateProjection::from(&projection);
        let value = serde_json::to_value(&narrow).unwrap();
        let wire = value.to_string();
        for forbidden in [
            "RUNTIME_SECRET",
            "must-not-leave",
            "writer_epoch",
            "runtime",
            "identity",
            "detail",
        ] {
            assert!(
                !wire.contains(forbidden),
                "{forbidden} 不得进入窄 DTO: {wire}"
            );
        }
        assert!(value.get("generation").is_none());
        assert_eq!(value["pending_permission_count"], 128);
        assert_eq!(value["background_count"], 128);
        assert_eq!(value["compatibility_epoch"], "9007199254740993");
    }

    #[test]
    fn agent_event_state_projection_roundtrip_and_bounds() {
        let env = PeerEnvelopeV2::new(
            "s1",
            1,
            PeerFrameV2::AgentEvent(PeerAgentEventV2 {
                pane_id: "t1".into(),
                agent_id: "kimi-code".into(),
                generation: "42:4".into(),
                event_kind: PeerAgentEventKind::StatusUpdate,
                access_mode: PeerAccessMode::Observe,
                instance_number: None,
                excerpt: None,
                cwd: None,
                project: None,
                repo_key: None,
                git_branch: None,
                options: vec![],
                waiting_token: None,
                status: None,
                native_observation: None,
                state_projection: Some(sample_state_projection()),
            }),
        );
        let wire = encode_peer_envelope(&env).unwrap();
        assert_eq!(decode_peer_envelope(&wire), PeerDecodeOutcome::Valid(env));

        let mut bad = wire.clone();
        bad["frame"]["state_projection"]["pending_permission_count"] = serde_json::json!(129);
        match decode_peer_envelope(&bad) {
            PeerDecodeOutcome::Valid(decoded) => match decoded.frame {
                PeerFrameV2::AgentEvent(ev) => assert_eq!(ev.state_projection, None),
                other => panic!("unexpected frame: {other:?}"),
            },
            other => panic!("坏投影不得拖垮整帧: {other:?}"),
        }
    }

    #[test]
    fn deserialize_peer_state_validates_capability_evidence_bounds() {
        let valid_reasons = [
            Some(CAPABILITY_REASON_UNSUPPORTED),
            Some(CAPABILITY_REASON_INVALID_IDENTIFIER),
            Some(CAPABILITY_REASON_INVALID_PAYLOAD),
            Some(CAPABILITY_REASON_TOO_LARGE),
            Some(CAPABILITY_REASON_REJECTED),
            None,
        ];
        let mut valid_map = BTreeMap::new();
        for (idx, capability) in ObservationCapability::ALL.into_iter().enumerate() {
            let reason = valid_reasons[idx % valid_reasons.len()];
            valid_map.insert(
                capability,
                CapabilityEvidenceWire {
                    state: if reason.is_some() {
                        crate::agents::observation::CapabilityState::Degraded
                    } else {
                        crate::agents::observation::CapabilityState::Observed
                    },
                    last_observed_at_ms: Some(PEER_TIMESTAMP_SAFE_MAX),
                    reason_code: reason.map(str::to_owned),
                },
            );
        }
        let mut valid_state = sample_state_projection();
        valid_state.compatibility_state = Some(BindingCompatibility::Stable);
        valid_state.compatibility_epoch = Some("42".into());
        valid_state.capability_evidence = Some(valid_map);
        let env = PeerEnvelopeV2::new(
            "s1",
            2,
            PeerFrameV2::AgentEvent(PeerAgentEventV2 {
                pane_id: "t1".into(),
                agent_id: "kimi-code".into(),
                generation: "42:4".into(),
                event_kind: PeerAgentEventKind::StatusUpdate,
                access_mode: PeerAccessMode::Observe,
                instance_number: None,
                excerpt: None,
                cwd: None,
                project: None,
                repo_key: None,
                git_branch: None,
                options: vec![],
                waiting_token: None,
                status: None,
                native_observation: None,
                state_projection: Some(valid_state),
            }),
        );
        let valid_wire = encode_peer_envelope(&env).unwrap();
        assert_eq!(
            decode_peer_envelope(&valid_wire),
            PeerDecodeOutcome::Valid(env)
        );

        let mut bad_wire = valid_wire.clone();
        bad_wire["frame"]["state_projection"]["capability_evidence"]["start"]["reason_code"] =
            serde_json::json!("sk-secret-must-not-pass");
        match decode_peer_envelope(&bad_wire) {
            PeerDecodeOutcome::Valid(PeerEnvelopeV2 {
                frame: PeerFrameV2::AgentEvent(ev),
                ..
            }) => assert_eq!(ev.state_projection, None),
            other => panic!("unexpected decode: {other:?}"),
        }
    }

    #[test]
    fn agent_event_repo_key_and_branch_roundtrip_and_missing_defaults_none() {
        let env = PeerEnvelopeV2::new(
            "s-git",
            1,
            PeerFrameV2::AgentEvent(PeerAgentEventV2 {
                pane_id: "t1".into(),
                agent_id: "claude-code".into(),
                generation: "42:1".into(),
                event_kind: PeerAgentEventKind::StatusUpdate,
                access_mode: PeerAccessMode::Observe,
                instance_number: Some(2),
                excerpt: None,
                cwd: Some("/Users/x/kaya-branch".into()),
                project: Some("重构".into()),
                repo_key: Some("github.com/yunhou/kaya".into()),
                git_branch: Some("feat/project-list".into()),
                options: vec![],
                waiting_token: None,
                status: None,
                native_observation: None,
                state_projection: None,
            }),
        );
        let wire = encode_peer_envelope(&env).unwrap();
        assert_eq!(wire["frame"]["repo_key"], "github.com/yunhou/kaya");
        assert_eq!(wire["frame"]["git_branch"], "feat/project-list");
        assert_eq!(decode_peer_envelope(&wire), PeerDecodeOutcome::Valid(env));

        let mut omitted = wire.clone();
        let obj = omitted["frame"].as_object_mut().unwrap();
        obj.remove("repo_key");
        obj.remove("git_branch");
        match decode_peer_envelope(&omitted) {
            PeerDecodeOutcome::Valid(PeerEnvelopeV2 {
                frame: PeerFrameV2::AgentEvent(ev),
                ..
            }) => {
                assert_eq!(ev.repo_key, None);
                assert_eq!(ev.git_branch, None);
            }
            other => panic!("unexpected decode: {other:?}"),
        }
    }

    #[test]
    fn peer_read_op_max_bytes_for_and_decode_enforces_read_reply_cap() {
        assert_eq!(
            PeerReadOp::Screen.max_bytes_for(None),
            PEER_SCREEN_MAX_BYTES
        );
        assert_eq!(PeerReadOp::Screen.max_bytes_for(Some(0)), 1024);
        assert_eq!(PeerReadOp::Screen.max_bytes_for(Some(4)), 4 * 1024);
        assert_eq!(
            PeerReadOp::Screen.max_bytes_for(Some(99)),
            PEER_SCREEN_MAX_BYTES
        );

        assert_eq!(
            PeerReadOp::Report.max_bytes_for(None),
            (PEER_REPORT_DEFAULT_KB as usize) * 1024
        );
        assert_eq!(PeerReadOp::Report.max_bytes_for(Some(0)), 1024);
        assert_eq!(PeerReadOp::Report.max_bytes_for(Some(16)), 16 * 1024);
        assert_eq!(
            PeerReadOp::Report.max_bytes_for(Some(128)),
            PEER_REPORT_MAX_BYTES
        );

        assert_eq!(PeerReadOp::StateSnapshot.max_bytes_for(None), 0);
        assert_eq!(PeerReadOp::StateSnapshot.max_bytes_for(Some(64)), 0);

        // 恰好 PEER_REPORT_MAX_BYTES 放行，超 1 字节必须判 Malformed。
        let ok_env = PeerEnvelopeV2::new(
            "s-cap",
            1,
            PeerFrameV2::ReadReply(PeerReadReply {
                request_id: "r-ok".into(),
                result: PeerReadResult::Ok {
                    text: "a".repeat(PEER_REPORT_MAX_BYTES),
                    truncated: true,
                    state: None,
                },
            }),
        );
        let ok_wire = encode_peer_envelope(&ok_env).unwrap();
        assert_eq!(
            decode_peer_envelope(&ok_wire),
            PeerDecodeOutcome::Valid(ok_env)
        );

        let over_env = PeerEnvelopeV2::new(
            "s-cap",
            2,
            PeerFrameV2::ReadReply(PeerReadReply {
                request_id: "r-over".into(),
                result: PeerReadResult::Ok {
                    text: "a".repeat(PEER_REPORT_MAX_BYTES + 1),
                    truncated: true,
                    state: None,
                },
            }),
        );
        let over_wire = encode_peer_envelope(&over_env).unwrap();
        assert_eq!(
            decode_peer_envelope(&over_wire),
            PeerDecodeOutcome::Malformed
        );
    }

    #[test]
    fn peer_write_op_input_require_existing_grant_defaults_false_and_roundtrips() {
        let legacy_json = serde_json::json!({
            "op": "input",
            "text": "hi",
            "submit": true,
            "queue_on_grant": false
        });
        let decoded: PeerWriteOp = serde_json::from_value(legacy_json).unwrap();
        assert_eq!(
            decoded,
            PeerWriteOp::Input {
                text: Some("hi".into()),
                key: None,
                submit: true,
                queue_on_grant: false,
                require_existing_grant: false,
            }
        );

        let strict = PeerWriteOp::Input {
            text: Some("hi".into()),
            key: None,
            submit: true,
            queue_on_grant: false,
            require_existing_grant: true,
        };
        let wire = serde_json::to_value(&strict).unwrap();
        assert_eq!(wire["require_existing_grant"], true);
        assert_eq!(serde_json::from_value::<PeerWriteOp>(wire).unwrap(), strict);
    }

    #[test]
    fn peer_report_empty_hint_is_bounded_and_clean_under_strict_scrub() {
        assert!(
            PEER_REPORT_EMPTY_HINT.len() < 1024,
            "空报告提示必须小于最小 1KB 响应上限: {}",
            PEER_REPORT_EMPTY_HINT.len()
        );
        assert!(PEER_REPORT_EMPTY_HINT.contains("[host]"));
        assert!(PEER_REPORT_EMPTY_HINT.contains("terminal_read"));
        let scrubbed = crate::llm::scrub::scrub_text(
            PEER_REPORT_EMPTY_HINT,
            crate::llm::scrub::ScrubLevel::Strict,
        );
        assert!(
            !scrubbed.had_redactions,
            "PEER_REPORT_EMPTY_HINT 在 Strict 档下不得触发误脱敏: {:?}",
            scrubbed.redactions
        );
        assert_eq!(scrubbed.text, PEER_REPORT_EMPTY_HINT);
    }
}
