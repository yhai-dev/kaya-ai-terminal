//! 前台**实例**身份(2026-10-30,Task 4 fix round 1,spec §6.1 闸 2 的延伸)。
//!
//! 「同一个 agent 的两个实例」在 agent_id 上分辨不出来 —— 前台 Claude Code
//! 退出、另一个 Claude Code 顶上,agent_id 完全一样,但**实例已经换了**。
//! 运行时配置执行器据此在**每次写入与每次核验前**复核「还是不是同一个
//! 实例」:旧意图绝不写进新实例。
//!
//! 身份 = **进程 id + 进程启动时间**:
//!
//! - unix:前台进程组(`tcgetpgrp`)的 leader pid + 该进程的启动时间
//!   (macOS `proc_pidinfo(PROC_PIDTBSDINFO)` / Linux `/proc/<pid>/stat`);
//! - Windows:进程树匹配到的 CLI 进程 pid + 其启动时间(sysinfo)。
//!
//! 启动时间让「pid 被内核回收后分配给别的进程」也不会被误判成同一个
//! 实例 —— 单靠 pid 不够。
//!
//! **macOS 死组长回退**(2026-11-28):`ls -lt | less` 这类管道里,组长
//! (ls)先退出并被回收,组内仍有存活成员(less)占据前台进程组,组长
//! 启动时间不可读。此时经 `KERN_PROC_PGRP` 定向枚举**该前台进程组**的
//! 存活成员,按(启动时间, pid)确定性选最新成员作为身份锚;候选仍须
//! 走原严格 / 本地读取路径复核,无候选或不可读保持未知(fail-closed)。
//! 组长存活(含跨 UID)时行为逐字不变。
//!
//! **Windows 不再回落成恒定的会话 shell pid**:ConPTY 没有前台进程组,
//! 恒定 pid 认不出「同 agent 换实例」—— Windows 走进程树匹配拿到
//! **CLI 进程自己的 pid**。

use crate::agents::catalog::Catalog;
use crate::pty::writer_store::TerminalWriterStore;

/// 前台实例身份(进程 id + 启动时间)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InstanceIdentity {
    /// 前台实例的进程 id(unix:正常为前台进程组 leader,macOS 死组长
    /// 回退时为同组最新存活成员;windows:CLI 进程)。
    pub pid: i32,
    /// 进程启动时间(平台原生单位;0 = 取不到 → 只用 pid 参与比较)。
    pub started_at: u64,
}

impl InstanceIdentity {
    /// **不透明代号**:`<pid>:<started_at>`。
    ///
    /// 刻意**不是**一个打包的数字(2026-10-30 最终评审 CRITICAL 1):
    /// 打包算术(`started_at << 32 | pid`)在真实系统上两头都坏 ——
    /// macOS 的启动时间本身已经是移位过的(`tvsec << 20`,约 1.9e15),
    /// 再左移 32 位就溢出 u64(debug 构建直接 panic);而打包后的数值
    /// 又远超 JS `Number.MAX_SAFE_INTEGER`(2^53),经 IPC 到前端会被
    /// 四舍五入 → 「代号变了」的假象 → 误报 `agent_runtime_instance_changed`。
    ///
    /// 字符串形态没有精度上限、没有溢出,前端**只做逐字比对**,不需要
    /// 理解它的内部结构。
    pub fn generation(&self) -> String {
        format!("{}:{}", self.pid, self.started_at)
    }
}

/// 当前前台实例身份(平台自适应)。
///
/// - unix:正常为前台进程组 leader 的 pid + 它的启动时间(便宜的
///   syscall);macOS 组长确已退出时回退为同组最新存活成员(见模块
///   文档的死组长回退);
/// - Windows:进程树匹配到的 CLI 进程 pid + 它的启动时间。
///
/// 取不到 → `None`(调用方按「身份不明」fail-closed 处理)。
pub fn foreground_instance(
    writers: &TerminalWriterStore,
    tab_id: &str,
    catalog: &Catalog,
) -> Option<InstanceIdentity> {
    platform::foreground_instance(writers, tab_id, catalog)
}

/// Unix前台实例快路径；不读取catalog。macOS 仅在组长确已退出时定向
/// 枚举该前台进程组选身份锚(见模块文档的死组长回退),其余形态不枚举。
#[cfg(unix)]
pub fn foreground_instance_for_fd(
    fd: &crate::pty::writer_store::FgDetectFd,
) -> Option<InstanceIdentity> {
    let pid = foreground_pid(fd)?;
    let started_at = process_started_at(pid);
    // macOS 死组长回退:组长确已退出(ESRCH)且启动时间不可读时,身份锚
    // 回退到同组最新存活成员。严格路径只用 process_started_at 复核候选 ——
    // 不利用 sysctl 可跨 UID 读取的特点放宽;选中跨 UID 存活成员时本路径
    // 仍取不到启动时间,按身份未知处理。组长存活(含跨 UID)时本分支
    // 不进入,行为逐字不变。
    #[cfg(target_os = "macos")]
    if started_at == 0 && platform::foreground_leader_gone(pid) {
        if let Some(member) = platform::group_latest_member(pid) {
            let member_started_at = process_started_at(member);
            if member_started_at != 0 {
                return Some(InstanceIdentity {
                    pid: member,
                    started_at: member_started_at,
                });
            }
        }
    }
    Some(InstanceIdentity { pid, started_at })
}

/// 解析 Unix PTY 当前前台锚点 PID：正常为 `tcgetpgrp` 组长 PID；
/// macOS 上仅当组长确已退出（ESRCH）且启动时间不可读时，沿用与
/// `foreground_instance_for_fd` 一致的同组最新存活成员回退。
#[cfg(unix)]
pub fn foreground_anchor_pid_for_fd(fd: &crate::pty::writer_store::FgDetectFd) -> Option<i32> {
    foreground_instance_for_fd(fd).map(|identity| identity.pid)
}

#[cfg(unix)]
fn foreground_pid(fd: &crate::pty::writer_store::FgDetectFd) -> Option<i32> {
    let pid = nix::unistd::tcgetpgrp(fd.as_fd()).ok()?.as_raw();
    (pid > 0).then_some(pid)
}

/// 本地终端专用采样，布尔位表明身份是否仅能经 EPERM 回退取得。
/// 自动应答只能用该回退证据确认应丢弃本票。
#[cfg(target_os = "macos")]
pub fn local_terminal_input_instance_for_fd(
    fd: &crate::pty::writer_store::FgDetectFd,
) -> Option<(InstanceIdentity, bool)> {
    let pid = foreground_pid(fd)?;
    if let Some((started_at, fallback)) = platform::local_terminal_input_start_time(pid) {
        return (started_at != 0).then_some((InstanceIdentity { pid, started_at }, fallback));
    }
    // 死组长回退:仅组长确已退出时进入;候选仍经原
    // local_terminal_input_start_time 读取,fallback 布尔保持
    // 「身份仅能经 EPERM 回退取得」的来源语义,不放宽 direct_ui /
    // xterm_reply 的既有判定。选中跨 UID 存活成员时,其身份可经该成员
    // 原有的 KERN_PROC_PID EPERM 回退取得(fallback=true),与组长存活
    // 时跨 UID 前台程序的既有判定一致。
    if !platform::foreground_leader_gone(pid) {
        return None;
    }
    let member = platform::group_latest_member(pid)?;
    let (started_at, fallback) = platform::local_terminal_input_start_time(member)?;
    (started_at != 0).then_some((
        InstanceIdentity {
            pid: member,
            started_at,
        },
        fallback,
    ))
}

/// 用户输入可绑定普通shell，但只有三态检测明确NoAgent才回落shell。
/// Windows的CLI选择与foreground_instance使用同一纯函数。
fn subtree_instance_pid(
    shell: i32,
    rows: &[crate::agents::running::ProcRow],
    catalog: &Catalog,
    allow_shell: bool,
) -> Option<i32> {
    match crate::agents::running::match_foreground_verbose_in_pty(
        true,
        Some(shell),
        rows,
        catalog,
        Some(shell),
    ) {
        crate::agents::running::FgMatch::Agent(agent) => Some(agent.pid),
        crate::agents::running::FgMatch::NoAgent if allow_shell => Some(shell),
        _ => None,
    }
}

/// ConPTY 没有前台进程组。仅供多块粘贴附加核验，不替换原输入目标。
#[derive(Debug, PartialEq, Eq)]
pub struct WindowsPasteTree(Vec<(i32, i32, u64)>);

impl WindowsPasteTree {
    fn from_rows(
        shell: i32,
        rows: &[crate::agents::running::ProcRow],
        target: InstanceIdentity,
    ) -> Option<Self> {
        use crate::agents::running::NativeProcessCommand;
        const MAX_NODES: usize = 64;
        const MAX_DEPTH: usize = 8;

        // 只遍历本会话，队列和结果均有界。不能在上限处截断后当作完整证据。
        let mut pending = vec![(shell, 0, 0)];
        let mut nodes = Vec::new();
        while let Some((pid, parent_start, depth)) = pending.pop() {
            if pid <= 0 || depth > MAX_DEPTH || nodes.iter().any(|&(seen, _, _)| seen == pid) {
                return None;
            }
            let mut matches = rows.iter().filter(|row| row.pid == pid);
            let row = matches.next()?;
            let NativeProcessCommand::Windows { started_at, .. } = row.native_command.as_ref()?
            else {
                return None;
            };
            if row.ppid <= 0
                || matches.next().is_some()
                || *started_at == 0
                || *started_at < parent_start
            {
                return None;
            }
            nodes.push((pid, row.ppid, *started_at));
            for child in rows.iter().filter(|child| child.ppid == pid) {
                if nodes.len() + pending.len() >= MAX_NODES {
                    return None;
                }
                pending.push((child.pid, *started_at, depth + 1));
            }
        }
        // 原 target 仍按原路径独立读取启动时间；两次读取间换代不能拼证据。
        if !nodes
            .iter()
            .any(|&(pid, _, start)| pid == target.pid && start == target.started_at)
        {
            return None;
        }
        nodes.sort_unstable();
        Some(Self(nodes))
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct WindowsInputSample {
    pub target: InstanceIdentity,
    pub paste_tree: Option<WindowsPasteTree>,
}

impl WindowsInputSample {
    pub fn from_rows(
        shell: i32,
        rows: &[crate::agents::running::ProcRow],
        catalog: &Catalog,
        read_start: impl FnOnce(i32) -> u64,
        include_tree: bool,
    ) -> Option<Self> {
        let pid = subtree_instance_pid(shell, rows, catalog, true)?;
        let started_at = read_start(pid);
        if started_at == 0 {
            return None;
        }
        let target = InstanceIdentity { pid, started_at };
        let paste_tree = if include_tree {
            WindowsPasteTree::from_rows(shell, rows, target)
        } else {
            None
        };
        Some(Self { target, paste_tree })
    }

    /// 同一对采样分别判断稳定性。子树波动不能影响普通输入或新 PTY 就绪。
    pub fn stable(mut sample: impl FnMut() -> Option<Self>) -> Option<Self> {
        let before = sample();
        let mut after = sample()?;
        let before = before?;
        if before.target != after.target {
            return None;
        }
        if before.paste_tree != after.paste_tree {
            after.paste_tree = None;
        }
        Some(after)
    }
}

#[cfg(windows)]
pub fn windows_input_sample_for_fd(
    fd: &crate::pty::writer_store::FgDetectFd,
    catalog: &Catalog,
    include_tree: bool,
) -> Option<WindowsInputSample> {
    WindowsInputSample::from_rows(
        fd.shell_pid()? as i32,
        &crate::agents::running::process_snapshot(),
        catalog,
        process_started_at,
        include_tree,
    )
}

/// 真实输入目标采样；Windows仅在后台使用，Unix受付复用上面的快路径。
pub fn input_instance_for_fd(
    fd: &crate::pty::writer_store::FgDetectFd,
    _catalog: &Catalog,
) -> Option<InstanceIdentity> {
    #[cfg(unix)]
    let identity = foreground_instance_for_fd(fd)?;
    #[cfg(windows)]
    let identity = windows_input_sample_for_fd(fd, _catalog, false)?.target;
    #[cfg(not(any(unix, windows)))]
    let identity = {
        let _ = fd;
        return None;
    };
    // 新输入不猜未知启动时间；不改变既有实例API的兼容返回。
    (identity.started_at != 0).then_some(identity)
}

/// 进程启动时间(平台实现)。
pub fn process_started_at(pid: i32) -> u64 {
    platform::process_started_at(pid)
}

/// 仅取目标进程的实际工作目录；PID 换代或读取失败时不使用 PTY 自报目录。
pub fn process_cwd(identity: InstanceIdentity) -> Option<String> {
    if identity.pid <= 0 || identity.started_at == 0 {
        return None;
    }
    let cwd = platform::process_cwd(identity)?;
    cwd.is_absolute()
        .then(|| cwd.into_os_string().into_string().ok())?
}

#[cfg(unix)]
mod platform {
    use super::*;

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub(super) fn process_cwd(identity: InstanceIdentity) -> Option<std::path::PathBuf> {
        if process_started_at(identity.pid) != identity.started_at {
            return None;
        }
        let cwd = read_process_cwd(identity.pid)?;
        (process_started_at(identity.pid) == identity.started_at).then_some(cwd)
    }

    #[cfg(target_os = "macos")]
    fn read_process_cwd(pid: i32) -> Option<std::path::PathBuf> {
        use std::os::unix::ffi::OsStrExt;

        // SAFETY: flavor 与本地定长缓冲匹配，只解析完整返回，不越过 vip_path。
        let mut info: libc::proc_vnodepathinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of_val(&info) as libc::c_int;
        let read = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDVNODEPATHINFO,
                0,
                (&mut info as *mut libc::proc_vnodepathinfo).cast(),
                size,
            )
        };
        if read != size {
            return None;
        }
        let path = info.pvi_cdir.vip_path.as_flattened();
        let end = path.iter().position(|&byte| byte == 0)?;
        let bytes: Vec<_> = path[..end].iter().map(|&byte| byte as u8).collect();
        Some(std::ffi::OsStr::from_bytes(&bytes).into())
    }

    #[cfg(target_os = "linux")]
    fn read_process_cwd(pid: i32) -> Option<std::path::PathBuf> {
        std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    pub(super) fn process_cwd(_identity: InstanceIdentity) -> Option<std::path::PathBuf> {
        None
    }

    pub(super) fn foreground_instance(
        writers: &TerminalWriterStore,
        tab_id: &str,
        _catalog: &Catalog,
    ) -> Option<InstanceIdentity> {
        let (_, _, fd) = writers.handles(tab_id)?;
        super::foreground_instance_for_fd(&fd)
    }

    /// macOS:`proc_pidinfo(PROC_PIDTBSDINFO)` → `pbi_start_tvsec/tvusec`。
    #[cfg(target_os = "macos")]
    pub(super) fn process_started_at(pid: i32) -> u64 {
        bsd_process_started_at(pid).unwrap_or(0)
    }

    #[cfg(target_os = "macos")]
    fn bsd_process_started_at(pid: i32) -> std::io::Result<u64> {
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
        // SAFETY:proc_pidinfo 按 size 写入 proc_bsdinfo;缓冲区是本地零初始化的
        // 定长结构,大小与 flavor 匹配。
        let rc = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTBSDINFO,
                0,
                &mut info as *mut libc::proc_bsdinfo as *mut libc::c_void,
                size,
            )
        };
        if rc == 0 {
            return Err(std::io::Error::last_os_error());
        }
        if rc != size {
            return Err(std::io::ErrorKind::InvalidData.into());
        }
        Ok(encode_start_time(
            info.pbi_start_tvsec,
            info.pbi_start_tvusec,
        ))
    }

    /// `sudo` 等切换有效 UID 的程序仍是 PTY 的前台进程，公开的
    /// KERN_PROC_PID 可以读取 PROC_PIDTBSDINFO 不再提供的启动时间。
    #[cfg(target_os = "macos")]
    pub(super) fn local_terminal_input_start_time(pid: i32) -> Option<(u64, bool)> {
        match bsd_process_started_at(pid) {
            Ok(started_at) => return Some((started_at, false)),
            Err(error) if error.raw_os_error() == Some(libc::EPERM) => {}
            Err(_) => return None,
        }
        unsafe extern "C" {
            fn kaya_macos_user_input_process_start_time(
                pid: libc::pid_t,
                started_at: *mut libc::timeval,
            ) -> libc::c_int;
        }
        let mut started_at = libc::timeval {
            tv_sec: 0,
            tv_usec: 0,
        };
        // SAFETY: C 函数只向本地、可写且布局一致的 timeval 写入。
        if unsafe { kaya_macos_user_input_process_start_time(pid, &mut started_at) } == 0 {
            return None;
        }
        Some((
            encode_start_time(started_at.tv_sec as u64, started_at.tv_usec as u64),
            true,
        ))
    }

    #[cfg(target_os = "macos")]
    fn encode_start_time(seconds: u64, microseconds: u64) -> u64 {
        // 人工输入与 runtime 的实例代号必须相同，才能按归属撤销等待票。
        (seconds << 20) | (microseconds / 1000)
    }

    /// 组长是否确已退出(ESRCH)或成为尚未被父进程回收的僵尸进程(`SZOMB`)。
    /// 跨 UID 存活进程在 `kill(pid, 0)` 时返回 `EPERM` —— 仍视为存活(`false`),
    /// 不触发成员枚举回退,从而绝不削弱 `EPERM` 保护。
    ///
    /// 当 `kill(pid, 0) == 0`(同 UID 进程条目尚存在)时,进一步通过
    /// `kaya_macos_probe_pid_sysctl` 三态探测内核状态:仅当内核明确回报
    /// `rc == 0`(`SZOMB` 僵尸或已退出)时返回 `true`,存活(`1`)与未知(`-1`)
    /// 均保持 `false`(fail-closed)。
    #[cfg(target_os = "macos")]
    pub(super) fn foreground_leader_gone(pid: i32) -> bool {
        unsafe extern "C" {
            fn kaya_macos_probe_pid_sysctl(
                pid: libc::pid_t,
                started_at: *mut libc::timeval,
                out_reason: *mut libc::c_int,
            ) -> libc::c_int;
        }
        // SAFETY: signal 0 只做存在性探测,不发送实际信号。
        if unsafe { libc::kill(pid, 0) } != 0 {
            return std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
        }
        let mut reason: libc::c_int = 0;
        // SAFETY: `started_at` 允许为 null,C helper 仅在非空时写入时间,并向 `reason` 写入状态码。
        let rc = unsafe { kaya_macos_probe_pid_sysctl(pid, std::ptr::null_mut(), &mut reason) };
        rc == 0
    }

    /// KERN_PROC_PGRP 枚举出的单个有效组成员(只含 pid 与启动时间元数据)。
    #[cfg(target_os = "macos")]
    #[repr(C)]
    #[derive(Debug, Clone, Copy)]
    pub(super) struct GroupMember {
        pub(super) pid: libc::pid_t,
        pub(super) start_sec: i64,
        pub(super) start_usec: i64,
    }

    /// 组内有效成员上限:远超任何真实管道规模;越界 fail-closed,
    /// 不无界分配。
    #[cfg(target_os = "macos")]
    pub(super) const MAX_GROUP_MEMBERS: usize = 256;

    /// 确定性选择:按 (start_sec, start_usec, pid) 取最新存活成员。
    /// 与枚举顺序无关;纯函数,边界由单测锁定。
    #[cfg(target_os = "macos")]
    pub(super) fn select_latest_group_member(members: &[GroupMember]) -> Option<i32> {
        members
            .iter()
            .max_by_key(|member| (member.start_sec, member.start_usec, member.pid))
            .map(|member| member.pid)
    }

    /// FFI 返回界限封装:当 `overflow != 0`、`count <= 0` 或 `count > MAX_GROUP_MEMBERS`
    /// 时返回 `None`(fail-closed),防止异常 FFI 返回值越界或静默截断。
    #[cfg(target_os = "macos")]
    pub(super) fn select_group_member_from_ffi(
        members: &[GroupMember; MAX_GROUP_MEMBERS],
        count: libc::c_int,
        overflow: libc::c_int,
    ) -> Option<i32> {
        if overflow != 0 || count <= 0 || (count as usize) > MAX_GROUP_MEMBERS {
            return None;
        }
        select_latest_group_member(&members[..count as usize])
    }

    /// 死组长回退的定向枚举:经 KERN_PROC_PGRP 读取**该前台进程组**的
    /// 存活成员(不做全量进程表扫描),返回最新成员 pid。无有效候选、
    /// 成员越界或 sysctl 失败均返回 None(fail-closed)。候选身份仍须
    /// 由调用方走原严格 / 本地读取路径复核。
    #[cfg(target_os = "macos")]
    pub(super) fn group_latest_member(pgid: i32) -> Option<i32> {
        unsafe extern "C" {
            fn kaya_macos_foreground_group_members(
                pgid: libc::pid_t,
                out: *mut GroupMember,
                capacity: libc::c_int,
                overflow: *mut libc::c_int,
            ) -> libc::c_int;
        }
        let mut members = [GroupMember {
            pid: 0,
            start_sec: 0,
            start_usec: 0,
        }; MAX_GROUP_MEMBERS];
        let mut overflow = 0;
        // SAFETY: C 函数只在 capacity 界限内写入本地数组;组记录超过
        // 上限时置 overflow 并返回 0,绝不越界。
        let count = unsafe {
            kaya_macos_foreground_group_members(
                pgid,
                members.as_mut_ptr(),
                MAX_GROUP_MEMBERS as libc::c_int,
                &mut overflow,
            )
        };
        select_group_member_from_ffi(&members, count, overflow)
    }

    /// Linux:`/proc/<pid>/stat` 第 22 个字段 = 启动时间(clock ticks)。
    #[cfg(target_os = "linux")]
    pub(super) fn process_started_at(pid: i32) -> u64 {
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            return 0;
        };
        // 第二个 ')' 之后是其余字段(第 3 个字段起)→ 启动时间是第 22 个。
        let Some(close) = stat.rfind(')') else {
            return 0;
        };
        let fields: Vec<&str> = stat[close + 1..].split_whitespace().collect();
        fields
            .get(19)
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0)
    }

    /// 其余 unix:取不到启动时间(退化为只比 pid)。
    #[cfg(all(unix, not(any(target_os = "macos", target_os = "linux"))))]
    pub(super) fn process_started_at(_pid: i32) -> u64 {
        0
    }
}

#[cfg(windows)]
mod platform {
    use super::*;

    pub(super) fn process_cwd(identity: InstanceIdentity) -> Option<std::path::PathBuf> {
        use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
        let pid = Pid::from_u32(identity.pid as u32);
        let mut sys = System::new();
        sys.refresh_processes_specifics(
            ProcessesToUpdate::Some(&[pid]),
            true,
            ProcessRefreshKind::nothing().with_cwd(UpdateKind::Always),
        );
        let process = sys.process(pid)?;
        (process.start_time() == identity.started_at)
            .then(|| process.cwd())?
            .map(ToOwned::to_owned)
    }

    pub(super) fn foreground_instance(
        writers: &TerminalWriterStore,
        tab_id: &str,
        catalog: &Catalog,
    ) -> Option<InstanceIdentity> {
        // ConPTY 没有前台进程组:恒定的会话 shell pid 认不出「同 agent
        // 换实例」—— 走进程树匹配拿 **CLI 进程自己的 pid**。
        let (_writer, _alive, fd) = writers.handles(tab_id)?;
        let shell_pid = fd.shell_pid()?;
        let rows = crate::agents::running::process_snapshot();
        let pid = super::subtree_instance_pid(shell_pid as i32, &rows, catalog, false)?;
        Some(InstanceIdentity {
            pid,
            started_at: super::process_started_at(pid),
        })
    }

    /// Windows:sysinfo 的进程启动时间(Unix epoch 秒)。
    ///
    /// 启动时间不是 refresh kind(sysinfo 首次见到该进程时就记下),按
    /// 既有 Windows 快照的同一形态枚举即可。
    pub(super) fn process_started_at(pid: i32) -> u64 {
        use sysinfo::{Pid, ProcessRefreshKind, RefreshKind, System, UpdateKind};
        let kind = ProcessRefreshKind::nothing()
            .with_exe(UpdateKind::OnlyIfNotSet)
            .with_cmd(UpdateKind::OnlyIfNotSet);
        let sys = System::new_with_specifics(RefreshKind::nothing().with_processes(kind));
        sys.process(Pid::from_u32(pid as u32))
            .map(|p| p.start_time())
            .unwrap_or(0)
    }
}

#[cfg(not(any(unix, windows)))]
mod platform {
    use super::*;

    pub(super) fn process_cwd(_identity: InstanceIdentity) -> Option<std::path::PathBuf> {
        None
    }

    pub(super) fn foreground_instance(
        _writers: &TerminalWriterStore,
        _tab_id: &str,
        _catalog: &Catalog,
    ) -> Option<InstanceIdentity> {
        None
    }

    pub(super) fn process_started_at(_pid: i32) -> u64 {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    #[test]
    fn process_cwd_requires_the_current_start_time() {
        let pid = std::process::id() as i32;
        let started_at = process_started_at(pid);
        let identity = InstanceIdentity { pid, started_at };
        let sampled = std::path::PathBuf::from(process_cwd(identity).unwrap());
        assert_eq!(
            sampled.canonicalize().unwrap(),
            std::env::current_dir().unwrap().canonicalize().unwrap()
        );
        assert!(process_cwd(InstanceIdentity {
            started_at: started_at + 1,
            ..identity
        })
        .is_none());
    }

    #[test]
    fn windows_input_pid_selection_covers_cold_shell_agent_and_unknown_snapshot() {
        let catalog = crate::agents::catalog::load_catalog_from(None);
        let shell = crate::agents::running::parse_ps_table("10 1 powershell");
        assert_eq!(subtree_instance_pid(10, &shell, &catalog, true), Some(10));
        assert_eq!(subtree_instance_pid(10, &shell, &catalog, false), None);
        let agent = crate::agents::running::parse_ps_table("10 1 powershell\n20 10 kimi");
        assert_eq!(subtree_instance_pid(10, &agent, &catalog, true), Some(20));
        assert_eq!(subtree_instance_pid(10, &agent, &catalog, false), Some(20));
        assert_eq!(subtree_instance_pid(10, &[], &catalog, true), None);
        assert_eq!(subtree_instance_pid(99, &agent, &catalog, true), None);
    }

    fn windows_row(pid: i32, parent: i32, start: u64) -> crate::agents::running::ProcRow {
        use crate::agents::running::{proc_row_windows, NativeProcessCommand};
        let name = if pid == 10 { "pwsh.exe" } else { "ssh.exe" };
        let mut row = proc_row_windows(pid, parent, name, &[name.to_owned()]);
        if let Some(NativeProcessCommand::Windows { started_at, .. }) = &mut row.native_command {
            *started_at = start;
        }
        row
    }

    #[test]
    fn windows_paste_distinguishes_ssh_from_shell_without_changing_input_pid() {
        let catalog = crate::agents::catalog::load_catalog_from(None);
        let mut rows = [
            windows_row(10, 1, 1),
            windows_row(20, 10, 2),
            windows_row(30, 20, 3),
            windows_row(40, 1, 0),
        ];
        let sample =
            |rows: &[_]| WindowsInputSample::from_rows(10, rows, &catalog, |_| 1, true).unwrap();
        let ssh = sample(&rows);
        let shell = sample(&rows[..1]);
        assert_eq!(ssh.target, shell.target);
        assert_eq!(ssh.target.generation(), "10:1");
        assert!(ssh.paste_tree.is_some() && shell.paste_tree.is_some());
        assert_ne!(ssh.paste_tree, shell.paste_tree, "SSH 退出后不能续写");
        assert_ne!(ssh, sample(&rows[..2]), "孙进程也参与核验");
        rows.reverse();
        assert_eq!(ssh, sample(&rows[1..]), "枚举顺序和其他会话不影响结果");
        let mut pair = [ssh, shell].into_iter();
        let unstable = WindowsInputSample::stable(|| pair.next()).unwrap();
        assert_eq!(unstable.target.generation(), "10:1");
        assert!(unstable.paste_tree.is_none());
    }

    #[test]
    fn windows_paste_rejects_missing_root_parent_without_changing_plain_target() {
        let catalog = crate::agents::catalog::load_catalog_from(None);
        for parent in [0, -1] {
            let rows = [windows_row(10, parent, 1), windows_row(20, 10, 2)];
            let sample = WindowsInputSample::from_rows(10, &rows, &catalog, |_| 1, true).unwrap();
            assert_eq!(sample.target.generation(), "10:1");
            assert!(sample.paste_tree.is_none(), "root ppid={parent}");
        }
    }

    #[test]
    fn windows_paste_rejects_partial_ambiguous_or_oversized_trees() {
        let tree = |rows: &[_]| {
            WindowsPasteTree::from_rows(
                10,
                rows,
                InstanceIdentity {
                    pid: 10,
                    started_at: 2,
                },
            )
        };
        let root = || windows_row(10, 1, 2);
        let mut missing = windows_row(20, 10, 3);
        missing.native_command = None;
        assert!(tree(&[]).is_none());
        assert!(tree(&[windows_row(10, 1, 1)]).is_none());
        assert!(tree(&[root(), missing]).is_none());
        assert!(tree(&[root(), windows_row(20, 10, 0)]).is_none());
        assert!(tree(&[root(), windows_row(20, 10, 1)]).is_none());
        assert!(tree(&[root(), windows_row(20, 10, 3), windows_row(20, 1, 3)]).is_none());
        assert!(tree(&[windows_row(10, 20, 2), windows_row(20, 10, 2)]).is_none());
        let mut broad = vec![root()];
        broad.extend((11..=74).map(|pid| windows_row(pid, 10, 3)));
        assert!(tree(&broad[..64]).is_some());
        assert!(tree(&broad).is_none());
        let mut deep = vec![root()];
        deep.extend((11..=19).map(|pid| windows_row(pid, pid - 1, 3)));
        assert!(tree(&deep[..9]).is_some());
        assert!(tree(&deep).is_none());
    }

    #[test]
    fn generation_differs_between_instances() {
        let a = InstanceIdentity {
            pid: 4242,
            started_at: 111,
        };
        let b = InstanceIdentity {
            pid: 4242,
            started_at: 222,
        };
        let c = InstanceIdentity {
            pid: 4243,
            started_at: 111,
        };
        assert_ne!(a.generation(), b.generation(), "启动时间不同 → 不同实例");
        assert_ne!(a.generation(), c.generation(), "pid 不同 → 不同实例");
        assert_eq!(a.generation(), a.generation());
    }

    #[test]
    fn generation_without_start_time_falls_back_to_pid() {
        let a = InstanceIdentity {
            pid: 77,
            started_at: 0,
        };
        let b = InstanceIdentity {
            pid: 78,
            started_at: 0,
        };
        assert_ne!(a.generation(), b.generation());
        // 取不到启动时间时代号仍是可比的字符串(前端只逐字比对)。
        assert_eq!(a.generation(), "77:0");
    }

    /// CRITICAL 1(2026-10-30 最终评审):代号必须是**不透明字符串** ——
    /// 打包算术在真实系统上溢出 u64(macOS 的启动时间已移位过)并超出
    /// JS 安全整数范围(经 IPC 往返被四舍五入 → 假「实例已换」)。
    #[test]
    fn generation_is_opaque_string_beyond_js_safe_integer() {
        // Windows 形态的启动时间(unix epoch 秒,约 1.79e9)。旧实现把它
        // 与 pid 打包进一个 u64 → 数值约 7.7e18,**远超** JS 的
        // Number.MAX_SAFE_INTEGER(2^53 = 9.007e15)→ 经 IPC 到前端被
        // 四舍五入 → 「代号变了」的假象。
        let windows_started_at: u64 = 1_787_000_000;
        let identity = InstanceIdentity {
            pid: 4242,
            started_at: windows_started_at,
        };
        let generation = identity.generation();
        assert_eq!(generation, format!("4242:{windows_started_at}"));
        // 逐字往返:不经任何数值转换 → 不丢精度。
        assert_eq!(
            generation.parse::<String>().unwrap(),
            generation,
            "代号必须能逐字往返"
        );
        // 旧打包形态确实越过了 JS 安全整数(这条断言锁住「为什么要改」)。
        let packed = (windows_started_at << 32) | 4242u64;
        assert!(packed > 9_007_199_254_740_993u64, "旧形态越界: {packed}");
        // 新形态的数值部分仍在安全整数内,但**整个代号**仍是字符串 ——
        // 前端逐字比对,不做数值解释。
        assert!(windows_started_at <= 9_007_199_254_740_993u64);
    }

    /// macOS 形态的启动时间(`tvsec << 20 | tvusec/1000`,约 1.9e15)在旧
    /// 实现里再左移 32 位 → **溢出 u64**(debug 构建直接 panic)。
    #[test]
    fn generation_does_not_overflow_for_macos_shaped_start_time() {
        let macos_started_at: u64 = (1_787_000_000u64 << 20) | 123_456;
        let identity = InstanceIdentity {
            pid: 4242,
            started_at: macos_started_at,
        };
        // 旧实现会 panic(debug)/静默回绕(release);新实现只是拼字符串。
        let generation = identity.generation();
        assert_eq!(generation, format!("4242:{macos_started_at}"));
        // 旧形态必然溢出(证明「这条路径以前是坏的」)。
        assert!(macos_started_at > u64::MAX >> 32);
    }

    /// 代号里不得出现任何会被 IPC 数值化解释的结构(纯 ASCII 数字 + 冒号)。
    #[test]
    fn generation_is_ascii_digits_and_colon() {
        let identity = InstanceIdentity {
            pid: 7,
            started_at: 1_787_000_000_000_000_123,
        };
        let generation = identity.generation();
        assert!(
            generation.chars().all(|c| c.is_ascii_digit() || c == ':'),
            "代号形态: {generation}"
        );
        assert_eq!(generation.split(':').count(), 2);
    }

    /// 当前进程自己的启动时间必须取得到(取不到就退化了 —— 这条守住
    /// 「启动时间真的可用」,而不是恒为 0)。
    #[test]
    fn current_process_start_time_is_available() {
        let pid = std::process::id() as i32;
        let started = process_started_at(pid);
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        assert_ne!(started, 0, "当前进程的启动时间必须取得到");
        #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
        assert_eq!(started, 0);
    }

    /// macOS 真实 PTY 夹具:`zsh -f -l` + 受控 TERM/LESS/PATH,用于
    /// `ls -lt | less` 死组长回归。输出由后台线程持续排干 —— tty 缓冲
    /// 写满后 zsh/less 会阻塞,测试将永远等不到状态迁移。
    #[cfg(target_os = "macos")]
    struct LiveShell {
        // 持有 master 保持 PTY 存活;读写分别经 writer / 排干线程的 reader。
        _master: Box<dyn portable_pty::MasterPty + Send>,
        child: Box<dyn portable_pty::Child + Send>,
        writer: std::sync::Arc<std::sync::Mutex<Box<dyn std::io::Write + Send>>>,
        fd: crate::pty::FgDetectFd,
        shell_pid: i32,
        _home: tempfile::TempDir,
    }

    #[cfg(target_os = "macos")]
    impl LiveShell {
        fn spawn_zsh() -> Self {
            let home = tempfile::tempdir().unwrap();
            for i in 0..3 {
                std::fs::write(home.path().join(format!("file-{i}.txt")), b"x\n").unwrap();
            }
            let pair = portable_pty::native_pty_system()
                .openpty(portable_pty::PtySize {
                    rows: 24,
                    cols: 80,
                    pixel_width: 0,
                    pixel_height: 0,
                })
                .unwrap();
            let mut command = portable_pty::CommandBuilder::new("/bin/zsh");
            command.args(["-f", "-l"]);
            command.env_clear();
            command.env("HOME", home.path());
            command.env("TERM", "xterm-256color");
            command.env("LESS", "");
            command.env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin");
            command.cwd(home.path());
            let child = pair.slave.spawn_command(command).unwrap();
            drop(pair.slave);
            let writer = pair.master.take_writer().unwrap();
            let fd = crate::pty::dup_master_fd(&*pair.master).unwrap();
            let shell_pid = child.process_id().unwrap() as i32;
            let mut reader = pair.master.try_clone_reader().unwrap();
            std::thread::spawn(move || {
                let mut buf = [0u8; 8192];
                loop {
                    match std::io::Read::read(&mut reader, &mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                }
            });
            Self {
                _master: pair.master,
                child,
                writer: std::sync::Arc::new(std::sync::Mutex::new(writer)),
                fd,
                shell_pid,
                _home: home,
            }
        }

        fn write(&self, bytes: &[u8]) {
            use std::io::Write;
            let mut writer = self.writer.lock().unwrap();
            writer.write_all(bytes).unwrap();
            writer.flush().unwrap();
        }

        fn foreground_pgid(&self) -> i32 {
            nix::unistd::tcgetpgrp(self.fd.as_fd())
                .map(|pid| pid.as_raw())
                .unwrap_or(-1)
        }

        /// 执行精确的 `ls -lt | less` 并条件轮询到「组长已退出且被回收、
        /// 组内仍有存活成员」的死组长状态;不靠固定 sleep 判断就绪。
        fn start_dead_leader_pipeline(&self) -> i32 {
            self.write(b"ls -lt | less\r");
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            loop {
                let pgid = self.foreground_pgid();
                if pgid > 0 && pgid != self.shell_pid && process_gone(pgid) && group_alive(pgid) {
                    return pgid;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "死组长 less 状态未就绪: pgid={pgid} shell={}",
                    self.shell_pid
                );
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }

        fn wait_shell_foreground(&self) {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            loop {
                if self.foreground_pgid() == self.shell_pid {
                    return;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "less 退出后原 shell 未回到前台"
                );
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }
    }

    #[cfg(target_os = "macos")]
    impl Drop for LiveShell {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    /// 进程是否确已退出(ESRCH);跨 UID 存活进程返回 EPERM,不算退出。
    #[cfg(target_os = "macos")]
    fn process_gone(pid: i32) -> bool {
        // SAFETY:signal 0 只做存在性探测,不发送实际信号。
        (unsafe { libc::kill(pid, 0) }) != 0
            && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
    }

    /// 进程组内是否仍有存活成员(负 pid = 进程组)。
    #[cfg(target_os = "macos")]
    fn group_alive(pgid: i32) -> bool {
        // SAFETY:signal 0 只做存在性探测,不发送实际信号。
        (unsafe { libc::kill(-pgid, 0) }) == 0
    }

    /// 测试侧数组成员:固定 `ps -axo pid=,pgid=,stat=`,返回该组内非僵尸
    /// 成员 pid。仅测试取证使用 —— 生产路径不做全量 ps。
    #[cfg(target_os = "macos")]
    fn live_group_members(pgid: i32) -> Vec<i32> {
        let output = std::process::Command::new("/bin/ps")
            .args(["-axo", "pid=,pgid=,stat="])
            .output()
            .unwrap();
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| {
                let mut parts = line.split_whitespace();
                let pid: i32 = parts.next()?.parse().ok()?;
                let row_pgid: i32 = parts.next()?.parse().ok()?;
                let stat = parts.next()?;
                (row_pgid == pgid && !stat.starts_with('Z')).then_some(pid)
            })
            .collect()
    }

    /// 2026-11-28 真实回归:`ls -lt | less` 的组长(ls)先退出并被回收,
    /// less 以另一个 PID 留在同一前台进程组。此前三条身份路径都只看组长
    /// 启动时间(得到 0/None),终端输入被同一身份校验挡死 —— q、方向键
    /// 甚至独立 Ctrl+C 都写不进去,终端看似卡死。身份锚必须回退到组内
    /// 最新存活成员。
    #[cfg(target_os = "macos")]
    #[test]
    fn dead_group_leader_falls_back_to_surviving_member_identity() {
        let shell = LiveShell::spawn_zsh();
        let pgid = shell.start_dead_leader_pipeline();
        // 严格路径:回退到组内成员(less),启动时间可读,两次采样稳定。
        let strict =
            foreground_instance_for_fd(&shell.fd).expect("死组长必须回退到组内最新存活成员");
        assert_ne!(strict.pid, pgid, "身份锚不得再是已退出的组长");
        assert_ne!(strict.started_at, 0, "成员启动时间必须可读");
        assert_eq!(
            foreground_instance_for_fd(&shell.fd),
            Some(strict),
            "两次采样必须选中同一成员"
        );
        // 本地输入路径:同 UID 成员不得走 EPERM 回退,身份与严格路径一致。
        let (local, used_fallback) =
            local_terminal_input_instance_for_fd(&shell.fd).expect("本地输入路径同样回退");
        assert_eq!(local, strict);
        assert!(!used_fallback, "同 UID 成员不得标记 EPERM 回退来源");
        // 共享输入路径(terminal_write / agent_launch / coordination)同样受益。
        let catalog = crate::agents::catalog::load_catalog_from(None);
        assert_eq!(input_instance_for_fd(&shell.fd, &catalog), Some(strict));
        // 身份恢复后 q 能真实送达 less:退出后原 shell 回到前台。
        shell.write(b"q");
        shell.wait_shell_foreground();
        // less 退出后身份回到原 shell 组长,回退不残留。
        let restored = foreground_instance_for_fd(&shell.fd).unwrap();
        assert_eq!(restored.pid, shell.shell_pid);
        assert_ne!(restored.started_at, 0);
    }

    /// 普通单进程前台(less 自己就是组长且存活):身份必须仍是组长本身,
    /// 死组长回退不得改写可读组长的既有行为。
    #[cfg(target_os = "macos")]
    #[test]
    fn live_single_process_leader_identity_is_unchanged() {
        let shell = LiveShell::spawn_zsh();
        shell.write(b"less file-0.txt\r");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let pgid = loop {
            let pgid = shell.foreground_pgid();
            if pgid > 0
                && pgid != shell.shell_pid
                && !process_gone(pgid)
                && process_started_at(pgid) != 0
            {
                break pgid;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "单进程 less 未进入前台: pgid={pgid}"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        let strict = foreground_instance_for_fd(&shell.fd).unwrap();
        assert_eq!(strict.pid, pgid, "可读组长必须保持组长身份");
        assert_eq!(strict.started_at, process_started_at(pgid));
        let (local, used_fallback) = local_terminal_input_instance_for_fd(&shell.fd).unwrap();
        assert_eq!(local, strict);
        assert!(!used_fallback);
        shell.write(b"q");
        shell.wait_shell_foreground();
    }

    /// 死组长 + 组内多个存活成员:`ls -lt | (less & wait)` 中 ls 被回收后,
    /// 管道 subshell 与 less 都留在同一前台进程组(该形态已在本机真实
    /// 验证:subshell 与 less 均非僵尸、less 不停顿、q 退出后无遗留)。
    /// 身份锚必须确定性地落在最新存活成员上,严格/本地路径两次采样一致;
    /// 清理后旧进程组不得有遗留。
    #[cfg(target_os = "macos")]
    #[test]
    fn dead_group_leader_with_multiple_surviving_members_is_stable() {
        let shell = LiveShell::spawn_zsh();
        shell.write(b"ls -lt | (less & wait)\r");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let pgid = loop {
            let pgid = shell.foreground_pgid();
            if pgid > 0 && pgid != shell.shell_pid && process_gone(pgid) {
                // 就绪条件必须实际证明至少两个非僵尸组成员。
                if live_group_members(pgid).len() >= 2 {
                    break pgid;
                }
            }
            assert!(
                std::time::Instant::now() < deadline,
                "多成员死组长状态未就绪: pgid={pgid}"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        let members = live_group_members(pgid);
        assert!(
            members.len() >= 2,
            "必须实际存在多个非僵尸组成员: {members:?}"
        );
        // 严格路径:身份锚是可读的最新存活成员,两次采样一致。
        let strict = foreground_instance_for_fd(&shell.fd).expect("多成员死组长必须回退到组内成员");
        assert_ne!(strict.pid, pgid, "身份锚不得再是已退出的组长");
        assert_ne!(strict.started_at, 0);
        assert!(
            members.contains(&strict.pid),
            "身份锚必须是真实组内存活成员: anchor={} members={members:?}",
            strict.pid
        );
        assert_eq!(
            foreground_instance_for_fd(&shell.fd),
            Some(strict),
            "两次采样必须选中同一成员"
        );
        // 本地输入路径:同 UID 成员不得走 EPERM 回退,身份与严格路径一致。
        let (local, used_fallback) =
            local_terminal_input_instance_for_fd(&shell.fd).expect("本地输入路径同样回退");
        assert_eq!(local, strict);
        assert!(!used_fallback, "同 UID 成员不得标记 EPERM 回退来源");
        // 真实 q 退出 less → subshell 收尾 → 原 shell 回前台;旧进程组
        // 不得有遗留成员(条件轮询,不靠固定 sleep)。
        shell.write(b"q");
        shell.wait_shell_foreground();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let leftover = live_group_members(pgid);
            if leftover.is_empty() {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "旧进程组不得有遗留成员: {leftover:?}"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    /// 候选选择的纯函数边界:空集、最新优先、与枚举顺序无关、同刻取大 pid。
    #[cfg(target_os = "macos")]
    #[test]
    fn group_member_selection_is_deterministic() {
        let member = |pid, start_sec, start_usec| platform::GroupMember {
            pid,
            start_sec,
            start_usec,
        };
        assert_eq!(platform::select_latest_group_member(&[]), None);
        assert_eq!(
            platform::select_latest_group_member(&[member(10, 5, 0)]),
            Some(10)
        );
        // 启动时间最新者优先,与枚举顺序无关。
        for members in [
            [member(10, 5, 0), member(11, 6, 0), member(12, 5, 1)],
            [member(12, 5, 1), member(11, 6, 0), member(10, 5, 0)],
        ] {
            assert_eq!(platform::select_latest_group_member(&members), Some(11));
        }
        // 秒相同比微秒。
        assert_eq!(
            platform::select_latest_group_member(&[member(10, 5, 1), member(11, 5, 2)]),
            Some(11)
        );
        // 同刻并列取大 pid —— 确定性,不依赖枚举顺序。
        for members in [
            [member(10, 5, 0), member(12, 5, 0), member(11, 5, 0)],
            [member(11, 5, 0), member(12, 5, 0), member(10, 5, 0)],
        ] {
            assert_eq!(platform::select_latest_group_member(&members), Some(12));
        }
    }

    /// 死组长判定的门条件:只有 ESRCH(组长确已退出并被回收)才算死组长。
    /// 跨 UID 存活(EPERM)与 root 下的成功读取都必须判为「不算死组长」,
    /// 否则存活组长的既有路径会被回退改写。
    #[cfg(target_os = "macos")]
    #[test]
    fn foreground_leader_gone_only_on_esrch() {
        // 不存在的长生命周期外 pid → ESRCH → 死组长。
        assert!(platform::foreground_leader_gone(i32::MAX));
        // 存活的跨 UID 组长(launchd,PID 1):非 root 时 kill 返回 EPERM、
        // root 时成功,两种情况都必须返回 false。
        assert!(!platform::foreground_leader_gone(1));
    }

    /// 无有效候选仍未知(fail-closed):不存在的进程组、非法 pgid 都
    /// 不得造出身份。
    #[cfg(target_os = "macos")]
    #[test]
    fn group_member_enumeration_without_valid_candidate_stays_unknown() {
        assert_eq!(platform::group_latest_member(0), None);
        assert_eq!(platform::group_latest_member(-1), None);
        assert_eq!(platform::group_latest_member(i32::MAX), None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_local_terminal_identity_preserves_sample_provenance() {
        // launchd 是稳定的跨 UID 样本，不依赖 sudoers 或交互式认证。
        let (started_at, used_fallback) = platform::local_terminal_input_start_time(1).unwrap();
        assert_ne!(started_at, 0);
        // SAFETY: geteuid 只读取当前进程的有效 UID。
        if unsafe { libc::geteuid() } != 0 {
            assert_eq!(process_started_at(1), 0);
            assert!(used_fallback);
        } else {
            assert_eq!((started_at, used_fallback), (process_started_at(1), false));
        }
        assert_eq!(platform::local_terminal_input_start_time(i32::MAX), None);

        let pid = std::process::id() as i32;
        assert_eq!(
            platform::local_terminal_input_start_time(pid),
            Some((process_started_at(pid), false))
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn select_group_member_from_ffi_bounds_out_of_range_counts() {
        let mut members = [platform::GroupMember {
            pid: 1,
            start_sec: 1,
            start_usec: 0,
        }; platform::MAX_GROUP_MEMBERS];
        members[0] = platform::GroupMember {
            pid: 42,
            start_sec: 100,
            start_usec: 0,
        };
        members[platform::MAX_GROUP_MEMBERS - 1] = platform::GroupMember {
            pid: 99,
            start_sec: 200,
            start_usec: 0,
        };

        assert_eq!(platform::select_group_member_from_ffi(&members, 0, 0), None);
        assert_eq!(
            platform::select_group_member_from_ffi(&members, -1, 0),
            None
        );
        assert_eq!(
            platform::select_group_member_from_ffi(&members, libc::c_int::MIN, 0),
            None
        );
        assert_eq!(platform::select_group_member_from_ffi(&members, 2, 1), None);
        assert_eq!(
            platform::select_group_member_from_ffi(&members, 1, 0),
            Some(42)
        );
        assert_eq!(
            platform::select_group_member_from_ffi(
                &members,
                platform::MAX_GROUP_MEMBERS as libc::c_int,
                0
            ),
            Some(99)
        );
        assert_eq!(
            platform::select_group_member_from_ffi(
                &members,
                platform::MAX_GROUP_MEMBERS as libc::c_int + 1,
                0
            ),
            None
        );
        assert_eq!(
            platform::select_group_member_from_ffi(&members, libc::c_int::MAX, 0),
            None
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn foreground_leader_gone_detects_unreaped_zombie_child_and_alive_self() {
        assert!(!platform::foreground_leader_gone(std::process::id() as i32));

        // SAFETY: 仅在测试中 fork 子进程并立即 `_exit(0)`，随后通过 `waitid(WNOWAIT)` 确认僵尸态，最后 `waitpid` 回收。
        let child_pid = unsafe { libc::fork() };
        assert!(child_pid >= 0, "fork failed");
        if child_pid == 0 {
            unsafe { libc::_exit(0) };
        }

        let mut siginfo: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let wait_rc = unsafe {
            libc::waitid(
                libc::P_PID,
                child_pid as libc::id_t,
                &mut siginfo,
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        assert_eq!(wait_rc, 0, "waitid(WNOWAIT) failed");
        assert!(platform::foreground_leader_gone(child_pid));

        let mut status: libc::c_int = 0;
        let reaped = unsafe { libc::waitpid(child_pid, &mut status, 0) };
        assert_eq!(reaped, child_pid);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_parse_group_members_enforces_overflow_bounds_and_enomem() {
        unsafe extern "C" {
            fn kaya_macos_parse_group_members(
                pgid: libc::pid_t,
                raw_list: *const libc::c_void,
                size: libc::size_t,
                cap: libc::size_t,
                sysctl_rc: libc::c_int,
                sysctl_errno: libc::c_int,
                out: *mut platform::GroupMember,
                capacity: libc::c_int,
                overflow: *mut libc::c_int,
            ) -> libc::c_int;
        }

        let pid = std::process::id() as libc::pid_t;
        // SAFETY: getpgrp 查询当前进程组 ID。
        let pgid = unsafe { libc::getpgrp() };
        let mut mib = [libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_PID, pid];
        // 使用 8 字节对齐缓冲保存真实 kinfo_proc 记录，不硬编码内核结构体布局。
        let mut record_words = vec![0u64; 256];
        let mut kinfo_size = record_words.len() * std::mem::size_of::<u64>();
        // SAFETY: mib 与可写对齐缓冲传给 KERN_PROC_PID 读取当前进程单条记录。
        let rc = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                mib.len() as libc::c_uint,
                record_words.as_mut_ptr().cast(),
                &mut kinfo_size,
                std::ptr::null_mut(),
                0,
            )
        };
        assert_eq!(rc, 0);
        assert!(kinfo_size > 0);
        assert_eq!(kinfo_size % std::mem::size_of::<u64>(), 0);
        let record_u64s = kinfo_size / std::mem::size_of::<u64>();
        let single_record = &record_words[..record_u64s];

        // 构造 257 条有效记录（保持 8 字节对齐）。
        let total_records = platform::MAX_GROUP_MEMBERS + 1;
        let mut many_words = Vec::with_capacity(record_u64s * total_records);
        for _ in 0..total_records {
            many_words.extend_from_slice(single_record);
        }

        let mut out = [platform::GroupMember {
            pid: 0,
            start_sec: 0,
            start_usec: 0,
        }; platform::MAX_GROUP_MEMBERS];

        // 1) 正好 256 条有效记录：成功返回 256 且 overflow == 0。
        let mut overflow = -1;
        let count_256 = unsafe {
            kaya_macos_parse_group_members(
                pgid,
                many_words.as_ptr().cast(),
                platform::MAX_GROUP_MEMBERS * kinfo_size,
                platform::MAX_GROUP_MEMBERS * kinfo_size,
                0,
                0,
                out.as_mut_ptr(),
                platform::MAX_GROUP_MEMBERS as libc::c_int,
                &mut overflow,
            )
        };
        assert_eq!(overflow, 0);
        assert_eq!(count_256, platform::MAX_GROUP_MEMBERS as libc::c_int);
        assert_eq!(out[0].pid, pid);

        // 2) >256 条记录（written >= capacity）：fail-closed 置 overflow = 1 并返回 0。
        overflow = 0;
        let count_257 = unsafe {
            kaya_macos_parse_group_members(
                pgid,
                many_words.as_ptr().cast(),
                total_records * kinfo_size,
                total_records * kinfo_size,
                0,
                0,
                out.as_mut_ptr(),
                platform::MAX_GROUP_MEMBERS as libc::c_int,
                &mut overflow,
            )
        };
        assert_eq!(count_257, 0);
        assert_eq!(overflow, 1);

        // 3) size > cap：fail-closed 置 overflow = 1 并返回 0。
        overflow = 0;
        let count_size_gt_cap = unsafe {
            kaya_macos_parse_group_members(
                pgid,
                many_words.as_ptr().cast(),
                2 * kinfo_size,
                kinfo_size,
                0,
                0,
                out.as_mut_ptr(),
                platform::MAX_GROUP_MEMBERS as libc::c_int,
                &mut overflow,
            )
        };
        assert_eq!(count_size_gt_cap, 0);
        assert_eq!(overflow, 1);

        // 4) 非对齐 size（半截记录）：fail-closed 置 overflow = 1 并返回 0。
        overflow = 0;
        let count_misaligned = unsafe {
            kaya_macos_parse_group_members(
                pgid,
                many_words.as_ptr().cast(),
                kinfo_size + 1,
                2 * kinfo_size,
                0,
                0,
                out.as_mut_ptr(),
                platform::MAX_GROUP_MEMBERS as libc::c_int,
                &mut overflow,
            )
        };
        assert_eq!(count_misaligned, 0);
        assert_eq!(overflow, 1);

        // 5) sysctl 返回 ENOMEM：fail-closed 置 overflow = 1 并返回 0。
        overflow = 0;
        let count_enomem = unsafe {
            kaya_macos_parse_group_members(
                pgid,
                many_words.as_ptr().cast(),
                kinfo_size,
                kinfo_size,
                -1,
                libc::ENOMEM,
                out.as_mut_ptr(),
                platform::MAX_GROUP_MEMBERS as libc::c_int,
                &mut overflow,
            )
        };
        assert_eq!(count_enomem, 0);
        assert_eq!(overflow, 1);

        // 6) 其他 sysctl 错误（如 EINVAL）：返回 0 且不置 overflow。
        overflow = 1;
        let count_einval = unsafe {
            kaya_macos_parse_group_members(
                pgid,
                many_words.as_ptr().cast(),
                kinfo_size,
                kinfo_size,
                -1,
                libc::EINVAL,
                out.as_mut_ptr(),
                platform::MAX_GROUP_MEMBERS as libc::c_int,
                &mut overflow,
            )
        };
        assert_eq!(count_einval, 0);
        assert_eq!(overflow, 0);
    }
}
