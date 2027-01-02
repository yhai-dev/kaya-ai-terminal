//! 双运行时 Chat 共享契约（Kaya Native / Codex Agent Runtime）。
//!
//! 本模块仅定义零内容（zero-content）的共享枚举、错误码、可用性 DTO、
//! 模型兼容判定与受控交接摘要构建器，不包含任何平台侧进程启动或敏感内容日志。

#[cfg(test)]
mod chat_full_tools_contract_test;
pub mod codex_ecosystem_config;
pub mod codex_host;
pub mod codex_interaction;
pub mod codex_launch;
pub mod codex_native_guard;
pub mod codex_protocol;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod codex_remote;
pub mod codex_transport;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod codex_workspace;
pub mod compatibility;
pub mod handoff;

/// 带图 `turn/start` 出站单帧上限：壳层图片预检必须与传输层同源校验。
pub use codex_transport::MAX_IMAGE_TURN_START_FRAME_BYTES;

use std::fmt;

use serde::{Deserialize, Serialize};

/// 单个宿主机允许同时激活的 Codex 隔离域进程默认上限。
pub const DEFAULT_MAX_ACTIVE_DOMAINS: usize = 4;

/// Chat 会话绑定的执行运行时类型。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatRuntimeKind {
    #[default]
    Kaya,
    Codex,
}

/// 双运行时受控错误码（零内容：绝不携带 secret、token、路径正文或原始 payload）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuntimeError {
    PlatformUnsupported,
    SidecarMissing,
    CodexPathBlocked,
    SidecarHashMismatch,
    SystemConfigUnverified,
    GatewayUnavailable,
    ModelUnsupported,
    RouteRevoked,
    SessionUnavailable,
    CompactRouteMismatch,
    DomainPoolFull,
    TurnInProgress,
    ProtocolError,
    SensitiveThreadUnverified,
    TransportClosed,
    TimedOut,
    ToolNotAllowlisted,
    ShellDenied,
    PermissionDenied,
    LaunchFailed,
    ReclaimUnconfirmed,
    Interrupted,
    InternalError,
}

impl RuntimeError {
    /// 固定 snake_case 错误码；同时作为 `Display` 输出与跨端原因码。
    pub const fn code(self) -> &'static str {
        match self {
            Self::PlatformUnsupported => "platform_unsupported",
            Self::SidecarMissing => "sidecar_missing",
            Self::CodexPathBlocked => "codex_path_blocked",
            Self::SidecarHashMismatch => "sidecar_hash_mismatch",
            Self::SystemConfigUnverified => "system_config_unverified",
            Self::GatewayUnavailable => "gateway_unavailable",
            Self::ModelUnsupported => "model_unsupported",
            Self::RouteRevoked => "route_revoked",
            Self::SessionUnavailable => "session_unavailable",
            Self::CompactRouteMismatch => "compact_route_mismatch",
            Self::DomainPoolFull => "domain_pool_full",
            Self::TurnInProgress => "turn_in_progress",
            Self::ProtocolError => "protocol_error",
            Self::SensitiveThreadUnverified => "sensitive_thread_unverified",
            Self::TransportClosed => "transport_closed",
            Self::TimedOut => "timed_out",
            Self::ToolNotAllowlisted => "tool_not_allowlisted",
            Self::ShellDenied => "shell_denied",
            Self::PermissionDenied => "permission_denied",
            Self::LaunchFailed => "launch_failed",
            Self::ReclaimUnconfirmed => "reclaim_unconfirmed",
            Self::Interrupted => "interrupted",
            Self::InternalError => "internal_error",
        }
    }
}

impl fmt::Display for RuntimeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}

impl std::error::Error for RuntimeError {}

/// Codex 运行时可用性状态摘要（零内容，不含本机路径、token 或凭据）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodexAvailability {
    pub available: bool,
    pub reason_code: String,
    pub platform_supported: bool,
    pub sidecar_verified: bool,
    pub gateway_running: bool,
    pub active_domains: usize,
    pub max_domains: usize,
    pub pinned_version: String,
    #[serde(default)]
    pub native_capabilities_enabled: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_kind_defaults_to_kaya_and_serializes_snake_case() {
        assert_eq!(ChatRuntimeKind::default(), ChatRuntimeKind::Kaya);
        assert_eq!(
            serde_json::to_string(&ChatRuntimeKind::Kaya).unwrap(),
            "\"kaya\""
        );
        assert_eq!(
            serde_json::to_string(&ChatRuntimeKind::Codex).unwrap(),
            "\"codex\""
        );
        assert_eq!(
            serde_json::from_str::<ChatRuntimeKind>("\"kaya\"").unwrap(),
            ChatRuntimeKind::Kaya
        );
        assert_eq!(
            serde_json::from_str::<ChatRuntimeKind>("\"codex\"").unwrap(),
            ChatRuntimeKind::Codex
        );
        assert_eq!(DEFAULT_MAX_ACTIVE_DOMAINS, 4);

        // 验证零内容错误码与 Display 输出逐字一致。
        let cases = [
            (RuntimeError::PlatformUnsupported, "platform_unsupported"),
            (RuntimeError::SidecarMissing, "sidecar_missing"),
            (RuntimeError::CodexPathBlocked, "codex_path_blocked"),
            (RuntimeError::SidecarHashMismatch, "sidecar_hash_mismatch"),
            (RuntimeError::GatewayUnavailable, "gateway_unavailable"),
            (RuntimeError::ModelUnsupported, "model_unsupported"),
            (RuntimeError::RouteRevoked, "route_revoked"),
            (RuntimeError::SessionUnavailable, "session_unavailable"),
            (RuntimeError::CompactRouteMismatch, "compact_route_mismatch"),
            (RuntimeError::DomainPoolFull, "domain_pool_full"),
            (RuntimeError::TurnInProgress, "turn_in_progress"),
            (RuntimeError::ProtocolError, "protocol_error"),
            (
                RuntimeError::SensitiveThreadUnverified,
                "sensitive_thread_unverified",
            ),
            (RuntimeError::TransportClosed, "transport_closed"),
            (RuntimeError::TimedOut, "timed_out"),
            (RuntimeError::ToolNotAllowlisted, "tool_not_allowlisted"),
            (RuntimeError::ShellDenied, "shell_denied"),
            (RuntimeError::PermissionDenied, "permission_denied"),
            (RuntimeError::LaunchFailed, "launch_failed"),
            (RuntimeError::ReclaimUnconfirmed, "reclaim_unconfirmed"),
            (RuntimeError::Interrupted, "interrupted"),
            (RuntimeError::InternalError, "internal_error"),
        ];
        for (err, expected) in cases {
            assert_eq!(err.code(), expected);
            assert_eq!(err.to_string(), expected);
        }
    }

    #[test]
    fn codex_availability_roundtrips_json() {
        let status = CodexAvailability {
            available: false,
            reason_code: RuntimeError::GatewayUnavailable.code().to_string(),
            platform_supported: true,
            sidecar_verified: true,
            gateway_running: false,
            active_domains: 0,
            max_domains: DEFAULT_MAX_ACTIVE_DOMAINS,
            pinned_version: "codex-cli 0.169.0+kaya.p0.1".to_string(),
            native_capabilities_enabled: false,
        };
        let json = serde_json::to_string(&status).unwrap();
        let back: CodexAvailability = serde_json::from_str(&json).unwrap();
        assert_eq!(back, status);
    }
}
