//! macOS 生产 sidecar Seatbelt 隔离与进程树回收（SIGTERM → 有界轮询 → SIGKILL）。
//!
//! 冻结入口和临时线程禁止 fork。系统 Codex 的持久进程额外允许记忆目录、
//! Git 基线与巩固命令，回收时必须验证整棵进程树。基础规则如下。
//! - `(version 1)` + `(deny default (with no-log))` + `(deny process-fork)`；
//! - 只允许读/执行钉死暂存 `PROGRAM`、`/usr/lib/dyld`、`/` 及私有 `$CODEX_HOME/tmp/arg0-macos`；
//! - 只允许在规范化 `WORK` 子树内读写与改权限；
//! - 只允许 `sysctl-read`、`/etc` 元数据与 `WORK` / `PROGRAM` 祖先目录链元数据（不放行内容枚举）；
//! - 网络出站仅按精确端口放行回环主机 `localhost:<port>`（macOS Seatbelt 拒绝数字 IP
//!   `127.0.0.1`），并叠加密封 `(deny network-outbound (remote ip6 "*:*"))`，
//!   从而在内核层把出站严格收敛为唯一授权的 IPv4 回环端口。

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use tokio::process::{Child, Command};

use super::{LaunchIsolationMode, ReclaimTimeouts, SentinelReadEnd, SidecarLaunchPolicy};
use crate::chat_runtime::RuntimeError;
use crate::process::identity::{
    self as proc_identity, IdentityStatus, ProcBsdSummary, ProcessIdentity, ProcessScanError,
};
use crate::process::verified_exec::{poll_sentinel_eof, SentinelState};

const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";
const MAX_TREE_NODES: usize = 4096;
const SIGKILL_REAP_TIMEOUT: Duration = Duration::from_secs(5);
const REAP_POLL_INTERVAL: Duration = Duration::from_millis(25);

/// 进程表探测与发信抽象（生产为真实 macOS libproc + kill/killpg，单测可注入截断/未知/溢出故障）。
trait ProcessScanner: Send + Sync {
    fn uid_pids(&self) -> Result<Vec<i32>, ProcessScanError>;
    fn bsdinfo(&self, pid: i32) -> Result<Option<ProcBsdSummary>, ProcessScanError>;
    fn identity_status(&self, identity: ProcessIdentity) -> IdentityStatus;
    fn kill_pid(&self, pid: i32, signal: libc::c_int) -> Result<(), RuntimeError>;
    fn kill_pgid(&self, pgid: i32, signal: libc::c_int) -> Result<(), RuntimeError>;
}

struct OsProcessScanner;

impl ProcessScanner for OsProcessScanner {
    fn uid_pids(&self) -> Result<Vec<i32>, ProcessScanError> {
        // SAFETY: `geteuid` 无副作用。
        let uid = unsafe { libc::geteuid() };
        proc_identity::macos::try_uid_pids(uid)
    }

    fn bsdinfo(&self, pid: i32) -> Result<Option<ProcBsdSummary>, ProcessScanError> {
        proc_identity::macos::probe_bsdinfo(pid)
    }

    fn identity_status(&self, identity: ProcessIdentity) -> IdentityStatus {
        proc_identity::macos::probe_identity(identity)
    }

    fn kill_pid(&self, pid: i32, signal: libc::c_int) -> Result<(), RuntimeError> {
        // SAFETY: 调用方已核验 PID + started_at 匹配。
        let rc = unsafe { libc::kill(pid, signal) };
        if rc != 0 && std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH) {
            return Err(RuntimeError::ReclaimUnconfirmed);
        }
        Ok(())
    }

    fn kill_pgid(&self, pgid: i32, signal: libc::c_int) -> Result<(), RuntimeError> {
        // SAFETY: 调用方已核验组长 PID + started_at 匹配。
        let rc = unsafe { libc::killpg(pgid, signal) };
        if rc != 0 && std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH) {
            return Err(RuntimeError::ReclaimUnconfirmed);
        }
        Ok(())
    }
}

/// 查询进程启动时间锚点（复用 `crate::process::identity` 唯一 FFI 实现）。
pub(crate) fn identity_started_at(pid: i32) -> u64 {
    proc_identity::identity_started_at(pid)
}

/// 晋升前再次核验同一 PID 和启动时间仍然存活。回收路径使用三态 `probe_identity`。
pub(crate) fn identity_alive(identity: ProcessIdentity) -> bool {
    proc_identity::macos::probe_identity(identity) == IdentityStatus::Alive
}

/// 转义 SBPL 字符串字面量（配合 `SidecarLaunchPolicy` 路径预检提供双层防注入）。
pub(crate) fn escape_sbpl_literal(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            other => out.push(other),
        }
    }
    out
}

/// 返回路径的祖先目录链（自根向叶，不含路径本身），用于生成逐项 `file-read-metadata`。
fn ancestor_chain(path: &Path) -> Vec<PathBuf> {
    let mut chain = Vec::new();
    let mut cursor = path.parent();
    while let Some(dir) = cursor {
        chain.push(dir.to_path_buf());
        cursor = dir.parent();
    }
    chain.reverse();
    chain
}

/// /usr/bin/git 是 xcrun 启动器，在受限进程中不能定位工具链。
/// 只选 Apple 工具链的实际可执行文件，缺失时保持普通对话可用。
pub(crate) fn memory_git() -> Option<&'static Path> {
    use std::os::unix::fs::MetadataExt;
    [
        "/Library/Developer/CommandLineTools/usr/bin/git",
        "/Applications/Xcode.app/Contents/Developer/usr/bin/git",
    ]
    .into_iter()
    .map(Path::new)
    .find(|path| {
        std::fs::symlink_metadata(path).is_ok_and(|m| {
            m.is_file() && m.uid() == 0 && m.mode() & 0o022 == 0 && m.mode() & 0o111 != 0
        }) && path.canonicalize().is_ok_and(|real| real == *path)
    })
}

/// 生成 macOS Seatbelt SBPL 轮廓，精确单端口 IPv4 回环并显式拒绝 IPv6。
pub(crate) fn seatbelt_profile_for_program(
    policy: &SidecarLaunchPolicy,
    program_path: &Path,
) -> String {
    let arg0 = escape_sbpl_literal(&policy.codex_home().join("tmp").join("arg0-macos"));
    let fork = if policy.has_shared_home() {
        "allow"
    } else {
        "deny"
    };
    let mut profile = format!(
        "(version 1)\n\
         (deny default (with no-log))\n\
         ({fork} process-fork)\n\
         (allow process-exec (literal (param \"PROGRAM\")))\n\
         (allow file-read* file-map-executable\n\
         \x20   (literal (param \"PROGRAM\")) (literal \"/usr/lib/dyld\") (literal \"/\"))\n\
         (allow file-read* file-write-data file-write-create file-write-unlink file-write-mode\n\
         \x20   (subpath (param \"WORK\")))\n\
         (allow sysctl-read)\n\
         (allow file-read-metadata (literal \"/etc\"))\n\
         (allow process-exec (literal \"{arg0}\"))\n\
         (allow file-read* file-map-executable (literal \"{arg0}\"))\n"
    );
    if policy.is_system_codex() {
        // 持久 CODEX_HOME 独立于临时 HOME 和工作区。临时会话没有这条授权。
        if policy.has_shared_home() {
            let state = escape_sbpl_literal(policy.codex_home());
            profile.push_str(&format!(
                "(allow file-read* file-write-data file-write-create file-write-unlink file-write-mode (subpath \"{state}\"))\n\
                 (allow file-read* file-write-data (literal \"/dev/null\"))\n\
                 (allow file-read-metadata (literal \"/dev\") (literal \"/dev/fd\") (literal \"/private\") (literal \"/private/etc\") (literal \"/bin\") (literal \"/usr\") (literal \"/usr/bin\"))\n"
            ));
            for exe in [
                "/bin/zsh",
                "/bin/bash",
                "/bin/sh",
                "/bin/cat",
                "/bin/ls",
                "/bin/mkdir",
                "/bin/mv",
                "/bin/rm",
                "/bin/cp",
                "/usr/bin/grep",
                "/usr/bin/find",
                "/usr/bin/head",
                "/usr/bin/tail",
                "/usr/bin/sed",
                "/usr/bin/sort",
                "/usr/bin/wc",
                "/usr/bin/awk",
                "/usr/bin/printf",
            ]
            .into_iter()
            .map(Path::new)
            .chain(memory_git())
            {
                let path = escape_sbpl_literal(exe);
                profile.push_str(&format!(
                    "(allow process-exec file-read* file-map-executable (literal \"{path}\"))\n"
                ));
            }
        }
        // 官方版通过 cfprefsd 执行受管配置检查。仅开放该服务和其只读共享内存。
        profile.push_str(
            "(allow mach-lookup (global-name \"com.apple.cfprefsd.agent\") (global-name \"com.apple.cfprefsd.daemon\"))\n\
             (allow ipc-posix-shm-read-data (ipc-posix-name-regex #\"^apple[.]cfprefs[.]\"))\n",
        );
        // ReadOnlySeatbelt 仅允许读取已授权的非保护工作区目录，严格禁止写入与跨目录访问。
        if policy.isolation_mode() == LaunchIsolationMode::ReadOnlySeatbelt {
            if let Some(ro_root) = policy.read_only_workspace_root() {
                let escaped = escape_sbpl_literal(ro_root);
                profile.push_str(&format!("(allow file-read* (subpath \"{escaped}\"))\n"));
            }
        }
    }

    // Codex 启动对 CODEX_HOME 与暂存可执行路径做 realpath 需 stat 祖先目录链；仅放行元数据，内容枚举仍拒。
    let mut seen_ancestors = HashSet::new();
    for ancestor in ancestor_chain(policy.work())
        .into_iter()
        .chain(policy.thread_cwd.ancestors().map(Path::to_path_buf))
        .chain(ancestor_chain(policy.codex_home()))
        .chain(ancestor_chain(program_path))
        .chain(
            memory_git()
                .filter(|_| policy.has_shared_home())
                .into_iter()
                .flat_map(ancestor_chain),
        )
    {
        if seen_ancestors.insert(ancestor.clone()) {
            let escaped = escape_sbpl_literal(&ancestor);
            profile.push_str(&format!(
                "(allow file-read-metadata (literal \"{escaped}\"))\n"
            ));
        }
    }

    // macOS Seatbelt 网络规则仅接受 `localhost`/`*` 主机名（数字 IP 如 `127.0.0.1` 会报语法错
    // 退出码 65）；因此按「精确网关端口 + localhost」放行并显式 deny 全部 ip6 出站，
    // 在内核层把允许目标唯一锁定到 IPv4 `127.0.0.1:<port>`。
    let port = policy.gateway_endpoint().port();
    profile.push_str(&format!(
        "(allow network-outbound (remote ip \"localhost:{port}\"))\n\
         (deny network-outbound (remote ip6 \"*:*\"))\n"
    ));
    profile
}

#[cfg(test)]
pub(crate) fn seatbelt_profile(policy: &SidecarLaunchPolicy) -> String {
    seatbelt_profile_for_program(policy, policy.program())
}

/// 构造受控 `codex-app-server` 启动命令：`NativeDirect` 直启暂存二进制，其余模式走外层 Seatbelt。
pub(crate) fn spawn_command(
    policy: &SidecarLaunchPolicy,
    program_path: &Path,
    env: Vec<(OsString, OsString)>,
) -> Result<Command, RuntimeError> {
    super::validate_safe_path(program_path)?;
    let mut command = if policy.isolation_mode() == LaunchIsolationMode::NativeDirect {
        if !policy.is_system_codex()
            || !policy.has_shared_home()
            || (!policy.is_trusted_native_direct() && policy.authorized_writable_roots().is_empty())
        {
            return Err(RuntimeError::LaunchFailed);
        }
        Command::new(program_path)
    } else {
        if (policy.isolation_mode() == LaunchIsolationMode::ReadOnlySeatbelt
            && (!policy.is_system_codex()
                || !policy.has_shared_home()
                || !policy.authorized_writable_roots().is_empty()))
            || !Path::new(SANDBOX_EXEC).is_file()
        {
            return Err(RuntimeError::LaunchFailed);
        }
        let mut cmd = Command::new(SANDBOX_EXEC);
        cmd.args([
            "-D",
            &format!("PROGRAM={}", program_path.display()),
            "-D",
            &format!("WORK={}", policy.work().display()),
            "-p",
            &seatbelt_profile_for_program(policy, program_path),
            "--",
        ]);
        cmd.arg(program_path);
        cmd
    };
    if policy.is_system_codex() {
        command.args(["app-server", "--listen", "stdio://", "--strict-config"]);
        command.args(policy.cli_override_args());
    }
    command.env_clear();
    for (key, value) in env {
        command.env(key, value);
    }
    command.current_dir(if policy.is_trusted_native_direct() {
        policy.thread_cwd()
    } else {
        policy.tmp()
    });
    Ok(command)
}

/// 受检进程表全量扫描：收集存活锚点、全部存活 `known` 成员、存活同 PGID 成员及其后代树。
/// 任一 `uid_pids` 截断/失败、`bsdinfo` 未知、三态身份 `Unknown`、`MAX_TREE_NODES` 溢出，
/// 或非禁 fork 沙箱下的锚点 PID 复用，均 fail-closed 返回 `Err(RuntimeError::ReclaimUnconfirmed)`。
fn checked_scan_survivors(
    scanner: &dyn ProcessScanner,
    anchor: ProcessIdentity,
    known: &[ProcessIdentity],
    fork_denied_by_sandbox: bool,
) -> Result<Vec<ProcessIdentity>, RuntimeError> {
    match scanner.bsdinfo(anchor.pid) {
        Ok(Some(info)) if info.started_at != anchor.started_at => {
            if !fork_denied_by_sandbox {
                return Err(RuntimeError::ReclaimUnconfirmed);
            }
        }
        Ok(Some(_)) | Ok(None) => {}
        Err(_) => return Err(RuntimeError::ReclaimUnconfirmed),
    }

    let current_pid = i32::try_from(std::process::id()).unwrap_or(-1);
    let pids = scanner
        .uid_pids()
        .map_err(|_| RuntimeError::ReclaimUnconfirmed)?;

    let mut children_by_ppid: HashMap<i32, Vec<ProcBsdSummary>> = HashMap::new();
    let mut pgid_members: Vec<ProcBsdSummary> = Vec::new();

    for pid in pids {
        if pid <= 0 {
            continue;
        }
        match scanner.bsdinfo(pid) {
            Ok(Some(info)) => {
                children_by_ppid.entry(info.ppid).or_default().push(info);
                let is_reused_anchor =
                    info.pid == anchor.pid && info.started_at != anchor.started_at;
                if info.pgid == anchor.pid
                    && info.started_at >= anchor.started_at
                    && !is_reused_anchor
                    && info.pid != current_pid
                {
                    pgid_members.push(info);
                }
            }
            Ok(None) => {}
            Err(_) => return Err(RuntimeError::ReclaimUnconfirmed),
        }
    }

    let mut stack: Vec<ProcessIdentity> = Vec::new();
    let mut push_seed = |id: ProcessIdentity| {
        if !stack.contains(&id) {
            stack.push(id);
        }
    };

    match scanner.identity_status(anchor) {
        IdentityStatus::Alive => push_seed(anchor),
        IdentityStatus::Exited => {}
        IdentityStatus::Unknown => return Err(RuntimeError::ReclaimUnconfirmed),
    }
    for &id in known {
        match scanner.identity_status(id) {
            IdentityStatus::Alive => push_seed(id),
            IdentityStatus::Exited => {}
            IdentityStatus::Unknown => return Err(RuntimeError::ReclaimUnconfirmed),
        }
    }
    for info in pgid_members {
        push_seed(ProcessIdentity {
            pid: info.pid,
            started_at: info.started_at,
        });
    }

    let mut out = Vec::new();
    let mut visited: HashSet<i32> = HashSet::new();
    while let Some(id) = stack.pop() {
        if !visited.insert(id.pid) {
            continue;
        }
        if out.len() >= MAX_TREE_NODES {
            return Err(RuntimeError::ReclaimUnconfirmed);
        }
        out.push(id);
        if let Some(children) = children_by_ppid.get(&id.pid) {
            for child_info in children {
                if child_info.pid == current_pid {
                    continue;
                }
                if !visited.contains(&child_info.pid) {
                    stack.push(ProcessIdentity {
                        pid: child_info.pid,
                        started_at: child_info.started_at,
                    });
                }
            }
        }
    }

    Ok(out)
}

/// 受检初始进程树采样。
pub(crate) fn tree_identities_checked(
    anchor: ProcessIdentity,
    fork_denied_by_sandbox: bool,
) -> Result<Vec<ProcessIdentity>, RuntimeError> {
    checked_scan_survivors(&OsProcessScanner, anchor, &[anchor], fork_denied_by_sandbox)
}

/// 单遍扫描收集锚点及其后代（仅测试辅助观测用）。
#[cfg(test)]
pub(crate) fn tree_identities(anchor_pid: i32) -> Vec<ProcessIdentity> {
    let started_at = identity_started_at(anchor_pid);
    if started_at == 0 {
        return Vec::new();
    }
    let anchor = ProcessIdentity {
        pid: anchor_pid,
        started_at,
    };
    checked_scan_survivors(&OsProcessScanner, anchor, &[anchor], false).unwrap_or_default()
}

/// 仅在锚点三态身份明确为 `Alive` 时向其进程组发信号；`Unknown` 零发信并 fail-closed。
fn signal_process_group_with(
    scanner: &dyn ProcessScanner,
    anchor: ProcessIdentity,
    signal: libc::c_int,
) -> Result<(), RuntimeError> {
    match scanner.identity_status(anchor) {
        IdentityStatus::Alive => scanner.kill_pgid(anchor.pid, signal),
        IdentityStatus::Exited => Ok(()),
        IdentityStatus::Unknown => Err(RuntimeError::ReclaimUnconfirmed),
    }
}

/// 仅在个体三态身份明确为 `Alive` 时单发信号；`Unknown` 零发信并 fail-closed。
fn signal_identity_with(
    scanner: &dyn ProcessScanner,
    identity: ProcessIdentity,
    signal: libc::c_int,
) -> Result<(), RuntimeError> {
    match scanner.identity_status(identity) {
        IdentityStatus::Alive => scanner.kill_pid(identity.pid, signal),
        IdentityStatus::Exited => Ok(()),
        IdentityStatus::Unknown => Err(RuntimeError::ReclaimUnconfirmed),
    }
}

#[cfg(test)]
fn signal_process_group(anchor: ProcessIdentity, signal: libc::c_int) -> Result<(), RuntimeError> {
    signal_process_group_with(&OsProcessScanner, anchor, signal)
}

#[cfg(test)]
fn signal_identity(identity: ProcessIdentity, signal: libc::c_int) -> Result<(), RuntimeError> {
    signal_identity_with(&OsProcessScanner, identity, signal)
}

fn merge_live_trees_checked(
    scanner: &dyn ProcessScanner,
    known: &mut Vec<ProcessIdentity>,
    anchor: ProcessIdentity,
    fork_denied_by_sandbox: bool,
) -> Result<Vec<ProcessIdentity>, RuntimeError> {
    let survivors = checked_scan_survivors(scanner, anchor, known, fork_denied_by_sandbox)?;
    for &id in &survivors {
        if !known.contains(&id) {
            known.push(id);
        }
    }
    Ok(survivors)
}

fn all_known_exited(
    scanner: &dyn ProcessScanner,
    known: &[ProcessIdentity],
) -> Result<bool, RuntimeError> {
    for &id in known {
        match scanner.identity_status(id) {
            IdentityStatus::Exited => {}
            IdentityStatus::Alive => return Ok(false),
            IdentityStatus::Unknown => return Err(RuntimeError::ReclaimUnconfirmed),
        }
    }
    Ok(true)
}

/// 轮询哨兵管道是否到达 EOF：遇到 `SentinelState::Error`（例如子进程恶意/异常写入哨兵管道）
/// 时锁存 `*sentinel_failed = true` 并返回 `false`，绝不在发送 `SIGTERM`/`SIGKILL` 前提前中止回收，
/// 确保 rogue 子进程仍被完整杀死并回收后再 fail-closed 返回 `ReclaimUnconfirmed`。
fn poll_sentinel_tracked(
    sentinel_read: Option<&SentinelReadEnd>,
    sentinel_failed: &mut bool,
) -> bool {
    if *sentinel_failed {
        return false;
    }
    let Some(fd) = sentinel_read else {
        return true;
    };
    match poll_sentinel_eof(fd.as_raw_fd()) {
        SentinelState::Eof => true,
        SentinelState::Open => false,
        SentinelState::Error => {
            *sentinel_failed = true;
            false
        }
    }
}

/// 只有在同时满足全部四项证明且哨兵管道无异常时才返回 `Ok(true)`：
/// 1. `child_reaped == true`；
/// 2. 继承哨兵管道已观察到 EOF（且未曾出现协议异常/读错）；
/// 3. 所有 `known` 身份均明确为 `IdentityStatus::Exited`（绝非 `Unknown`）；
/// 4. 最终完整受检扫描确认零存活后代与同 PGID 残留成员。
fn verify_fully_reclaimed(
    scanner: &dyn ProcessScanner,
    anchor: ProcessIdentity,
    known: &mut Vec<ProcessIdentity>,
    child_reaped: bool,
    sentinel_read: Option<&SentinelReadEnd>,
    sentinel_failed: &mut bool,
    fork_denied_by_sandbox: bool,
) -> Result<bool, RuntimeError> {
    if !child_reaped {
        return Ok(false);
    }
    if !poll_sentinel_tracked(sentinel_read, sentinel_failed) {
        return Ok(false);
    }
    if !all_known_exited(scanner, known)? {
        return Ok(false);
    }
    let survivors = merge_live_trees_checked(scanner, known, anchor, fork_denied_by_sandbox)?;
    Ok(survivors.is_empty() && !*sentinel_failed)
}

async fn reclaim_tree_with(
    scanner: &dyn ProcessScanner,
    anchor: ProcessIdentity,
    known: &mut Vec<ProcessIdentity>,
    child: &mut Child,
    sentinel_read: Option<&SentinelReadEnd>,
    fork_denied_by_sandbox: bool,
    timeouts: ReclaimTimeouts,
) -> Result<(), RuntimeError> {
    let mut sentinel_failed = false;
    if reclaim_tree_attempt(
        scanner,
        anchor,
        known,
        child,
        sentinel_read,
        fork_denied_by_sandbox,
        timeouts,
        &mut sentinel_failed,
    )
    .await
    .is_ok()
    {
        return Ok(());
    }

    // 进程表不可靠时，Child 仍精确指向宿主自己的未回收子进程。
    // start_kill 不利用未知的 PID/PGID 列表，并在 Child 已被 wait 回收后安全空转。
    reap_direct_child(child, timeouts.sigkill_reap).await?;

    // 在仍持有已知身份、哨兵和 Child 的同一任务中，有限重试瞬时失效的树证明。
    let deadline = Instant::now() + timeouts.sigkill_reap;
    loop {
        if verify_fully_reclaimed(
            scanner,
            anchor,
            known,
            true,
            sentinel_read,
            &mut sentinel_failed,
            fork_denied_by_sandbox,
        )
        .is_ok_and(|verified| verified)
        {
            return Ok(());
        }
        if sentinel_failed || Instant::now() >= deadline {
            return Err(RuntimeError::ReclaimUnconfirmed);
        }
        if let Ok(survivors) =
            merge_live_trees_checked(scanner, known, anchor, fork_denied_by_sandbox)
        {
            for survivor in survivors {
                let _ = signal_identity_with(scanner, survivor, libc::SIGKILL);
            }
        }
        tokio::time::sleep(timeouts.poll_interval).await;
    }
}

async fn reap_direct_child(child: &mut Child, timeout: Duration) -> Result<(), RuntimeError> {
    if matches!(child.try_wait(), Ok(Some(_))) {
        return Ok(());
    }
    let _ = child.start_kill();
    match tokio::time::timeout(timeout, child.wait()).await {
        Ok(Ok(_)) => Ok(()),
        _ => Err(RuntimeError::ReclaimUnconfirmed),
    }
}

async fn reclaim_tree_attempt(
    scanner: &dyn ProcessScanner,
    anchor: ProcessIdentity,
    known: &mut Vec<ProcessIdentity>,
    child: &mut Child,
    sentinel_read: Option<&SentinelReadEnd>,
    fork_denied_by_sandbox: bool,
    timeouts: ReclaimTimeouts,
    sentinel_failed: &mut bool,
) -> Result<(), RuntimeError> {
    if !known.contains(&anchor) {
        known.push(anchor);
    }
    // 先做完整受检扫描：任何截断/失败/未知/溢出直接 fail-closed，发送零信号。
    merge_live_trees_checked(scanner, known, anchor, fork_denied_by_sandbox)?;
    if known.is_empty() {
        return Err(RuntimeError::ReclaimUnconfirmed);
    }

    let mut child_reaped = matches!(child.try_wait(), Ok(Some(_)));
    if !child_reaped {
        child_reaped = tokio::time::timeout(timeouts.eof_drain, child.wait())
            .await
            .ok()
            .and_then(Result::ok)
            .is_some();
    }

    merge_live_trees_checked(scanner, known, anchor, fork_denied_by_sandbox)?;
    if verify_fully_reclaimed(
        scanner,
        anchor,
        known,
        child_reaped,
        sentinel_read,
        sentinel_failed,
        fork_denied_by_sandbox,
    )? {
        return Ok(());
    }

    let mut signal_failed = false;

    // 阶段 1：优雅 SIGTERM + 有界轮询（同时覆盖原进程组、同 PGID 残留成员与 setsid 逃逸后代）。
    if !child_reaped && signal_process_group_with(scanner, anchor, libc::SIGTERM).is_err() {
        signal_failed = true;
    }
    for id in known.iter().copied() {
        if id != anchor && signal_identity_with(scanner, id, libc::SIGTERM).is_err() {
            signal_failed = true;
        }
    }

    let term_deadline = Instant::now() + timeouts.sigterm_grace;
    loop {
        if !child_reaped && matches!(child.try_wait(), Ok(Some(_))) {
            child_reaped = true;
        }
        let eof = poll_sentinel_tracked(sentinel_read, sentinel_failed);
        if child_reaped && all_known_exited(scanner, known)? {
            if eof
                && verify_fully_reclaimed(
                    scanner,
                    anchor,
                    known,
                    child_reaped,
                    sentinel_read,
                    sentinel_failed,
                    fork_denied_by_sandbox,
                )?
            {
                return if signal_failed || *sentinel_failed {
                    Err(RuntimeError::ReclaimUnconfirmed)
                } else {
                    Ok(())
                };
            }
            if *sentinel_failed {
                let survivors =
                    merge_live_trees_checked(scanner, known, anchor, fork_denied_by_sandbox)?;
                if survivors.is_empty() {
                    break;
                }
            }
        }
        if Instant::now() >= term_deadline {
            break;
        }
        tokio::time::sleep(timeouts.poll_interval).await;
    }

    // 阶段 2：升级 SIGKILL（从全部存活节点与同 PGID 二次受检采样，兜住后派生后代）。
    merge_live_trees_checked(scanner, known, anchor, fork_denied_by_sandbox)?;
    if !child_reaped {
        if signal_process_group_with(scanner, anchor, libc::SIGKILL).is_err() {
            signal_failed = true;
        }
        if signal_identity_with(scanner, anchor, libc::SIGKILL).is_err() {
            signal_failed = true;
        }
    }
    for id in known.iter().copied() {
        if id != anchor && signal_identity_with(scanner, id, libc::SIGKILL).is_err() {
            signal_failed = true;
        }
    }
    if !child_reaped {
        child_reaped = tokio::time::timeout(timeouts.sigkill_reap, child.wait())
            .await
            .ok()
            .and_then(Result::ok)
            .is_some();
        if !child_reaped {
            return Err(RuntimeError::ReclaimUnconfirmed);
        }
    }

    let kill_deadline = Instant::now() + timeouts.sigkill_reap;
    loop {
        let all_dead = all_known_exited(scanner, known)?;
        let eof = poll_sentinel_tracked(sentinel_read, sentinel_failed);
        if all_dead && eof {
            let survivors =
                merge_live_trees_checked(scanner, known, anchor, fork_denied_by_sandbox)?;
            if survivors.is_empty() {
                break;
            }
            for id in survivors {
                if signal_identity_with(scanner, id, libc::SIGKILL).is_err() {
                    signal_failed = true;
                }
            }
        } else {
            // 哨兵管道尚未 EOF 或已故障：重新受检扫描是否有新暴露的后代或同 PGID 成员并补发 SIGKILL。
            let survivors =
                merge_live_trees_checked(scanner, known, anchor, fork_denied_by_sandbox)?;
            if all_dead && survivors.is_empty() && *sentinel_failed {
                return Err(RuntimeError::ReclaimUnconfirmed);
            }
            for id in survivors {
                if signal_identity_with(scanner, id, libc::SIGKILL).is_err() {
                    signal_failed = true;
                }
            }
        }
        if Instant::now() >= kill_deadline {
            return Err(RuntimeError::ReclaimUnconfirmed);
        }
        tokio::time::sleep(timeouts.poll_interval).await;
    }

    if signal_failed || *sentinel_failed {
        return Err(RuntimeError::ReclaimUnconfirmed);
    }
    Ok(())
}

/// 有界回收完整进程树（生产入口）。
pub(crate) async fn reclaim_tree(
    anchor: ProcessIdentity,
    known: &mut Vec<ProcessIdentity>,
    child: &mut Child,
    sentinel_read: Option<&SentinelReadEnd>,
    fork_denied_by_sandbox: bool,
) -> Result<(), RuntimeError> {
    reclaim_tree_with(
        &OsProcessScanner,
        anchor,
        known,
        child,
        sentinel_read,
        fork_denied_by_sandbox,
        ReclaimTimeouts::DEFAULT,
    )
    .await
}

/// 带自定义超时预算的有界进程树回收（供 `DesktopShellTool` 强制 ≤ 3s 回收预算复用）。
pub(crate) async fn reclaim_tree_with_timeouts(
    anchor: ProcessIdentity,
    known: &mut Vec<ProcessIdentity>,
    child: &mut Child,
    sentinel_read: Option<&SentinelReadEnd>,
    fork_denied_by_sandbox: bool,
    timeouts: ReclaimTimeouts,
) -> Result<(), RuntimeError> {
    reclaim_tree_with(
        &OsProcessScanner,
        anchor,
        known,
        child,
        sentinel_read,
        fork_denied_by_sandbox,
        timeouts,
    )
    .await
}

/// 尚未采样到 `started_at` 锚点时的未核验子进程回收（例如同步 spawn 后在等待锚点前即被取消或子进程秒退）：
/// - 若此刻仍可读到 `pid` 的真实启动时间，直接升级走完整 `reclaim_tree`；
/// - 否则必须先杀死并回收直接子进程，再要求继承哨兵管道确认 EOF 才返回 `Ok(())`；任一未证或哨兵异常即 fail-closed 返回 `ReclaimUnconfirmed`。
pub(crate) async fn reclaim_unanchored(
    pid: Option<i32>,
    child: &mut Child,
    sentinel_read: Option<&SentinelReadEnd>,
    fork_denied_by_sandbox: bool,
) -> Result<(), RuntimeError> {
    if let Some(p) = pid.filter(|&p| p > 0) {
        let started_at = identity_started_at(p);
        if started_at != 0 {
            let anchor = ProcessIdentity { pid: p, started_at };
            let mut known = vec![anchor];
            return reclaim_tree(
                anchor,
                &mut known,
                child,
                sentinel_read,
                fork_denied_by_sandbox,
            )
            .await;
        }
    }

    reap_direct_child(child, SIGKILL_REAP_TIMEOUT).await?;
    if sentinel_read.is_none() {
        return Err(RuntimeError::ReclaimUnconfirmed);
    }

    let mut sentinel_failed = false;
    let deadline = Instant::now() + SIGKILL_REAP_TIMEOUT;
    loop {
        if poll_sentinel_tracked(sentinel_read, &mut sentinel_failed) {
            return Ok(());
        }
        if sentinel_failed || Instant::now() >= deadline {
            return Err(RuntimeError::ReclaimUnconfirmed);
        }
        tokio::time::sleep(REAP_POLL_INTERVAL).await;
    }
}

/// `Drop` 兜底的非阻塞强制清理（仅用于调用方未走 `stop()` 提前丢弃句柄时防孤儿泄漏）。
pub(crate) fn kill_best_effort(anchor: ProcessIdentity, known: &[ProcessIdentity]) {
    let mut targets = known.to_vec();
    if let Ok(survivors) = checked_scan_survivors(&OsProcessScanner, anchor, &targets, false) {
        for id in survivors {
            if !targets.contains(&id) {
                targets.push(id);
            }
        }
    }
    let _ = signal_process_group_with(&OsProcessScanner, anchor, libc::SIGKILL);
    let _ = signal_identity_with(&OsProcessScanner, anchor, libc::SIGKILL);
    for id in targets {
        if id != anchor {
            let _ = signal_identity_with(&OsProcessScanner, id, libc::SIGKILL);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
    use std::os::fd::AsRawFd;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::process::verified_exec::create_sentinel_pipe;

    fn attach_sentinel_pipe(cmd: &mut Command) -> (SentinelReadEnd, SentinelReadEnd) {
        let (read_fd, write_fd) = create_sentinel_pipe().expect("create sentinel pipe");
        let write_raw = write_fd.as_raw_fd();
        unsafe {
            cmd.pre_exec(move || {
                if libc::fcntl(write_raw, libc::F_SETFD, 0) != 0 {
                    Err(std::io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }
        (read_fd, write_fd)
    }

    #[test]
    fn seatbelt_profile_denies_default_forbids_fork_and_pins_exact_ipv4_loopback_port_only() {
        let dir = tempfile::tempdir().unwrap();
        let binary = std::env::current_exe().unwrap();
        let endpoint = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 18942));
        let policy = SidecarLaunchPolicy::for_domain_for_test(
            &binary,
            dir.path(),
            endpoint,
            "kaya/deepseek-v4.1-flash",
        )
        .unwrap();

        let profile = seatbelt_profile(&policy);
        assert!(profile.contains("(version 1)"));
        assert!(profile.contains("(deny default (with no-log))"));
        assert!(profile.contains("(deny process-fork)"));
        assert!(profile.contains("(allow process-exec (literal (param \"PROGRAM\")))"));
        assert!(profile.contains("(literal \"/usr/lib/dyld\")"));
        assert!(profile.contains("(subpath (param \"WORK\"))"));
        assert!(profile.contains("(allow sysctl-read)"));
        assert!(profile.contains("(allow file-read-metadata (literal \"/etc\"))"));
        assert!(profile.contains("arg0-macos"));

        // 祖先目录链必须逐项生成 file-read-metadata（例如 `/private`）。
        assert!(profile.contains("(allow file-read-metadata (literal \"/\"))"));

        // 精确单端口回环放行 + 显式 IPv6 deny，绝不放行通配、外网或用户目录。
        assert_eq!(profile.matches("(allow network-outbound").count(), 1);
        assert!(profile.contains("(allow network-outbound (remote ip \"localhost:18942\"))"));
        assert_eq!(
            profile
                .matches("(deny network-outbound (remote ip6 \"*:*\"))")
                .count(),
            1
        );
        assert!(!profile.contains("localhost:*"));
        assert!(!profile.contains("(allow network-outbound (remote ip \"*"));
        assert!(!profile.contains("subpath \"/Users\""));
        assert!(!profile.contains("subpath \"/etc\""));

        // 真实 macOS sandbox-exec 必须成功编译并执行本 SBPL 轮廓。
        let status = std::process::Command::new(SANDBOX_EXEC)
            .arg("-D")
            .arg("PROGRAM=/usr/bin/true")
            .arg("-D")
            .arg(format!("WORK={}", policy.work().display()))
            .arg("-p")
            .arg(&profile)
            .arg("--")
            .arg("/usr/bin/true")
            .status()
            .expect("sandbox-exec must compile generated SBPL");
        assert!(
            status.success(),
            "generated SBPL profile must be accepted by macOS sandbox-exec"
        );

        // 真实 macOS sandbox-exec 下用未修改的生产 SBPL 验证 `(deny process-fork)` 在内核层拦截 fork()。
        // `/bin/dash` 为独立 Mach-O 二进制且仅链 `libSystem.B.dylib`，无额外 wrapper exec。
        let dash_profile = seatbelt_profile_for_program(&policy, Path::new("/bin/dash"));
        let fork_check = std::process::Command::new(SANDBOX_EXEC)
            .arg("-D")
            .arg("PROGRAM=/bin/dash")
            .arg("-D")
            .arg(format!("WORK={}", policy.work().display()))
            .arg("-p")
            .arg(&dash_profile)
            .arg("--")
            .arg("/bin/dash")
            .arg("-c")
            .arg("printf 'READY\\n'; ( : ); printf 'FORK_ALLOWED\\n'")
            .output()
            .expect("sandbox-exec dash fork check must execute");
        let fork_stdout = String::from_utf8_lossy(&fork_check.stdout);
        let fork_stderr = String::from_utf8_lossy(&fork_check.stderr);
        assert!(
            !fork_check.status.success(),
            "fork() must be denied inside production sidecar Seatbelt profile (stdout={fork_stdout:?}, stderr={fork_stderr:?})"
        );
        assert!(
            fork_stdout.contains("READY"),
            "dash must start cleanly inside Seatbelt before fork attempt (stdout={fork_stdout:?}, stderr={fork_stderr:?})"
        );
        assert!(
            !fork_stdout.contains("FORK_ALLOWED"),
            "subshell fork must not succeed under (deny process-fork)"
        );
        assert!(
            fork_stderr.contains("Cannot fork"),
            "expected kernel fork denial from dash, got stderr={fork_stderr:?}"
        );
    }

    #[test]
    fn signal_identity_refuses_mismatched_start_time() {
        // 用当前进程 PID 搭配伪造的 started_at，必须静默跳过（零信号），不能误杀当前测试进程。
        let me = i32::try_from(std::process::id()).unwrap();
        let real_start = identity_started_at(me);
        assert_ne!(real_start, 0);
        let stale = ProcessIdentity {
            pid: me,
            started_at: real_start.wrapping_add(1),
        };
        assert!(!identity_alive(stale));
        assert_eq!(signal_identity(stale, libc::SIGKILL), Ok(()));
        assert_eq!(signal_process_group(stale, libc::SIGKILL), Ok(()));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn spawn_command_clears_ambient_env_keeps_empty_sidecar_argv_and_omits_token_from_argv() {
        use std::ffi::OsStr;

        use crate::chat_runtime::codex_launch::PROD_GATEWAY_TOKEN_ENV;
        use crate::gateway::consumer_capability::PROD_CAPABILITY_PREFIX;

        let dir = tempfile::tempdir().unwrap();
        let endpoint = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 18943));
        let policy = SidecarLaunchPolicy::for_domain_for_test(
            Path::new("/usr/bin/env"),
            dir.path(),
            endpoint,
            "kaya/deepseek-v4.1-flash",
        )
        .unwrap();
        let token = format!("{PROD_CAPABILITY_PREFIX}{}", "b".repeat(64));
        let env = policy.child_env(&token).unwrap();

        let mut cmd = spawn_command(&policy, policy.program(), env).unwrap();
        let std_cmd = cmd.as_std();
        assert_eq!(std_cmd.get_program(), OsStr::new(SANDBOX_EXEC));
        assert_eq!(std_cmd.get_current_dir(), Some(policy.tmp()));

        // argv 精确以 `["--", policy.program()]` 结尾，无额外 sidecar 参数且零 token 出现。
        let args: Vec<&OsStr> = std_cmd.get_args().collect();
        assert_eq!(args.len(), 8);
        assert_eq!(args[0], OsStr::new("-D"));
        assert_eq!(args[2], OsStr::new("-D"));
        assert_eq!(args[4], OsStr::new("-p"));
        assert_eq!(args[6], OsStr::new("--"));
        assert_eq!(args[7], policy.program().as_os_str());
        for arg in &args {
            let text = arg.to_string_lossy();
            assert!(!text.contains(&token), "token must never appear in argv");
            assert!(
                !text.contains(PROD_CAPABILITY_PREFIX),
                "capability prefix must never appear in argv"
            );
        }

        // get_envs 仅包含 5 个白名单变量（配合 env_clear 彻底剥离宿主环境）。
        let configured_envs: Vec<(String, Option<String>)> = std_cmd
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|val| val.to_string_lossy().into_owned()),
                )
            })
            .collect();
        assert_eq!(configured_envs.len(), 5);
        assert!(configured_envs.iter().all(|(_, v)| v.is_some()));
        let mut configured_keys: Vec<&str> =
            configured_envs.iter().map(|(k, _)| k.as_str()).collect();
        configured_keys.sort_unstable();
        assert_eq!(
            configured_keys,
            vec![
                "CODEX_HOME",
                "HOME",
                PROD_GATEWAY_TOKEN_ENV,
                "PATH",
                "TMPDIR",
            ]
        );

        // 在真实 macOS sandbox-exec 中执行 `/usr/bin/env`，验证子进程实际只收到这 5 个变量，
        // 绝不继承宿主 `USER` / `CARGO` / 原 `HOME` 等 ambient 环境。
        let output = cmd
            .output()
            .await
            .expect("spawn_command must run /usr/bin/env under sandbox-exec");
        assert!(
            output.status.success(),
            "sandboxed /usr/bin/env exited with {:?}",
            output.status
        );
        let stdout = String::from_utf8(output.stdout).unwrap();
        let mut observed: HashMap<String, String> = HashMap::new();
        for line in stdout.lines() {
            if let Some((k, v)) = line.split_once('=') {
                observed.insert(k.to_string(), v.to_string());
            }
        }
        let expected_home = policy.work().join("home").to_string_lossy().into_owned();
        assert_eq!(
            observed.len(),
            5,
            "sandboxed child must inherit zero ambient env vars: {:?}",
            observed.keys().collect::<Vec<_>>()
        );
        assert_eq!(observed.get("HOME"), Some(&expected_home));
        assert_eq!(
            observed.get("CODEX_HOME"),
            Some(&policy.codex_home().to_string_lossy().into_owned())
        );
        assert_eq!(
            observed.get("TMPDIR"),
            Some(&policy.tmp().to_string_lossy().into_owned())
        );
        assert_eq!(
            observed.get("PATH").map(String::as_str),
            Some("/usr/bin:/bin:/usr/sbin:/sbin")
        );
        assert_eq!(observed.get(PROD_GATEWAY_TOKEN_ENV), Some(&token));
        // 宿主 ambient 变量必须彻底消失。
        for ambient in [
            "USER",
            "SHELL",
            "OPENAI_API_KEY",
            "HTTP_PROXY",
            "HTTPS_PROXY",
        ] {
            assert!(
                !observed.contains_key(ambient),
                "ambient env {ambient} leaked into sandboxed child"
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn reclaim_tree_discovers_and_sigkills_grandchild_spawned_by_setsid_descendant_after_anchor_exits(
    ) {
        // 构造极端逃逸场景：
        // 1. anchor 派生一个 `setsid()` 且忽略 SIGTERM 的子进程，随后 anchor 在短延迟后自行退出；
        // 2. 该 `setsid` 子进程在收到 SIGTERM 时再 fork 一个忽略 SIGTERM 的孙进程 `/bin/sleep 60`；
        // 验证 `reclaim_tree` 的 Stage 2 会从存活 `setsid` 节点重扫后代并全部 SIGKILL，且同步写回 `known`。
        let mut cmd = Command::new("/usr/bin/perl");
        cmd.arg("-MPOSIX=setsid").arg("-e").arg(
            "my $p = fork(); \
             if (defined($p) && $p == 0) { \
               setsid(); \
               my $spawned = 0; \
               $SIG{TERM} = sub { \
                 return if $spawned++; \
                 my $g = fork(); \
                 if (defined($g) && $g == 0) { $SIG{TERM} = 'IGNORE'; exec('/bin/sleep', '60'); exit 1; } \
               }; \
               while (1) { select(undef, undef, undef, 60); } \
             } \
             select(undef, undef, undef, 0.2); \
             exit 0;",
        );
        cmd.stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        cmd.process_group(0);
        let (sentinel_read, sentinel_write) = attach_sentinel_pipe(&mut cmd);

        let mut child = cmd.spawn().expect("spawn setsid grandchild escape harness");
        drop(sentinel_write);
        let anchor_pid = i32::try_from(child.id().unwrap()).unwrap();
        let mut anchor_start = 0;
        for _ in 0..40 {
            anchor_start = identity_started_at(anchor_pid);
            if anchor_start != 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_ne!(anchor_start, 0);
        let anchor = ProcessIdentity {
            pid: anchor_pid,
            started_at: anchor_start,
        };

        // 在 anchor 退出前采样到 `setsid` 子进程。
        let mut known = Vec::new();
        for _ in 0..20 {
            known = tree_identities(anchor_pid);
            if known.len() >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            known.len() >= 2,
            "must capture setsid child before anchor exits"
        );
        let initial_len = known.len();

        // 等待 anchor 自行退出后再进入 reclaim_tree，迫使 Stage 2 从存活 setsid 节点重扫新 fork 的孙进程。
        let _ = child.wait().await;
        assert!(!identity_alive(anchor));

        reclaim_tree(anchor, &mut known, &mut child, Some(&sentinel_read), false)
            .await
            .expect("reclaim_tree must reap setsid child and its late-forked grandchild");

        assert!(
            known.len() > initial_len,
            "Stage 2 multi-root rescan must discover and record the grandchild spawned during SIGTERM"
        );
        for id in &known {
            assert!(
                !identity_alive(*id),
                "every recorded identity (including late-forked grandchild) must be dead"
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn reclaim_tree_discovers_same_pgid_child_forked_after_initial_snapshot_and_anchor_exit()
    {
        // anchor 在初始快照之后才 fork 同 PGID 子进程（且忽略 SIGTERM），然后 anchor 自己退出。
        // 初始 known 只有 [anchor]，reclaim_tree 必须经同 PGID 扫描发现并杀死子进程。
        let mut cmd = Command::new("/usr/bin/perl");
        cmd.arg("-e").arg(
            "select(undef, undef, undef, 0.15); \
             my $p = fork(); \
             if (defined($p) && $p == 0) { \
               $SIG{TERM} = 'IGNORE'; \
               exec('/bin/sleep', '60'); \
               exit 1; \
             } \
             exit 0;",
        );
        cmd.stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        cmd.process_group(0);
        let (sentinel_read, sentinel_write) = attach_sentinel_pipe(&mut cmd);

        let mut child = cmd.spawn().expect("spawn late same-pgid child harness");
        drop(sentinel_write);
        let anchor_pid = i32::try_from(child.id().unwrap()).unwrap();
        let mut anchor_start = 0;
        for _ in 0..40 {
            anchor_start = identity_started_at(anchor_pid);
            if anchor_start != 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_ne!(anchor_start, 0);
        let anchor = ProcessIdentity {
            pid: anchor_pid,
            started_at: anchor_start,
        };
        // 初始快照只记录了 anchor，未观察到稍后才 fork 的同 PGID 子进程。
        let mut known = vec![anchor];

        // 等待 anchor 自行退出（子进程留在同 PGID 且持有哨兵写端）。
        let _ = child.wait().await;
        assert!(!identity_alive(anchor));
        assert_eq!(
            poll_sentinel_eof(sentinel_read.as_raw_fd()),
            SentinelState::Open
        );

        reclaim_tree(anchor, &mut known, &mut child, Some(&sentinel_read), false)
            .await
            .expect(
                "reclaim_tree must discover and kill unobserved same-PGID child after anchor exit",
            );

        assert!(
            known.len() >= 2,
            "same-PGID survivor must be discovered and added to known"
        );
        for id in &known {
            assert!(
                !identity_alive(*id),
                "discovered same-PGID child must be dead"
            );
        }
        assert_eq!(
            poll_sentinel_eof(sentinel_read.as_raw_fd()),
            SentinelState::Eof
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn reclaim_tree_fails_closed_on_truncated_unknown_node_cap_and_non_eof_sentinel() {
        enum FaultMode {
            Truncated,
            OnceTruncated,
            UnknownIdentity,
            OverflowNodes,
        }

        struct FaultScanner {
            mode: FaultMode,
            signals_sent: AtomicUsize,
            scans: AtomicUsize,
        }

        impl ProcessScanner for FaultScanner {
            fn uid_pids(&self) -> Result<Vec<i32>, ProcessScanError> {
                match self.mode {
                    FaultMode::Truncated => Err(ProcessScanError::Truncated),
                    FaultMode::OnceTruncated if self.scans.fetch_add(1, Ordering::SeqCst) == 0 => {
                        Err(ProcessScanError::Truncated)
                    }
                    FaultMode::OnceTruncated => Ok(Vec::new()),
                    FaultMode::UnknownIdentity => Ok(vec![50001]),
                    FaultMode::OverflowNodes => {
                        Ok((100_000..100_000 + (MAX_TREE_NODES as i32) + 5).collect())
                    }
                }
            }

            fn bsdinfo(&self, pid: i32) -> Result<Option<ProcBsdSummary>, ProcessScanError> {
                match self.mode {
                    FaultMode::Truncated | FaultMode::OnceTruncated => Ok(None),
                    FaultMode::UnknownIdentity => Err(ProcessScanError::IdentityUnknown),
                    FaultMode::OverflowNodes => {
                        if pid == 100_000 {
                            Ok(Some(ProcBsdSummary {
                                pid,
                                ppid: 1,
                                pgid: 100_000,
                                started_at: 10,
                            }))
                        } else if pid > 100_000 {
                            Ok(Some(ProcBsdSummary {
                                pid,
                                ppid: 100_000,
                                pgid: 100_000,
                                started_at: 11,
                            }))
                        } else {
                            Ok(None)
                        }
                    }
                }
            }

            fn identity_status(&self, identity: ProcessIdentity) -> IdentityStatus {
                match self.mode {
                    FaultMode::UnknownIdentity => IdentityStatus::Unknown,
                    FaultMode::Truncated | FaultMode::OnceTruncated => IdentityStatus::Exited,
                    FaultMode::OverflowNodes => {
                        if identity.pid >= 100_000 {
                            IdentityStatus::Alive
                        } else {
                            IdentityStatus::Exited
                        }
                    }
                }
            }

            fn kill_pid(&self, _pid: i32, _signal: libc::c_int) -> Result<(), RuntimeError> {
                self.signals_sent.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }

            fn kill_pgid(&self, _pgid: i32, _signal: libc::c_int) -> Result<(), RuntimeError> {
                self.signals_sent.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        }

        let fast = ReclaimTimeouts {
            eof_drain: Duration::from_millis(50),
            sigterm_grace: Duration::from_millis(60),
            sigkill_reap: Duration::from_millis(250),
            poll_interval: Duration::from_millis(10),
        };

        // 1. Truncated / Unknown / MAX_TREE_NODES overflow 均返回 ReclaimUnconfirmed 且零发信。
        for (mode, anchor) in [
            (
                FaultMode::Truncated,
                ProcessIdentity {
                    pid: 50001,
                    started_at: 10,
                },
            ),
            (
                FaultMode::UnknownIdentity,
                ProcessIdentity {
                    pid: 50001,
                    started_at: 10,
                },
            ),
            (
                FaultMode::OverflowNodes,
                ProcessIdentity {
                    pid: 100_000,
                    started_at: 10,
                },
            ),
        ] {
            let scanner = FaultScanner {
                mode,
                signals_sent: AtomicUsize::new(0),
                scans: AtomicUsize::new(0),
            };
            let mut child = Command::new("/bin/sleep")
                .arg("30")
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            assert!(child.try_wait().unwrap().is_none());
            let mut known = vec![anchor];
            let err =
                reclaim_tree_with(&scanner, anchor, &mut known, &mut child, None, false, fast)
                    .await
                    .expect_err("injected scan fault must fail closed");
            assert_eq!(err, RuntimeError::ReclaimUnconfirmed);
            assert!(
                child.try_wait().unwrap().is_some(),
                "direct child must be reaped"
            );
            assert_eq!(
                scanner.signals_sent.load(Ordering::SeqCst),
                0,
                "faulted scan must send zero signals"
            );
        }

        let scanner = FaultScanner {
            mode: FaultMode::OnceTruncated,
            signals_sent: AtomicUsize::new(0),
            scans: AtomicUsize::new(0),
        };
        let mut child = Command::new("/bin/sleep")
            .arg("30")
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let anchor = ProcessIdentity {
            pid: i32::try_from(child.id().unwrap()).unwrap(),
            started_at: 1,
        };
        let mut known = vec![anchor];
        reclaim_tree_with(&scanner, anchor, &mut known, &mut child, None, false, fast)
            .await
            .unwrap();
        assert!(child.try_wait().unwrap().is_some());
        assert!(scanner.scans.load(Ordering::SeqCst) > 1);
        assert_eq!(scanner.signals_sent.load(Ordering::SeqCst), 0);

        // 2. 哨兵管道未观察到 EOF（写端仍被某进程持有）→ ReclaimUnconfirmed。
        let (sentinel_read, _held_write) = create_sentinel_pipe().unwrap();
        let mut child = Command::new("/usr/bin/true").spawn().unwrap();
        let pid = i32::try_from(child.id().unwrap()).unwrap();
        let _ = child.wait().await;
        let anchor = ProcessIdentity { pid, started_at: 1 };
        let mut known = vec![anchor];
        let err = reclaim_tree_with(
            &OsProcessScanner,
            anchor,
            &mut known,
            &mut child,
            Some(&sentinel_read),
            true,
            fast,
        )
        .await
        .expect_err("non-EOF sentinel pipe must fail closed");
        assert_eq!(err, RuntimeError::ReclaimUnconfirmed);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn fake_scanner_identity_status_unknown_propagates_reclaim_unconfirmed_everywhere() {
        // #14 回归：即使 bsdinfo 返回 Ok(None)（或仅对已知成员查询三态身份返回 Unknown），
        // checked_scan_survivors、all_known_exited、signal_* 与 reclaim_tree_with 都必须严格
        // 返回 Err(RuntimeError::ReclaimUnconfirmed) 且零发信。
        struct UnknownStatusScanner {
            signals_sent: AtomicUsize,
        }

        impl ProcessScanner for UnknownStatusScanner {
            fn uid_pids(&self) -> Result<Vec<i32>, ProcessScanError> {
                Ok(Vec::new())
            }

            fn bsdinfo(&self, _pid: i32) -> Result<Option<ProcBsdSummary>, ProcessScanError> {
                Ok(None)
            }

            fn identity_status(&self, _identity: ProcessIdentity) -> IdentityStatus {
                IdentityStatus::Unknown
            }

            fn kill_pid(&self, _pid: i32, _signal: libc::c_int) -> Result<(), RuntimeError> {
                self.signals_sent.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }

            fn kill_pgid(&self, _pgid: i32, _signal: libc::c_int) -> Result<(), RuntimeError> {
                self.signals_sent.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        }

        let scanner = UnknownStatusScanner {
            signals_sent: AtomicUsize::new(0),
        };
        let anchor = ProcessIdentity {
            pid: 61001,
            started_at: 777,
        };
        let known_slice = [anchor];

        assert_eq!(
            checked_scan_survivors(&scanner, anchor, &known_slice, true),
            Err(RuntimeError::ReclaimUnconfirmed)
        );
        assert_eq!(
            all_known_exited(&scanner, &known_slice),
            Err(RuntimeError::ReclaimUnconfirmed)
        );
        assert_eq!(
            signal_process_group_with(&scanner, anchor, libc::SIGTERM),
            Err(RuntimeError::ReclaimUnconfirmed)
        );
        assert_eq!(
            signal_identity_with(&scanner, anchor, libc::SIGKILL),
            Err(RuntimeError::ReclaimUnconfirmed)
        );

        let fast = ReclaimTimeouts {
            eof_drain: Duration::from_millis(30),
            sigterm_grace: Duration::from_millis(30),
            sigkill_reap: Duration::from_millis(30),
            poll_interval: Duration::from_millis(10),
        };
        let mut child = Command::new("/usr/bin/true").spawn().unwrap();
        let _ = child.wait().await;
        let mut known = vec![anchor];
        assert_eq!(
            reclaim_tree_with(&scanner, anchor, &mut known, &mut child, None, true, fast).await,
            Err(RuntimeError::ReclaimUnconfirmed)
        );
        assert_eq!(
            scanner.signals_sent.load(Ordering::SeqCst),
            0,
            "IdentityStatus::Unknown must fail closed with zero signals"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn reclaim_tree_bounded_and_kills_child_continuously_writing_to_sentinel() {
        // 构造忽略 SIGTERM 且持续往继承哨兵管道写字节的 rogue 子进程：
        // 回收必须在有界时间内通过 SIGKILL 杀死并回收子进程，绝不陷入无界读循环或提前跳过杀进程，
        // 并在确认子进程已死后 fail-closed 返回 Err(RuntimeError::ReclaimUnconfirmed)。
        let mut cmd = Command::new("/usr/bin/perl");
        let (sentinel_read, sentinel_write) = attach_sentinel_pipe(&mut cmd);
        let write_raw = sentinel_write.as_raw_fd();
        cmd.arg("-e")
            .arg(
                "$SIG{TERM} = 'IGNORE'; \
                 open(my $fh, '>&=', $ARGV[0]) or die; \
                 my $buf = 'X' x 4096; \
                 while (1) { syswrite($fh, $buf); }",
            )
            .arg(write_raw.to_string());
        cmd.stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        cmd.process_group(0);

        let mut child = cmd.spawn().expect("spawn continuous sentinel-writer child");
        drop(sentinel_write);

        let anchor_pid = i32::try_from(child.id().unwrap()).unwrap();
        let mut anchor_start = 0;
        for _ in 0..40 {
            anchor_start = identity_started_at(anchor_pid);
            if anchor_start != 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_ne!(anchor_start, 0);
        let anchor = ProcessIdentity {
            pid: anchor_pid,
            started_at: anchor_start,
        };

        // 用 poll(POLLIN) 等待子进程确实已向哨兵管道写入字节（不消费数据，留给 reclaim_tree_with 观测）。
        let mut ready = false;
        for _ in 0..100 {
            let mut pfd = libc::pollfd {
                fd: sentinel_read.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let rc = unsafe { libc::poll(&mut pfd, 1, 10) };
            if rc > 0 && (pfd.revents & libc::POLLIN) != 0 {
                ready = true;
                break;
            }
        }
        assert!(
            ready,
            "rogue child must have written bytes into sentinel pipe"
        );
        assert!(identity_alive(anchor));

        let timeouts = ReclaimTimeouts {
            eof_drain: Duration::from_millis(60),
            sigterm_grace: Duration::from_millis(80),
            sigkill_reap: Duration::from_secs(2),
            poll_interval: Duration::from_millis(10),
        };
        let mut known = vec![anchor];
        let start = Instant::now();
        let res = reclaim_tree_with(
            &OsProcessScanner,
            anchor,
            &mut known,
            &mut child,
            Some(&sentinel_read),
            false,
            timeouts,
        )
        .await;
        let elapsed = start.elapsed();

        assert_eq!(
            res,
            Err(RuntimeError::ReclaimUnconfirmed),
            "sentinel write anomaly must fail closed"
        );
        assert!(
            !identity_alive(anchor),
            "rogue child continuously writing to sentinel pipe must still be killed and reaped"
        );
        assert!(
            elapsed < Duration::from_millis(1500),
            "reclaim_tree_with must finish well within bounded deadline without stalling kill_deadline, took {elapsed:?}"
        );
    }
}
