// feature(非 test)构建下,本模块是为 src-tauri seam 暴露的 live 入口;
// Task 1/2 的 real-binary 消费者全是 #[ignore] 测试,常量/辅助项在该构建
// 形态下合法地无人引用 —— 收窄允许 dead_code,不触碰 item 级可见性。
#![cfg_attr(all(feature = "qualification", not(test)), allow(dead_code))]

pub mod affinity;
mod cleanup;
pub(super) mod compatibility_report;
pub(super) mod config_probe;
pub mod evidence;
#[cfg(all(test, target_os = "macos"))]
pub(super) mod gateway_fixture;
pub(super) mod isolation_probe;
pub mod launch;
pub mod live;
pub(super) mod probe_child;
pub(super) mod protocol;
mod tracked_serve;
pub(super) mod transport;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProbeError {
    ChildRouteMismatch,
    EvidenceJson,
    EvidenceFields,
    EvidenceIdentity,
    EvidenceHash,
    EvidenceTarget,
    EvidenceSource,
    EvidenceOutcome,
    EvidenceReason,
    EvidenceRoute,
    EvidenceCounts,
    #[cfg(any(test, feature = "qualification"))]
    FixtureRoute,
    #[cfg(any(test, feature = "qualification"))]
    FixtureStart,
    #[cfg(any(test, feature = "qualification"))]
    FixtureStop,
    // 有界私有 stdio 协议与 epoch（Task 3）：只携带固定码，不存原始帧/payload。
    FrameTooLarge,
    MalformedFrame,
    Eof,
    ConnectionClosed,
    PendingFull,
    OutQueueFull,
    EventsFull,
    UnknownMethod,
    ShellDenied,
    ToolNotAllowlisted,
    UnknownRequestId,
    DuplicateResponse,
    StaleEpoch,
    TimedOut,
    Shutdown,
    RpcError,
    DuplicateRequestId,
    // Task 4 真实进程隔离/凭据/回收：启动策略、OS 绑定与进程树收尾。
    PolicyBinary,
    PolicyHash,
    PolicyPath,
    PolicyEndpoint,
    PolicyConfig,
    PolicyCapability,
    SpawnFailed,
    IdentityMismatch,
    ReclaimUnconfirmed,
    IsolationUnsupported,
    SensitiveLeak,
    CapabilityRejected,
    InvalidStopState,
    // Task 3 live runner：硬预算门、固定 case 闭集与 live 证据来源闸。
    // 只携带固定码；行正文、usage 明细与路由内容绝不入错误面。
    LiveBudget,
    LiveCaseList,
}

impl ProbeError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::ChildRouteMismatch => "child_route_mismatch",
            Self::EvidenceJson => "evidence_json",
            Self::EvidenceFields => "evidence_fields",
            Self::EvidenceIdentity => "evidence_identity",
            Self::EvidenceHash => "evidence_hash",
            Self::EvidenceTarget => "evidence_target",
            Self::EvidenceSource => "evidence_source",
            Self::EvidenceOutcome => "evidence_outcome",
            Self::EvidenceReason => "evidence_reason",
            Self::EvidenceRoute => "evidence_route",
            Self::EvidenceCounts => "evidence_counts",
            #[cfg(any(test, feature = "qualification"))]
            Self::FixtureRoute => "fixture_route",
            #[cfg(any(test, feature = "qualification"))]
            Self::FixtureStart => "fixture_start",
            #[cfg(any(test, feature = "qualification"))]
            Self::FixtureStop => "fixture_stop",
            Self::FrameTooLarge => "frame_too_large",
            Self::MalformedFrame => "malformed_frame",
            Self::Eof => "eof",
            Self::ConnectionClosed => "connection_closed",
            Self::PendingFull => "pending_full",
            Self::OutQueueFull => "out_queue_full",
            Self::EventsFull => "events_full",
            Self::UnknownMethod => "unknown_method",
            Self::ShellDenied => "shell_denied",
            Self::ToolNotAllowlisted => "tool_not_allowlisted",
            Self::UnknownRequestId => "unknown_request_id",
            Self::DuplicateResponse => "duplicate_response",
            Self::StaleEpoch => "stale_epoch",
            Self::TimedOut => "timed_out",
            Self::Shutdown => "shutdown",
            Self::RpcError => "rpc_error",
            Self::DuplicateRequestId => "duplicate_request_id",
            Self::PolicyBinary => "policy_binary",
            Self::PolicyHash => "policy_hash",
            Self::PolicyPath => "policy_path",
            Self::PolicyEndpoint => "policy_endpoint",
            Self::PolicyConfig => "policy_config",
            Self::PolicyCapability => "policy_capability",
            Self::SpawnFailed => "spawn_failed",
            Self::IdentityMismatch => "identity_mismatch",
            Self::ReclaimUnconfirmed => "reclaim_unconfirmed",
            Self::IsolationUnsupported => "isolation_unsupported",
            Self::SensitiveLeak => "sensitive_leak",
            Self::CapabilityRejected => "capability_rejected",
            Self::InvalidStopState => "invalid_stop_state",
            Self::LiveBudget => "live_budget",
            Self::LiveCaseList => "live_case_list",
        }
    }
}
