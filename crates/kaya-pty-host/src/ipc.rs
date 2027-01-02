use kaya_pty_protocol::{HostErrorCode, MAX_UNIX_SOCKET_PATH_BYTES};
use std::path::Path;

pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = a.len() ^ b.len();
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= usize::from(x ^ y);
    }
    diff == 0
}

pub fn is_valid_auth_token(token: &str) -> bool {
    token.len() == 64 && token.bytes().all(|b| b.is_ascii_hexdigit())
}

pub(crate) fn has_clean_path_segments(path: &Path) -> bool {
    let raw = path.as_os_str().as_encoded_bytes();
    !raw.is_empty()
        && !matches!(raw.last(), Some(b'/') | Some(b'\\'))
        && !raw
            .split(|&b| b == b'/' || b == b'\\')
            .any(|s| s == b"." || s == b"..")
}

#[cfg(unix)]
mod imp {
    use super::*;
    use kaya_pty_protocol::{encode_frame, FrameKind, MAX_FRAME_BYTES};
    use std::fmt::Write as _;
    use std::fs::{DirBuilder, Permissions};
    use std::io::{ErrorKind, Read};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{DirBuilderExt, FileTypeExt, OpenOptionsExt, PermissionsExt};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::time::{Duration, Instant};

    const FRAME_BODY_TIMEOUT: Duration = Duration::from_secs(10);

    pub struct RecvFrame {
        pub kind: FrameKind,
        pub payload: Vec<u8>,
        pub fd: Option<OwnedFd>,
    }

    pub fn generate_auth_token_hex() -> Result<String, HostErrorCode> {
        let mut bytes = [0u8; 32];
        let mut f = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_CLOEXEC)
            .open("/dev/urandom")
            .map_err(|_| HostErrorCode::IoFatal)?;
        f.read_exact(&mut bytes)
            .map_err(|_| HostErrorCode::IoFatal)?;
        let mut hex = String::with_capacity(64);
        for b in bytes {
            let _ = write!(&mut hex, "{b:02x}");
        }
        Ok(hex)
    }

    fn open_dir_nofollow(dir: &Path) -> Result<(OwnedFd, libc::stat), HostErrorCode> {
        if !has_clean_path_segments(dir) {
            return Err(HostErrorCode::InvalidId);
        }
        let cpath = std::ffi::CString::new(dir.as_os_str().as_bytes())
            .map_err(|_| HostErrorCode::InvalidId)?;
        let fd = unsafe {
            libc::open(
                cpath.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_DIRECTORY,
            )
        };
        if fd < 0 {
            return Err(HostErrorCode::IoFatal);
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

    pub fn ensure_secure_dir_0700(dir: &Path) -> Result<(), HostErrorCode> {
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
        verify_secure_dir_0700(dir)
    }

    pub fn verify_secure_dir_0700(dir: &Path) -> Result<(), HostErrorCode> {
        let (_fd, st) = open_dir_nofollow(dir)?;
        if (st.st_mode & 0o077) != 0 {
            return Err(HostErrorCode::AuthFailed);
        }
        Ok(())
    }

    pub fn bind_secure_unix_listener(socket_path: &Path) -> Result<UnixListener, HostErrorCode> {
        if socket_path.as_os_str().as_encoded_bytes().len() > MAX_UNIX_SOCKET_PATH_BYTES {
            return Err(HostErrorCode::PathTooLong);
        }
        if !has_clean_path_segments(socket_path) {
            return Err(HostErrorCode::InvalidId);
        }
        let parent = socket_path.parent().ok_or(HostErrorCode::InvalidId)?;
        ensure_secure_dir_0700(parent)?;
        if let Ok(meta) = std::fs::symlink_metadata(socket_path) {
            if meta.file_type().is_symlink() || !meta.file_type().is_socket() {
                return Err(HostErrorCode::AuthFailed);
            }
            std::fs::remove_file(socket_path).map_err(|_| HostErrorCode::IoFatal)?;
        }
        let listener = UnixListener::bind(socket_path).map_err(|_| HostErrorCode::IoFatal)?;
        let meta = std::fs::symlink_metadata(socket_path).map_err(|_| HostErrorCode::IoFatal)?;
        if meta.file_type().is_symlink() || !meta.file_type().is_socket() {
            return Err(HostErrorCode::AuthFailed);
        }
        std::fs::set_permissions(socket_path, Permissions::from_mode(0o600))
            .map_err(|_| HostErrorCode::IoFatal)?;
        Ok(listener)
    }

    fn peer_cred(stream: &UnixStream) -> Result<(libc::uid_t, Option<u32>), HostErrorCode> {
        #[cfg(target_os = "macos")]
        {
            let (mut euid, mut egid) = (0 as libc::uid_t, 0 as libc::gid_t);
            if unsafe { libc::getpeereid(stream.as_raw_fd(), &mut euid, &mut egid) } != 0 {
                return Err(HostErrorCode::AuthFailed);
            }
            let mut pid: libc::pid_t = 0;
            let mut len = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
            let rc = unsafe {
                libc::getsockopt(
                    stream.as_raw_fd(),
                    libc::SOL_LOCAL,
                    libc::LOCAL_PEERPID,
                    (&mut pid as *mut libc::pid_t).cast(),
                    &mut len,
                )
            };
            Ok((euid, (rc == 0 && pid > 0).then_some(pid as u32)))
        }
        #[cfg(target_os = "linux")]
        {
            let mut cred = libc::ucred {
                pid: 0,
                uid: 0,
                gid: 0,
            };
            let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
            let rc = unsafe {
                libc::getsockopt(
                    stream.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_PEERCRED,
                    (&mut cred as *mut libc::ucred).cast(),
                    &mut len,
                )
            };
            if rc != 0 {
                return Err(HostErrorCode::AuthFailed);
            }
            Ok((cred.uid, (cred.pid > 0).then_some(cred.pid as u32)))
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            let _ = stream;
            Err(HostErrorCode::AuthFailed)
        }
    }

    pub fn verify_peer_uid(stream: &UnixStream) -> Result<(), HostErrorCode> {
        let (euid, _) = peer_cred(stream)?;
        if euid != unsafe { libc::geteuid() } {
            return Err(HostErrorCode::AuthFailed);
        }
        Ok(())
    }

    pub fn peer_pid(stream: &UnixStream) -> Option<u32> {
        peer_cred(stream).ok().and_then(|(_, pid)| pid)
    }

    #[repr(C, align(8))]
    struct CmsgBuf([u8; 64]);

    fn send_flags(sock: RawFd) -> libc::c_int {
        #[cfg(target_os = "macos")]
        {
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
        }
        #[cfg(target_os = "linux")]
        {
            let _ = sock;
            libc::MSG_NOSIGNAL
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            let _ = sock;
            0
        }
    }

    pub fn send_frame_with_fd(
        stream: &UnixStream,
        kind: FrameKind,
        payload: &[u8],
        fd: Option<RawFd>,
    ) -> Result<(), HostErrorCode> {
        let encoded = encode_frame(kind, payload)?;
        let sock = stream.as_raw_fd();
        let flags = send_flags(sock);
        let mut offset = 0usize;
        let mut pending_fd = fd;
        let mut enobufs_dl: Option<Instant> = None;
        while offset < encoded.len() {
            let chunk = &encoded[offset..];
            let mut iov = libc::iovec {
                iov_base: chunk.as_ptr() as *mut libc::c_void,
                iov_len: chunk.len(),
            };
            let mut cbuf = CmsgBuf([0u8; 64]);
            let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
            msg.msg_iov = &mut iov;
            msg.msg_iovlen = 1;
            if let Some(send_fd) = pending_fd {
                let space = unsafe { libc::CMSG_SPACE(std::mem::size_of::<RawFd>() as u32) };
                msg.msg_control = cbuf.0.as_mut_ptr().cast();
                msg.msg_controllen = space as _;
                unsafe {
                    let hdr = libc::CMSG_FIRSTHDR(&msg);
                    (*hdr).cmsg_level = libc::SOL_SOCKET;
                    (*hdr).cmsg_type = libc::SCM_RIGHTS;
                    (*hdr).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<RawFd>() as u32) as _;
                    std::ptr::write_unaligned(libc::CMSG_DATA(hdr).cast::<RawFd>(), send_fd);
                }
            }
            let n = unsafe { libc::sendmsg(sock, &msg, flags) };
            if n > 0 {
                offset += n as usize;
                pending_fd = None;
                enobufs_dl = None;
            } else if n < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == ErrorKind::Interrupted {
                    continue;
                }
                if err.raw_os_error() == Some(libc::ENOBUFS) {
                    let dl =
                        *enobufs_dl.get_or_insert_with(|| Instant::now() + Duration::from_secs(2));
                    if Instant::now() < dl {
                        std::thread::sleep(Duration::from_millis(2));
                        continue;
                    }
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
        allow_clean_eof: bool,
        body_timeout: Duration,
        mid_deadline: &mut Option<Instant>,
    ) -> Result<bool, HostErrorCode> {
        let mut offset = 0usize;
        while offset < buf.len() {
            let rem = &mut buf[offset..];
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
                let mut extra_fds = false;
                unsafe {
                    let mut hdr = libc::CMSG_FIRSTHDR(&msg);
                    while !hdr.is_null() {
                        if (*hdr).cmsg_level == libc::SOL_SOCKET
                            && (*hdr).cmsg_type == libc::SCM_RIGHTS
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
                                        extra_fds = true;
                                    }
                                }
                            }
                        }
                        hdr = libc::CMSG_NXTHDR(&msg, hdr);
                    }
                }
                if (msg.msg_flags & libc::MSG_CTRUNC) != 0 || extra_fds {
                    return Err(HostErrorCode::InvalidFrame);
                }
                mid_deadline.get_or_insert_with(|| Instant::now() + body_timeout);
                offset += n as usize;
                continue;
            }
            if n == 0 {
                return if allow_clean_eof && offset == 0 {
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
                if allow_clean_eof && offset == 0 {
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

    pub fn recv_frame_with_fd_timeout(
        stream: &UnixStream,
        body_timeout: Duration,
    ) -> Result<Option<RecvFrame>, HostErrorCode> {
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
        Ok(Some(RecvFrame {
            kind,
            payload: body.split_off(1),
            fd: captured,
        }))
    }

    pub fn recv_frame_with_fd(stream: &UnixStream) -> Result<Option<RecvFrame>, HostErrorCode> {
        recv_frame_with_fd_timeout(stream, FRAME_BODY_TIMEOUT)
    }
}

#[cfg(unix)]
pub use imp::*;
