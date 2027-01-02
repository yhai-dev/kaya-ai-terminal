//! 非 macOS 平台 sidecar 启动与回收占位（一律 fail-closed 返回 `PlatformUnsupported`）。

use std::ffi::OsString;
use std::path::Path;

use tokio::process::{Child, Command};

use super::{ReclaimTimeouts, SentinelReadEnd, SidecarLaunchPolicy};
use crate::chat_runtime::RuntimeError;
use crate::process::identity::ProcessIdentity;

pub(crate) fn identity_started_at(_pid: i32) -> u64 {
    0
}

pub(crate) fn identity_alive(_identity: ProcessIdentity) -> bool {
    false
}

pub(crate) fn spawn_command(
    _policy: &SidecarLaunchPolicy,
    _program_path: &Path,
    _env: Vec<(OsString, OsString)>,
) -> Result<Command, RuntimeError> {
    Err(RuntimeError::PlatformUnsupported)
}

#[allow(dead_code)]
pub(crate) fn tree_identities(_anchor_pid: i32) -> Vec<ProcessIdentity> {
    Vec::new()
}

pub(crate) fn tree_identities_checked(
    _anchor: ProcessIdentity,
    _fork_denied_by_sandbox: bool,
) -> Result<Vec<ProcessIdentity>, RuntimeError> {
    Err(RuntimeError::PlatformUnsupported)
}

#[allow(dead_code)]
pub(crate) async fn reclaim_tree_with_timeouts(
    _: ProcessIdentity,
    _: &mut Vec<ProcessIdentity>,
    _: &mut Child,
    _: Option<&SentinelReadEnd>,
    _: bool,
    _: ReclaimTimeouts,
) -> Result<(), RuntimeError> {
    Err(RuntimeError::PlatformUnsupported)
}

pub(crate) async fn reclaim_tree(
    _anchor: ProcessIdentity,
    _known: &mut Vec<ProcessIdentity>,
    _child: &mut Child,
    _sentinel_read: Option<&SentinelReadEnd>,
    _fork_denied_by_sandbox: bool,
) -> Result<(), RuntimeError> {
    Err(RuntimeError::PlatformUnsupported)
}

pub(crate) async fn reclaim_unanchored(
    _pid: Option<i32>,
    _child: &mut Child,
    _sentinel_read: Option<&SentinelReadEnd>,
    _fork_denied_by_sandbox: bool,
) -> Result<(), RuntimeError> {
    Err(RuntimeError::PlatformUnsupported)
}

pub(crate) fn kill_best_effort(_anchor: ProcessIdentity, _known: &[ProcessIdentity]) {}
