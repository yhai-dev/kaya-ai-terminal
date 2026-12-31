//! 进程身份(PID + 启动时间)与 socket→PID 归属判定(生产 consumer 准入共享层)。
//!
//! 从 `codex_qualification::launch::macos` 提取(Task 3,设计 §5.3):生产网关
//! consumer 准入与资格验证使用**同一套** OS 身份证据与同一处 socket 地址
//! 解码,不得存在两份平行实现。
//! - macOS: `proc_pidinfo` / `proc_pidfdinfo` (`PROC_PIDLISTFDS` + `PROC_PIDFDSOCKETINFO`)，
//!   端口按网络字节序解释(与 lsof 一致),不匹配时不回退到其它解释冒充证据；
//! - Windows: `OpenProcess` + `GetProcessTimes` + `GetExtendedTcpTable(AF_INET, TCP_TABLE_OWNER_PID_CONNECTIONS)`；
//! - Linux: `/proc/{pid}/stat` + `/proc/net/tcp` + `/proc/<pid>/fd/*`；
//! - 其它未知平台一律 `Unsupported`(fail-closed),绝不伪造归属。

use std::net::SocketAddr;

/// 进程身份:PID + 启动时间逐字匹配,防止 PID 复用与迟到清理。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProcessIdentity {
    pub pid: i32,
    pub started_at: u64,
}

/// 三态存活判定：严格区分「明确已退出（ESRCH 或 PID 已被新启动时间复用）」与「无法读取/身份未知」。
/// 回收逻辑严禁将 `Unknown` 误判为已退出。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) enum IdentityStatus {
    Alive,
    Exited,
    Unknown,
}

/// 进程/FD 扫描完整性失败码：禁止截断或读取失败伪装为干净空集。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) enum ProcessScanError {
    Failed,
    Truncated,
    IdentityUnknown,
}

/// 进程内核基础摘要（来自 `PROC_PIDTBSDINFO`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) struct ProcBsdSummary {
    pub(crate) pid: i32,
    pub(crate) ppid: i32,
    pub(crate) pgid: i32,
    pub(crate) started_at: u64,
}

/// socket 属主解析失败形态;consumer 准入对全部 fail-closed(零内容拒绝)。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcessIdentityError {
    /// 找不到匹配该四元组的 socket(含非 IPv4 形态)。
    NotFound,
    /// 多个进程命中同一四元组,无法唯一归属。
    Ambiguous,
    /// 平台不支持 socket→PID 归属(非 macOS;macOS 构建下仅非 macOS
    /// 桩构造,生产核验把任一形态统一拒绝)。
    #[allow(dead_code)]
    Unsupported,
}

#[cfg(target_os = "macos")]
pub(crate) mod macos {
    use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};

    use super::{
        IdentityStatus, ProcBsdSummary, ProcessIdentity, ProcessIdentityError, ProcessScanError,
    };

    // libproc.h 未随 libc crate 暴露的 flavor 常量(值取自 macOS SDK sys/proc_info.h)。
    pub(crate) const PROC_PIDFDSOCKETINFO: libc::c_int = 3;
    pub(crate) const PROX_FDTYPE_VNODE: u32 = 1;
    const PROC_UID_ONLY: u32 = 4;
    const PROX_FDTYPE_SOCKET: libc::c_int = 2;
    const AF_INET: libc::c_int = 2;
    const IPPROTO_TCP: libc::c_int = 6;
    /// in_sockinfo.insi_vflag 的 IPv4 标记(ini_IPV4)。
    const INI_IPV4: u8 = 1;

    /// proc_fileinfo(sys/proc_info.h):socket_fdinfo 与 vnode_fdinfowithpath
    /// 的首成员;与资格验证 launch 模块共用同一布局定义。
    #[repr(C)]
    pub(crate) struct ProcFileinfo {
        pub(crate) fi_openflags: u32,
        pub(crate) fi_status: u32,
        pub(crate) fi_offset: i64,
        pub(crate) fi_type: i32,
        pub(crate) fi_guardflags: u32,
    }

    /// vinfo_stat(sys/proc_info.h):socket_info 与 vnode_info 的 stat 成员。
    #[repr(C)]
    #[allow(dead_code)]
    pub(crate) struct VinfoStat {
        pub(crate) vst_dev: u32,
        pub(crate) vst_mode: u16,
        pub(crate) vst_nlink: u16,
        pub(crate) vst_ino: u64,
        pub(crate) vst_uid: u32,
        pub(crate) vst_gid: u32,
        pub(crate) vst_atime: i64,
        pub(crate) vst_atimensec: i64,
        pub(crate) vst_mtime: i64,
        pub(crate) vst_mtimensec: i64,
        pub(crate) vst_ctime: i64,
        pub(crate) vst_ctimensec: i64,
        pub(crate) vst_birthtime: i64,
        pub(crate) vst_birthtimensec: i64,
        pub(crate) vst_size: i64,
        pub(crate) vst_blocks: i64,
        pub(crate) vst_blksize: i32,
        pub(crate) vst_flags: u32,
        pub(crate) vst_gen: u32,
        pub(crate) vst_rdev: u32,
        pub(crate) vst_qspare: [i64; 2],
    }

    /// vnode_info(sys/proc_info.h)，供 vnode 的 FD 查询共用。
    #[repr(C)]
    pub(crate) struct VnodeInfo {
        pub(crate) vi_stat: VinfoStat,
        pub(crate) vi_type: i32,
        pub(crate) vi_pad: i32,
        pub(crate) vi_fsid: [i32; 2],
    }

    /// sockbuf_info(sys/proc_info.h)。
    #[repr(C)]
    #[allow(dead_code)]
    pub(crate) struct SockbufInfo {
        sbi_cc: u32,
        sbi_hiwat: u32,
        sbi_mbcnt: u32,
        sbi_mbmax: u32,
        sbi_lowat: u32,
        sbi_flags: i16,
        sbi_timeo: i16,
    }

    /// in4in6_addr(sys/proc_info.h)。
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct In4In6Addr {
        i46a_pad32: [u32; 3],
        i46a_addr4: libc::in_addr,
    }

    /// in_sockinfo(sys/proc_info.h)。
    #[repr(C)]
    #[allow(dead_code)]
    #[derive(Clone, Copy)]
    struct InSockinfo {
        insi_fport: i32,
        insi_lport: i32,
        insi_gencnt: u64,
        insi_flags: u32,
        insi_flow: u32,
        insi_vflag: u8,
        insi_ip_ttl: u8,
        rfu_1: u32,
        insi_faddr: In4In6Addr,
        insi_laddr: In4In6Addr,
        insi_v4: u8,
        insi_v6: [u8; 8],
    }

    /// tcp_sockinfo(sys/proc_info.h):首成员即 in_sockinfo。
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct TcpSockinfo {
        tcpsi_ini: InSockinfo,
        #[allow(dead_code)]
        rest: [u8; 128],
    }

    /// socket_info.soi_proto 联合体(sys/proc_info.h)。
    #[repr(C)]
    union SocketProto {
        pri_tcp: TcpSockinfo,
        // 内核 socket_fdinfo 共 792 字节:union 实际占 528 字节(C 侧含更大的
        // un_sockinfo 变体)。缓冲小于内核结构时 proc_pidfdinfo 返回 ENOMEM。
        _pad: [u8; 528],
    }

    /// socket_info(sys/proc_info.h)。
    #[repr(C)]
    struct SocketInfo {
        soi_stat: VinfoStat,
        soi_so: u64,
        soi_pcb: u64,
        soi_type: i32,
        soi_protocol: i32,
        soi_family: i32,
        soi_options: i16,
        soi_linger: i16,
        soi_state: i16,
        soi_qlen: i16,
        soi_incqlen: i16,
        soi_qlimit: i16,
        soi_timeo: i16,
        soi_error: u16,
        soi_oobmark: u32,
        soi_rcv: SockbufInfo,
        soi_snd: SockbufInfo,
        soi_kind: i32,
        rfu_1: u32,
        soi_proto: SocketProto,
    }

    /// socket_fdinfo(sys/proc_info.h)。
    #[repr(C)]
    struct SocketFdinfo {
        pfi: ProcFileinfo,
        psi: SocketInfo,
    }

    const SZOMB: u32 = 5;

    /// `sysctl(KERN_PROC_PID)` 三态探测无法证实存活或退出时的负向原因码。
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    #[allow(dead_code)]
    pub(crate) enum ProbeUnknownReason {
        InvalidPid,
        PermissionDenied,
        OutOfMemory,
        SyscallError,
        ShortRead,
        PidMismatch,
        ZeroStat,
        InvalidTimeval,
        UnexpectedReturn,
    }

    /// `sysctl(KERN_PROC_PID)` 三态探测结果：严禁把任何错误折叠为“已退出”。
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    #[allow(dead_code)]
    pub(crate) enum SysctlProcStatus {
        Alive(u64),
        Exited,
        Unknown(ProbeUnknownReason),
    }

    pub(crate) fn probe_unknown_reason_from_code(code: libc::c_int) -> ProbeUnknownReason {
        match code {
            1 => ProbeUnknownReason::InvalidPid,
            2 => ProbeUnknownReason::PermissionDenied,
            3 => ProbeUnknownReason::OutOfMemory,
            4 => ProbeUnknownReason::SyscallError,
            5 => ProbeUnknownReason::ShortRead,
            6 => ProbeUnknownReason::PidMismatch,
            7 => ProbeUnknownReason::ZeroStat,
            8 => ProbeUnknownReason::InvalidTimeval,
            _ => ProbeUnknownReason::UnexpectedReturn,
        }
    }

    /// 将 `kaya_macos_probe_pid_sysctl` 的三态返回值与 `(started_at, reason_code)` 解码为 `SysctlProcStatus`。
    pub(crate) fn decode_sysctl_probe(
        rc: libc::c_int,
        started_at: libc::timeval,
        reason_code: libc::c_int,
    ) -> SysctlProcStatus {
        match rc {
            0 => SysctlProcStatus::Exited,
            1 => {
                if started_at.tv_sec <= 0
                    || started_at.tv_usec < 0
                    || started_at.tv_usec >= 1_000_000
                {
                    return SysctlProcStatus::Unknown(ProbeUnknownReason::InvalidTimeval);
                }
                let encoded =
                    ((started_at.tv_sec as u64) << 20) | ((started_at.tv_usec as u64) / 1000);
                if encoded == 0 {
                    SysctlProcStatus::Unknown(ProbeUnknownReason::InvalidTimeval)
                } else {
                    SysctlProcStatus::Alive(encoded)
                }
            }
            -1 => SysctlProcStatus::Unknown(probe_unknown_reason_from_code(reason_code)),
            _ => SysctlProcStatus::Unknown(ProbeUnknownReason::UnexpectedReturn),
        }
    }

    /// 通过 `sysctl(KERN_PROC_PID)` 三态 C helper 判定进程状态：
    /// 仅内核明确证实不存在（`ESRCH` / `size == 0` / `SZOMB`）返回 `Exited`；
    /// `EPERM`、`ENOMEM`、短读、`p_pid` 失配、`p_stat == 0` 或非法 `timeval` 一律返回 `Unknown`。
    pub(crate) fn probe_pid_sysctl(pid: i32) -> SysctlProcStatus {
        unsafe extern "C" {
            fn kaya_macos_probe_pid_sysctl(
                pid: libc::pid_t,
                started_at: *mut libc::timeval,
                out_reason: *mut libc::c_int,
            ) -> libc::c_int;
        }
        let mut started_at = libc::timeval {
            tv_sec: 0,
            tv_usec: 0,
        };
        let mut reason: libc::c_int = 0;
        // SAFETY: C helper 仅向调用方本地 `timeval` 与 `c_int` 写入。
        let rc = unsafe { kaya_macos_probe_pid_sysctl(pid, &mut started_at, &mut reason) };
        decode_sysctl_probe(rc, started_at, reason)
    }

    /// 纯决策辅助函数：在 `proc_pidinfo(PROC_PIDTBSDINFO)` 未返回完整 `proc_bsdinfo` 后，
    /// 根据 `(rc, proc_errno)`、`kill(pid, 0) == ESRCH` 与三态 `sysctl` 探测结果分类。
    ///
    /// 仅当内核明确证明进程已退出（`proc_errno == ESRCH`、`kill(pid, 0) == ESRCH`
    /// 或 `sysctl_probe() == Exited`）时返回 `Ok(None)`；`EPERM`、`Alive(_)` 与一切 `Unknown(_)`
    /// 一律 fail-closed 返回 `Err(ProcessScanError::IdentityUnknown)`。
    pub(crate) fn classify_bsdinfo_fallback<K, S>(
        _rc: libc::c_int,
        proc_errno: Option<libc::c_int>,
        kill_zero_is_esrch: K,
        sysctl_probe: S,
    ) -> Result<Option<ProcBsdSummary>, ProcessScanError>
    where
        K: FnOnce() -> bool,
        S: FnOnce() -> SysctlProcStatus,
    {
        if proc_errno == Some(libc::ESRCH) {
            return Ok(None);
        }
        if proc_errno == Some(libc::EPERM) {
            return Err(ProcessScanError::IdentityUnknown);
        }
        if kill_zero_is_esrch() {
            return Ok(None);
        }
        match sysctl_probe() {
            SysctlProcStatus::Exited => Ok(None),
            SysctlProcStatus::Alive(_) | SysctlProcStatus::Unknown(_) => {
                Err(ProcessScanError::IdentityUnknown)
            }
        }
    }

    /// 精确读取进程 BSD 信息：仅在内核明确返回 `ESRCH`（不存在或已进入 `P_LIST_EXITED` 退出态）、
    /// `kill(pid, 0) == ESRCH`、三态 `sysctl` 明确证实已退出或明确 `SZOMB` 僵尸时返回 `Ok(None)`；
    /// `EPERM`、`ENOMEM`、截断短读、字段失配、未知错误或 `started_at == 0`
    /// 一律 fail-closed 返回 `Err(ProcessScanError::IdentityUnknown)`。
    pub(crate) fn probe_bsdinfo(pid: i32) -> Result<Option<ProcBsdSummary>, ProcessScanError> {
        if pid <= 0 {
            return Err(ProcessScanError::IdentityUnknown);
        }
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
        // 先清零线程局部 errno，防止残留错误码干扰 `proc_pidinfo == 0` 分支判断。
        unsafe {
            *libc::__error() = 0;
        }
        let rc = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTBSDINFO,
                0,
                &mut info as *mut libc::proc_bsdinfo as *mut libc::c_void,
                size,
            )
        };
        let proc_errno = std::io::Error::last_os_error().raw_os_error();
        if rc == size {
            if info.pbi_status == SZOMB {
                return Ok(None);
            }
            let started_at = (info.pbi_start_tvsec << 20) | (info.pbi_start_tvusec / 1000);
            if started_at == 0 {
                return Err(ProcessScanError::IdentityUnknown);
            }
            let ppid =
                i32::try_from(info.pbi_ppid).map_err(|_| ProcessScanError::IdentityUnknown)?;
            let pgid =
                i32::try_from(info.pbi_pgid).map_err(|_| ProcessScanError::IdentityUnknown)?;
            return Ok(Some(ProcBsdSummary {
                pid,
                ppid,
                pgid,
                started_at,
            }));
        }
        classify_bsdinfo_fallback(
            rc,
            proc_errno,
            || {
                unsafe {
                    *libc::__error() = 0;
                }
                let kill_rc = unsafe { libc::kill(pid, 0) };
                kill_rc == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
            },
            || probe_pid_sysctl(pid),
        )
    }

    /// 三态存活检查：只有明确 `ESRCH` 或 PID 已被不同 `started_at` 复用时才返回 `Exited`；
    /// 权限不足/查询失败返回 `Unknown`，严禁当作已退出。
    pub(crate) fn probe_identity(identity: ProcessIdentity) -> IdentityStatus {
        if identity.pid <= 0 || identity.started_at == 0 {
            return IdentityStatus::Unknown;
        }
        match probe_bsdinfo(identity.pid) {
            Ok(Some(info)) if info.started_at == identity.started_at => IdentityStatus::Alive,
            Ok(Some(_)) | Ok(None) => IdentityStatus::Exited,
            Err(_) => IdentityStatus::Unknown,
        }
    }

    /// 带余量与重试的完整全机 PID 列表：缓冲填满仍截断返回 `Err(Truncated)`，系统调用失败返回 `Err(Failed)`。
    pub(crate) fn try_all_pids() -> Result<Vec<i32>, ProcessScanError> {
        for _ in 0..5 {
            let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
            if count < 0 {
                return Err(ProcessScanError::Failed);
            }
            let cap =
                ((count as usize).saturating_mul(2)).max((count as usize).saturating_add(256));
            let mut buf = vec![0i32; cap];
            let byte_cap = i32::try_from(std::mem::size_of_val(&buf[..]))
                .map_err(|_| ProcessScanError::Failed)?;
            let got =
                unsafe { libc::proc_listallpids(buf.as_mut_ptr() as *mut libc::c_void, byte_cap) };
            if got < 0 {
                return Err(ProcessScanError::Failed);
            }
            let got_count = got as usize;
            if got_count < cap {
                buf.truncate(got_count);
                buf.retain(|pid| *pid > 0);
                return Ok(buf);
            }
        }
        Err(ProcessScanError::Truncated)
    }

    /// 带余量与重试的当前 UID 完整 PID 列表（`proc_listpids(PROC_UID_ONLY, ...)` 返回字节数）。
    pub(crate) fn try_uid_pids(uid: u32) -> Result<Vec<i32>, ProcessScanError> {
        let elem = std::mem::size_of::<i32>();
        for _ in 0..5 {
            let needed_bytes =
                unsafe { libc::proc_listpids(PROC_UID_ONLY, uid, std::ptr::null_mut(), 0) };
            if needed_bytes < 0 {
                return Err(ProcessScanError::Failed);
            }
            let needed_count = (needed_bytes as usize) / elem;
            let cap = (needed_count.saturating_mul(2)).max(needed_count.saturating_add(256));
            let mut buf = vec![0i32; cap];
            let byte_cap =
                i32::try_from(cap.saturating_mul(elem)).map_err(|_| ProcessScanError::Failed)?;
            let got_bytes = unsafe {
                libc::proc_listpids(
                    PROC_UID_ONLY,
                    uid,
                    buf.as_mut_ptr() as *mut libc::c_void,
                    byte_cap,
                )
            };
            if got_bytes < 0 {
                return Err(ProcessScanError::Failed);
            }
            let got_count = (got_bytes as usize) / elem;
            if got_count < cap {
                buf.truncate(got_count);
                buf.retain(|pid| *pid > 0);
                return Ok(buf);
            }
        }
        Err(ProcessScanError::Truncated)
    }

    /// 带余量与重试的 PID FD 列表查询：缓冲打满或系统调用失败绝不静默返回空集。
    pub(crate) fn try_list_fds(pid: i32) -> Result<Vec<libc::proc_fdinfo>, ProcessScanError> {
        if pid <= 0 {
            return Err(ProcessScanError::IdentityUnknown);
        }
        let elem = std::mem::size_of::<libc::proc_fdinfo>();
        for _ in 0..5 {
            let needed = unsafe {
                libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0)
            };
            if needed <= 0 {
                return Err(ProcessScanError::Failed);
            }
            let needed_count = (needed as usize) / elem;
            let cap = (needed_count.saturating_mul(2)).max(needed_count.saturating_add(64));
            let mut buf = vec![
                libc::proc_fdinfo {
                    proc_fd: 0,
                    proc_fdtype: 0,
                };
                cap
            ];
            let byte_cap =
                i32::try_from(cap.saturating_mul(elem)).map_err(|_| ProcessScanError::Failed)?;
            let got = unsafe {
                libc::proc_pidinfo(
                    pid,
                    libc::PROC_PIDLISTFDS,
                    0,
                    buf.as_mut_ptr() as *mut libc::c_void,
                    byte_cap,
                )
            };
            if got <= 0 {
                return Err(ProcessScanError::Failed);
            }
            let got_count = (got as usize) / elem;
            if got_count < cap {
                buf.truncate(got_count);
                return Ok(buf);
            }
        }
        Err(ProcessScanError::Truncated)
    }

    /// 进程身份(PID + 启动时间)查询:proc_pidinfo(PROC_PIDTBSDINFO)。
    pub(crate) fn identity_started_at(pid: i32) -> u64 {
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
        // SAFETY:proc_pidinfo 按 size 写入 proc_bsdinfo;缓冲区是本地零初始化的
        // 定长结构,大小与 flavor 匹配(与 agents/instance.rs 同一方法)。
        let rc = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTBSDINFO,
                0,
                &mut info as *mut libc::proc_bsdinfo as *mut libc::c_void,
                size,
            )
        };
        if rc != size {
            return 0;
        }
        (info.pbi_start_tvsec << 20) | (info.pbi_start_tvusec / 1000)
    }

    /// 父进程 PID(进程树枚举用;资格验证 launch 模块消费,生产 consumer
    /// 准入不依赖父子关系)。
    #[allow(dead_code)]
    pub(crate) fn ppid_of(pid: i32) -> Option<i32> {
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
        // SAFETY:同上,proc_pidinfo 按定长结构写入。
        let rc = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTBSDINFO,
                0,
                &mut info as *mut libc::proc_bsdinfo as *mut libc::c_void,
                size,
            )
        };
        (rc == size).then(|| i32::try_from(info.pbi_ppid).unwrap_or(0))
    }

    /// 带余量与有界重试的 socket 扫描用 FD 列表查询：
    /// - 仅在明确 `EPERM`（跨 UID/受保护进程）或 `ESRCH`（已退出）时返回 `Ok(None)` 跳过；
    /// - `needed == 0` 且 `errno == 0` 视为空 FD 表返回 `Ok(Some(Vec::new()))`；
    /// - 缓冲持续打满返 `Err(Truncated)`、其它失败返 `Err(Failed)`，绝不静默返回空集掩盖截断。
    pub(crate) fn try_list_fds_for_socket_scan(
        pid: i32,
    ) -> Result<Option<Vec<libc::proc_fdinfo>>, ProcessScanError> {
        if pid <= 0 {
            return Ok(None);
        }
        let elem = std::mem::size_of::<libc::proc_fdinfo>();
        for _ in 0..5 {
            unsafe {
                *libc::__error() = 0;
            }
            let needed = unsafe {
                libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0)
            };
            let probe_errno = std::io::Error::last_os_error().raw_os_error();
            if needed <= 0 {
                if matches!(probe_errno, Some(libc::EPERM | libc::ESRCH)) {
                    return Ok(None);
                }
                if needed == 0 && matches!(probe_errno, None | Some(0)) {
                    return Ok(Some(Vec::new()));
                }
                return Err(ProcessScanError::Failed);
            }
            let needed_count = (needed as usize) / elem;
            let cap = (needed_count.saturating_mul(2)).max(needed_count.saturating_add(64));
            let mut buf = vec![
                libc::proc_fdinfo {
                    proc_fd: 0,
                    proc_fdtype: 0,
                };
                cap
            ];
            let byte_cap =
                i32::try_from(cap.saturating_mul(elem)).map_err(|_| ProcessScanError::Failed)?;
            unsafe {
                *libc::__error() = 0;
            }
            let got = unsafe {
                libc::proc_pidinfo(
                    pid,
                    libc::PROC_PIDLISTFDS,
                    0,
                    buf.as_mut_ptr() as *mut libc::c_void,
                    byte_cap,
                )
            };
            let fill_errno = std::io::Error::last_os_error().raw_os_error();
            if got <= 0 {
                if matches!(fill_errno, Some(libc::EPERM | libc::ESRCH)) {
                    return Ok(None);
                }
                if got == 0 && matches!(fill_errno, None | Some(0)) {
                    return Ok(Some(Vec::new()));
                }
                return Err(ProcessScanError::Failed);
            }
            let got_count = (got as usize) / elem;
            if got_count < cap {
                buf.truncate(got_count);
                return Ok(Some(buf));
            }
        }
        Err(ProcessScanError::Truncated)
    }

    fn v4(addr: SocketAddr) -> Option<SocketAddrV4> {
        match addr {
            SocketAddr::V4(v4) => Some(v4),
            SocketAddr::V6(_) => None,
        }
    }

    pub(crate) fn find_socket_owner_with<FPids, FFds, FMatch, FStart>(
        all_pids: FPids,
        mut list_fds: FFds,
        mut fd_matches: FMatch,
        mut started_at_of: FStart,
    ) -> Result<ProcessIdentity, ProcessIdentityError>
    where
        FPids: FnOnce() -> Result<Vec<i32>, ProcessScanError>,
        FFds: FnMut(i32) -> Result<Option<Vec<libc::proc_fdinfo>>, ProcessScanError>,
        FMatch: FnMut(i32, &libc::proc_fdinfo) -> bool,
        FStart: FnMut(i32) -> u64,
    {
        let pids = all_pids().map_err(|_| ProcessIdentityError::NotFound)?;
        let mut owners = Vec::new();
        for pid in pids {
            if pid <= 0 {
                continue;
            }
            let Some(fds) = list_fds(pid).map_err(|_| ProcessIdentityError::NotFound)? else {
                continue;
            };
            for fd in fds {
                if fd_matches(pid, &fd) {
                    let started_at = started_at_of(pid);
                    if started_at == 0 {
                        // 命中精确四元组但取不到有效启动时间：立即 fail-closed，
                        // 与 Windows/Linux 一致，绝不静默跳过把 Ambiguous 塌缩为 Ok(single)。
                        return Err(ProcessIdentityError::NotFound);
                    }
                    owners.push(ProcessIdentity { pid, started_at });
                    break;
                }
            }
        }
        owners.sort_by_key(|identity| (identity.pid, identity.started_at));
        owners.dedup();
        match owners.as_slice() {
            [single] => Ok(*single),
            [] => Err(ProcessIdentityError::NotFound),
            _ => Err(ProcessIdentityError::Ambiguous),
        }
    }

    fn socket_fd_matches_v4(
        pid: i32,
        fd: &libc::proc_fdinfo,
        local: SocketAddrV4,
        remote: SocketAddrV4,
    ) -> bool {
        if fd.proc_fdtype as libc::c_int != PROX_FDTYPE_SOCKET {
            return false;
        }
        let mut info: SocketFdinfo = unsafe { std::mem::zeroed() };
        // SAFETY:proc_pidfdinfo 按 flavor 写入定长 socket_fdinfo。
        let rc = unsafe {
            libc::proc_pidfdinfo(
                pid,
                fd.proc_fd,
                PROC_PIDFDSOCKETINFO,
                &mut info as *mut SocketFdinfo as *mut libc::c_void,
                std::mem::size_of::<SocketFdinfo>() as libc::c_int,
            )
        };
        if rc != std::mem::size_of::<SocketFdinfo>() as libc::c_int {
            return false;
        }
        if info.psi.soi_family != AF_INET || info.psi.soi_protocol != IPPROTO_TCP {
            return false;
        }
        // SAFETY:family/protocol 已确认为 TCP,联合体按 pri_tcp 读。
        let ini = unsafe { info.psi.soi_proto.pri_tcp.tcpsi_ini };
        if ini.insi_vflag != INI_IPV4 {
            return false;
        }
        let lport = u16::from_be(ini.insi_lport as u16);
        let fport = u16::from_be(ini.insi_fport as u16);
        let laddr = Ipv4Addr::from(u32::from_be(ini.insi_laddr.i46a_addr4.s_addr));
        let faddr = Ipv4Addr::from(u32::from_be(ini.insi_faddr.i46a_addr4.s_addr));
        laddr == *local.ip()
            && faddr == *remote.ip()
            && lport == local.port()
            && fport == remote.port()
    }

    /// OS socket→PID 映射:按精确 local/peer 四元组在全机进程 fd 表中找
    /// socket 属主;unknown(含非 IPv4、扫描截断或命中但启动时间不可读)→ `NotFound`,
    /// multiple → `Ambiguous`,一律 fail-closed。
    pub(crate) fn find_socket_owner(
        local: SocketAddr,
        remote: SocketAddr,
    ) -> Result<ProcessIdentity, ProcessIdentityError> {
        let (Some(local), Some(remote)) = (v4(local), v4(remote)) else {
            return Err(ProcessIdentityError::NotFound);
        };
        find_socket_owner_with(
            try_all_pids,
            try_list_fds_for_socket_scan,
            |pid, fd| socket_fd_matches_v4(pid, fd, local, remote),
            identity_started_at,
        )
    }
}

#[cfg(target_os = "macos")]
#[allow(dead_code, unused_imports)]
pub(crate) use macos::identity_started_at;

#[cfg(target_os = "windows")]
pub(crate) mod windows {
    use std::net::{Ipv4Addr, SocketAddr};

    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_INSUFFICIENT_BUFFER, ERROR_INVALID_PARAMETER, FILETIME,
        NO_ERROR,
    };
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GetExtendedTcpTable, MIB_TCPROW_OWNER_PID, TCP_TABLE_OWNER_PID_CONNECTIONS,
    };
    use windows_sys::Win32::Networking::WinSock::AF_INET;
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    use super::{IdentityStatus, ProcessIdentity, ProcessIdentityError};

    /// 读取指定 PID 的 Windows 进程创建时间（100ns FILETIME 64 位计数）；不可读或无效返回 0。
    pub(crate) fn identity_started_at(pid: u32) -> u64 {
        creation_time(pid).unwrap_or_default()
    }

    pub(crate) fn probe_identity(identity: ProcessIdentity) -> IdentityStatus {
        match creation_time(identity.pid as u32) {
            Ok(started_at) if started_at == identity.started_at => IdentityStatus::Alive,
            Ok(_) => IdentityStatus::Exited,
            Err(status) => status,
        }
    }

    fn creation_time(pid: u32) -> Result<u64, IdentityStatus> {
        if pid == 0 {
            return Err(IdentityStatus::Unknown);
        }
        // SAFETY: `OpenProcess` / `GetProcessTimes` / `CloseHandle` 仅操作本地定长结构与返回句柄。
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if handle.is_null() {
                return Err(if GetLastError() == ERROR_INVALID_PARAMETER {
                    IdentityStatus::Exited
                } else {
                    IdentityStatus::Unknown
                });
            }
            let mut created: FILETIME = std::mem::zeroed();
            let mut exited: FILETIME = std::mem::zeroed();
            let mut kernel: FILETIME = std::mem::zeroed();
            let mut user: FILETIME = std::mem::zeroed();
            let ok = GetProcessTimes(handle, &mut created, &mut exited, &mut kernel, &mut user);
            CloseHandle(handle);
            if ok == 0 {
                return Err(IdentityStatus::Unknown);
            }
            let started_at =
                (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime);
            if started_at == 0 {
                return Err(IdentityStatus::Unknown);
            }
            Ok(started_at)
        }
    }

    /// Windows OS socket→PID 归属判定：基于 `GetExtendedTcpTable(AF_INET, TCP_TABLE_OWNER_PID_CONNECTIONS)`
    /// 精确匹配 IPv4 四元组；命中行若 `dwOwningPid == 0` 或启动时间不可读一律 fail-closed 返回 `NotFound`。
    pub(crate) fn find_socket_owner(
        local: SocketAddr,
        remote: SocketAddr,
    ) -> Result<ProcessIdentity, ProcessIdentityError> {
        let (SocketAddr::V4(local), SocketAddr::V4(remote)) = (local, remote) else {
            return Err(ProcessIdentityError::NotFound);
        };

        let mut needed: u32 = 0;
        // SAFETY: 空指针仅查询所需字节长度。
        let probe_rc = unsafe {
            GetExtendedTcpTable(
                std::ptr::null_mut(),
                &mut needed,
                0,
                u32::from(AF_INET),
                TCP_TABLE_OWNER_PID_CONNECTIONS,
                0,
            )
        };
        if probe_rc != ERROR_INSUFFICIENT_BUFFER && probe_rc != NO_ERROR {
            return Err(ProcessIdentityError::NotFound);
        }

        let header_bytes = std::mem::size_of::<u32>();
        let row_bytes = std::mem::size_of::<MIB_TCPROW_OWNER_PID>();
        let mut buf: Vec<u32> = Vec::new();
        let mut byte_len: usize = 0;
        let mut fetched = false;

        for _ in 0..5 {
            let alloc_bytes = (needed as usize).max(header_bytes).saturating_add(4096);
            let words = alloc_bytes.div_ceil(std::mem::size_of::<u32>());
            buf.resize(words, 0);
            let cap_bytes = buf
                .len()
                .checked_mul(std::mem::size_of::<u32>())
                .and_then(|n| u32::try_from(n).ok())
                .ok_or(ProcessIdentityError::NotFound)?;
            let mut size = cap_bytes;
            // SAFETY: `buf` 为 4 字节对齐且字节长度等于 `cap_bytes` 的有效可写缓冲。
            let rc = unsafe {
                GetExtendedTcpTable(
                    buf.as_mut_ptr().cast::<core::ffi::c_void>(),
                    &mut size,
                    0,
                    u32::from(AF_INET),
                    TCP_TABLE_OWNER_PID_CONNECTIONS,
                    0,
                )
            };
            if rc == NO_ERROR {
                byte_len = (size as usize).min(cap_bytes as usize);
                fetched = true;
                break;
            }
            if rc == ERROR_INSUFFICIENT_BUFFER {
                needed = size.max(needed.saturating_add(4096));
                continue;
            }
            return Err(ProcessIdentityError::NotFound);
        }

        if !fetched || byte_len < header_bytes {
            return Err(ProcessIdentityError::NotFound);
        }

        let num_entries = buf[0] as usize;
        let required_bytes = num_entries
            .checked_mul(row_bytes)
            .and_then(|n| header_bytes.checked_add(n))
            .ok_or(ProcessIdentityError::NotFound)?;
        if required_bytes > byte_len {
            return Err(ProcessIdentityError::NotFound);
        }

        let base_ptr = buf.as_ptr().cast::<u8>();
        let mut owners = Vec::new();
        for idx in 0..num_entries {
            // SAFETY: 上述严格边界校验已保证 `header_bytes + (idx + 1) * row_bytes <= byte_len <= buf.len() * 4`。
            let row = unsafe {
                std::ptr::read_unaligned(
                    base_ptr
                        .add(header_bytes + idx * row_bytes)
                        .cast::<MIB_TCPROW_OWNER_PID>(),
                )
            };
            let laddr = Ipv4Addr::from(row.dwLocalAddr.to_ne_bytes());
            let raddr = Ipv4Addr::from(row.dwRemoteAddr.to_ne_bytes());
            let lport = u16::from_be((row.dwLocalPort & 0xFFFF) as u16);
            let rport = u16::from_be((row.dwRemotePort & 0xFFFF) as u16);
            if laddr == *local.ip()
                && raddr == *remote.ip()
                && lport == local.port()
                && rport == remote.port()
            {
                if row.dwOwningPid == 0 {
                    return Err(ProcessIdentityError::NotFound);
                }
                let pid =
                    i32::try_from(row.dwOwningPid).map_err(|_| ProcessIdentityError::NotFound)?;
                if pid <= 0 {
                    return Err(ProcessIdentityError::NotFound);
                }
                let started_at = identity_started_at(row.dwOwningPid);
                if started_at == 0 {
                    return Err(ProcessIdentityError::NotFound);
                }
                owners.push(ProcessIdentity { pid, started_at });
            }
        }

        owners.sort_by_key(|identity| (identity.pid, identity.started_at));
        owners.dedup();
        match owners.as_slice() {
            [single] => Ok(*single),
            [] => Err(ProcessIdentityError::NotFound),
            _ => Err(ProcessIdentityError::Ambiguous),
        }
    }
}

#[cfg(any(test, target_os = "linux"))]
fn parse_proc_net_tcp_addr(raw: &str) -> Option<(std::net::Ipv4Addr, u16)> {
    let (ip_hex, port_hex) = raw.split_once(':')?;
    if ip_hex.len() != 8 || port_hex.len() != 4 {
        return None;
    }
    let ip_raw = u32::from_str_radix(ip_hex, 16).ok()?;
    let port = u16::from_str_radix(port_hex, 16).ok()?;
    Some((std::net::Ipv4Addr::from(ip_raw.to_ne_bytes()), port))
}

#[cfg(any(test, target_os = "linux"))]
fn parse_proc_net_tcp_inodes(
    content: &str,
    local: std::net::SocketAddrV4,
    remote: std::net::SocketAddrV4,
) -> Result<Vec<u64>, ProcessIdentityError> {
    let mut inodes = Vec::new();
    for line in content.lines().skip(1) {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 10 {
            continue;
        }
        // 排除 LISTEN（0A）套接字，只匹配已建立/活跃连接四元组。
        if fields[3].eq_ignore_ascii_case("0A") {
            continue;
        }
        let Some((laddr, lport)) = parse_proc_net_tcp_addr(fields[1]) else {
            continue;
        };
        let Some((raddr, rport)) = parse_proc_net_tcp_addr(fields[2]) else {
            continue;
        };
        if laddr == *local.ip()
            && raddr == *remote.ip()
            && lport == local.port()
            && rport == remote.port()
        {
            let inode = fields[9]
                .parse::<u64>()
                .map_err(|_| ProcessIdentityError::NotFound)?;
            if inode == 0 {
                return Err(ProcessIdentityError::NotFound);
            }
            inodes.push(inode);
        }
    }
    inodes.sort_unstable();
    inodes.dedup();
    if inodes.is_empty() {
        return Err(ProcessIdentityError::NotFound);
    }
    Ok(inodes)
}

#[cfg(target_os = "linux")]
pub(crate) mod linux {
    use std::net::SocketAddr;

    use super::{parse_proc_net_tcp_inodes, ProcessIdentity, ProcessIdentityError};

    /// 读取 `/proc/{pid}/stat` 中最后一个 `')'` 之后的第 19 个字段（`starttime`）；不可读返回 0。
    pub(crate) fn identity_started_at(pid: u32) -> u64 {
        if pid == 0 {
            return 0;
        }
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            return 0;
        };
        let Some(close) = stat.rfind(')') else {
            return 0;
        };
        stat[close + 1..]
            .split_whitespace()
            .nth(19)
            .and_then(|field| field.parse::<u64>().ok())
            .unwrap_or(0)
    }

    /// Linux OS socket→PID 归属判定：解析 `/proc/net/tcp`（IPv4，排除 `0A` LISTEN）找到精确四元组
    /// 对应的 socket inode，再扫描 `/proc/<pid>/fd/*` 符号链接 `socket:[<inode>]` 核验唯一属主与非零启动时间。
    pub(crate) fn find_socket_owner(
        local: SocketAddr,
        remote: SocketAddr,
    ) -> Result<ProcessIdentity, ProcessIdentityError> {
        let (SocketAddr::V4(local), SocketAddr::V4(remote)) = (local, remote) else {
            return Err(ProcessIdentityError::NotFound);
        };
        let table =
            std::fs::read_to_string("/proc/net/tcp").map_err(|_| ProcessIdentityError::NotFound)?;
        let inodes = parse_proc_net_tcp_inodes(&table, local, remote)?;
        let targets: Vec<String> = inodes
            .into_iter()
            .map(|inode| format!("socket:[{inode}]"))
            .collect();

        let proc_dir = std::fs::read_dir("/proc").map_err(|_| ProcessIdentityError::NotFound)?;
        let mut owners = Vec::new();
        for entry in proc_dir.flatten() {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            let Ok(pid_u32) = name_str.parse::<u32>() else {
                continue;
            };
            let Ok(pid) = i32::try_from(pid_u32) else {
                continue;
            };
            if pid <= 0 {
                continue;
            }
            let Ok(fd_dir) = std::fs::read_dir(entry.path().join("fd")) else {
                continue;
            };
            for fd_entry in fd_dir.flatten() {
                let Ok(link) = std::fs::read_link(fd_entry.path()) else {
                    continue;
                };
                if link
                    .to_str()
                    .is_some_and(|s| targets.iter().any(|target| target == s))
                {
                    let started_at = identity_started_at(pid_u32);
                    if started_at == 0 {
                        return Err(ProcessIdentityError::NotFound);
                    }
                    owners.push(ProcessIdentity { pid, started_at });
                    break;
                }
            }
        }

        owners.sort_by_key(|identity| (identity.pid, identity.started_at));
        owners.dedup();
        match owners.as_slice() {
            [single] => Ok(*single),
            [] => Err(ProcessIdentityError::NotFound),
            _ => Err(ProcessIdentityError::Ambiguous),
        }
    }
}

/// OS socket→PID 归属：macOS / Windows / Linux 走真实 OS 查询；其它未知平台一律 `Unsupported`。
#[cfg(target_os = "macos")]
pub(crate) fn find_socket_owner(
    local: SocketAddr,
    remote: SocketAddr,
) -> Result<ProcessIdentity, ProcessIdentityError> {
    macos::find_socket_owner(local, remote)
}

#[cfg(target_os = "windows")]
pub(crate) fn find_socket_owner(
    local: SocketAddr,
    remote: SocketAddr,
) -> Result<ProcessIdentity, ProcessIdentityError> {
    windows::find_socket_owner(local, remote)
}

#[cfg(target_os = "linux")]
pub(crate) fn find_socket_owner(
    local: SocketAddr,
    remote: SocketAddr,
) -> Result<ProcessIdentity, ProcessIdentityError> {
    linux::find_socket_owner(local, remote)
}

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
pub(crate) fn find_socket_owner(
    _local: SocketAddr,
    _remote: SocketAddr,
) -> Result<ProcessIdentity, ProcessIdentityError> {
    Err(ProcessIdentityError::Unsupported)
}

/// 获取当前进程真实 OS 身份（PID + OS 启动时间）；其它未知平台返回 `Err(Unsupported)`，绝不伪造锚点。
pub fn current_process_identity() -> Result<ProcessIdentity, ProcessIdentityError> {
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        return Err(ProcessIdentityError::Unsupported);
    }

    #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
    {
        let pid_u32 = std::process::id();
        let pid = i32::try_from(pid_u32).map_err(|_| ProcessIdentityError::NotFound)?;
        if pid <= 0 {
            return Err(ProcessIdentityError::NotFound);
        }
        #[cfg(target_os = "macos")]
        let started_at = macos::identity_started_at(pid);
        #[cfg(target_os = "windows")]
        let started_at = windows::identity_started_at(pid_u32);
        #[cfg(target_os = "linux")]
        let started_at = linux::identity_started_at(pid_u32);
        if started_at == 0 {
            return Err(ProcessIdentityError::NotFound);
        }
        Ok(ProcessIdentity { pid, started_at })
    }
}

pub(crate) fn probe_process_identity(identity: ProcessIdentity) -> IdentityStatus {
    if identity.pid <= 0 || identity.started_at <= 1 {
        return IdentityStatus::Unknown;
    }
    #[cfg(target_os = "macos")]
    {
        macos::probe_identity(identity)
    }
    #[cfg(target_os = "windows")]
    {
        windows::probe_identity(identity)
    }
    #[cfg(target_os = "linux")]
    {
        use nix::errno::Errno;
        use nix::sys::signal::kill;
        use nix::unistd::Pid;

        match linux::identity_started_at(identity.pid as u32) {
            started_at if started_at == identity.started_at => IdentityStatus::Alive,
            0 if kill(Pid::from_raw(identity.pid), None) == Err(Errno::ESRCH) => {
                IdentityStatus::Exited
            }
            0 => IdentityStatus::Unknown,
            _ => IdentityStatus::Exited,
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        IdentityStatus::Unknown
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
    #[test]
    fn current_process_identity_is_stable_and_nonzero() {
        let a = current_process_identity().expect("current process identity must resolve");
        let b = current_process_identity().expect("second read must succeed");
        assert_eq!(a, b);
        assert_eq!(a.pid, std::process::id() as i32);
        assert_ne!(a.started_at, 0);
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    #[test]
    fn unknown_os_find_socket_owner_and_current_identity_stay_unsupported() {
        let addr: SocketAddr = "127.0.0.1:12345".parse().unwrap();
        assert_eq!(
            find_socket_owner(addr, addr),
            Err(ProcessIdentityError::Unsupported)
        );
        assert_eq!(
            current_process_identity(),
            Err(ProcessIdentityError::Unsupported)
        );
    }

    #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
    fn run_socket_fixture(helper: &str) {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg(format!("process::identity::tests::{helper}"))
            .args(["--ignored", "--nocapture"])
            .output()
            .expect("exec isolated socket fixture");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success(),
            "isolated socket fixture {helper}: {stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let completion = format!("socket fixture completed: {helper}");
        assert!(
            stdout.lines().any(|line| line == completion),
            "socket fixture did not report completion: {helper}\n{stdout}"
        );
    }

    #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
    #[test]
    #[should_panic(expected = "socket fixture did not report completion")]
    fn socket_fixture_rejects_zero_matched_tests() {
        run_socket_fixture("nonexistent_socket_contract_helper");
    }

    #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
    #[test]
    fn find_socket_owner_resolves_same_process_loopback_and_rejects_ghost_and_ipv6() {
        run_socket_fixture("same_process_socket_contract_helper");
    }

    #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
    #[test]
    #[ignore]
    fn same_process_socket_contract_helper() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let listen_addr = listener.local_addr().unwrap();
        let client = std::net::TcpStream::connect(listen_addr).expect("connect loopback");
        let (server, peer) = listener.accept().expect("accept loopback");

        let expected = current_process_identity().expect("self identity");
        let duplicate = client.try_clone().expect("duplicate within same process");
        let owner = find_socket_owner(peer, server.local_addr().unwrap())
            .expect("must resolve same-process loopback socket owner");
        assert_eq!(owner, expected);

        // 幽灵端口与 IPv6 一律 NotFound（fail-closed）。
        let ghost: SocketAddr = "127.0.0.1:1".parse().unwrap();
        assert_eq!(
            find_socket_owner(ghost, server.local_addr().unwrap()),
            Err(ProcessIdentityError::NotFound)
        );
        let v6: SocketAddr = "[::1]:12345".parse().unwrap();
        assert_eq!(
            find_socket_owner(v6, v6),
            Err(ProcessIdentityError::NotFound)
        );

        drop(duplicate);
        println!("\nsocket fixture completed: same_process_socket_contract_helper");
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn deliberately_shared_socket_remains_ambiguous_until_child_closes_it() {
        run_socket_fixture("shared_socket_contract_helper");
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    #[ignore]
    fn shared_socket_contract_helper() {
        use std::io::{BufRead, BufReader};
        use std::os::fd::AsRawFd;
        use std::os::unix::process::CommandExt;
        use std::process::{Command, Stdio};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let local = listener.local_addr().unwrap();
        let client = std::net::TcpStream::connect(local).unwrap();
        let (_server, peer) = listener.accept().unwrap();
        let fd = client.as_raw_fd();
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "process::identity::tests::hold_shared_socket_helper",
                "--ignored",
                "--nocapture",
            ])
            .env("KAYA_TEST_SHARED_SOCKET_FD", fd.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        // SAFETY: 只在指定 child 内以 async-signal-safe 的 fcntl 解封该已打开的 FD。
        unsafe {
            command.pre_exec(move || {
                if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = command.spawn().expect("exec shared socket holder");
        let mut ready = BufReader::new(child.stdout.take().unwrap());
        let ready = (&mut ready)
            .lines()
            .map_while(Result::ok)
            .any(|line| line == "socket held");
        let shared = find_socket_owner(peer, local);
        drop(child.stdin.take());
        assert!(
            child.wait().unwrap().success(),
            "child must close the inherited socket"
        );
        assert!(ready, "child must acknowledge holding the inherited socket");
        assert_eq!(shared, Err(ProcessIdentityError::Ambiguous));
        assert_eq!(find_socket_owner(peer, local), current_process_identity());
        drop(client);
        println!("\nsocket fixture completed: shared_socket_contract_helper");
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    #[ignore]
    fn hold_shared_socket_helper() {
        use std::io::Read;
        use std::os::fd::FromRawFd;

        let fd = std::env::var("KAYA_TEST_SHARED_SOCKET_FD")
            .unwrap()
            .parse()
            .unwrap();
        // SAFETY: 唯一调用者把此 socket FD 交给新 exec 的 helper。
        let client = unsafe { std::net::TcpStream::from_raw_fd(fd) };
        assert!(client.peer_addr().unwrap().is_ipv4());
        // libtest 可能在测试正文前写入未换行的状态前缀。
        println!("\nsocket held");
        assert_eq!(std::io::stdin().read(&mut [0]).unwrap(), 0);
        drop(client);
    }

    #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
    #[test]
    #[ignore]
    fn socket_owner_child_helper() {
        use std::io::Read;
        let target = std::env::var("KAYA_TEST_SOCKET_TARGET").expect("KAYA_TEST_SOCKET_TARGET env");
        let mut stream = std::net::TcpStream::connect(&target).expect("child connect");
        let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(10)));
        let mut buf = [0u8; 1];
        let _ = stream.read(&mut buf);
    }

    #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
    #[test]
    fn child_process_socket_owner_resolves_to_child_not_self() {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let listen_addr = listener.local_addr().unwrap();
        let exe = std::env::current_exe().expect("current test exe");
        let mut child = std::process::Command::new(exe)
            .args([
                "--exact",
                "process::identity::tests::socket_owner_child_helper",
                "--ignored",
                "--nocapture",
            ])
            .env("KAYA_TEST_SOCKET_TARGET", listen_addr.to_string())
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn child helper");
        let child_pid = i32::try_from(child.id()).expect("child pid fits i32");

        let (mut accepted, peer) = listener.accept().expect("accept child socket");
        let owner = find_socket_owner(peer, accepted.local_addr().unwrap())
            .expect("must resolve child process socket owner");
        let self_id = current_process_identity().expect("self identity");
        assert_eq!(owner.pid, child_pid);
        assert_ne!(owner.pid, self_id.pid);
        assert_ne!(owner.started_at, 0);
        assert_ne!(owner, self_id);

        let _ = accepted.write_all(b"x");
        drop(accepted);
        let status = child.wait().expect("reap child helper");
        assert!(status.success(), "child helper exited with {status:?}");
    }

    #[test]
    fn linux_proc_net_tcp_parser_excludes_listen_and_fails_closed_on_zero_inode() {
        use std::net::{Ipv4Addr, SocketAddrV4};
        let lo_hex = format!("{:08X}", u32::from_ne_bytes(Ipv4Addr::LOCALHOST.octets()));
        let sample = format!(
            "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n\
               0: {lo_hex}:1F90 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 99999 1\n\
               1: {lo_hex}:C350 {lo_hex}:1F90 01 00000000:00000000 00:00000000 00000000  1000        0 54321 1\n\
               2: {lo_hex}:C351 {lo_hex}:1F90 01 00000000:00000000 00:00000000 00000000  1000        0 0 1\n"
        );
        let local = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0xC350);
        let remote = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0x1F90);
        assert_eq!(
            parse_proc_net_tcp_inodes(&sample, local, remote),
            Ok(vec![54321])
        );

        // LISTEN 行必须被排除。
        let listen_local = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0x1F90);
        let listen_remote = SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0);
        assert_eq!(
            parse_proc_net_tcp_inodes(&sample, listen_local, listen_remote),
            Err(ProcessIdentityError::NotFound)
        );

        // 命中但 inode == 0 必须 fail-closed。
        let zero_local = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0xC351);
        assert_eq!(
            parse_proc_net_tcp_inodes(&sample, zero_local, remote),
            Err(ProcessIdentityError::NotFound)
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_sysctl_probe_decoding_and_bsdinfo_fallback_fail_closed_on_unknown() {
        use macos::{
            classify_bsdinfo_fallback, decode_sysctl_probe, ProbeUnknownReason, SysctlProcStatus,
        };

        let zero_tv = libc::timeval {
            tv_sec: 0,
            tv_usec: 0,
        };
        let valid_tv = libc::timeval {
            tv_sec: 1_700_000_000,
            tv_usec: 500_000,
        };

        // 1. 明确已退出（ESRCH / size==0 / SZOMB → C helper 返回 0）→ Exited。
        assert_eq!(decode_sysctl_probe(0, zero_tv, 0), SysctlProcStatus::Exited);

        // 2. 明确存活（C helper 返回 1 且 timeval 合法）→ Alive(encoded)。
        let expected_encoded = ((1_700_000_000u64) << 20) | 500;
        assert_eq!(
            decode_sysctl_probe(1, valid_tv, 0),
            SysctlProcStatus::Alive(expected_encoded)
        );

        // 3. 各种 Unknown 错误码全部映射为 SysctlProcStatus::Unknown(...)，绝不折叠为 Exited。
        let unknown_cases = [
            (1, ProbeUnknownReason::InvalidPid),
            (2, ProbeUnknownReason::PermissionDenied), // EPERM
            (3, ProbeUnknownReason::OutOfMemory),      // ENOMEM
            (4, ProbeUnknownReason::SyscallError),     // 其它 errno
            (5, ProbeUnknownReason::ShortRead),        // 短读/尺寸不匹配
            (6, ProbeUnknownReason::PidMismatch),      // p_pid 失配
            (7, ProbeUnknownReason::ZeroStat),         // p_stat == 0
            (8, ProbeUnknownReason::InvalidTimeval),   // 非法 timeval
            (99, ProbeUnknownReason::UnexpectedReturn),
        ];
        for (code, expected_reason) in unknown_cases {
            assert_eq!(
                decode_sysctl_probe(-1, zero_tv, code),
                SysctlProcStatus::Unknown(expected_reason)
            );
        }
        // 即便 rc == 1，非法 timeval（tv_sec <= 0 或 tv_usec 越界）仍必须返回 Unknown(InvalidTimeval)。
        for bad_tv in [
            libc::timeval {
                tv_sec: 0,
                tv_usec: 0,
            },
            libc::timeval {
                tv_sec: -1,
                tv_usec: 100,
            },
            libc::timeval {
                tv_sec: 100,
                tv_usec: -1,
            },
            libc::timeval {
                tv_sec: 100,
                tv_usec: 1_000_000,
            },
        ] {
            assert_eq!(
                decode_sysctl_probe(1, bad_tv, 0),
                SysctlProcStatus::Unknown(ProbeUnknownReason::InvalidTimeval)
            );
        }

        // 4. classify_bsdinfo_fallback：
        //    - ESRCH → Ok(None)
        assert_eq!(
            classify_bsdinfo_fallback(
                0,
                Some(libc::ESRCH),
                || false,
                || SysctlProcStatus::Unknown(ProbeUnknownReason::PermissionDenied)
            ),
            Ok(None)
        );
        //    - EPERM → Err(IdentityUnknown)
        assert_eq!(
            classify_bsdinfo_fallback(0, Some(libc::EPERM), || true, || SysctlProcStatus::Exited),
            Err(ProcessScanError::IdentityUnknown)
        );
        //    - rc == 0 + kill(pid, 0) == ESRCH → Ok(None)
        assert_eq!(
            classify_bsdinfo_fallback(
                0,
                None,
                || true,
                || SysctlProcStatus::Unknown(ProbeUnknownReason::OutOfMemory)
            ),
            Ok(None)
        );
        //    - rc == 0 / 短读 / 其它 errno + sysctl == Exited（覆盖 size==0、ESRCH、SZOMB）→ Ok(None)
        for (rc, err) in [(0, None), (16, None), (-1, Some(libc::ENOMEM))] {
            assert_eq!(
                classify_bsdinfo_fallback(rc, err, || false, || SysctlProcStatus::Exited),
                Ok(None)
            );
        }
        //    - sysctl == Alive(_) → Err(IdentityUnknown)
        assert_eq!(
            classify_bsdinfo_fallback(0, None, || false, || SysctlProcStatus::Alive(42)),
            Err(ProcessScanError::IdentityUnknown)
        );
        //    - 所有 Unknown 原因在 rc == 0 / 短读 / ENOMEM 路径一律 Err(IdentityUnknown)
        for (_, reason) in unknown_cases {
            for (rc, err) in [(0, None), (16, None), (-1, Some(libc::ENOMEM))] {
                assert_eq!(
                    classify_bsdinfo_fallback(
                        rc,
                        err,
                        || false,
                        || SysctlProcStatus::Unknown(reason)
                    ),
                    Err(ProcessScanError::IdentityUnknown),
                    "unknown reason {reason:?} with rc={rc} err={err:?} must never collapse to Exited"
                );
            }
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_real_probe_pid_sysctl_distinguishes_self_invalid_zombie_and_exited() {
        use macos::{probe_pid_sysctl, ProbeUnknownReason, SysctlProcStatus};

        let me = i32::try_from(std::process::id()).unwrap();
        let expected_start = macos::identity_started_at(me);
        assert_ne!(expected_start, 0);
        assert_eq!(
            probe_pid_sysctl(me),
            SysctlProcStatus::Alive(expected_start)
        );
        assert_eq!(
            probe_pid_sysctl(0),
            SysctlProcStatus::Unknown(ProbeUnknownReason::InvalidPid)
        );
        assert_eq!(
            probe_pid_sysctl(-1),
            SysctlProcStatus::Unknown(ProbeUnknownReason::InvalidPid)
        );

        // 派生立即退出的子进程：在 wait() 前先观测其进入 SZOMB（Exited），wait() 后观测 size==0/ESRCH（Exited）。
        let mut child = std::process::Command::new("/usr/bin/true")
            .spawn()
            .expect("spawn /usr/bin/true");
        let child_pid = i32::try_from(child.id()).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let mut saw_zombie_exited = false;
        while std::time::Instant::now() < deadline {
            if probe_pid_sysctl(child_pid) == SysctlProcStatus::Exited {
                saw_zombie_exited = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            saw_zombie_exited,
            "unreaped zombie child must report SysctlProcStatus::Exited"
        );
        let _ = child.wait();
        assert_eq!(probe_pid_sysctl(child_pid), SysctlProcStatus::Exited);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_find_socket_owner_fails_closed_on_truncation_and_zero_started_at() {
        use macos::find_socket_owner_with;

        let fd = libc::proc_fdinfo {
            proc_fd: 7,
            proc_fdtype: 2,
        };

        // 1. all_pids 截断或失败必须 fail-closed，绝不降级成部分结果。
        assert_eq!(
            find_socket_owner_with(
                || Err(ProcessScanError::Truncated),
                |_| Ok(Some(vec![fd])),
                |_, _| true,
                |_| 100,
            ),
            Err(ProcessIdentityError::NotFound)
        );
        // 2. 任一 PID 的 FD 扫描持续 Truncated（或非 EPERM/ESRCH 失败）必须 fail-closed，
        //    防止漏扫共享同一回环 socket 的第二属主把 Ambiguous fail-open 为 Ok(single)。
        assert_eq!(
            find_socket_owner_with(
                || Ok(vec![101, 202]),
                |pid| {
                    if pid == 101 {
                        Ok(Some(vec![fd]))
                    } else {
                        Err(ProcessScanError::Truncated)
                    }
                },
                |_, _| true,
                |_| 100,
            ),
            Err(ProcessIdentityError::NotFound)
        );
        // 3. EPERM/ESRCH（Ok(None)）跳过正常，不影响同机唯一属主识别。
        assert_eq!(
            find_socket_owner_with(
                || Ok(vec![1, 101]),
                |pid| {
                    if pid == 1 {
                        Ok(None)
                    } else {
                        Ok(Some(vec![fd]))
                    }
                },
                |pid, _| pid == 101,
                |_| 555,
            ),
            Ok(ProcessIdentity {
                pid: 101,
                started_at: 555,
            })
        );
        // 4. 命中精确四元组但 started_at == 0 立即 fail-closed，绝不跳过把多属主塌缩成 Ok(single)。
        assert_eq!(
            find_socket_owner_with(
                || Ok(vec![101, 202]),
                |_| Ok(Some(vec![fd])),
                |_, _| true,
                |pid| if pid == 101 { 777 } else { 0 },
            ),
            Err(ProcessIdentityError::NotFound)
        );
        // 5. 两个可读属主命中同一四元组返回 Ambiguous。
        assert_eq!(
            find_socket_owner_with(
                || Ok(vec![101, 202]),
                |_| Ok(Some(vec![fd])),
                |_, _| true,
                |pid| u64::try_from(pid).unwrap() * 10,
            ),
            Err(ProcessIdentityError::Ambiguous)
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_find_socket_owner_survives_concurrent_fd_churn() {
        // 与 `same_process_socket_contract_helper` 同款独立子进程隔离：避免同进程其他并行测试的
        // `posix_spawn`/`fork` 预 exec 窗口短暂共享本进程 socket FD 而合法返回 Ambiguous。
        run_socket_fixture("macos_find_socket_owner_fd_churn_helper");
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore]
    fn macos_find_socket_owner_fd_churn_helper() {
        use std::net::{TcpListener, TcpStream};
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let server_addr = listener.local_addr().unwrap();
        let client = TcpStream::connect(server_addr).expect("connect loopback");
        let (_accepted, _) = listener.accept().expect("accept loopback");
        let local = client.local_addr().unwrap();
        let remote = client.peer_addr().unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let churn = std::thread::spawn(move || {
            let mut batch = Vec::with_capacity(64);
            while !stop_bg.load(Ordering::Relaxed) {
                batch.clear();
                for _ in 0..48 {
                    if let Ok(f) = std::fs::File::open("/dev/null") {
                        batch.push(f);
                    }
                }
            }
        });

        let me = i32::try_from(std::process::id()).unwrap();
        let expected_start = macos::identity_started_at(me);
        assert_ne!(expected_start, 0);
        for _ in 0..8 {
            let found =
                find_socket_owner(local, remote).expect("must locate self socket under FD churn");
            assert_eq!(
                found,
                ProcessIdentity {
                    pid: me,
                    started_at: expected_start,
                }
            );
        }
        stop.store(true, Ordering::Relaxed);
        let _ = churn.join();
        println!("\nsocket fixture completed: macos_find_socket_owner_fd_churn_helper");
    }
}
