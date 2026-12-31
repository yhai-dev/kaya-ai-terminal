//! 受控可执行文件校验暂存（消除 verify-to-exec 替换窗口 / TOCTOU）与哨兵管道工具。
//!
//! macOS 生产路径在 `exec` 前将候选二进制通过单次 `O_NOFOLLOW` 打开并直接从 `src_fd`
//! 复制/克隆到独立 `0o700 -> 0o500` 密封暂存目录（位于子进程可写 `WORK` 目录之外），
//! 对暂存 `staged_fd` 计算 SHA-256 并核验钉死摘要与禁用官方二进制列表，记录
//! `StagedInode`（dev/ino/size/mtime/ctime），并在 `spawn` 前后复核文件及密封目录
//! 零篡改、且子进程脱离 `/usr/bin/sandbox-exec` 后运行镜像 vnode 与暂存文件一致。
//! 非 macOS 平台一律返回 `StageExecError::Unsupported`（fail-closed）。

/// 暂存校验与运行镜像复核错误码（零内容：不携带路径正文或哈希原文）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) enum StageExecError {
    Unsupported,
    SourceMissing,
    HardlinkRejected,
    HashMismatch,
    StockBinaryForbidden,
    StageIoFailed,
    Tampered,
    SpawnImageMismatch,
}

/// 暂存可执行文件的精确内核 inode 身份快照。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct StagedInode {
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
    pub mtime_sec: i64,
    pub mtime_nsec: i64,
    pub ctime_sec: i64,
    pub ctime_nsec: i64,
}

/// 候选源文件身份快照（单次暂存前后核验，消除冷启动双算 SHA-256 并防克隆窗口原地修改）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SourceFileIdentity {
    pub size: u64,
    #[cfg(unix)]
    pub dev: u64,
    #[cfg(unix)]
    pub ino: u64,
    #[cfg(unix)]
    pub mtime_sec: i64,
    #[cfg(unix)]
    pub mtime_nsec: i64,
    #[cfg(unix)]
    pub ctime_sec: i64,
    #[cfg(unix)]
    pub ctime_nsec: i64,
    #[cfg(not(unix))]
    pub modified: Option<std::time::SystemTime>,
}

impl SourceFileIdentity {
    pub(crate) fn from_metadata(meta: &std::fs::Metadata) -> Option<Self> {
        if !meta.is_file() {
            return None;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Some(Self {
                size: meta.len(),
                dev: u64::from(meta.dev() as u32),
                ino: meta.ino(),
                mtime_sec: meta.mtime(),
                mtime_nsec: meta.mtime_nsec(),
                ctime_sec: meta.ctime(),
                ctime_nsec: meta.ctime_nsec(),
            })
        }
        #[cfg(not(unix))]
        {
            Some(Self {
                size: meta.len(),
                modified: meta.modified().ok(),
            })
        }
    }
}

pub(crate) fn hex_sha256(digest: ring::digest::Digest) -> String {
    use std::fmt::Write as _;
    let mut hex = String::with_capacity(64);
    for byte in digest.as_ref() {
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

/// 使用 `ring` 硬件加速指令流式计算 SHA-256 十六进制摘要。
pub(crate) fn sha256_reader(reader: &mut impl std::io::Read) -> std::io::Result<String> {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        ctx.update(&buf[..n]);
    }
    Ok(hex_sha256(ctx.finish()))
}

/// 继承哨兵管道状态：只有观察到 `Eof` 才证明锚点及一切后代均已关闭写端。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) enum SentinelState {
    Open,
    Eof,
    Error,
}

/// 创建 `(read_fd, write_fd)` 哨兵管道：两端原子打开为 `FD_CLOEXEC`，`read_fd` 设为
/// `O_NONBLOCK`；调用方仅在目标子进程的 `pre_exec` 中为 `write_fd` 清除 `FD_CLOEXEC`，
/// 并在 `spawn` 返回后立即关闭父进程持有的 `write_fd`，防止并发 `spawn` 误继承写端。
#[cfg(unix)]
#[allow(dead_code)]
pub(crate) fn create_sentinel_pipe() -> std::io::Result<(std::os::fd::OwnedFd, std::os::fd::OwnedFd)>
{
    create_sentinel_pipe_impl(
        #[cfg(test)]
        || {},
    )
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn create_sentinel_pipe_impl(
    #[cfg(test)] after_open: impl FnOnce(),
) -> std::io::Result<(std::os::fd::OwnedFd, std::os::fd::OwnedFd)> {
    use std::os::fd::{FromRawFd, OwnedFd};
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: `fds` 为 2 个 c_int 的有效可写缓冲。
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `pipe2` 刚返回两个新打开的独占文件描述符。
    let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };
    #[cfg(test)]
    after_open();

    if unsafe { libc::fcntl(fds[0], libc::F_SETFL, libc::O_NONBLOCK) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok((read_fd, write_fd))
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
fn create_sentinel_pipe_impl(
    #[cfg(test)] after_open: impl FnOnce(),
) -> std::io::Result<(std::os::fd::OwnedFd, std::os::fd::OwnedFd)> {
    use std::ffi::{CString, OsStr};
    use std::fs::{self, OpenOptions};
    use std::io;
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
    use std::path::Path;

    // Darwin 没有 pipe2 或 SOCK_CLOEXEC。用私有目录内的 FIFO 原子打开两端，
    // 在交付 FD 前摘除路径，保留单向 pipe 的 EOF 语义。
    let template = std::env::temp_dir().join("kaya-sentinel.XXXXXX");
    let mut dir = CString::new(template.as_os_str().as_bytes())?.into_bytes_with_nul();
    // SAFETY: 缓冲可写、以 NUL 结尾，且模板以六个 X 结尾。mkdtemp 原地填充名称。
    if unsafe { libc::mkdtemp(dir.as_mut_ptr().cast()) }.is_null() {
        return Err(io::Error::last_os_error());
    }
    let dir = Path::new(OsStr::from_bytes(&dir[..dir.len() - 1]));
    let fifo = dir.join("pipe");
    let result = (|| {
        let name = CString::new(fifo.as_os_str().as_bytes())?;
        // SAFETY: name 是有效的 NUL 结尾路径，位于刚创建的私有目录内。
        if unsafe { libc::mkfifo(name.as_ptr(), 0o600) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let flags = libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK;
        let read = OpenOptions::new()
            .read(true)
            .custom_flags(flags)
            .open(&fifo)?;
        let write = OpenOptions::new()
            .write(true)
            .custom_flags(flags)
            .open(&fifo)?;
        #[cfg(test)]
        after_open();

        let reader = read.metadata()?;
        let writer = write.metadata()?;
        if !reader.file_type().is_fifo()
            || !writer.file_type().is_fifo()
            || (reader.dev(), reader.ino()) != (writer.dev(), writer.ino())
        {
            return Err(io::Error::other("sentinel FIFO changed during open"));
        }
        // 仅读端保持非阻塞。F_SETFL 不影响打开时的 FD_CLOEXEC。
        if unsafe { libc::fcntl(write.as_raw_fd(), libc::F_SETFL, 0) } != 0 {
            return Err(io::Error::last_os_error());
        }
        fs::remove_file(&fifo)?;
        Ok((read.into(), write.into()))
    })();
    if result.is_err() {
        let _ = fs::remove_file(&fifo);
    }
    let removed_dir = fs::remove_dir(dir);
    let ends = result?;
    removed_dir?;
    Ok(ends)
}

/// 非阻塞探测哨兵管道是否已全部关闭（EOF）。
///
/// 哨兵管道严禁写入任何正文字节；若读到意外字节（`rc > 0`）或 `EINTR` 超限，
/// 立即返回 `SentinelState::Error`（绝不无界循环排空，防止 rogue 子进程拖死停机回收）。
#[cfg(unix)]
#[allow(dead_code)]
pub(crate) fn poll_sentinel_eof(fd: std::os::fd::RawFd) -> SentinelState {
    const MAX_EINTR_ATTEMPTS: usize = 8;
    let mut buf = [0u8; 64];
    for _ in 0..MAX_EINTR_ATTEMPTS {
        // SAFETY: `fd` 为调用方持有的有效非阻塞读端，`buf` 为有效可写缓冲。
        let rc = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
        if rc == 0 {
            return SentinelState::Eof;
        }
        if rc > 0 {
            // 子进程不应向哨兵管道写入任何字节；首读即视为协议异常并 fail-closed。
            return SentinelState::Error;
        }
        match std::io::Error::last_os_error().raw_os_error() {
            Some(e) if e == libc::EINTR => continue,
            Some(e) if e == libc::EAGAIN || e == libc::EWOULDBLOCK => return SentinelState::Open,
            _ => return SentinelState::Error,
        }
    }
    SentinelState::Error
}

#[cfg(target_os = "macos")]
mod imp {
    use std::ffi::{CStr, CString, OsString};
    use std::mem::MaybeUninit;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    use std::os::unix::fs::DirBuilderExt;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    use super::{hex_sha256, SourceFileIdentity, StageExecError, StagedInode};

    const BIN_NAME: &CStr = c"bin";
    const SANDBOX_EXEC_PATH: &str = "/usr/bin/sandbox-exec";
    const SPAWN_IMAGE_POLL_TIMEOUT: Duration = Duration::from_millis(500);
    const SPAWN_IMAGE_POLL_INTERVAL: Duration = Duration::from_millis(10);

    unsafe extern "C" {
        fn fclonefileat(
            srcfd: libc::c_int,
            dst_dirfd: libc::c_int,
            dst: *const libc::c_char,
            flags: u32,
        ) -> libc::c_int;

        fn kaya_macos_proc_exec_vnode(
            pid: libc::pid_t,
            exec_path: *const libc::c_char,
            out_dev: *mut u64,
            out_ino: *mut u64,
        ) -> libc::c_int;
    }

    fn path_to_cstring(path: &Path) -> Result<CString, StageExecError> {
        CString::new(path.as_os_str().as_bytes()).map_err(|_| StageExecError::StageIoFailed)
    }

    fn fstat_fd(fd: RawFd) -> Result<libc::stat, StageExecError> {
        let mut st = MaybeUninit::<libc::stat>::uninit();
        // SAFETY: `st` 为有效未初始化 `libc::stat` 缓冲，成功返回 0 时已完整初始化。
        let rc = unsafe { libc::fstat(fd, st.as_mut_ptr()) };
        if rc != 0 {
            return Err(StageExecError::StageIoFailed);
        }
        Ok(unsafe { st.assume_init() })
    }

    fn fstatat_nofollow(dir_fd: RawFd, name: &CStr) -> Result<libc::stat, StageExecError> {
        let mut st = MaybeUninit::<libc::stat>::uninit();
        // SAFETY: `dir_fd` 有效，`name` 以 NUL 结尾，`st` 为有效 `libc::stat` 缓冲。
        let rc = unsafe {
            libc::fstatat(
                dir_fd,
                name.as_ptr(),
                st.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if rc != 0 {
            return Err(StageExecError::Tampered);
        }
        Ok(unsafe { st.assume_init() })
    }

    fn lstat_path(path: &Path) -> Result<libc::stat, StageExecError> {
        let c_path = path_to_cstring(path)?;
        let mut st = MaybeUninit::<libc::stat>::uninit();
        // SAFETY: `c_path` 以 NUL 结尾，`st` 为有效 `libc::stat` 缓冲。
        let rc = unsafe { libc::lstat(c_path.as_ptr(), st.as_mut_ptr()) };
        if rc != 0 {
            return Err(StageExecError::SpawnImageMismatch);
        }
        Ok(unsafe { st.assume_init() })
    }

    fn inode_from_stat(st: &libc::stat) -> Result<StagedInode, StageExecError> {
        let size = u64::try_from(st.st_size).map_err(|_| StageExecError::Tampered)?;
        Ok(StagedInode {
            dev: u64::from(st.st_dev as u32),
            ino: st.st_ino,
            size,
            mtime_sec: st.st_mtime,
            mtime_nsec: st.st_mtime_nsec,
            ctime_sec: st.st_ctime,
            ctime_nsec: st.st_ctime_nsec,
        })
    }

    fn is_regular_file(st: &libc::stat) -> bool {
        (st.st_mode & libc::S_IFMT) == libc::S_IFREG
    }

    fn is_directory(st: &libc::stat) -> bool {
        (st.st_mode & libc::S_IFMT) == libc::S_IFDIR
    }

    fn mode_perm_bits(st: &libc::stat) -> u32 {
        u32::from(st.st_mode) & 0o7777
    }

    fn current_euid() -> u32 {
        // SAFETY: `geteuid` 无副作用且恒安全。
        unsafe { libc::geteuid() }
    }

    /// 构造期目录清理守卫：在 `stage_verified_executable` 任一中途失败时解锁、删文件并删空目录。
    struct StageDirCleanup {
        dir_fd: Option<OwnedFd>,
        dir_path: PathBuf,
    }

    impl StageDirCleanup {
        fn disarm(mut self) -> (OwnedFd, PathBuf) {
            let fd = self
                .dir_fd
                .take()
                .expect("StageDirCleanup must still hold dir_fd when disarmed");
            let path = std::mem::take(&mut self.dir_path);
            (fd, path)
        }
    }

    impl Drop for StageDirCleanup {
        fn drop(&mut self) {
            if let Some(dir_fd) = self.dir_fd.take() {
                let _ = unsafe { libc::fchmod(dir_fd.as_raw_fd(), 0o700) };
                let _ = unsafe { libc::unlinkat(dir_fd.as_raw_fd(), BIN_NAME.as_ptr(), 0) };
                drop(dir_fd);
                if !self.dir_path.as_os_str().is_empty() {
                    let _ = std::fs::remove_dir(&self.dir_path);
                }
            }
        }
    }

    fn ensure_stage_parent(stage_parent: &Path) -> Result<PathBuf, StageExecError> {
        if !stage_parent.is_absolute() {
            return Err(StageExecError::StageIoFailed);
        }
        match std::fs::symlink_metadata(stage_parent) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                    return Err(StageExecError::StageIoFailed);
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                let mut builder = std::fs::DirBuilder::new();
                builder.recursive(true).mode(0o700);
                builder
                    .create(stage_parent)
                    .map_err(|_| StageExecError::StageIoFailed)?;
            }
            Err(_) => return Err(StageExecError::StageIoFailed),
        }

        let c_parent = path_to_cstring(stage_parent)?;
        let raw_parent = unsafe {
            libc::open(
                c_parent.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if raw_parent < 0 {
            return Err(StageExecError::StageIoFailed);
        }
        let parent_fd = unsafe { OwnedFd::from_raw_fd(raw_parent) };
        let st = fstat_fd(parent_fd.as_raw_fd())?;
        if !is_directory(&st) || st.st_uid != current_euid() {
            return Err(StageExecError::StageIoFailed);
        }
        if mode_perm_bits(&st) != 0o700 {
            let rc = unsafe { libc::fchmod(parent_fd.as_raw_fd(), 0o700) };
            if rc != 0 {
                return Err(StageExecError::StageIoFailed);
            }
        }
        drop(parent_fd);
        std::fs::canonicalize(stage_parent).map_err(|_| StageExecError::StageIoFailed)
    }

    fn copy_fd_to_stage_bin(src_fd: RawFd, stage_dir_fd: RawFd) -> Result<(), StageExecError> {
        let dst_raw = unsafe {
            libc::openat(
                stage_dir_fd,
                BIN_NAME.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600 as libc::c_uint,
            )
        };
        if dst_raw < 0 {
            return Err(StageExecError::StageIoFailed);
        }
        let dst_fd = unsafe { OwnedFd::from_raw_fd(dst_raw) };
        let mut buf = [0u8; 64 * 1024];
        loop {
            let n = unsafe { libc::read(src_fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n == 0 {
                break;
            }
            if n < 0 {
                if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                return Err(StageExecError::StageIoFailed);
            }
            let mut written = 0usize;
            let total = n as usize;
            while written < total {
                let w = unsafe {
                    libc::write(
                        dst_fd.as_raw_fd(),
                        buf[written..total].as_ptr().cast(),
                        total - written,
                    )
                };
                if w < 0 {
                    if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                        continue;
                    }
                    return Err(StageExecError::StageIoFailed);
                }
                if w == 0 {
                    return Err(StageExecError::StageIoFailed);
                }
                written += w as usize;
            }
        }
        if unsafe { libc::fsync(dst_fd.as_raw_fd()) } != 0 {
            return Err(StageExecError::StageIoFailed);
        }
        if unsafe { libc::fchmod(dst_fd.as_raw_fd(), 0o500) } != 0 {
            return Err(StageExecError::StageIoFailed);
        }
        Ok(())
    }

    fn source_identity_from_stat(st: &libc::stat) -> Result<SourceFileIdentity, StageExecError> {
        let size = u64::try_from(st.st_size).map_err(|_| StageExecError::Tampered)?;
        Ok(SourceFileIdentity {
            size,
            dev: u64::from(st.st_dev as u32),
            ino: st.st_ino,
            mtime_sec: st.st_mtime,
            mtime_nsec: st.st_mtime_nsec,
            ctime_sec: st.st_ctime,
            ctime_nsec: st.st_ctime_nsec,
        })
    }

    fn pread_full_chunk(
        fd: RawFd,
        buf: &mut [u8],
        mut offset: libc::off_t,
    ) -> Result<usize, StageExecError> {
        let mut total = 0usize;
        while total < buf.len() {
            let n = unsafe {
                libc::pread(
                    fd,
                    buf[total..].as_mut_ptr().cast(),
                    buf.len() - total,
                    offset,
                )
            };
            if n == 0 {
                break;
            }
            if n < 0 {
                if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                return Err(StageExecError::StageIoFailed);
            }
            let count = n as usize;
            total += count;
            offset = offset
                .checked_add(n as libc::off_t)
                .ok_or(StageExecError::StageIoFailed)?;
        }
        Ok(total)
    }

    fn sha256_fd(fd: RawFd) -> Result<String, StageExecError> {
        let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
        let mut buf = vec![0u8; 256 * 1024];
        let mut offset: libc::off_t = 0;
        loop {
            let count = pread_full_chunk(fd, &mut buf, offset)?;
            if count == 0 {
                break;
            }
            ctx.update(&buf[..count]);
            offset = offset
                .checked_add(count as libc::off_t)
                .ok_or(StageExecError::StageIoFailed)?;
        }
        Ok(hex_sha256(ctx.finish()))
    }

    /// 密封暂存目录后，在单次硬件 SHA-256 扫描内同步将 `staged_fd` 与仍打开的 `src_fd`
    /// 逐字节比对，闭合克隆完成至重新打开 `bin` 之间的同用户等长替换窗口。
    fn sha256_staged_matching_source_fd(
        staged_fd: RawFd,
        src_fd: RawFd,
    ) -> Result<String, StageExecError> {
        let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
        let mut staged_buf = vec![0u8; 256 * 1024];
        let mut src_buf = vec![0u8; 256 * 1024];
        let mut offset: libc::off_t = 0;
        loop {
            let n_staged = pread_full_chunk(staged_fd, &mut staged_buf, offset)?;
            let n_src = pread_full_chunk(src_fd, &mut src_buf, offset)?;
            if n_staged != n_src || staged_buf[..n_staged] != src_buf[..n_src] {
                return Err(StageExecError::Tampered);
            }
            if n_staged == 0 {
                break;
            }
            ctx.update(&staged_buf[..n_staged]);
            offset = offset
                .checked_add(n_staged as libc::off_t)
                .ok_or(StageExecError::StageIoFailed)?;
        }
        Ok(hex_sha256(ctx.finish()))
    }

    fn read_proc_pidpath(pid: i32) -> Option<PathBuf> {
        let mut bytes = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
        // SAFETY: 内核写入不超过缓冲区字节数的路径。
        let size =
            unsafe { libc::proc_pidpath(pid, bytes.as_mut_ptr().cast(), bytes.len() as u32) };
        if size <= 0 {
            return None;
        }
        let end = bytes.iter().position(|&b| b == 0).unwrap_or(size as usize);
        if end == 0 {
            return None;
        }
        Some(PathBuf::from(OsString::from_vec(bytes[..end].to_vec())))
    }

    fn read_proc_exec_vnode(pid: i32, exec_path: &Path) -> Option<(u64, u64)> {
        if pid <= 0 {
            return None;
        }
        let c_path = CString::new(exec_path.as_os_str().as_bytes()).ok()?;
        let mut dev: u64 = 0;
        let mut ino: u64 = 0;
        // SAFETY: `c_path` 以 NUL 结尾，`dev` 与 `ino` 为有效可写指针。
        let rc = unsafe { kaya_macos_proc_exec_vnode(pid, c_path.as_ptr(), &mut dev, &mut ino) };
        if rc == 1 {
            Some((dev, ino))
        } else {
            None
        }
    }

    /// 已校验并密封暂存的可执行文件句柄：生命周期内保持目录与文件只读不可写，
    /// `Drop` 时按 `fchmod(0o700) -> unlinkat("bin") -> rmdir` 彻底清理。
    pub(crate) struct StagedExecutable {
        stage_dir_fd: OwnedFd,
        stage_dir_path: PathBuf,
        staged_fd: OwnedFd,
        path: PathBuf,
        identity: StagedInode,
        sha256: String,
    }

    impl std::fmt::Debug for StagedExecutable {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("StagedExecutable")
                .field("identity", &self.identity)
                .field("sha256", &self.sha256)
                .finish_non_exhaustive()
        }
    }

    impl Drop for StagedExecutable {
        fn drop(&mut self) {
            // SAFETY: `stage_dir_fd` 为有效目录 fd，`BIN_NAME` 为静态 NUL 结尾字面量。
            let _ = unsafe { libc::fchmod(self.stage_dir_fd.as_raw_fd(), 0o700) };
            let _ = unsafe { libc::unlinkat(self.stage_dir_fd.as_raw_fd(), BIN_NAME.as_ptr(), 0) };
            let _ = std::fs::remove_dir(&self.stage_dir_path);
        }
    }

    impl StagedExecutable {
        pub(crate) fn path(&self) -> &Path {
            &self.path
        }

        pub(crate) fn sha256(&self) -> &str {
            &self.sha256
        }

        #[allow(dead_code)]
        pub(crate) fn identity(&self) -> StagedInode {
            self.identity
        }

        #[cfg(test)]
        pub(crate) fn stage_dir_path(&self) -> &Path {
            &self.stage_dir_path
        }

        /// 复核暂存文件描述符、目录项与密封目录本身均未被替换、硬链接、改权或篡改。
        pub(crate) fn verify_unchanged(&self) -> Result<(), StageExecError> {
            let euid = current_euid();
            let st_fd =
                fstat_fd(self.staged_fd.as_raw_fd()).map_err(|_| StageExecError::Tampered)?;
            if !is_regular_file(&st_fd)
                || st_fd.st_nlink != 1
                || st_fd.st_uid != euid
                || mode_perm_bits(&st_fd) != 0o500
                || inode_from_stat(&st_fd)? != self.identity
            {
                return Err(StageExecError::Tampered);
            }

            let st_at = fstatat_nofollow(self.stage_dir_fd.as_raw_fd(), BIN_NAME)?;
            if !is_regular_file(&st_at)
                || st_at.st_nlink != 1
                || st_at.st_uid != euid
                || mode_perm_bits(&st_at) != 0o500
                || inode_from_stat(&st_at)? != self.identity
            {
                return Err(StageExecError::Tampered);
            }

            let st_dir =
                fstat_fd(self.stage_dir_fd.as_raw_fd()).map_err(|_| StageExecError::Tampered)?;
            if !is_directory(&st_dir) || st_dir.st_uid != euid || mode_perm_bits(&st_dir) != 0o500 {
                return Err(StageExecError::Tampered);
            }
            Ok(())
        }

        /// 严格核验单个 `allowed_alt_paths` 候选（例如 Codex 自物化的 `CODEX_HOME/tmp/arg0-macos`）：
        /// 绝不以路径字符串或 `canonicalize` 相等绕过；必须无跟随打开父目录与叶文件、
        /// 证明打开 fd 的 `(dev, ino)` 逐字等于进程内核实际运行镜像 `(running_dev, running_ino)`、
        /// 流式 SHA-256 逐字等于 `self.sha256`，且哈希后 fd 与目录项、进程路径和运行 vnode 全程未变。
        fn verify_allowed_alt_image(
            &self,
            pid: i32,
            exec_path: &Path,
            running_dev: u64,
            running_ino: u64,
            alt: &Path,
        ) -> Result<bool, StageExecError> {
            if !alt.is_absolute() {
                return Ok(false);
            }
            let (Some(parent), Some(file_name)) = (alt.parent(), alt.file_name()) else {
                return Ok(false);
            };

            let Ok(parent_lstat) = lstat_path(parent) else {
                return Ok(false);
            };
            if !is_directory(&parent_lstat) {
                return Ok(false);
            }
            let Ok(alt_lstat) = lstat_path(alt) else {
                return Ok(false);
            };
            if !is_regular_file(&alt_lstat) {
                return Ok(false);
            }

            let Ok(c_parent) = path_to_cstring(parent) else {
                return Ok(false);
            };
            // SAFETY: `c_parent` 为有效 NUL 结尾路径；`O_DIRECTORY | O_NOFOLLOW` 拒绝符号链接父目录。
            let parent_raw = unsafe {
                libc::open(
                    c_parent.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if parent_raw < 0 {
                return Ok(false);
            }
            let parent_fd = unsafe { OwnedFd::from_raw_fd(parent_raw) };
            let Ok(parent_fstat) = fstat_fd(parent_fd.as_raw_fd()) else {
                return Ok(false);
            };
            if !is_directory(&parent_fstat) {
                return Ok(false);
            }

            let Ok(canonical_parent) = std::fs::canonicalize(parent) else {
                return Ok(false);
            };
            let Ok(canon_parent_stat) = lstat_path(&canonical_parent) else {
                return Ok(false);
            };
            if !is_directory(&canon_parent_stat)
                || canon_parent_stat.st_dev != parent_fstat.st_dev
                || canon_parent_stat.st_ino != parent_fstat.st_ino
            {
                return Ok(false);
            }
            if exec_path != canonical_parent.join(file_name) {
                return Ok(false);
            }

            let Ok(c_leaf) = CString::new(file_name.as_bytes()) else {
                return Ok(false);
            };
            // SAFETY: `parent_fd` 有效，`c_leaf` 以 NUL 结尾；`O_NOFOLLOW | O_NONBLOCK` 拒绝符号链接与 FIFO 阻塞。
            let alt_raw = unsafe {
                libc::openat(
                    parent_fd.as_raw_fd(),
                    c_leaf.as_ptr(),
                    libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
                )
            };
            if alt_raw < 0 {
                return Ok(false);
            }
            let alt_fd = unsafe { OwnedFd::from_raw_fd(alt_raw) };

            let Ok(st_before) = fstat_fd(alt_fd.as_raw_fd()) else {
                return Ok(false);
            };
            let euid = current_euid();
            if !is_regular_file(&st_before)
                || st_before.st_uid != euid
                || st_before.st_nlink != 1
                || u64::from(st_before.st_dev as u32) != running_dev
                || st_before.st_ino != running_ino
            {
                return Ok(false);
            }
            let Ok(before_id) = inode_from_stat(&st_before) else {
                return Ok(false);
            };

            let Ok(actual_sha) = sha256_fd(alt_fd.as_raw_fd()) else {
                return Ok(false);
            };
            if actual_sha != self.sha256 {
                return Ok(false);
            }

            let Ok(st_after) = fstat_fd(alt_fd.as_raw_fd()) else {
                return Ok(false);
            };
            if !is_regular_file(&st_after)
                || st_after.st_uid != euid
                || st_after.st_nlink != 1
                || inode_from_stat(&st_after).ok() != Some(before_id)
            {
                return Ok(false);
            }
            let Ok(st_entry) = fstatat_nofollow(parent_fd.as_raw_fd(), &c_leaf) else {
                return Ok(false);
            };
            if !is_regular_file(&st_entry)
                || st_entry.st_uid != euid
                || st_entry.st_nlink != 1
                || inode_from_stat(&st_entry).ok() != Some(before_id)
            {
                return Ok(false);
            }

            if read_proc_pidpath(pid).as_deref() != Some(exec_path) {
                return Ok(false);
            }
            if read_proc_exec_vnode(pid, exec_path) != Some((running_dev, running_ino)) {
                return Ok(false);
            }
            self.verify_unchanged()?;
            Ok(true)
        }

        /// 等待子进程脱离 `/usr/bin/sandbox-exec` 并核验其实际运行镜像的内核 `(dev, ino)`
        /// 逐字匹配本暂存文件（或经完整无跟随打开 + 运行 vnode 绑定 + SHA-256 核验的 `allowed_alt_paths`）。
        /// 进程已退出、`proc_pidpath` / `PROC_PIDREGIONPATHINFO` 失败或镜像不匹配一律 fail-closed 返回 `SpawnImageMismatch`。
        pub(crate) fn verify_spawned_image_vnode(
            &self,
            pid: i32,
            allowed_alt_paths: &[PathBuf],
        ) -> Result<(), StageExecError> {
            if pid <= 0 {
                return Err(StageExecError::SpawnImageMismatch);
            }
            let deadline = Instant::now() + SPAWN_IMAGE_POLL_TIMEOUT;
            loop {
                self.verify_unchanged()?;
                match read_proc_pidpath(pid) {
                    Some(exec_path) if exec_path == Path::new(SANDBOX_EXEC_PATH) => {
                        if Instant::now() >= deadline {
                            return Err(StageExecError::SpawnImageMismatch);
                        }
                        std::thread::sleep(SPAWN_IMAGE_POLL_INTERVAL);
                    }
                    Some(exec_path) => {
                        let (running_dev, running_ino) = read_proc_exec_vnode(pid, &exec_path)
                            .ok_or(StageExecError::SpawnImageMismatch)?;
                        if running_dev == self.identity.dev
                            && running_ino == self.identity.ino
                            && exec_path == self.path
                        {
                            self.verify_unchanged()?;
                            return Ok(());
                        }
                        for alt in allowed_alt_paths {
                            if self.verify_allowed_alt_image(
                                pid,
                                &exec_path,
                                running_dev,
                                running_ino,
                                alt,
                            )? {
                                return Ok(());
                            }
                        }
                        return Err(StageExecError::SpawnImageMismatch);
                    }
                    None => return Err(StageExecError::SpawnImageMismatch),
                }
            }
        }
    }

    enum ExpectedSource<'a> {
        Sha256(&'a str),
        SourceIdentity(SourceFileIdentity),
    }

    pub(crate) fn stage_verified_executable(
        source_path: &Path,
        stage_parent: &Path,
        prefix: &str,
        expected_sha256: &str,
        forbidden_sha256: Option<&str>,
    ) -> Result<StagedExecutable, StageExecError> {
        stage_verified_executable_inner(
            source_path,
            stage_parent,
            prefix,
            ExpectedSource::Sha256(expected_sha256),
            forbidden_sha256,
            #[cfg(test)]
            |_| {},
        )
    }

    /// 按已核验源文件身份单次暂存并计算硬件 SHA-256：密封暂存目录后将 `staged_fd` 与
    /// 仍打开的 `src_fd` 逐字节比对并计算唯一一次硬件 SHA-256，并在比对后复核 `src_fd`
    /// 身份与 `nlink==1` 全程未变。
    pub(crate) fn stage_verified_executable_matching_source(
        source_path: &Path,
        stage_parent: &Path,
        prefix: &str,
        expected_source: SourceFileIdentity,
        forbidden_sha256: Option<&str>,
    ) -> Result<StagedExecutable, StageExecError> {
        stage_verified_executable_inner(
            source_path,
            stage_parent,
            prefix,
            ExpectedSource::SourceIdentity(expected_source),
            forbidden_sha256,
            #[cfg(test)]
            |_| {},
        )
    }

    #[cfg(test)]
    pub(crate) fn stage_verified_executable_matching_source_with_hook(
        source_path: &Path,
        stage_parent: &Path,
        prefix: &str,
        expected_source: SourceFileIdentity,
        forbidden_sha256: Option<&str>,
        after_clone_before_open: impl FnOnce(&Path),
    ) -> Result<StagedExecutable, StageExecError> {
        stage_verified_executable_inner(
            source_path,
            stage_parent,
            prefix,
            ExpectedSource::SourceIdentity(expected_source),
            forbidden_sha256,
            after_clone_before_open,
        )
    }

    fn stage_verified_executable_inner(
        source_path: &Path,
        stage_parent: &Path,
        prefix: &str,
        expected: ExpectedSource<'_>,
        forbidden_sha256: Option<&str>,
        #[cfg(test)] after_clone_before_open: impl FnOnce(&Path),
    ) -> Result<StagedExecutable, StageExecError> {
        if prefix.is_empty()
            || !prefix
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(StageExecError::StageIoFailed);
        }

        // 1. 先单次 O_NOFOLLOW 打开源二进制并核验常规文件 + 单硬链接（先检查源再建目录）。
        let c_source = path_to_cstring(source_path).map_err(|_| StageExecError::SourceMissing)?;
        // SAFETY: `c_source` 为有效 NUL 结尾路径；`O_NONBLOCK` 防止 FIFO 阻塞。
        let src_raw = unsafe {
            libc::open(
                c_source.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        if src_raw < 0 {
            return Err(StageExecError::SourceMissing);
        }
        let src_fd = unsafe { OwnedFd::from_raw_fd(src_raw) };
        let src_stat = fstat_fd(src_fd.as_raw_fd()).map_err(|_| StageExecError::SourceMissing)?;
        if !is_regular_file(&src_stat) {
            return Err(StageExecError::SourceMissing);
        }
        if src_stat.st_nlink != 1 {
            return Err(StageExecError::HardlinkRejected);
        }
        if let ExpectedSource::SourceIdentity(expected_source) = expected {
            if source_identity_from_stat(&src_stat)? != expected_source {
                return Err(StageExecError::Tampered);
            }
        }

        // 2. 在子进程可写目录之外准备 `0o700` 唯一暂存目录并验证属主与权限。
        let canonical_parent = ensure_stage_parent(stage_parent)?;
        let stage_dir_path =
            canonical_parent.join(format!("{prefix}_{}", uuid::Uuid::new_v4().simple()));
        let mut dir_builder = std::fs::DirBuilder::new();
        dir_builder.mode(0o700);
        dir_builder
            .create(&stage_dir_path)
            .map_err(|_| StageExecError::StageIoFailed)?;

        let c_stage_dir = path_to_cstring(&stage_dir_path)?;
        let dir_raw = unsafe {
            libc::open(
                c_stage_dir.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if dir_raw < 0 {
            let _ = std::fs::remove_dir(&stage_dir_path);
            return Err(StageExecError::StageIoFailed);
        }
        let stage_dir_fd = unsafe { OwnedFd::from_raw_fd(dir_raw) };
        let cleanup = StageDirCleanup {
            dir_fd: Some(stage_dir_fd),
            dir_path: stage_dir_path,
        };
        let stage_dir_raw = cleanup
            .dir_fd
            .as_ref()
            .expect("cleanup holds dir_fd")
            .as_raw_fd();

        let euid = current_euid();
        let dir_stat = fstat_fd(stage_dir_raw)?;
        if !is_directory(&dir_stat) || dir_stat.st_uid != euid || mode_perm_bits(&dir_stat) != 0o700
        {
            return Err(StageExecError::StageIoFailed);
        }

        // 3. 直接从已打开 `src_fd` 克隆（优先 APFS CoW `fclonefileat`）或流式复制到 `stage_dir_fd/"bin"`。
        let clone_rc =
            unsafe { fclonefileat(src_fd.as_raw_fd(), stage_dir_raw, BIN_NAME.as_ptr(), 0) };
        if clone_rc != 0 {
            let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            if errno == libc::EXDEV
                || errno == libc::ENOTSUP
                || errno == libc::EOPNOTSUPP
                || errno == libc::EINVAL
                || errno == libc::ENOSYS
            {
                copy_fd_to_stage_bin(src_fd.as_raw_fd(), stage_dir_raw)?;
            } else {
                return Err(StageExecError::StageIoFailed);
            }
        }
        #[cfg(test)]
        after_clone_before_open(&cleanup.dir_path);

        // 4. 保持 `src_fd` 打开以供密封后逐字节一致性核验；打开暂存 `bin` 并立即密封目录与文件为 `0o500`。
        let staged_raw = unsafe {
            libc::openat(
                stage_dir_raw,
                BIN_NAME.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        if staged_raw < 0 {
            return Err(StageExecError::StageIoFailed);
        }
        let staged_fd = unsafe { OwnedFd::from_raw_fd(staged_raw) };
        if unsafe { libc::fchmod(staged_fd.as_raw_fd(), 0o500) } != 0 {
            return Err(StageExecError::StageIoFailed);
        }
        if unsafe { libc::fchmod(stage_dir_raw, 0o500) } != 0 {
            return Err(StageExecError::StageIoFailed);
        }
        let staged_stat = fstat_fd(staged_fd.as_raw_fd())?;
        if !is_regular_file(&staged_stat)
            || staged_stat.st_nlink != 1
            || staged_stat.st_uid != euid
            || mode_perm_bits(&staged_stat) != 0o500
        {
            return Err(StageExecError::StageIoFailed);
        }
        if let ExpectedSource::SourceIdentity(expected_source) = expected {
            let staged_size =
                u64::try_from(staged_stat.st_size).map_err(|_| StageExecError::Tampered)?;
            if staged_size != expected_source.size {
                return Err(StageExecError::Tampered);
            }
        }

        // 5. 对已密封的 `staged_fd` 计算唯一一次硬件 SHA-256；来源身份模式同步逐字节核验 `staged_fd == src_fd`
        //    并在比对完成后复核 `src_fd` 身份与 `nlink==1` 全程未变，彻底闭合克隆/重开与原地篡改窗口。
        let actual_sha256 = match expected {
            ExpectedSource::SourceIdentity(expected_source) => {
                let sha =
                    sha256_staged_matching_source_fd(staged_fd.as_raw_fd(), src_fd.as_raw_fd())?;
                let after_stat =
                    fstat_fd(src_fd.as_raw_fd()).map_err(|_| StageExecError::Tampered)?;
                if !is_regular_file(&after_stat)
                    || after_stat.st_nlink != 1
                    || source_identity_from_stat(&after_stat)? != expected_source
                {
                    return Err(StageExecError::Tampered);
                }
                sha
            }
            ExpectedSource::Sha256(expected_sha256) => {
                let sha = sha256_fd(staged_fd.as_raw_fd())?;
                if forbidden_sha256.is_some_and(|forbidden| sha == forbidden) {
                    return Err(StageExecError::StockBinaryForbidden);
                }
                if sha != expected_sha256 {
                    return Err(StageExecError::HashMismatch);
                }
                sha
            }
        };
        drop(src_fd);
        if forbidden_sha256.is_some_and(|forbidden| actual_sha256 == forbidden) {
            return Err(StageExecError::StockBinaryForbidden);
        }

        // 6. 记录已密封 `StagedInode` 并复核目录项/fd/密封目录零篡改。
        let sealed_stat = fstat_fd(staged_fd.as_raw_fd())?;
        let identity = inode_from_stat(&sealed_stat)?;
        let (stage_dir_fd, stage_dir_path) = cleanup.disarm();
        let path = stage_dir_path.join("bin");

        let staged = StagedExecutable {
            stage_dir_fd,
            stage_dir_path,
            staged_fd,
            path,
            identity,
            sha256: actual_sha256,
        };
        staged.verify_unchanged()?;
        Ok(staged)
    }
}

#[cfg(not(target_os = "macos"))]
mod imp {
    use std::path::{Path, PathBuf};

    use super::{SourceFileIdentity, StageExecError, StagedInode};

    #[derive(Debug)]
    pub(crate) struct StagedExecutable {
        path: PathBuf,
        identity: StagedInode,
        sha256: String,
    }

    #[allow(dead_code)]
    impl StagedExecutable {
        pub(crate) fn path(&self) -> &Path {
            &self.path
        }

        pub(crate) fn sha256(&self) -> &str {
            &self.sha256
        }

        pub(crate) fn identity(&self) -> StagedInode {
            self.identity
        }

        pub(crate) fn verify_unchanged(&self) -> Result<(), StageExecError> {
            Err(StageExecError::Unsupported)
        }

        pub(crate) fn verify_spawned_image_vnode(
            &self,
            _pid: i32,
            _allowed_alt_paths: &[PathBuf],
        ) -> Result<(), StageExecError> {
            Err(StageExecError::Unsupported)
        }
    }

    #[allow(dead_code)]
    pub(crate) fn stage_verified_executable(
        _source_path: &Path,
        _stage_parent: &Path,
        _prefix: &str,
        _expected_sha256: &str,
        _forbidden_sha256: Option<&str>,
    ) -> Result<StagedExecutable, StageExecError> {
        Err(StageExecError::Unsupported)
    }

    #[allow(dead_code)]
    pub(crate) fn stage_verified_executable_matching_source(
        _source_path: &Path,
        _stage_parent: &Path,
        _prefix: &str,
        _expected_source: SourceFileIdentity,
        _forbidden_sha256: Option<&str>,
    ) -> Result<StagedExecutable, StageExecError> {
        Err(StageExecError::Unsupported)
    }
}

#[cfg(all(test, target_os = "macos"))]
pub(crate) use imp::stage_verified_executable_matching_source_with_hook;

#[allow(unused_imports)]
pub(crate) use imp::{
    stage_verified_executable, stage_verified_executable_matching_source, StagedExecutable,
};

#[cfg(all(test, target_os = "macos"))]
#[path = "verified_exec_test.rs"]
mod verified_exec_test;

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    use sha2::{Digest, Sha256};

    use super::*;

    fn sha256_bytes(bytes: &[u8]) -> String {
        let mut h = Sha256::new();
        h.update(bytes);
        format!("{:x}", h.finalize())
    }

    fn sha256_path(path: &Path) -> String {
        let bytes = std::fs::read(path).expect("read file for sha256");
        sha256_bytes(&bytes)
    }

    #[test]
    fn stage_rejects_hardlink_symlink_mismatch_and_forbidden_hash_and_cleans_up() {
        let tmp = tempfile::tempdir().unwrap();
        let stage_parent = tmp.path().join("exec-stage");
        let src = tmp.path().join("src-bin");
        let payload = b"#!/bin/sh\necho staged-v1\n";
        std::fs::write(&src, payload).unwrap();
        let good_hash = sha256_bytes(payload);

        // 1. 哈希失配 → HashMismatch 且不残留暂存子目录。
        assert_eq!(
            stage_verified_executable(&src, &stage_parent, "test", &"0".repeat(64), None).err(),
            Some(StageExecError::HashMismatch)
        );
        if stage_parent.exists() {
            assert_eq!(std::fs::read_dir(&stage_parent).unwrap().count(), 0);
        }

        // 2. 命中禁用官方 hash → StockBinaryForbidden 且清理干净。
        assert_eq!(
            stage_verified_executable(&src, &stage_parent, "test", &good_hash, Some(&good_hash))
                .err(),
            Some(StageExecError::StockBinaryForbidden)
        );
        assert_eq!(std::fs::read_dir(&stage_parent).unwrap().count(), 0);

        // 3. 符号链接 → SourceMissing。
        let sym = tmp.path().join("sym-bin");
        std::os::unix::fs::symlink(&src, &sym).unwrap();
        assert_eq!(
            stage_verified_executable(&sym, &stage_parent, "test", &good_hash, None).err(),
            Some(StageExecError::SourceMissing)
        );

        // 4. 硬链接（nlink > 1）→ HardlinkRejected。
        let hard = tmp.path().join("hard-bin");
        std::fs::hard_link(&src, &hard).unwrap();
        assert_eq!(
            stage_verified_executable(&src, &stage_parent, "test", &good_hash, None).err(),
            Some(StageExecError::HardlinkRejected)
        );
        assert_eq!(
            stage_verified_executable(&hard, &stage_parent, "test", &good_hash, None).err(),
            Some(StageExecError::HardlinkRejected)
        );
    }

    #[test]
    fn source_swap_after_staging_still_executes_verified_staged_bytes_and_drop_cleans_up() {
        let tmp = tempfile::tempdir().unwrap();
        let stage_parent = tmp.path().join("exec-stage");
        let src = tmp.path().join("tool.sh");
        let original = b"#!/bin/sh\nprintf 'VERIFIED_V1'\n";
        std::fs::write(&src, original).unwrap();
        let good_hash = sha256_bytes(original);

        let staged =
            stage_verified_executable(&src, &stage_parent, "swaptest", &good_hash, None).unwrap();
        let staged_dir = staged.stage_dir_path().to_path_buf();
        let staged_bin = staged.path().to_path_buf();
        assert!(staged_bin.exists());
        assert_eq!(staged.sha256(), good_hash);
        staged.verify_unchanged().unwrap();

        // 暂存后彻底替换源路径内容，模拟 verify-to-exec TOCTOU 攻击。
        std::fs::write(&src, b"#!/bin/sh\nprintf 'EVIL_SWAPPED_V2'\n").unwrap();
        std::fs::set_permissions(&src, std::fs::Permissions::from_mode(0o755)).unwrap();

        // 暂存文件不受源路径替换影响，verify_unchanged 仍通过且执行到的是原校验字节。
        staged.verify_unchanged().unwrap();
        let out = std::process::Command::new(staged.path())
            .output()
            .expect("execute staged script");
        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stdout), "VERIFIED_V1");

        // Drop 后必须自动清理 bin 与暂存目录。
        drop(staged);
        assert!(!staged_bin.exists());
        assert!(!staged_dir.exists());
    }

    #[test]
    fn tampering_staged_mode_or_directory_or_file_fails_verify_unchanged_closed() {
        let tmp = tempfile::tempdir().unwrap();
        let stage_parent = tmp.path().join("exec-stage");
        let src = tmp.path().join("bin");
        let payload = b"staged-immutable-bytes";
        std::fs::write(&src, payload).unwrap();
        let good_hash = sha256_bytes(payload);

        // 场景 A：放宽暂存目录权限（0o500 -> 0o700）立即触发 Tampered。
        let staged_a =
            stage_verified_executable(&src, &stage_parent, "tampera", &good_hash, None).unwrap();
        staged_a.verify_unchanged().unwrap();
        std::fs::set_permissions(
            staged_a.stage_dir_path(),
            std::fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        assert_eq!(staged_a.verify_unchanged(), Err(StageExecError::Tampered));
        drop(staged_a);

        // 场景 B：解锁目录并替换 bin 内容（即使权限改回 0o500）仍因 inode/ctime 变化触发 Tampered。
        let staged_b =
            stage_verified_executable(&src, &stage_parent, "tamperb", &good_hash, None).unwrap();
        std::fs::set_permissions(
            staged_b.stage_dir_path(),
            std::fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        std::fs::remove_file(staged_b.path()).unwrap();
        std::fs::write(staged_b.path(), b"evil-replacement").unwrap();
        std::fs::set_permissions(staged_b.path(), std::fs::Permissions::from_mode(0o500)).unwrap();
        std::fs::set_permissions(
            staged_b.stage_dir_path(),
            std::fs::Permissions::from_mode(0o500),
        )
        .unwrap();
        assert_eq!(staged_b.verify_unchanged(), Err(StageExecError::Tampered));
    }

    fn copy_runnable_macho(system_bin: &str, dst: &Path) {
        use std::io::Write;
        // macOS Apple Silicon 上 `/bin/sleep`、`/bin/cat` 为 SSV `[x86_64, arm64e]` 通用二进制，
        // 脱离 SSV 后 ad-hoc 重签的 `arm64e` 会被 AMFI SIGKILL，无 Rosetta 2 的 arm64 环境无法回退
        // `x86_64`；直接编译极简原生宿主架构 Mach-O（如 `arm64`）确保无 Rosetta 依赖且签名有效。
        let src = match system_bin {
            "/bin/cat" => {
                "static const char k_role[] = \"kaya-test-cat\";\n\
                 #include <unistd.h>\n\
                 int main(void) {\n\
                     char buf[256];\n\
                     while (read(0, buf, sizeof(buf)) > 0) {}\n\
                     return k_role[0] == 0;\n\
                 }\n"
            }
            _ => {
                "static const char k_role[] = \"kaya-test-sleep\";\n\
                 #include <stdlib.h>\n\
                 #include <unistd.h>\n\
                 int main(int argc, char **argv) {\n\
                     unsigned int secs = (argc > 1 && atoi(argv[1]) > 0)\n\
                         ? (unsigned int)atoi(argv[1])\n\
                         : 30U;\n\
                     sleep(secs);\n\
                     return k_role[0] == 0;\n\
                 }\n"
            }
        };
        let mut child = std::process::Command::new("/usr/bin/cc")
            .args(["-x", "c", "-", "-o"])
            .arg(dst)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("spawn /usr/bin/cc for test Mach-O helper");
        child
            .stdin
            .as_mut()
            .expect("open cc stdin")
            .write_all(src.as_bytes())
            .expect("write C source to cc stdin");
        let output = child.wait_with_output().expect("wait for /usr/bin/cc");
        assert!(
            output.status.success(),
            "compile test Mach-O helper failed for {dst:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        std::fs::set_permissions(dst, std::fs::Permissions::from_mode(0o700))
            .expect("chmod compiled Mach-O helper");
    }

    #[test]
    fn verify_spawned_image_vnode_accepts_staged_binary_and_rejects_foreign_binary() {
        let tmp = tempfile::tempdir().unwrap();
        let stage_parent = tmp.path().join("exec-stage");
        let sleep_src = tmp.path().join("sleep-copy");
        copy_runnable_macho("/bin/sleep", &sleep_src);
        let hash = sha256_path(&sleep_src);

        let staged =
            stage_verified_executable(&sleep_src, &stage_parent, "vnode", &hash, None).unwrap();

        // 1. 启动暂存二进制：vnode 核验必须通过。
        let mut child_ok = std::process::Command::new(staged.path())
            .arg("30")
            .spawn()
            .expect("spawn staged sleep");
        let pid_ok = i32::try_from(child_ok.id()).unwrap();
        let res_ok = staged.verify_spawned_image_vnode(pid_ok, &[]);
        assert!(child_ok.try_wait().unwrap().is_none());
        let _ = child_ok.kill();
        let _ = child_ok.wait();
        assert_eq!(res_ok, Ok(()));

        // 2. 启动不同二进制（/bin/sleep 本体）：vnode 核验必须拒绝 SpawnImageMismatch。
        let mut child_bad = std::process::Command::new("/bin/sleep")
            .arg("30")
            .spawn()
            .expect("spawn foreign sleep");
        let pid_bad = i32::try_from(child_bad.id()).unwrap();
        let res_bad = staged.verify_spawned_image_vnode(pid_bad, &[]);
        let _ = child_bad.kill();
        let _ = child_bad.wait();
        assert_eq!(res_bad, Err(StageExecError::SpawnImageMismatch));
    }

    #[test]
    fn verify_spawned_image_vnode_accepts_verified_regular_fallback_image() {
        let tmp = tempfile::tempdir().unwrap();
        let stage_parent = tmp.path().join("exec-stage");
        let sleep_src = tmp.path().join("sleep-src");
        copy_runnable_macho("/bin/sleep", &sleep_src);
        let hash = sha256_path(&sleep_src);
        let staged =
            stage_verified_executable(&sleep_src, &stage_parent, "altok", &hash, None).unwrap();

        let fallback_dir = tmp.path().join("tmp");
        std::fs::create_dir(&fallback_dir).unwrap();
        let fallback = fallback_dir.join("arg0-macos");
        std::fs::copy(&sleep_src, &fallback).unwrap();
        std::fs::set_permissions(&fallback, std::fs::Permissions::from_mode(0o700)).unwrap();

        let mut child = std::process::Command::new(&fallback)
            .arg("30")
            .spawn()
            .expect("spawn fallback sleep copy");
        let pid = i32::try_from(child.id()).unwrap();
        let res = staged.verify_spawned_image_vnode(pid, std::slice::from_ref(&fallback));
        assert!(child.try_wait().unwrap().is_none());
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(res, Ok(()));
    }

    #[test]
    fn verify_spawned_image_vnode_rejects_preplaced_different_binary_at_fallback_path() {
        let tmp = tempfile::tempdir().unwrap();
        let stage_parent = tmp.path().join("exec-stage");
        let sleep_src = tmp.path().join("sleep-src");
        copy_runnable_macho("/bin/sleep", &sleep_src);
        let hash = sha256_path(&sleep_src);
        let staged =
            stage_verified_executable(&sleep_src, &stage_parent, "altdiff", &hash, None).unwrap();

        let fallback_dir = tmp.path().join("tmp");
        std::fs::create_dir(&fallback_dir).unwrap();
        let fallback = fallback_dir.join("arg0-macos");
        copy_runnable_macho("/bin/cat", &fallback);

        let mut child = std::process::Command::new(&fallback)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn preplaced /bin/cat copy at fallback path");
        let pid = i32::try_from(child.id()).unwrap();
        let res = staged.verify_spawned_image_vnode(pid, std::slice::from_ref(&fallback));
        assert!(child.try_wait().unwrap().is_none());
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(res, Err(StageExecError::SpawnImageMismatch));
    }

    #[test]
    fn verify_spawned_image_vnode_rejects_symlink_at_fallback_path_even_with_matching_bytes() {
        let tmp = tempfile::tempdir().unwrap();
        let stage_parent = tmp.path().join("exec-stage");
        let sleep_src = tmp.path().join("sleep-src");
        copy_runnable_macho("/bin/sleep", &sleep_src);
        let hash = sha256_path(&sleep_src);
        let staged =
            stage_verified_executable(&sleep_src, &stage_parent, "altsym", &hash, None).unwrap();

        // 场景 A：叶文件本身为符号链接（即便指向字节完全匹配的常规副本）。
        let real_dir = tmp.path().join("real-dir");
        std::fs::create_dir(&real_dir).unwrap();
        let real_copy = real_dir.join("arg0-macos");
        std::fs::copy(&sleep_src, &real_copy).unwrap();
        std::fs::set_permissions(&real_copy, std::fs::Permissions::from_mode(0o700)).unwrap();

        let sym_leaf_dir = tmp.path().join("sym-leaf-tmp");
        std::fs::create_dir(&sym_leaf_dir).unwrap();
        let sym_leaf = sym_leaf_dir.join("arg0-macos");
        std::os::unix::fs::symlink(&real_copy, &sym_leaf).unwrap();

        let mut child_a = std::process::Command::new(&sym_leaf)
            .arg("30")
            .spawn()
            .expect("spawn symlinked fallback leaf");
        let pid_a = i32::try_from(child_a.id()).unwrap();
        let res_a = staged.verify_spawned_image_vnode(pid_a, std::slice::from_ref(&sym_leaf));
        assert!(child_a.try_wait().unwrap().is_none());
        let _ = child_a.kill();
        let _ = child_a.wait();
        assert_eq!(res_a, Err(StageExecError::SpawnImageMismatch));

        // 场景 B：父目录本身为符号链接（即便目标目录内文件字节完全匹配）。
        let sym_parent = tmp.path().join("sym-parent-tmp");
        std::os::unix::fs::symlink(&real_dir, &sym_parent).unwrap();
        let via_sym_parent = sym_parent.join("arg0-macos");

        let mut child_b = std::process::Command::new(&via_sym_parent)
            .arg("30")
            .spawn()
            .expect("spawn fallback through symlinked parent");
        let pid_b = i32::try_from(child_b.id()).unwrap();
        let res_b = staged.verify_spawned_image_vnode(pid_b, std::slice::from_ref(&via_sym_parent));
        assert!(child_b.try_wait().unwrap().is_none());
        let _ = child_b.kill();
        let _ = child_b.wait();
        assert_eq!(res_b, Err(StageExecError::SpawnImageMismatch));
    }

    #[test]
    fn verify_spawned_image_vnode_rejects_same_path_replacement_after_spawn() {
        let tmp = tempfile::tempdir().unwrap();
        let stage_parent = tmp.path().join("exec-stage");
        let sleep_src = tmp.path().join("sleep-src");
        copy_runnable_macho("/bin/sleep", &sleep_src);
        let hash = sha256_path(&sleep_src);
        let staged =
            stage_verified_executable(&sleep_src, &stage_parent, "altswap", &hash, None).unwrap();

        let fallback_dir = tmp.path().join("tmp");
        std::fs::create_dir(&fallback_dir).unwrap();
        let fallback = fallback_dir.join("arg0-macos");
        copy_runnable_macho("/bin/cat", &fallback);

        // 先在 tmp/arg0-macos 启动 /bin/cat 副本。
        let mut child = std::process::Command::new(&fallback)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn /bin/cat copy at fallback path");
        let pid = i32::try_from(child.id()).unwrap();
        assert_eq!(
            staged.verify_spawned_image_vnode(pid, std::slice::from_ref(&fallback)),
            Err(StageExecError::SpawnImageMismatch)
        );
        assert!(
            child.try_wait().unwrap().is_none(),
            "cat child must still be alive before path replacement"
        );

        // 启动后用字节完全匹配的 /bin/sleep 副本原子替换同路径 tmp/arg0-macos：
        // 磁盘路径此刻与已校验摘要一致，但进程运行中的实际内核 vnode 仍是旧 /bin/cat，必须拒绝。
        let replacement = fallback_dir.join("arg0-macos.replacement");
        std::fs::copy(&sleep_src, &replacement).unwrap();
        std::fs::set_permissions(&replacement, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::rename(&replacement, &fallback).unwrap();
        assert_eq!(sha256_path(&fallback), staged.sha256());
        assert!(
            child.try_wait().unwrap().is_none(),
            "cat child must still be alive after path replacement"
        );

        let res = staged.verify_spawned_image_vnode(pid, std::slice::from_ref(&fallback));
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(res, Err(StageExecError::SpawnImageMismatch));
    }

    #[test]
    fn verify_spawned_image_vnode_rejects_hardlinked_fallback_binary() {
        let tmp = tempfile::tempdir().unwrap();
        let stage_parent = tmp.path().join("exec-stage");
        let sleep_src = tmp.path().join("sleep-src");
        copy_runnable_macho("/bin/sleep", &sleep_src);
        let hash = sha256_path(&sleep_src);
        let staged =
            stage_verified_executable(&sleep_src, &stage_parent, "althard", &hash, None).unwrap();

        let fallback_dir = tmp.path().join("tmp");
        std::fs::create_dir(&fallback_dir).unwrap();
        let fallback = fallback_dir.join("arg0-macos");
        std::fs::copy(&sleep_src, &fallback).unwrap();
        std::fs::set_permissions(&fallback, std::fs::Permissions::from_mode(0o700)).unwrap();
        let hard_alias = fallback_dir.join("arg0-macos-hardlink");
        std::fs::hard_link(&fallback, &hard_alias).unwrap();

        let mut child = std::process::Command::new(&fallback)
            .arg("30")
            .spawn()
            .expect("spawn hardlinked fallback sleep");
        let pid = i32::try_from(child.id()).unwrap();
        let res = staged.verify_spawned_image_vnode(pid, std::slice::from_ref(&fallback));
        assert!(child.try_wait().unwrap().is_none());
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(res, Err(StageExecError::SpawnImageMismatch));
    }
}

#[cfg(all(test, unix))]
mod sentinel_tests {
    use std::os::fd::AsRawFd;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use super::*;

    fn run_sentinel_fixture(helper: &str) {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg(format!("process::verified_exec::sentinel_tests::{helper}"))
            .args(["--ignored", "--nocapture"])
            .output()
            .expect("exec isolated sentinel fixture");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success(),
            "isolated sentinel fixture {helper}: {stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let completion = format!("sentinel fixture completed: {helper}");
        assert!(
            stdout.lines().any(|line| line == completion),
            "sentinel fixture did not report completion: {helper}\n{stdout}"
        );
    }

    #[test]
    #[should_panic(expected = "sentinel fixture did not report completion")]
    fn sentinel_fixture_rejects_zero_matched_tests() {
        run_sentinel_fixture("nonexistent_sentinel_helper");
    }

    #[test]
    fn unrelated_exec_cannot_hold_sentinel_open_during_creation() {
        // 独立子进程隔离：避免同进程其他并行测试线程的 `posix_spawn`/`fork` 预 exec 窗口
        // 短暂持有 `O_CLOEXEC` 写端内核引用而干扰单次即刻 `poll_sentinel_eof == Eof` 断言。
        run_sentinel_fixture("unrelated_exec_sentinel_helper");
    }

    #[test]
    #[ignore]
    fn unrelated_exec_sentinel_helper() {
        use std::process::{Command, Stdio};

        let mut helper = None;
        let (read, write) = create_sentinel_pipe_impl(|| {
            // spawn 返回即越过 exec，stdin 保持打开确保无关 helper 在 EOF 采样时还活着。
            helper = Some(
                Command::new("/bin/cat")
                    .stdin(Stdio::piped())
                    .stdout(Stdio::null())
                    .spawn()
                    .expect("exec unrelated helper"),
            );
        })
        .expect("create sentinel pipe");
        let mut helper = helper.unwrap();
        let before_close = poll_sentinel_eof(read.as_raw_fd());
        drop(write);
        let state = poll_sentinel_eof(read.as_raw_fd());
        let running = helper.try_wait().unwrap().is_none();
        drop(helper.stdin.take());
        assert!(helper.wait().unwrap().success());
        assert!(running, "unrelated helper must outlive the sentinel writer");
        assert_eq!(before_close, SentinelState::Open);
        assert_eq!(
            state,
            SentinelState::Eof,
            "unrelated exec retained the writer"
        );
        println!("\nsentinel fixture completed: unrelated_exec_sentinel_helper");
    }

    #[test]
    fn poll_sentinel_eof_returns_error_immediately_on_continuous_writer() {
        let (read_fd, write_fd) = create_sentinel_pipe().expect("create sentinel pipe");
        // 将写端设为非阻塞，便于测试收尾安全停掉后台持续写线程而不触发 SIGPIPE。
        let flags = unsafe { libc::fcntl(write_fd.as_raw_fd(), libc::F_GETFL) };
        assert!(flags >= 0);
        assert_eq!(
            unsafe {
                libc::fcntl(
                    write_fd.as_raw_fd(),
                    libc::F_SETFL,
                    flags | libc::O_NONBLOCK,
                )
            },
            0
        );

        let stop = Arc::new(AtomicBool::new(false));
        let wrote_any = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let wrote_bg = Arc::clone(&wrote_any);
        let writer = std::thread::spawn(move || {
            let chunk = [b'A'; 64];
            while !stop_bg.load(Ordering::Relaxed) {
                let rc = unsafe {
                    libc::write(write_fd.as_raw_fd(), chunk.as_ptr().cast(), chunk.len())
                };
                if rc > 0 {
                    wrote_bg.store(true, Ordering::Release);
                } else {
                    std::thread::sleep(Duration::from_micros(50));
                }
            }
            drop(write_fd);
        });

        let wait_deadline = Instant::now() + Duration::from_secs(2);
        while !wrote_any.load(Ordering::Acquire) {
            assert!(
                Instant::now() < wait_deadline,
                "writer thread did not enqueue any byte in time"
            );
            std::thread::sleep(Duration::from_millis(1));
        }

        let start = Instant::now();
        let state = poll_sentinel_eof(read_fd.as_raw_fd());
        let elapsed = start.elapsed();

        stop.store(true, Ordering::SeqCst);
        writer.join().expect("join writer thread");
        drop(read_fd);

        assert_eq!(state, SentinelState::Error);
        assert!(
            elapsed < Duration::from_millis(50),
            "poll_sentinel_eof must fail immediately on unexpected bytes, took {elapsed:?}"
        );
    }
}
