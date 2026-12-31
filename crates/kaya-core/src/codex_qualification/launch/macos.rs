//! macOS 平台支撑(Task 4 / Task 3 提取):Seatbelt 最小资源白面、进程树
//! 终止与 vnode 泄漏扫描;进程身份与 socket→PID 映射的 FFI 本体在
//! `crate::process::identity`(生产 consumer 准入共用),本模块只保留薄
//! 适配与 tree/vnode 既有行为 —— 不得出现第二套 socket 地址解码。
//!
//! SBPL 轮廓继承 `scripts/codex-schema-isolation.mjs` 已验收的最小白面
//! (deny default、PROGRAM、/usr/lib/dyld、literal `/`、WORK 子路径、sysctl-read),
//! 网络只允许精确端点——不整体放行 localhost;系统运行时资源与用户内容分离,
//! 不整体放行 HOME、/etc、/Users。

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::net::SocketAddr;
#[cfg(test)]
use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::Path;

use tokio::process::Command;

use super::super::ProbeError;
use super::{LaunchPolicy, ProcessIdentity, ScanIncompleteReason};
use crate::process::identity::{
    self as proc_identity, IdentityStatus, ProcBsdSummary, ProcessScanError,
};

pub(crate) use crate::process::identity::identity_started_at;
pub(crate) use crate::process::identity::macos::probe_identity;

const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";
/// 单次进程树扫描的节点上限：超限一律 fail-closed，绝不截断后假报干净。
const MAX_TREE_NODES: usize = 4096;
/// libproc.h 未随 libc crate 暴露的 flavor 常量(值取自 macOS SDK sys/proc_info.h)。
const PROC_PIDFDVNODEPATHINFO: libc::c_int = 2;

/// vnode_fdinfowithpath(sys/proc_info.h)。
#[repr(C)]
struct VnodeFdinfoWithPath {
    pfi: proc_identity::macos::ProcFileinfo,
    vi: proc_identity::macos::VnodeInfo,
    vip_path: [libc::c_char; 1024],
}

/// 转义 SBPL 字符串字面量（与 `codex_launch_macos.rs` 同口径）。
fn escape_sbpl_literal(path: &Path) -> String {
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

/// Seatbelt 轮廓：最小白面 + 可选显式 `(deny process-fork)` + 逐项证明的系统运行时资源 + 精确端点。
/// 端点从 LaunchPolicy 校验后的闭集取数值端口，无注入面。
/// `ProgramKind::Codex` 与非派生 helper 一律传 `deny_fork = true`；仅显式验证子/孙进程
/// 回收的 helper 动作（`Action::SpawnGrandchild*` / `SpawnOrphanSetsid*`）允许 `deny_fork = false`。
pub(crate) fn seatbelt_profile_for_program(
    policy: &LaunchPolicy,
    program_path: &Path,
    deny_fork: bool,
) -> String {
    // 基线继承 Task 1 已验收最小 SBPL；新增资源逐项证明（见下）。
    let arg0 = escape_sbpl_literal(&policy.codex_home().join("tmp").join("arg0-macos"));
    let fork_rule = if deny_fork {
        "(deny process-fork)\n"
    } else {
        ""
    };
    let mut profile = format!(
        "(version 1)\n\
         (deny default (with no-log))\n\
         {fork_rule}\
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
    // 逐项证明的新增资源（相对 Task 1 已验收最小白面）：
    // 1. file-write-mode@WORK：codex 启动在私有 CODEX_HOME/tmp 物化自身副本
    //    arg0-macos 后 chmod；只在私有存储内放开属性写。
    // 2. process-exec + file-map-executable 精确 literal arg0-macos：codex exec
    //    该私有副本；只允许这一个已验证路径，不允许执行 WORK 内任意文件。
    // 3. file-read-metadata literal /etc：codex 启动 stat /etc 目录本身
    //    （实测缺此则启动失败；只元数据，不读内容；/var、/Users、
    //    /System/Cryptexes/OS 实测非必需，保持拒绝）。
    // 4. WORK 与暂存 PROGRAM 祖先链 read-metadata（逐项去重生成）：codex 对 CODEX_HOME
    //    与暂存可执行路径做 realpath 需 stat 每个祖先目录；只放行元数据，内容枚举仍拒。
    let mut seen_ancestors = HashSet::new();
    for ancestor in ancestor_chain(policy.work())
        .into_iter()
        .chain(ancestor_chain(program_path))
    {
        if seen_ancestors.insert(ancestor.clone()) {
            let escaped = escape_sbpl_literal(&ancestor);
            profile.push_str(&format!(
                "(allow file-read-metadata (literal \"{escaped}\"))\n"
            ));
        }
    }
    for endpoint in policy.endpoints() {
        // 精确端点白面：SBPL 网络地址语法只接受 `localhost`/`*` 主机
        // （macOS Seatbelt 拒绝数字 IP），因此按「精确端口 + 仅回环主机」
        // 放行 —— 其它任何端口（v4 与 v6）都被拒；绝不放行整个 localhost。
        profile.push_str(&format!(
            "(allow network-outbound (remote ip \"localhost:{}\"))\n",
            endpoint.port()
        ));
    }
    if !policy.endpoints().is_empty() {
        // 显式 IPv6 出站拒绝：localhost 主机语法不区分协议族，
        // allow 会同时放行同端口 [::1]；deny 优先级高于 allow，
        // 把 v6 收敛回默认拒绝，只保留精确 IPv4 端点白面。
        profile.push_str("(deny network-outbound (remote ip6 \"*:*\"))\n");
    }
    profile
}

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn seatbelt_profile(policy: &LaunchPolicy, deny_fork: bool) -> String {
    seatbelt_profile_for_program(policy, policy.program(), deny_fork)
}

/// 路径的祖先目录链（不含路径本身）：用于生成逐项 read-metadata 白面。
fn ancestor_chain(path: &Path) -> Vec<std::path::PathBuf> {
    let mut chain = Vec::new();
    let mut cursor = path.parent();
    while let Some(dir) = cursor {
        chain.push(dir.to_path_buf());
        cursor = dir.parent();
    }
    chain.reverse();
    chain
}

/// 构造 spawn 命令：sandboxed=true 走 sandbox-exec 包装，否则直接 spawn `program_path`。
pub(crate) fn spawn_command(
    policy: &LaunchPolicy,
    program_path: &Path,
    argv: Vec<OsString>,
    env: Vec<(OsString, OsString)>,
    sandboxed: bool,
    deny_fork: bool,
) -> Result<Command, ProbeError> {
    let mut command = if sandboxed {
        if !Path::new(SANDBOX_EXEC).is_file() {
            return Err(ProbeError::IsolationUnsupported);
        }
        let Some(text) = program_path.to_str() else {
            return Err(ProbeError::PolicyPath);
        };
        if text.is_empty()
            || text.chars().any(char::is_control)
            || text.bytes().any(|b| matches!(b, b'"' | b'\\'))
        {
            return Err(ProbeError::PolicyPath);
        }
        let mut wrapped = Command::new(SANDBOX_EXEC);
        wrapped
            .arg("-D")
            .arg(format!("PROGRAM={}", program_path.display()));
        wrapped
            .arg("-D")
            .arg(format!("WORK={}", policy.work().display()));
        wrapped.arg("-p").arg(seatbelt_profile_for_program(
            policy,
            program_path,
            deny_fork,
        ));
        wrapped.arg("--");
        wrapped.arg(program_path);
        wrapped
    } else {
        Command::new(program_path)
    };
    wrapped_args(&mut command, argv);
    command.env_clear();
    for (key, value) in env {
        command.env(key, value);
    }
    // cwd 在私有存储内：落地相对路径不逃逸。
    command.current_dir(policy.tmp());
    Ok(command)
}

fn wrapped_args(command: &mut Command, argv: Vec<OsString>) {
    command.args(argv);
}

/// 纯函数单遍进程树展开（按 `ProcessIdentity` 精确匹配根身份，防 PID 复用误归属）：
/// - 任一根 `pid <= 0 || started_at == 0` → `Err(ReclaimUnconfirmed)`；
/// - `pids` 失败/截断 → `Err(ReclaimUnconfirmed)`；
/// - 任一存活 PID 或根的 `probe_pid` 返回 `Err(_)` → `Err(ReclaimUnconfirmed)`；
/// - 根已退出（`Ok(None)`）或 PID 已被不同 `started_at` 复用 → 跳过且绝不展开其子进程；
/// - 仅当 `summary.started_at == root.started_at` 时输出并展开 `child.started_at >= parent.started_at` 的后代，
///   按 `(pid, started_at)` 去重，节点超限 `max_nodes` 一律 fail-closed。
fn collect_tree_from_snapshot<F>(
    roots: &[ProcessIdentity],
    pids: Result<Vec<i32>, ProcessScanError>,
    mut probe_pid: F,
    max_nodes: usize,
) -> Result<Vec<ProcessIdentity>, ProbeError>
where
    F: FnMut(i32) -> Result<Option<ProcBsdSummary>, ProcessScanError>,
{
    if roots.is_empty() {
        return Ok(Vec::new());
    }
    for root in roots {
        if root.pid <= 0 || root.started_at == 0 {
            return Err(ProbeError::ReclaimUnconfirmed);
        }
    }
    let pids = pids.map_err(|_| ProbeError::ReclaimUnconfirmed)?;
    let mut by_pid: HashMap<i32, ProcBsdSummary> = HashMap::with_capacity(pids.len());
    let mut children_by_ppid: HashMap<i32, Vec<ProcBsdSummary>> = HashMap::new();
    for pid in pids {
        if pid <= 0 || by_pid.contains_key(&pid) {
            continue;
        }
        let Some(summary) = probe_pid(pid).map_err(|_| ProbeError::ReclaimUnconfirmed)? else {
            continue;
        };
        children_by_ppid
            .entry(summary.ppid)
            .or_default()
            .push(summary);
        by_pid.insert(pid, summary);
    }

    let mut stack: Vec<ProcBsdSummary> = Vec::new();
    for &root in roots {
        let summary = match by_pid.get(&root.pid).copied() {
            Some(summary) => Some(summary),
            None => probe_pid(root.pid).map_err(|_| ProbeError::ReclaimUnconfirmed)?,
        };
        let Some(summary) = summary else {
            continue;
        };
        if summary.started_at != root.started_at {
            // PID 已被新进程复用：严禁输出冒名进程或展开其子进程。
            continue;
        }
        stack.push(summary);
    }

    let mut out = Vec::new();
    let mut visited: HashSet<(i32, u64)> = HashSet::new();
    while let Some(parent) = stack.pop() {
        let key = (parent.pid, parent.started_at);
        if !visited.insert(key) {
            continue;
        }
        if out.len() >= max_nodes {
            return Err(ProbeError::ReclaimUnconfirmed);
        }
        out.push(ProcessIdentity {
            pid: parent.pid,
            started_at: parent.started_at,
        });
        if let Some(children) = children_by_ppid.get(&parent.pid) {
            for &child in children {
                if child.started_at < parent.started_at {
                    continue;
                }
                if !visited.contains(&(child.pid, child.started_at)) {
                    stack.push(child);
                }
            }
        }
    }
    Ok(out)
}

/// 纯函数受检树 + 同 PGID 存活扫描：除按精确 `ProcessIdentity` 展开 `anchor` 与 `roots` 外，
/// 额外纳入仍留在原 `anchor` 进程组（`pgid == anchor.pid`、`started_at >= anchor.started_at`、
/// 非当前进程、非复用后的冒名进程组）中的残留成员及其后代。
fn collect_tree_and_pgid_from_snapshot<F>(
    anchor: ProcessIdentity,
    roots: &[ProcessIdentity],
    current_pid: i32,
    pids: Result<Vec<i32>, ProcessScanError>,
    mut probe_pid: F,
    max_nodes: usize,
) -> Result<Vec<ProcessIdentity>, ProbeError>
where
    F: FnMut(i32) -> Result<Option<ProcBsdSummary>, ProcessScanError>,
{
    if anchor.pid <= 0 || anchor.started_at == 0 {
        return Err(ProbeError::ReclaimUnconfirmed);
    }
    for root in roots {
        if root.pid <= 0 || root.started_at == 0 {
            return Err(ProbeError::ReclaimUnconfirmed);
        }
    }
    let pids = pids.map_err(|_| ProbeError::ReclaimUnconfirmed)?;
    let mut by_pid: HashMap<i32, ProcBsdSummary> = HashMap::with_capacity(pids.len());
    let mut children_by_ppid: HashMap<i32, Vec<ProcBsdSummary>> = HashMap::new();
    for pid in pids {
        if pid <= 0 || by_pid.contains_key(&pid) {
            continue;
        }
        let Some(summary) = probe_pid(pid).map_err(|_| ProbeError::ReclaimUnconfirmed)? else {
            continue;
        };
        children_by_ppid
            .entry(summary.ppid)
            .or_default()
            .push(summary);
        by_pid.insert(pid, summary);
    }

    let anchor_summary = match by_pid.get(&anchor.pid).copied() {
        Some(summary) => Some(summary),
        None => probe_pid(anchor.pid).map_err(|_| ProbeError::ReclaimUnconfirmed)?,
    };
    let anchor_reused_at = match anchor_summary {
        Some(summary) if summary.started_at != anchor.started_at => Some(summary.started_at),
        _ => None,
    };

    let mut stack: Vec<ProcBsdSummary> = Vec::new();
    for &root in std::iter::once(&anchor).chain(roots.iter()) {
        let summary = match by_pid.get(&root.pid).copied() {
            Some(summary) => Some(summary),
            None => probe_pid(root.pid).map_err(|_| ProbeError::ReclaimUnconfirmed)?,
        };
        let Some(summary) = summary else {
            continue;
        };
        if summary.started_at != root.started_at {
            continue;
        }
        stack.push(summary);
    }

    for &summary in by_pid.values() {
        if summary.pid == current_pid {
            continue;
        }
        let is_reused_anchor = summary.pid == anchor.pid && summary.started_at != anchor.started_at;
        let after_reuse = anchor_reused_at.is_some_and(|reused_at| summary.started_at >= reused_at);
        if summary.pgid == anchor.pid
            && summary.started_at >= anchor.started_at
            && !is_reused_anchor
            && !after_reuse
        {
            stack.push(summary);
        }
    }

    let mut out = Vec::new();
    let mut visited: HashSet<(i32, u64)> = HashSet::new();
    while let Some(parent) = stack.pop() {
        let key = (parent.pid, parent.started_at);
        if !visited.insert(key) {
            continue;
        }
        if out.len() >= max_nodes {
            return Err(ProbeError::ReclaimUnconfirmed);
        }
        out.push(ProcessIdentity {
            pid: parent.pid,
            started_at: parent.started_at,
        });
        if let Some(children) = children_by_ppid.get(&parent.pid) {
            for &child in children {
                if child.pid == current_pid || child.started_at < parent.started_at {
                    continue;
                }
                if !visited.contains(&(child.pid, child.started_at)) {
                    stack.push(child);
                }
            }
        }
    }
    Ok(out)
}

/// 从给定根身份集合单遍扫描 OS 进程表，收集全部匹配存活根及其后代进程身份。
///
/// 直接调用 `proc_identity::macos::probe_bsdinfo`：任何列表截断/失败、
/// `IdentityUnknown` 错误或超过 `MAX_TREE_NODES` (4096) 上限，一律 fail-closed
/// 返回 `Err(ProbeError::ReclaimUnconfirmed)`，绝不静默返回不完整集合。
pub(crate) fn tree_identities_from_roots(
    roots: &[ProcessIdentity],
) -> Result<Vec<ProcessIdentity>, ProbeError> {
    // SAFETY: `getuid()` 为无副作用系统调用；受管进程树运行在当前真实 UID 下，
    // 按 UID 扫描避免把跨 UID 系统守护进程（如 PID 1）误判为扫描故障，
    // 同时对传入 `roots` 中的任何不可读存活 PID 仍严格 fail-closed。
    let uid = unsafe { libc::getuid() };
    let pids = proc_identity::macos::try_uid_pids(uid);
    collect_tree_from_snapshot(
        roots,
        pids,
        proc_identity::macos::probe_bsdinfo,
        MAX_TREE_NODES,
    )
}

/// 合并受检进程树与同 PGID（`pgid == anchor.pid`）残留成员扫描。
pub(crate) fn tree_and_pgid_survivors(
    anchor: ProcessIdentity,
    roots: &[ProcessIdentity],
) -> Result<Vec<ProcessIdentity>, ProbeError> {
    // SAFETY: `getuid()` 为无副作用系统调用。
    let uid = unsafe { libc::getuid() };
    let pids = proc_identity::macos::try_uid_pids(uid);
    let current_pid = i32::try_from(std::process::id()).unwrap_or(-1);
    collect_tree_and_pgid_from_snapshot(
        anchor,
        roots,
        current_pid,
        pids,
        proc_identity::macos::probe_bsdinfo,
        MAX_TREE_NODES,
    )
}

fn terminate_tree_with<P, K>(
    anchor: ProcessIdentity,
    probe: P,
    kill_pg: K,
) -> Result<(), ProbeError>
where
    P: FnOnce(ProcessIdentity) -> IdentityStatus,
    K: FnOnce(i32) -> Result<(), Option<i32>>,
{
    match probe(anchor) {
        IdentityStatus::Exited => Ok(()),
        IdentityStatus::Unknown => Err(ProbeError::ReclaimUnconfirmed),
        IdentityStatus::Alive => match kill_pg(anchor.pid) {
            Ok(()) => Ok(()),
            Err(Some(libc::ESRCH)) => Ok(()),
            Err(_) => Err(ProbeError::ReclaimUnconfirmed),
        },
    }
}

fn terminate_identity_with<P, K>(
    identity: ProcessIdentity,
    probe: P,
    kill_one: K,
) -> Result<(), ProbeError>
where
    P: FnOnce(ProcessIdentity) -> IdentityStatus,
    K: FnOnce(i32) -> Result<(), Option<i32>>,
{
    match probe(identity) {
        IdentityStatus::Exited => Ok(()),
        IdentityStatus::Unknown => Err(ProbeError::ReclaimUnconfirmed),
        IdentityStatus::Alive => match kill_one(identity.pid) {
            Ok(()) => Ok(()),
            Err(Some(libc::ESRCH)) => Ok(()),
            Err(_) => Err(ProbeError::ReclaimUnconfirmed),
        },
    }
}

/// 终止整个原进程树：三态复核锚点身份——仅 `Alive` 发 `killpg(SIGKILL)`，
/// `Exited` 零信号返回 `Ok(())`，`Unknown` 零信号并返回 `Err(ReclaimUnconfirmed)`。
pub(crate) fn terminate_tree(anchor: ProcessIdentity) -> Result<(), ProbeError> {
    terminate_tree_with(anchor, probe_identity, |pid| {
        // SAFETY: `killpg` 向本进程持有的组长发信号；锚点身份刚经 `probe_identity` 确证 `Alive`。
        let rc = unsafe { libc::killpg(pid, libc::SIGKILL) };
        if rc == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error().raw_os_error())
        }
    })
}

/// 按已核验身份终止单个组外后代（setsid 逃逸）：三态复核——仅 `Alive` 发 `SIGKILL`，
/// `Exited` 零信号返回 `Ok(())`，`Unknown` 零信号并返回 `Err(ReclaimUnconfirmed)`。
pub(crate) fn terminate_identity(identity: ProcessIdentity) -> Result<(), ProbeError> {
    terminate_identity_with(identity, probe_identity, |pid| {
        // SAFETY: `kill` 按 pid 发信号；目标身份刚经 `probe_identity` 确证 `Alive`。
        let rc = unsafe { libc::kill(pid, libc::SIGKILL) };
        if rc == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error().raw_os_error())
        }
    })
}

/// OS socket→PID 映射薄适配：FFI 本体在 `process::identity`(与生产
/// consumer 准入同一实现);此处只把解析失败映射到本模块固定错误码。
pub(crate) fn find_socket_owner(
    local: SocketAddr,
    remote: SocketAddr,
) -> Result<ProcessIdentity, ProbeError> {
    proc_identity::find_socket_owner(local, remote).map_err(|_| ProbeError::IdentityMismatch)
}

/// 进程树全部 vnode 路径（受检版本）：拒绝空成员集、非 `Alive` 成员、FD 列表
/// 失败/截断，以及 `PROX_FDTYPE_VNODE` 的 `proc_pidfdinfo <= 0` 或空路径
/// （针对良性并发关闭 FD 竞态最多整批重试 1 次）。
pub(crate) fn vnode_paths_checked(
    members: &[ProcessIdentity],
) -> Result<Vec<String>, ScanIncompleteReason> {
    if members.is_empty() {
        return Err(ScanIncompleteReason::EmptyMembers);
    }
    'attempts: for attempt in 0..2 {
        let mut out = Vec::new();
        for identity in members {
            if probe_identity(*identity) != IdentityStatus::Alive {
                return Err(ScanIncompleteReason::MemberNotAlive);
            }
            let fds = proc_identity::macos::try_list_fds(identity.pid)
                .map_err(|_| ScanIncompleteReason::FdScanFailed)?;
            for fd in fds {
                if fd.proc_fdtype != proc_identity::macos::PROX_FDTYPE_VNODE {
                    continue;
                }
                let mut info: VnodeFdinfoWithPath = unsafe { std::mem::zeroed() };
                // SAFETY: `proc_pidfdinfo` 按 flavor 写入定长 `VnodeFdinfoWithPath`。
                let rc = unsafe {
                    libc::proc_pidfdinfo(
                        identity.pid,
                        fd.proc_fd,
                        PROC_PIDFDVNODEPATHINFO,
                        &mut info as *mut VnodeFdinfoWithPath as *mut libc::c_void,
                        std::mem::size_of::<VnodeFdinfoWithPath>() as libc::c_int,
                    )
                };
                if rc <= 0 {
                    if attempt == 0 {
                        continue 'attempts;
                    }
                    return Err(ScanIncompleteReason::VnodeInfoFailed);
                }
                let bytes: Vec<u8> = info
                    .vip_path
                    .iter()
                    .take_while(|&&ch| ch != 0)
                    .map(|&ch| ch as u8)
                    .collect();
                if bytes.is_empty() {
                    if attempt == 0 {
                        continue 'attempts;
                    }
                    return Err(ScanIncompleteReason::VnodeInfoFailed);
                }
                out.push(String::from_utf8_lossy(&bytes).into_owned());
            }
            if probe_identity(*identity) != IdentityStatus::Alive {
                return Err(ScanIncompleteReason::MemberNotAlive);
            }
        }
        return Ok(out);
    }
    Err(ScanIncompleteReason::VnodeInfoFailed)
}

/// 系统构建号（Evidence os_build；无内容敏感面）。
pub(crate) fn os_build() -> String {
    let mut buf = [0u8; 96];
    let mut len = buf.len() as libc::size_t;
    let name = b"kern.osversion\0";
    // SAFETY:sysctlbyname 按 name 写入 buf，len 为缓冲区长度。
    let rc = unsafe {
        libc::sysctlbyname(
            name.as_ptr() as *const libc::c_char,
            buf.as_mut_ptr() as *mut libc::c_void,
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 {
        return "unavailable".to_string();
    }
    let len = len.min(buf.len());
    String::from_utf8_lossy(&buf[..len])
        .trim_end_matches('\0')
        .to_string()
}

/// 私有存储外路径是否属于允许的系统运行时资源白面。
pub(crate) fn is_system_runtime_path(path: &Path) -> bool {
    let s = path.to_string_lossy();
    s == "/"
        || s == "/etc"
        || s.starts_with("/usr/lib/")
        || s.starts_with("/usr/share/")
        || s.starts_with("/System/")
        || s.starts_with("/private/var/db/dyld")
        || s.starts_with("/dev/")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// hermetic OS 映射自检：本进程 loopback 连接的 socket→PID 映射必须
    /// 精确返回本进程身份（PID + 启动时间），且不依赖任何真实 Codex。
    /// 映射本体在 `process::identity`;这里复核提取后的适配行为不变。
    #[test]
    fn socket_owner_maps_live_loopback_connection() {
        let listener = std::net::TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
            .expect("loopback listener");
        let local = listener.local_addr().unwrap();
        let stream = std::net::TcpStream::connect(local).expect("loopback connect");
        let (accepted, peer) = listener.accept().expect("loopback accept");
        // 发起方 socket（本进程的 connect 端）：laddr=peer、faddr=listener。
        let owner = find_socket_owner(peer, accepted.local_addr().unwrap())
            .expect("live connection must have exactly one OS owner");
        let me = i32::try_from(std::process::id()).unwrap();
        assert_eq!(owner.pid, me, "owner must be this process");
        assert_eq!(
            identity_started_at(owner.pid),
            owner.started_at,
            "owner start time must match verbatim"
        );
        drop(stream);
        drop(accepted);
        // unknown 四元组必须 fail-closed。
        let ghost = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 1);
        assert_eq!(
            find_socket_owner(SocketAddr::V4(ghost), local),
            Err(ProbeError::IdentityMismatch)
        );
    }

    #[test]
    fn profile_keeps_the_smallest_proven_surface() {
        let root = std::env::temp_dir().join(format!(
            "kaya-p0-prof-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let policy = super::super::LaunchPolicy::for_helper(&root, vec![]).unwrap();
        let profile = seatbelt_profile(&policy, true);
        assert!(profile.contains("(deny default"));
        assert!(
            profile.contains("(deny process-fork)"),
            "deny_fork=true must emit (deny process-fork)"
        );
        assert!(profile.contains("(param \"PROGRAM\")"));
        assert!(profile.contains("(literal \"/usr/lib/dyld\")"));
        assert!(profile.contains("(subpath (param \"WORK\"))"));
        assert!(profile.contains("sysctl-read"));
        assert!(
            !profile.contains("(allow network-outbound"),
            "no endpoint => no network allow"
        );
        assert!(!profile.contains("subpath \"/Users\""));
        assert!(!profile.contains("subpath \"/etc\""));
        let allow_fork_profile = seatbelt_profile(&policy, false);
        assert!(
            !allow_fork_profile.contains("(deny process-fork)"),
            "deny_fork=false must omit (deny process-fork) for grandchild-spawning helper tests"
        );
        // 精确端点只按端口放行回环，绝不出现整体 localhost 通配；
        // 有端点时 profile 必须含一条显式 IPv6 deny（精确 v4 白面收紧）。
        let policy = super::super::LaunchPolicy::for_helper(
            &root,
            vec![SocketAddr::V4(SocketAddrV4::new(
                Ipv4Addr::LOCALHOST,
                18089,
            ))],
        )
        .unwrap();
        let profile = seatbelt_profile(&policy, true);
        assert!(profile.contains("(deny process-fork)"));
        assert_eq!(profile.matches("(allow network-outbound").count(), 1);
        assert_eq!(
            profile
                .matches("(deny network-outbound (remote ip6")
                .count(),
            1
        );
        assert!(profile.contains("localhost:18089"));
        assert!(!profile.contains("localhost:*"));

        // 暂存可执行路径位于 WORK 之外的 `exec-stage/qual_xxx/bin`：
        // `seatbelt_profile_for_program` 必须为其祖先链去重生成 file-read-metadata（且不放行写权限）。
        let staged_dir = policy.exec_stage_parent().join("qual_test_stage");
        let staged_bin = staged_dir.join("bin");
        let staged_profile = seatbelt_profile_for_program(&policy, &staged_bin, true);
        let stage_parent_rule = format!(
            "(allow file-read-metadata (literal \"{}\"))",
            policy.exec_stage_parent().display()
        );
        let stage_dir_rule = format!(
            "(allow file-read-metadata (literal \"{}\"))",
            staged_dir.display()
        );
        assert_eq!(
            staged_profile.matches(&stage_parent_rule).count(),
            1,
            "exec-stage parent ancestor must appear exactly once"
        );
        assert_eq!(
            staged_profile.matches(&stage_dir_rule).count(),
            1,
            "exec-stage per-launch dir ancestor must appear exactly once"
        );
        assert_eq!(
            staged_profile
                .matches("(allow file-read-metadata (literal \"/\"))")
                .count(),
            1,
            "shared root ancestor must be deduplicated"
        );
        assert!(
            !staged_profile.contains(&format!(
                "(subpath \"{}\")",
                policy.exec_stage_parent().display()
            )),
            "exec-stage must never be granted subpath write access"
        );
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn collect_tree_fails_closed_on_scan_error_unknown_and_node_cap() {
        let root_10 = ProcessIdentity {
            pid: 10,
            started_at: 100,
        };
        // 非法根（pid <= 0 或 started_at == 0）直接 fail-closed。
        assert_eq!(
            collect_tree_from_snapshot(
                &[ProcessIdentity {
                    pid: 0,
                    started_at: 100
                }],
                Ok(vec![]),
                |_| Ok(None),
                MAX_TREE_NODES
            ),
            Err(ProbeError::ReclaimUnconfirmed)
        );
        assert_eq!(
            collect_tree_from_snapshot(
                &[ProcessIdentity {
                    pid: 10,
                    started_at: 0
                }],
                Ok(vec![]),
                |_| Ok(None),
                MAX_TREE_NODES
            ),
            Err(ProbeError::ReclaimUnconfirmed)
        );
        assert_eq!(
            collect_tree_from_snapshot(
                &[root_10],
                Err(ProcessScanError::Failed),
                |_| Ok(None),
                MAX_TREE_NODES
            ),
            Err(ProbeError::ReclaimUnconfirmed)
        );
        assert_eq!(
            collect_tree_from_snapshot(
                &[root_10],
                Err(ProcessScanError::Truncated),
                |_| Ok(None),
                MAX_TREE_NODES
            ),
            Err(ProbeError::ReclaimUnconfirmed)
        );
        // 扫描中任一存活 PID 的 probe 失败（IdentityUnknown）必须 fail-closed。
        assert_eq!(
            collect_tree_from_snapshot(
                &[root_10],
                Ok(vec![10, 20]),
                |pid| {
                    if pid == 20 {
                        Err(ProcessScanError::IdentityUnknown)
                    } else {
                        Ok(Some(ProcBsdSummary {
                            pid,
                            ppid: 1,
                            pgid: 10,
                            started_at: 100,
                        }))
                    }
                },
                MAX_TREE_NODES
            ),
            Err(ProbeError::ReclaimUnconfirmed)
        );
        // 节点数超过上限必须 fail-closed，绝不截断后返回部分节点。
        assert_eq!(
            collect_tree_from_snapshot(
                &[ProcessIdentity {
                    pid: 10,
                    started_at: 110
                }],
                Ok(vec![10, 11, 12]),
                |pid| {
                    Ok(Some(ProcBsdSummary {
                        pid,
                        ppid: if pid == 10 { 1 } else { 10 },
                        pgid: 10,
                        started_at: 100 + pid as u64,
                    }))
                },
                2
            ),
            Err(ProbeError::ReclaimUnconfirmed)
        );
        // 正常多级树返回完整身份集。
        let ok = collect_tree_from_snapshot(
            &[ProcessIdentity {
                pid: 10,
                started_at: 1010,
            }],
            Ok(vec![10, 11, 12, 99]),
            |pid| {
                let ppid = match pid {
                    10 => 1,
                    11 => 10,
                    12 => 11,
                    _ => 1,
                };
                Ok(Some(ProcBsdSummary {
                    pid,
                    ppid,
                    pgid: pid,
                    started_at: 1000 + pid as u64,
                }))
            },
            MAX_TREE_NODES,
        )
        .expect("complete tree");
        assert_eq!(ok.len(), 3);
        assert!(ok.iter().any(|id| id.pid == 12));
        assert!(!ok.iter().any(|id| id.pid == 99));
    }

    #[test]
    fn collect_tree_rejects_reused_pid_impostors_and_expands_only_matching_live_roots() {
        // 1) PID 10 已被新进程（started_at = 9999）复用并带冒名子进程 11/12 → 必须返回空集，绝不输出或展开。
        let reused_root = ProcessIdentity {
            pid: 10,
            started_at: 100,
        };
        let reused_res = collect_tree_from_snapshot(
            &[reused_root],
            Ok(vec![10, 11, 12]),
            |pid| {
                let (ppid, started_at) = match pid {
                    10 => (1, 9999),
                    11 => (10, 10000),
                    12 => (11, 10001),
                    _ => unreachable!(),
                };
                Ok(Some(ProcBsdSummary {
                    pid,
                    ppid,
                    pgid: 10,
                    started_at,
                }))
            },
            MAX_TREE_NODES,
        )
        .expect("reused PID scan must succeed with empty set");
        assert!(
            reused_res.is_empty(),
            "reused PID and its impostor children must not be emitted: {reused_res:?}"
        );

        // 2) 根本身未出现在 UID 列表且 probe_pid 返回 IdentityUnknown → 必须 fail-closed。
        assert_eq!(
            collect_tree_from_snapshot(
                &[reused_root],
                Ok(vec![]),
                |_| Err(ProcessScanError::IdentityUnknown),
                MAX_TREE_NODES,
            ),
            Err(ProbeError::ReclaimUnconfirmed)
        );

        // 3) 混合根集合：[复用根 10, 已退出根 30, 精确匹配活体根 20] → 仅展开匹配根 20 及其后代（且忽略早于父进程启动的脏子项）。
        let mixed_roots = [
            ProcessIdentity {
                pid: 10,
                started_at: 100,
            },
            ProcessIdentity {
                pid: 30,
                started_at: 300,
            },
            ProcessIdentity {
                pid: 20,
                started_at: 200,
            },
        ];
        let mixed = collect_tree_from_snapshot(
            &mixed_roots,
            Ok(vec![10, 11, 20, 21, 22, 23]),
            |pid| match pid {
                // 冒名根 10 及其子进程 11
                10 => Ok(Some(ProcBsdSummary {
                    pid: 10,
                    ppid: 1,
                    pgid: 10,
                    started_at: 999,
                })),
                11 => Ok(Some(ProcBsdSummary {
                    pid: 11,
                    ppid: 10,
                    pgid: 10,
                    started_at: 1000,
                })),
                // 精确匹配根 20 及其合法子孙 21 -> 22；23 启动时间早于 20（不可能为真子进程）应被过滤
                20 => Ok(Some(ProcBsdSummary {
                    pid: 20,
                    ppid: 1,
                    pgid: 20,
                    started_at: 200,
                })),
                21 => Ok(Some(ProcBsdSummary {
                    pid: 21,
                    ppid: 20,
                    pgid: 20,
                    started_at: 205,
                })),
                22 => Ok(Some(ProcBsdSummary {
                    pid: 22,
                    ppid: 21,
                    pgid: 22,
                    started_at: 210,
                })),
                23 => Ok(Some(ProcBsdSummary {
                    pid: 23,
                    ppid: 20,
                    pgid: 23,
                    started_at: 150,
                })),
                // 已退出根 30
                30 => Ok(None),
                _ => Ok(None),
            },
            MAX_TREE_NODES,
        )
        .expect("mixed root scan must succeed");
        assert_eq!(
            mixed.len(),
            3,
            "only matching live root 20 and its true descendants 21/22 may be emitted: {mixed:?}"
        );
        assert!(mixed.contains(&ProcessIdentity {
            pid: 20,
            started_at: 200
        }));
        assert!(mixed.contains(&ProcessIdentity {
            pid: 21,
            started_at: 205
        }));
        assert!(mixed.contains(&ProcessIdentity {
            pid: 22,
            started_at: 210
        }));
        assert!(!mixed
            .iter()
            .any(|id| id.pid == 10 || id.pid == 11 || id.pid == 23 || id.pid == 30));
    }

    #[test]
    fn collect_tree_and_pgid_finds_same_pgid_survivor_after_anchor_exit_and_ignores_reused_anchor()
    {
        let anchor = ProcessIdentity {
            pid: 50,
            started_at: 500,
        };
        // anchor 已退出（Ok(None)），但 pid 51 仍留在 pgid == 50 且启动时间 >= 500，必须被发现。
        let found = collect_tree_and_pgid_from_snapshot(
            anchor,
            &[anchor],
            999,
            Ok(vec![51, 52]),
            |pid| match pid {
                51 => Ok(Some(ProcBsdSummary {
                    pid: 51,
                    ppid: 1,
                    pgid: 50,
                    started_at: 505,
                })),
                52 => Ok(Some(ProcBsdSummary {
                    pid: 52,
                    ppid: 51,
                    pgid: 52,
                    started_at: 510,
                })),
                _ => Ok(None),
            },
            MAX_TREE_NODES,
        )
        .expect("same-pgid scan must succeed");
        assert_eq!(found.len(), 2);
        assert!(found.contains(&ProcessIdentity {
            pid: 51,
            started_at: 505
        }));
        assert!(found.contains(&ProcessIdentity {
            pid: 52,
            started_at: 510
        }));

        // anchor PID 50 已被新进程（started_at = 9000）复用并创建同名 PGID 的子进程 55 → 绝不可误捕。
        let after_reuse = collect_tree_and_pgid_from_snapshot(
            anchor,
            &[anchor],
            999,
            Ok(vec![50, 55]),
            |pid| match pid {
                50 => Ok(Some(ProcBsdSummary {
                    pid: 50,
                    ppid: 1,
                    pgid: 50,
                    started_at: 9000,
                })),
                55 => Ok(Some(ProcBsdSummary {
                    pid: 55,
                    ppid: 50,
                    pgid: 50,
                    started_at: 9001,
                })),
                _ => Ok(None),
            },
            MAX_TREE_NODES,
        )
        .expect("reused anchor scan must succeed");
        assert!(
            after_reuse.is_empty(),
            "reused anchor and its new pgrp children must not be reported as survivors: {after_reuse:?}"
        );
    }

    #[test]
    fn terminate_sends_zero_signals_when_identity_is_unknown() {
        let id = ProcessIdentity {
            pid: 4242,
            started_at: 99,
        };
        let mut pg_signaled = false;
        assert_eq!(
            terminate_tree_with(
                id,
                |_| IdentityStatus::Unknown,
                |_| {
                    pg_signaled = true;
                    Ok(())
                }
            ),
            Err(ProbeError::ReclaimUnconfirmed)
        );
        assert!(!pg_signaled, "Unknown 身份严禁发送 killpg");

        let mut pid_signaled = false;
        assert_eq!(
            terminate_identity_with(
                id,
                |_| IdentityStatus::Unknown,
                |_| {
                    pid_signaled = true;
                    Ok(())
                }
            ),
            Err(ProbeError::ReclaimUnconfirmed)
        );
        assert!(!pid_signaled, "Unknown 身份严禁发送 kill");

        // Exited 零信号且返回 Ok。
        assert_eq!(
            terminate_identity_with(
                id,
                |_| IdentityStatus::Exited,
                |_| {
                    pid_signaled = true;
                    Ok(())
                }
            ),
            Ok(())
        );
        assert!(!pid_signaled);
    }

    #[test]
    fn vnode_paths_checked_rejects_empty_and_non_alive_members() {
        assert_eq!(
            vnode_paths_checked(&[]),
            Err(ScanIncompleteReason::EmptyMembers)
        );
        // 失效身份（不存在 PID 或启动时间不匹配）绝不可返回干净空集。
        let me = i32::try_from(std::process::id()).unwrap();
        let real_start = identity_started_at(me);
        assert_ne!(real_start, 0);
        assert_eq!(
            vnode_paths_checked(&[ProcessIdentity {
                pid: me,
                started_at: real_start.wrapping_add(1),
            }]),
            Err(ScanIncompleteReason::MemberNotAlive)
        );
        // 跨 UID PID 1 处于 Unknown，同样拒绝。
        assert_eq!(
            vnode_paths_checked(&[ProcessIdentity {
                pid: 1,
                started_at: 1,
            }]),
            Err(ScanIncompleteReason::MemberNotAlive)
        );
        // 本进程为 Alive，可正常扫描。
        let live = vnode_paths_checked(&[ProcessIdentity {
            pid: me,
            started_at: real_start,
        }]);
        assert!(
            live.is_ok(),
            "live process vnode scan must succeed: {live:?}"
        );
    }
}
