//! 客户端侧 `AF_UNIX` 帧收发、`SCM_RIGHTS`、对端 UID/PID 核验与受控目录/令牌读取。

use super::has_clean_path_segments;
use kaya_pty_protocol::{encode_frame, FrameKind, HostErrorCode, MAX_FRAME_BYTES};
use std::fs::DirBuilder;
use std::io::{ErrorKind, Read};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

const MAX_TOKEN_BYTES: u64 = 256;
const FRAME_BODY_TIMEOUT: Duration = Duration::from_secs(10);

#[allow(dead_code)]
pub(crate) struct ClientFrame {
    pub kind: FrameKind,
    pub payload: Vec<u8>,
    pub fd: Option<OwnedFd>,
}

fn open_dir_nofollow(dir: &Path) -> Result<(OwnedFd, libc::stat), HostErrorCode> {
    if !has_clean_path_segments(dir) {
        return Err(HostErrorCode::InvalidId);
    }
    let cpath =
        std::ffi::CString::new(dir.as_os_str().as_bytes()).map_err(|_| HostErrorCode::InvalidId)?;
    let fd = unsafe {
        libc::open(
            cpath.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_DIRECTORY,
        )
    };
    if fd < 0 {
        let code = match std::io::Error::last_os_error().raw_os_error() {
            Some(libc::ELOOP) | Some(libc::ENOTDIR) => HostErrorCode::AuthFailed,
            _ => HostErrorCode::IoFatal,
        };
        return Err(code);
    }
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(owned.as_raw_fd(), &mut st) } != 0
        || (st.st_mode & libc::S_IFMT) != libc::S_IFDIR
        || st.st_uid != unsafe { libc::geteuid() }
    {
        return Err(HostErrorCode::AuthFailed);
    }
    Ok((owned, st))
}

#[allow(dead_code)]
pub(crate) fn verify_dir_0700(dir: &Path) -> Result<(), HostErrorCode> {
    let (_fd, st) = open_dir_nofollow(dir)?;
    if (st.st_mode & 0o077) != 0 {
        return Err(HostErrorCode::AuthFailed);
    }
    Ok(())
}

#[allow(dead_code)]
pub(crate) fn ensure_dir_0700(dir: &Path) -> Result<(), HostErrorCode> {
    if !has_clean_path_segments(dir) {
        return Err(HostErrorCode::InvalidId);
    }
    if let Some(parent) = dir.parent() {
        if !parent.as_os_str().is_empty() && !parent.exists() {
            std::fs::create_dir_all(parent).map_err(|_| HostErrorCode::IoFatal)?;
        }
    }
    match DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
        Err(_) => return Err(HostErrorCode::IoFatal),
    }
    let (fd, st) = open_dir_nofollow(dir)?;
    if (st.st_mode & 0o077) != 0 && unsafe { libc::fchmod(fd.as_raw_fd(), 0o700) } != 0 {
        return Err(HostErrorCode::IoFatal);
    }
    verify_dir_0700(dir)
}

#[allow(dead_code)]
pub(crate) fn read_regular_0600(path: &Path, max_bytes: u64) -> Result<Vec<u8>, HostErrorCode> {
    if !has_clean_path_segments(path) {
        return Err(HostErrorCode::InvalidId);
    }
    let parent = path.parent().ok_or(HostErrorCode::InvalidId)?;
    verify_dir_0700(parent)?;
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| {
            if e.kind() == ErrorKind::NotFound {
                HostErrorCode::NotFound
            } else {
                HostErrorCode::AuthFailed
            }
        })?;
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(f.as_raw_fd(), &mut st) } != 0
        || (st.st_mode & libc::S_IFMT) != libc::S_IFREG
        || st.st_uid != unsafe { libc::geteuid() }
        || (st.st_mode & 0o077) != 0
        || st.st_size < 0
        || (st.st_size as u64) > max_bytes
    {
        return Err(HostErrorCode::AuthFailed);
    }
    let mut bytes = Vec::with_capacity((st.st_size as usize).min(max_bytes as usize));
    f.take(max_bytes + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| HostErrorCode::IoFatal)?;
    if (bytes.len() as u64) > max_bytes {
        return Err(HostErrorCode::AuthFailed);
    }
    Ok(bytes)
}

#[allow(dead_code)]
pub(crate) fn read_token_file_0600(path: &Path) -> Result<String, HostErrorCode> {
    let bytes = read_regular_0600(path, MAX_TOKEN_BYTES)?;
    let token = std::str::from_utf8(&bytes)
        .map_err(|_| HostErrorCode::AuthFailed)?
        .trim()
        .to_owned();
    if token.len() != 64 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(HostErrorCode::AuthFailed);
    }
    Ok(token)
}

#[allow(dead_code)]
pub(crate) fn verify_peer_uid_and_pid(
    stream: &UnixStream,
    expected_pid: Option<u32>,
) -> Result<u32, HostErrorCode> {
    #[cfg(target_os = "macos")]
    let (uid, pid) = {
        let (mut euid, mut egid) = (0 as libc::uid_t, 0 as libc::gid_t);
        if unsafe { libc::getpeereid(stream.as_raw_fd(), &mut euid, &mut egid) } != 0 {
            return Err(HostErrorCode::AuthFailed);
        }
        let mut p: libc::pid_t = 0;
        let mut len = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
        if unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_LOCAL,
                libc::LOCAL_PEERPID,
                (&mut p as *mut libc::pid_t).cast(),
                &mut len,
            )
        } != 0
            || p <= 0
        {
            return Err(HostErrorCode::AuthFailed);
        }
        (euid, p as u32)
    };
    #[cfg(target_os = "linux")]
    let (uid, pid) = {
        let mut cred = libc::ucred {
            pid: 0,
            uid: 0,
            gid: 0,
        };
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        if unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&mut cred as *mut libc::ucred).cast(),
                &mut len,
            )
        } != 0
            || cred.pid <= 0
        {
            return Err(HostErrorCode::AuthFailed);
        }
        (cred.uid, cred.pid as u32)
    };
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (stream, expected_pid);
        return Err(HostErrorCode::AuthFailed);
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        if uid != unsafe { libc::geteuid() } || expected_pid.is_some_and(|e| e != pid) {
            return Err(HostErrorCode::AuthFailed);
        }
        Ok(pid)
    }
}

#[allow(dead_code)]
pub(crate) fn is_process_alive_with_start(pid: u32, started_at: u64) -> bool {
    let Ok(p) = i32::try_from(pid) else {
        return false;
    };
    if p <= 1 || started_at == 0 {
        return false;
    }
    #[cfg(target_os = "macos")]
    {
        const SZOMB: u32 = 5;
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
        let rc = unsafe {
            libc::proc_pidinfo(
                p,
                libc::PROC_PIDTBSDINFO,
                0,
                (&mut info as *mut libc::proc_bsdinfo).cast(),
                size,
            )
        };
        if rc != size || info.pbi_status == SZOMB {
            return false;
        }
        ((info.pbi_start_tvsec << 20) | (info.pbi_start_tvusec / 1000)) == started_at
    }
    #[cfg(not(target_os = "macos"))]
    {
        let rc = unsafe { libc::kill(p, 0) };
        rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
}

#[repr(C, align(8))]
struct CmsgBuf([u8; 64]);

#[allow(dead_code)]
pub(crate) fn send_frame(
    stream: &UnixStream,
    kind: FrameKind,
    payload: &[u8],
) -> Result<(), HostErrorCode> {
    let encoded = encode_frame(kind, payload)?;
    let sock = stream.as_raw_fd();
    #[cfg(target_os = "macos")]
    let flags = {
        let one: libc::c_int = 1;
        unsafe {
            libc::setsockopt(
                sock,
                libc::SOL_SOCKET,
                libc::SO_NOSIGPIPE,
                (&one as *const libc::c_int).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
        }
        0
    };
    #[cfg(target_os = "linux")]
    let flags = libc::MSG_NOSIGNAL;
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let flags = 0;

    let mut off = 0usize;
    let mut enobufs_dl: Option<Instant> = None;
    while off < encoded.len() {
        let chunk = &encoded[off..];
        let n = unsafe { libc::send(sock, chunk.as_ptr().cast(), chunk.len(), flags) };
        if n > 0 {
            off += n as usize;
            enobufs_dl = None;
        } else if n < 0 {
            let err = std::io::Error::last_os_error();
            let k = err.kind();
            if k == ErrorKind::Interrupted {
                continue;
            }
            if err.raw_os_error() == Some(libc::ENOBUFS) {
                let dl = *enobufs_dl.get_or_insert_with(|| Instant::now() + Duration::from_secs(2));
                if Instant::now() < dl {
                    std::thread::sleep(Duration::from_millis(2));
                    continue;
                }
            }
            if off == 0 && matches!(k, ErrorKind::WouldBlock | ErrorKind::TimedOut) {
                return Err(HostErrorCode::Timeout);
            }
            return Err(HostErrorCode::IoFatal);
        } else {
            return Err(HostErrorCode::IoFatal);
        }
    }
    Ok(())
}

fn wait_readable_until(sock: RawFd, deadline: Instant) -> Result<(), HostErrorCode> {
    let mut pfd = libc::pollfd {
        fd: sock,
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Err(HostErrorCode::IoFatal);
        }
        let wait_ms = rem.as_millis().clamp(1, i32::MAX as u128) as libc::c_int;
        pfd.revents = 0;
        let rc = unsafe { libc::poll(&mut pfd, 1, wait_ms) };
        if rc < 0 {
            if std::io::Error::last_os_error().kind() == ErrorKind::Interrupted {
                continue;
            }
            return Err(HostErrorCode::IoFatal);
        }
        if rc == 0 {
            if Instant::now() >= deadline {
                return Err(HostErrorCode::IoFatal);
            }
            continue;
        }
        if (pfd.revents & libc::POLLNVAL) != 0 {
            return Err(HostErrorCode::IoFatal);
        }
        return Ok(());
    }
}

fn recv_exact_cmsg(
    sock: RawFd,
    buf: &mut [u8],
    captured: &mut Option<OwnedFd>,
    allow_eof: bool,
    body_timeout: Duration,
    mid_deadline: &mut Option<Instant>,
) -> Result<bool, HostErrorCode> {
    let mut off = 0usize;
    while off < buf.len() {
        let rem = &mut buf[off..];
        let mut iov = libc::iovec {
            iov_base: rem.as_mut_ptr().cast(),
            iov_len: rem.len(),
        };
        let mut cbuf = CmsgBuf([0u8; 64]);
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cbuf.0.as_mut_ptr().cast();
        msg.msg_controllen = cbuf.0.len() as _;
        let n = unsafe { libc::recvmsg(sock, &mut msg, 0) };
        if n > 0 {
            let mut extra = false;
            unsafe {
                let mut hdr = libc::CMSG_FIRSTHDR(&msg);
                while !hdr.is_null() {
                    if (*hdr).cmsg_level == libc::SOL_SOCKET && (*hdr).cmsg_type == libc::SCM_RIGHTS
                    {
                        let base = libc::CMSG_LEN(0) as usize;
                        let count = ((*hdr).cmsg_len as usize).saturating_sub(base)
                            / std::mem::size_of::<RawFd>();
                        let data = libc::CMSG_DATA(hdr);
                        for i in 0..count {
                            let raw = std::ptr::read_unaligned(
                                data.add(i * std::mem::size_of::<RawFd>()).cast::<RawFd>(),
                            );
                            if raw >= 0 {
                                let _ = libc::fcntl(raw, libc::F_SETFD, libc::FD_CLOEXEC);
                                let owned = OwnedFd::from_raw_fd(raw);
                                if captured.is_none() {
                                    *captured = Some(owned);
                                } else {
                                    extra = true;
                                }
                            }
                        }
                    }
                    hdr = libc::CMSG_NXTHDR(&msg, hdr);
                }
            }
            if (msg.msg_flags & libc::MSG_CTRUNC) != 0 || extra {
                return Err(HostErrorCode::InvalidFrame);
            }
            mid_deadline.get_or_insert_with(|| Instant::now() + body_timeout);
            off += n as usize;
            continue;
        }
        if n == 0 {
            return if allow_eof && off == 0 {
                Ok(false)
            } else {
                Err(HostErrorCode::InvalidFrame)
            };
        }
        let err = std::io::Error::last_os_error();
        if err.kind() == ErrorKind::Interrupted {
            continue;
        }
        if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) {
            if allow_eof && off == 0 {
                return Err(HostErrorCode::Timeout);
            }
            let dl = *mid_deadline.get_or_insert_with(|| Instant::now() + body_timeout);
            wait_readable_until(sock, dl)?;
            continue;
        }
        return Err(HostErrorCode::IoFatal);
    }
    Ok(true)
}

#[allow(dead_code)]
pub(crate) fn recv_frame_with_fd_timeout(
    stream: &UnixStream,
    body_timeout: Duration,
) -> Result<Option<ClientFrame>, HostErrorCode> {
    let sock = stream.as_raw_fd();
    let mut hdr = [0u8; 4];
    let mut captured = None;
    let mut mid_deadline = None;
    if !recv_exact_cmsg(
        sock,
        &mut hdr,
        &mut captured,
        true,
        body_timeout,
        &mut mid_deadline,
    )? {
        return Ok(None);
    }
    let body_len = u32::from_be_bytes(hdr) as usize;
    if !(1..=MAX_FRAME_BYTES).contains(&body_len) {
        return Err(HostErrorCode::InvalidFrame);
    }
    let mut body = vec![0u8; body_len];
    recv_exact_cmsg(
        sock,
        &mut body,
        &mut captured,
        false,
        body_timeout,
        &mut mid_deadline,
    )?;
    let kind = FrameKind::from_u8(body[0])?;
    Ok(Some(ClientFrame {
        kind,
        payload: body.split_off(1),
        fd: captured,
    }))
}

#[allow(dead_code)]
pub(crate) fn recv_frame_with_fd(
    stream: &UnixStream,
) -> Result<Option<ClientFrame>, HostErrorCode> {
    recv_frame_with_fd_timeout(stream, FRAME_BODY_TIMEOUT)
}
