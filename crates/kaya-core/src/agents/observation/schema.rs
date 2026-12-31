//! 与无特权 helper 共用的白名单协议。未知原始 JSON 字段绝不进入 DTO。
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    path::PathBuf,
    time::{Instant, SystemTime},
};

/// `NativeObservation` 与旧 peer wire 的协议号；normalized event 不复用它。
pub const OBSERVATION_SCHEMA_VERSION: u32 = 1;
/// 仅用于 helper → Collector 的 normalized `ObservationEvent`。
pub const OBSERVATION_EVENT_SCHEMA_VERSION: u32 = 2;
pub const MAX_RAW_INPUT_BYTES: usize = 1024 * 1024;
pub const MAX_EVENT_BYTES: usize = 16 * 1024;
pub const MAX_NATIVE_ID_BYTES: usize = 128;
pub const MAX_PENDING_REQUESTS: usize = 128;
pub const MAX_BACKGROUND_TASKS: usize = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AgentId {
    ClaudeCode,
    Codex,
    OpenCode,
    KimiCode,
}
impl AgentId {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "claude-code" => Some(Self::ClaudeCode),
            "codex" => Some(Self::Codex),
            "opencode" => Some(Self::OpenCode),
            "kimi-code" => Some(Self::KimiCode),
            _ => None,
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ClaudeCode => "claude-code",
            Self::Codex => "codex",
            Self::OpenCode => "opencode",
            Self::KimiCode => "kimi-code",
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObservationEventKind {
    SessionStarted,
    SessionEnded,
    PromptSubmitted,
    TurnStarted,
    ToolStarted,
    ToolEnded,
    ToolFailed,
    PermissionRequested,
    PermissionResolved,
    InputRequested,
    InputResolved,
    StopCandidate,
    TurnEnded,
    TurnInterrupted,
    TurnFailed,
    BackgroundStarted,
    BackgroundEnded,
    ActivityRunning,
    ActivityIdle,
    ActivityRetrying,
    Heartbeat,
}
/// 独立能力证据的闭集；`TurnEnd` 与 `TurnFailure` 绝不共用桶。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObservationCapability {
    Start,
    Tools,
    PermissionRequest,
    PermissionResolution,
    InputRequest,
    Interruption,
    TurnFailure,
    TurnEnd,
    StopCandidate,
    Background,
    Heartbeat,
}

impl ObservationCapability {
    /// 固定顺序的闭集；每绑定最多 11 项证据。
    pub const ALL: [Self; 11] = [
        Self::Start,
        Self::Tools,
        Self::PermissionRequest,
        Self::PermissionResolution,
        Self::InputRequest,
        Self::Interruption,
        Self::TurnFailure,
        Self::TurnEnd,
        Self::StopCandidate,
        Self::Background,
        Self::Heartbeat,
    ];
}

/// 单能力证据状态；`Unsupported` 是 descriptor 结论，不因事件被改写。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityState {
    Unverified,
    Observed,
    Degraded,
    Unsupported,
}

/// 每绑定的内存证据；`reason_code` 只允许固定短码，不保存原生 ID。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CapabilityEvidence {
    pub capability: ObservationCapability,
    pub state: CapabilityState,
    /// 最后一次被接受事件的时间；拒绝不写该字段（拒绝没有时间戳）。
    pub last_observed_at_ms: Option<u64>,
    pub reason_code: Option<&'static str>,
}

/// 进入 `NativeObservation` 的证据行；可选字段，为空时整键省略。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityEvidenceWire {
    pub state: CapabilityState,
    /// 最后一次被接受事件的时间；`Degraded` 行保留旧值或为空，绝不表示拒绝时刻。
    pub last_observed_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason_code: Option<String>,
}

/// 固定短码；不进日志、不含原文。
pub const CAPABILITY_REASON_UNSUPPORTED: &str = "unsupported";
pub const CAPABILITY_REASON_INVALID_IDENTIFIER: &str = "invalid_identifier";
pub const CAPABILITY_REASON_INVALID_PAYLOAD: &str = "invalid_payload";
pub const CAPABILITY_REASON_TOO_LARGE: &str = "too_large";
pub const CAPABILITY_REASON_REJECTED: &str = "rejected";

/// Claude 官方 SessionStart 的固定来源；不是执行许可或回合完成证明。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionStartReason {
    Startup,
    Resume,
    Clear,
    Compact,
    Fork,
}

fn is_false(value: &bool) -> bool {
    !value
}
/// adapter 的接入形态；与 CLI 版本无关。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObservationTransport {
    CommandHook,
    EventPlugin,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ObservationPlatform {
    #[serde(rename = "macos")]
    MacOs,
}
/// 版本无关的兼容性依据：只声明协议与形态，CLI 版本号不参与可用性判断。
/// `supported_platform` 是 adapter 声明支持的目标平台；当前主机是否可启用仍由
/// 安装层的 `compatibility_for` 平台门禁裁定。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdapterDescriptor {
    pub agent_id: AgentId,
    pub transport: ObservationTransport,
    pub config_schema_version: u32,
    pub event_contract_version: u32,
    pub supported_platform: ObservationPlatform,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObservationEvent {
    pub schema_version: u32,
    pub agent: AgentId,
    pub adapter_schema: u32,
    pub contract_revision: u32,
    pub kind: ObservationEventKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_start_reason: Option<SessionStartReason>,
    /// 明确的 child/parent 上下文，仅作排除主会话的负向证据。
    #[serde(default, skip_serializing_if = "is_false")]
    pub child_session: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub native_session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub native_turn_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub native_request_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub native_task_id: Option<String>,
    /// 仅真实上游有序契约可以填；本版本四个 adapter 均不伪造。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub native_sequence: Option<u64>,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObservationError {
    UnsupportedAdapter,
    InvalidPayload,
    InvalidIdentifier,
    InputTooLarge,
    EventTooLarge,
    UnknownBinding,
    StaleBinding,
    CapacityExceeded,
    /// 结构可读但字段非法：只拒绝该 kind 对应的能力，不是通道降级。
    CapabilityRejected,
}
impl std::fmt::Display for ObservationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for ObservationError {}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservationCapabilities {
    pub experimental: bool,
    pub turn_identity: bool,
    pub permission_resolution: bool,
    pub input_requests: bool,
    pub interruption: bool,
    pub explicit_turn_end: bool,
    pub background_snapshot: bool,
    pub heartbeat: bool,
    pub native_ordering: bool,
    pub activity_ttl_ms: u64,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NativeActivity {
    Unknown,
    Running,
    WaitingPermission,
    WaitingInput,
    Retrying,
    Idle,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnObservation {
    Unknown,
    StopCandidate,
    EndedReported,
    InterruptedReported,
    FailedReported,
}
/// 原生回合阶段：只表示 Agent 报告过「已提交」或「正在执行」，不是完成证明。
///
/// 独立于旧 `TurnObservation` 词表：老 peer 反序列化旧枚举时不认识新取值会丢弃
/// 整个 native 投影，因此新语义走 `NativeObservation.current_turn` 可选字段。
///
/// 只服务只读展示与字段仲裁；不得用于任务验收、Acceptance 生成或 Claim 释放，
/// 也不得作为自动写入许可。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NativeTurnState {
    /// `PromptSubmitted`：只证明提交，不升级 running。
    Submitted,
    /// `TurnStarted` / `ToolStarted` / `ActivityRunning`：明确执行证据。
    Running,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObservationHealth {
    AwaitingEvent,
    Observed,
    Stale,
    Degraded,
    Unbound,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PendingKind {
    Permission,
    Input,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PendingState {
    ReportedPending,
    ConfirmedPending,
    Resolved,
    Unknown,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingRequest {
    pub kind: PendingKind,
    pub native_request_id: Option<String>,
    pub state: PendingState,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackgroundCompleteness {
    Unknown,
    Partial,
    Snapshot,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeObservation {
    pub schema_version: u32,
    pub activity: NativeActivity,
    pub last_turn_observation: TurnObservation,
    /// 当前原生回合阶段；缺省不序列化，旧 peer / 消费者照常反序列化。
    /// 只读展示 / 仲裁用，不构成完成证明，也不进入验收或 Claim 判定。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_turn: Option<NativeTurnState>,
    pub native_turn_id: Option<String>,
    pub pending_requests: Vec<PendingRequest>,
    pub background_tasks: Vec<String>,
    pub background_completeness: BackgroundCompleteness,
    pub observation_health: ObservationHealth,
    pub capabilities: ObservationCapabilities,
    /// 每能力独立证据；可选字段，为空时整键省略，旧消费者照常反序列化。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub capability_evidence: BTreeMap<ObservationCapability, CapabilityEvidenceWire>,
    pub observed_at_ms: Option<u64>,
    /// 固定来源与确定程度，不复用执行许可/验证证明。
    pub source: ObservationSource,
    pub confidence: ObservationConfidence,
    pub tool_failure_count: u32,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObservationSource {
    NativeHook,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObservationConfidence {
    Observed,
}

/// 每绑定的内存兼容性状态；不进入旧 `NativeObservation` wire，也不构成执行许可。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BindingCompatibility {
    /// 当前 epoch 已取得核心真实起点事件，安装证据也完整。
    Stable,
    /// 安装内容或配置证据发生变化，等待当前 epoch 的真实起点事件。
    Checking,
    /// 真实契约 / 完整性冲突，需要人工核对（持久 needs_reconcile）。
    Conflict,
}

/// 原 CLI 可执行入口（含 node 形态的 script）的元数据快照。
///
/// 只用来发现安装内容变化：路径、长度与 mtime 一致即视为未变化；不解释版本号。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutableStamp {
    pub path: PathBuf,
    pub len: u64,
    pub modified: SystemTime,
}

/// 每绑定的兼容性证据。全部驻内存；epoch 与 `changed_at` 一起决定旧候选和旧票是否过期。
#[derive(Debug, Clone)]
pub struct BindingCompatibilityEvidence {
    pub state: BindingCompatibility,
    pub compatibility_epoch: u64,
    pub changed_at: Instant,
    /// 当前原 CLI 是 kaya 启动之后出现的实例（现有 known_origin 约束）。
    pub known_origin: bool,
    /// `None` 表示没有可探测的精确入口或探测不可用（只记诊断，不拒绝事件）。
    pub executable_stamp: Option<Vec<ExecutableStamp>>,
}

impl BindingCompatibilityEvidence {
    pub fn stable(known_origin: bool, executable_stamp: Option<Vec<ExecutableStamp>>) -> Self {
        Self {
            state: BindingCompatibility::Stable,
            compatibility_epoch: 0,
            changed_at: Instant::now(),
            known_origin,
            executable_stamp,
        }
    }
    pub fn checking(
        compatibility_epoch: u64,
        changed_at: Instant,
        known_origin: bool,
        executable_stamp: Option<Vec<ExecutableStamp>>,
    ) -> Self {
        Self {
            state: BindingCompatibility::Checking,
            compatibility_epoch,
            changed_at,
            known_origin,
            executable_stamp,
        }
    }
}

/// 恢复 `stable` 的核心事件白名单：只认当前 epoch、现有 known_origin 与新鲜候选。
///
/// `StopCandidate` / 冷 idle / 无法确定新旧的终局永远不得恢复。
pub fn can_recover(
    evidence: &BindingCompatibilityEvidence,
    kind: ObservationEventKind,
    candidate_captured_at: Instant,
) -> bool {
    evidence.state == BindingCompatibility::Checking
        && evidence.known_origin
        && candidate_captured_at >= evidence.changed_at
        && matches!(
            kind,
            ObservationEventKind::SessionStarted
                | ObservationEventKind::PromptSubmitted
                | ObservationEventKind::TurnStarted
                | ObservationEventKind::ActivityRunning
        )
}
