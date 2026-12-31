//! 非 macOS 平台占位（Task 4）：真实 OS 隔离验收只允许 macOS 当前平台。
//! Windows（及其它平台）保持 `isolation_unsupported`，真实用例报告
//! NOT_RUN，绝不伪造证据。

use std::ffi::OsString;
use std::net::SocketAddr;
use std::path::Path;

use tokio::process::Command;

use super::super::ProbeError;
use super::{LaunchPolicy, ProcessIdentity, ScanIncompleteReason};
use crate::process::identity::IdentityStatus;

#[allow(dead_code)]
pub(crate) fn seatbelt_profile_for_program(
    _policy: &LaunchPolicy,
    _program_path: &Path,
    _deny_fork: bool,
) -> String {
    String::new()
}

#[allow(dead_code)]
pub(crate) fn seatbelt_profile(_policy: &LaunchPolicy, _deny_fork: bool) -> String {
    String::new()
}

pub(crate) fn spawn_command(
    _policy: &LaunchPolicy,
    _program_path: &Path,
    _argv: Vec<OsString>,
    _env: Vec<(OsString, OsString)>,
    _sandboxed: bool,
    _deny_fork: bool,
) -> Result<Command, ProbeError> {
    Err(ProbeError::IsolationUnsupported)
}

pub(crate) fn tree_identities_from_roots(
    _roots: &[ProcessIdentity],
) -> Result<Vec<ProcessIdentity>, ProbeError> {
    Err(ProbeError::IsolationUnsupported)
}

pub(crate) fn tree_and_pgid_survivors(
    _anchor: ProcessIdentity,
    _roots: &[ProcessIdentity],
) -> Result<Vec<ProcessIdentity>, ProbeError> {
    Err(ProbeError::IsolationUnsupported)
}

pub(crate) fn terminate_tree(_anchor: ProcessIdentity) -> Result<(), ProbeError> {
    Err(ProbeError::IsolationUnsupported)
}

pub(crate) fn terminate_identity(_identity: ProcessIdentity) -> Result<(), ProbeError> {
    Err(ProbeError::IsolationUnsupported)
}

pub(crate) fn identity_started_at(_pid: i32) -> u64 {
    0
}

pub(crate) fn probe_identity(_identity: ProcessIdentity) -> IdentityStatus {
    IdentityStatus::Unknown
}

pub(crate) fn find_socket_owner(
    _local: SocketAddr,
    _remote: SocketAddr,
) -> Result<ProcessIdentity, ProbeError> {
    Err(ProbeError::IsolationUnsupported)
}

pub(crate) fn vnode_paths_checked(
    _members: &[ProcessIdentity],
) -> Result<Vec<String>, ScanIncompleteReason> {
    Err(ScanIncompleteReason::PlatformUnsupported)
}

pub(crate) fn os_build() -> String {
    "unavailable".to_string()
}

pub(crate) fn is_system_runtime_path(_path: &std::path::Path) -> bool {
    false
}
