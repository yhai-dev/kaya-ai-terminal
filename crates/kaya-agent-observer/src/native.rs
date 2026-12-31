//! 平台原生进程身份；不得回落到秒级时间或仅 PID。

use serde::{Deserialize, Serialize};

pub const MAX_ANCESTORS: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeProcessIdentity {
    pub pid: u32,
    /// macOS 微秒 / Linux kernel ticks / Windows FILETIME；不进 JS number。
    pub started_at: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcessSample {
    pub identity: NativeProcessIdentity,
    pub parent_pid: u32,
    pub process_group: u32,
    pub user_id: u32,
}

/// 有界祖先链必须在 helper 仍活着时双采样；不接受只有 PID 的迟到绑定。
pub fn sample_ancestors(peer: NativeProcessIdentity) -> Option<Vec<ProcessSample>> {
    let mut chain = Vec::new();
    let mut pid = peer.pid;
    for _ in 0..MAX_ANCESTORS {
        let row = sample_process(pid)?;
        if chain.is_empty() && row.identity != peer {
            return None;
        }
        if chain
            .iter()
            .any(|prior: &ProcessSample| prior.identity.pid == pid)
        {
            return None;
        }
        chain.push(row);
        if row.parent_pid == 0 || row.parent_pid == 1 {
            return revalidate_chain(&chain).then_some(chain);
        }
        pid = row.parent_pid;
    }
    None
}

pub fn revalidate_chain(chain: &[ProcessSample]) -> bool {
    !chain.is_empty()
        && chain.len() <= MAX_ANCESTORS
        && chain
            .iter()
            .all(|sample| sample_process(sample.identity.pid).as_ref() == Some(sample))
        && chain
            .windows(2)
            .all(|pair| pair[0].parent_pid == pair[1].identity.pid)
}

/// 只按已验证的祖先 PID 读取 argv0/argv1，立即丢弃其余参数。
/// 不扫描全机进程、不把命令正文传给事件或日志。
pub fn command_prefix(identity: NativeProcessIdentity) -> Option<Vec<String>> {
    read_command_arguments(identity, 2)
}

/// 按强身份读取有界 argv。调用方只提取所需的固定事实，不保留正文。
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn command_arguments(identity: NativeProcessIdentity) -> Option<Vec<String>> {
    read_command_arguments(identity, usize::MAX)
}

fn read_command_arguments(identity: NativeProcessIdentity, limit: usize) -> Option<Vec<String>> {
    if sample_process(identity.pid)?.identity != identity {
        return None;
    }
    #[cfg(target_os = "macos")]
    let args = {
        let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, identity.pid as i32];
        let mut bytes = vec![0u8; 64 * 1024];
        let mut size = bytes.len();
        // SAFETY: 缓冲区固定 64KiB，内核按 size 写入；超限失败即不关联。
        if unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                mib.len() as u32,
                bytes.as_mut_ptr().cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        } != 0
            || size < 5
        {
            return None;
        }
        bytes.truncate(size);
        let count = i32::from_ne_bytes(bytes[..4].try_into().ok()?);
        if count <= 0 {
            return None;
        }
        let mut offset = 4;
        while offset < bytes.len() && bytes[offset] != 0 {
            offset += 1;
        }
        while offset < bytes.len() && bytes[offset] == 0 {
            offset += 1;
        }
        let count = (count as usize).min(limit);
        let args = bytes[offset..]
            .split_inclusive(|b| *b == 0)
            .take(count)
            .map(|part| String::from_utf8(part.strip_suffix(&[0])?.to_vec()).ok())
            .collect::<Option<Vec<_>>>()?;
        if args.len() != count {
            return None;
        }
        args
    };
    #[cfg(target_os = "linux")]
    let args = {
        use std::io::Read;
        let file = std::fs::File::open(format!("/proc/{}/cmdline", identity.pid)).ok()?;
        let mut bytes = Vec::new();
        file.take(65537).read_to_end(&mut bytes).ok()?;
        if bytes.len() > 65536 {
            return None;
        }
        // cmdline 以最后一个参数的 NUL 结束，不生成额外空参数。
        bytes
            .strip_suffix(&[0])?
            .split(|b| *b == 0)
            .take(limit)
            .map(|part| String::from_utf8(part.to_vec()).ok())
            .collect::<Option<Vec<_>>>()?
    };
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = limit;
        return None;
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    (sample_process(identity.pid)?.identity == identity).then_some(args)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProcessExecutable {
    Live(std::path::PathBuf),
    UnlinkedExecPath(std::path::PathBuf),
}

#[cfg(target_os = "macos")]
fn read_macos_exec_path(identity: NativeProcessIdentity) -> Option<std::path::PathBuf> {
    if sample_process(identity.pid)?.identity != identity {
        return None;
    }
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, identity.pid as i32];
    let mut bytes = vec![0u8; 64 * 1024];
    let mut size = bytes.len();
    // SAFETY: 缓冲区固定 64KiB，内核按 size 写入；超限或身份变化即丢弃。
    if unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as u32,
            bytes.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    } != 0
        || size < 5
    {
        return None;
    }
    bytes.truncate(size);
    let count = i32::from_ne_bytes(bytes[..4].try_into().ok()?);
    if count <= 0 {
        return None;
    }
    let end = 4 + bytes[4..].iter().position(|b| *b == 0)?;
    if end == 4 {
        return None;
    }
    use std::os::unix::ffi::OsStringExt;
    let path = std::path::PathBuf::from(std::ffi::OsString::from_vec(bytes[4..end].to_vec()));
    if !path.is_absolute() || sample_process(identity.pid)?.identity != identity {
        return None;
    }
    Some(path)
}

/// 读取进程不可变的内核执行入口路径（macOS `KERN_PROCARGS2` `exec_path`，unlink 前后一致）；
/// 须双采样强身份校验，其它平台暂返回 `None`。
pub fn process_exec_path(identity: NativeProcessIdentity) -> Option<std::path::PathBuf> {
    #[cfg(target_os = "macos")]
    {
        read_macos_exec_path(identity)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = identity;
        None
    }
}

/// 读取进程可执行路径；仅在二进制已被 unlink 时返回 `UnlinkedExecPath`
/// （macOS `proc_pidpath` `ENOENT` 回退 `exec_path`；Linux `/proc/<pid>/exe` 剥离 ` (deleted)`），
/// 其它错误（如 `EPERM`/`ESRCH`）仍 fail-closed。
pub fn process_executable(identity: NativeProcessIdentity) -> Option<ProcessExecutable> {
    if sample_process(identity.pid)?.identity != identity {
        return None;
    }
    #[cfg(target_os = "macos")]
    {
        let mut bytes = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
        // SAFETY: 清 errno 并查询内核可执行路径，缓冲区固定大小且不进日志。
        let (size, errno) = unsafe {
            *libc::__error() = 0;
            let size = libc::proc_pidpath(
                identity.pid as i32,
                bytes.as_mut_ptr().cast(),
                bytes.len() as u32,
            );
            let errno = std::io::Error::last_os_error().raw_os_error();
            (size, errno)
        };
        if size > 0 {
            let valid_len = (size as usize).min(bytes.len());
            let end = bytes[..valid_len]
                .iter()
                .position(|b| *b == 0)
                .unwrap_or(valid_len);
            use std::os::unix::ffi::OsStringExt;
            let path =
                std::path::PathBuf::from(std::ffi::OsString::from_vec(bytes[..end].to_vec()));
            return (sample_process(identity.pid)?.identity == identity)
                .then_some(ProcessExecutable::Live(path));
        }
        if errno == Some(libc::ENOENT) {
            return read_macos_exec_path(identity).map(ProcessExecutable::UnlinkedExecPath);
        }
        None
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};
        let path = std::fs::read_link(format!("/proc/{}/exe", identity.pid)).ok()?;
        let exec = match path.as_os_str().as_bytes().strip_suffix(b" (deleted)") {
            Some(prefix) if !prefix.is_empty() && !path.exists() => {
                ProcessExecutable::UnlinkedExecPath(std::path::PathBuf::from(
                    std::ffi::OsString::from_vec(prefix.to_vec()),
                ))
            }
            _ => ProcessExecutable::Live(path),
        };
        return (sample_process(identity.pid)?.identity == identity).then_some(exec);
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        None
    }
}

pub fn executable_path(identity: NativeProcessIdentity) -> Option<std::path::PathBuf> {
    match process_executable(identity)? {
        ProcessExecutable::Live(path) => Some(path),
        ProcessExecutable::UnlinkedExecPath(_) => None,
    }
}

#[cfg(target_os = "macos")]
pub fn sample_process(pid: u32) -> Option<ProcessSample> {
    if pid == 0 || pid > i32::MAX as u32 {
        return None;
    }
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of_val(&info) as i32;
    // SAFETY: 固定 flavor 对应 proc_bsdinfo；内核写入大小受 size 限制。
    if unsafe {
        libc::proc_pidinfo(
            pid as i32,
            libc::PROC_PIDTBSDINFO,
            0,
            (&mut info as *mut libc::proc_bsdinfo).cast(),
            size,
        )
    } != size
    {
        return None;
    }
    let started_at = info
        .pbi_start_tvsec
        .checked_mul(1_000_000)?
        .checked_add(info.pbi_start_tvusec)?;
    (started_at != 0).then_some(ProcessSample {
        identity: NativeProcessIdentity { pid, started_at },
        parent_pid: info.pbi_ppid,
        process_group: info.pbi_pgid,
        user_id: info.pbi_uid,
    })
}

#[cfg(target_os = "linux")]
pub fn sample_process(pid: u32) -> Option<ProcessSample> {
    use std::os::unix::fs::MetadataExt;
    if pid == 0 {
        return None;
    }
    let path = format!("/proc/{pid}/stat");
    let stat = std::fs::read_to_string(&path).ok()?;
    let close = stat.rfind(')')?;
    let fields: Vec<_> = stat[close + 1..].split_whitespace().collect();
    let started_at = fields.get(19)?.parse().ok()?;
    (started_at != 0).then_some(ProcessSample {
        identity: NativeProcessIdentity { pid, started_at },
        parent_pid: fields.get(1)?.parse().ok()?,
        process_group: fields.get(2)?.parse().ok()?,
        user_id: std::fs::metadata(path).ok()?.uid(),
    })
}

#[cfg(windows)]
pub fn sample_process(pid: u32) -> Option<ProcessSample> {
    use windows_sys::Win32::{
        Foundation::{CloseHandle, FILETIME, INVALID_HANDLE_VALUE},
        System::{
            Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
                TH32CS_SNAPPROCESS,
            },
            Threading::{GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
        },
    };
    // Windows 通道尚未验证，因此此 API 只提供原生 creation time，不开放 Collector。
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return None;
        }
        let mut created: FILETIME = std::mem::zeroed();
        let mut exited: FILETIME = std::mem::zeroed();
        let mut kernel: FILETIME = std::mem::zeroed();
        let mut user: FILETIME = std::mem::zeroed();
        let result = GetProcessTimes(handle, &mut created, &mut exited, &mut kernel, &mut user);
        CloseHandle(handle);
        if result == 0 {
            return None;
        }
        let started_at = ((created.dwHighDateTime as u64) << 32) | created.dwLowDateTime as u64;
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return None;
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of_val(&entry) as u32;
        let mut valid = Process32FirstW(snapshot, &mut entry);
        let mut parent = None;
        while valid != 0 {
            if entry.th32ProcessID == pid {
                parent = Some(entry.th32ParentProcessID);
                break;
            }
            valid = Process32NextW(snapshot, &mut entry);
        }
        CloseHandle(snapshot);
        (started_at != 0).then_some(ProcessSample {
            identity: NativeProcessIdentity { pid, started_at },
            parent_pid: parent?,
            process_group: 0,
            user_id: 0,
        })
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
pub fn sample_process(_pid: u32) -> Option<ProcessSample> {
    None
}

/// Kernel boot identity；无法取得时停止新增绑定，不使用应用启动时间伪装。
pub fn boot_identity() -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        let mut boot: libc::timeval = unsafe { std::mem::zeroed() };
        let mut size = std::mem::size_of_val(&boot);
        // SAFETY: kern.boottime 返回 timeval，写入上限为 size。
        if unsafe {
            libc::sysctlbyname(
                c"kern.boottime".as_ptr(),
                (&mut boot as *mut libc::timeval).cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        } != 0
        {
            return None;
        }
        Some(format!("{}:{}", boot.tv_sec, boot.tv_usec))
    }
    #[cfg(target_os = "linux")]
    {
        std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .ok()
            .map(|s| s.trim().to_owned())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        None
    }
}

#[cfg(test)]
mod tests {
    // Windows 原生观察尚未验收(AGENTS:保持 unsupported);祖先链/强身份断言
    // 只覆盖已支持平台。Windows 通道保留明确 fail-closed 断言:观察面
    // command_prefix / executable_path 恒为 None,不实现未经验证的支持。
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn current_process_has_strong_identity_and_bounded_ancestors() {
        let current = super::sample_process(std::process::id()).unwrap();
        assert_eq!(current.identity.pid, std::process::id());
        assert_ne!(current.identity.started_at, 0);
        assert_eq!(
            super::sample_process(current.identity.pid).unwrap(),
            current
        );
        let chain = super::sample_ancestors(current.identity).unwrap();
        assert_eq!(chain[0], current);
        assert!(chain.len() <= 32);
        assert!(super::revalidate_chain(&chain));
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    #[test]
    fn unsupported_platform_observation_surfaces_fail_closed() {
        // Windows CI(review #168):sample_ancestors 在 Windows 祖先链上返回
        // None(进程快照 / OpenProcess 存在不可验证的失效面),这正是
        // fail-closed 语义;观察出口绝不得把 None 伪装成成功。用伪造
        // started_at 的合成身份断言,与 sample_process 是否可用无关。
        let forged = super::NativeProcessIdentity {
            pid: std::process::id(),
            started_at: 1,
        };
        assert!(super::sample_ancestors(forged).is_none());
        assert!(super::command_prefix(forged).is_none());
        assert!(super::executable_path(forged).is_none());
    }

    // 与上面强身份姊妹测试同一平台 cfg:不支持的目标上 `sample_process` 恒
    // 返回 None(见上方 unsupported 分支),这里 unwrap 会 panic;fail-closed
    // 覆盖已由 `unsupported_platform_observation_surfaces_fail_closed` 锁定。
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn changed_start_identity_cannot_be_reused() {
        let mut current = super::sample_process(std::process::id()).unwrap().identity;
        current.started_at += 1;
        assert!(super::sample_ancestors(current).is_none());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn process_executable_falls_back_to_exec_path_only_on_unlinked_enoent() {
        use std::io::{Read, Write};
        use std::process::{Command, Stdio};

        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("keepalive.c");
        let v1 = dir.path().join("v1");
        let v2 = dir.path().join("v2");
        let exe = dir.path().join("claude.exe");
        let link = dir.path().join("claude");
        std::fs::write(
            &src,
            "#include <stdio.h>\n#include <unistd.h>\nint main(void) { write(1, \"R\", 1); return getchar() == EOF; }\n",
        )
        .unwrap();
        assert!(Command::new("cc")
            .arg(&src)
            .arg("-o")
            .arg(&v1)
            .status()
            .unwrap()
            .success());
        std::fs::copy(&v1, &v2).unwrap();
        std::fs::hard_link(&v1, &exe).unwrap();
        std::os::unix::fs::symlink(&exe, &link).unwrap();

        let mut child = Command::new(&link)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut ready = [0u8; 1];
        child.stdout.take().unwrap().read_exact(&mut ready).unwrap();
        let pid = child.id();
        let identity = super::sample_process(pid).unwrap().identity;

        let live = super::executable_path(identity).expect("live executable before unlink");
        let exec_before = super::process_exec_path(identity).expect("exec_path before unlink");
        assert!(
            exec_before.is_absolute(),
            "exec_path must be absolute: {exec_before:?}"
        );
        assert_eq!(
            exec_before.file_name().and_then(|s| s.to_str()),
            Some("claude")
        );
        assert_eq!(
            super::process_executable(identity),
            Some(super::ProcessExecutable::Live(live))
        );

        // 模拟 npm / native 自动更新：unlink 旧二进制与链接并替换同名硬链接
        std::fs::remove_file(&exe).unwrap();
        std::fs::remove_file(&v1).unwrap();
        std::fs::hard_link(&v2, &exe).unwrap();

        // 原严格 API 必须继续返回 None，不得削弱 live 契约
        assert_eq!(super::executable_path(identity), None);
        assert_eq!(
            super::process_exec_path(identity),
            Some(exec_before.clone())
        );
        match super::process_executable(identity) {
            Some(super::ProcessExecutable::UnlinkedExecPath(path)) => {
                assert!(path.is_absolute(), "exec_path must be absolute: {path:?}");
                assert_eq!(path.file_name().and_then(|s| s.to_str()), Some("claude"));
            }
            other => panic!("expected UnlinkedExecPath, got {other:?}"),
        }

        let mut forged = identity;
        forged.started_at += 1;
        assert_eq!(super::process_executable(forged), None);
        assert_eq!(super::process_exec_path(forged), None);
        assert_eq!(
            super::process_executable(super::NativeProcessIdentity {
                pid: u32::MAX,
                started_at: 1,
            }),
            None
        );
        assert_eq!(
            super::process_exec_path(super::NativeProcessIdentity {
                pid: u32::MAX,
                started_at: 1,
            }),
            None
        );

        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(b"\n");
        }
        let _ = child.wait();
    }
}
