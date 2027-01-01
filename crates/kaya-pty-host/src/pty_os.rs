use crate::vt_state::FgCandidate;
use kaya_pty_protocol::HostErrorCode;
use parking_lot::Mutex;
use portable_pty::{Child, MasterPty};
use std::path::{Component, PathBuf};
use std::time::{Duration, Instant};

const REAP_POLL: Duration = Duration::from_millis(15);
/// PTY 写阻塞上限（严格小于客户端 5s `DEFAULT_RPC_TIMEOUT`），避免单窗格从端停读拖死整条共享 UDS 连接。
pub const PTY_WRITE_TIMEOUT: Duration = Duration::from_millis(3500);

pub struct ChildState {
    pub child: Option<Box<dyn Child + Send>>,
    pub zdotdir: Option<PathBuf>,
}

pub struct ZdotdirGuard(pub Option<PathBuf>);
impl Drop for ZdotdirGuard {
    fn drop(&mut self) {
        if let Some(dir) = self.0.take() {
            remove_zdotdir_safe(dir);
        }
    }
}

pub fn remove_zdotdir_safe(dir: PathBuf) {
    let raw = dir.as_os_str().as_encoded_bytes();
    let ends_with_sep = matches!(raw.last(), None | Some(b'/') | Some(b'\\'));
    let has_dot_segment = raw
        .split(|&b| b == b'/' || b == b'\\')
        .any(|seg| seg == b"." || seg == b"..");
    let clean_components = dir
        .components()
        .all(|c| !matches!(c, Component::ParentDir | Component::CurDir));
    if !ends_with_sep
        && !has_dot_segment
        && dir.is_absolute()
        && dir.parent().is_some()
        && dir.file_name().is_some()
        && clean_components
        && std::fs::symlink_metadata(&dir).is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir())
    {
        let _ = std::fs::remove_dir_all(&dir);
    }
}

pub fn reap_child_locked(
    cs: &mut ChildState,
    shell_pid: Option<u32>,
    fg_pgrp: Option<u32>,
    master: Option<&(dyn MasterPty + Send)>,
    timeout: Duration,
    send_hup: bool,
) -> Option<i32> {
    let mut exit_code = None;
    if let Some(mut child) = cs.child.take() {
        if let Ok(Some(st)) = child.try_wait() {
            exit_code = Some(st.exit_code() as i32);
        } else {
            if send_hup {
                signal_pgroups(shell_pid, fg_pgrp, false);
            }
            let deadline = Instant::now() + timeout;
            loop {
                if let Some(m) = master {
                    flush_pty(m);
                }
                if let Ok(Some(st)) = child.try_wait() {
                    exit_code = Some(st.exit_code() as i32);
                    break;
                }
                if Instant::now() >= deadline {
                    let cur_fg = master.and_then(|m| self::fg_pgrp(m)).or(fg_pgrp);
                    signal_pgroups(shell_pid, cur_fg, true);
                    if cur_fg != fg_pgrp {
                        signal_pgroups(None, fg_pgrp, true);
                    }
                    let _ = child.kill();
                    if let Some(m) = master {
                        flush_pty(m);
                    }
                    if let Ok(st) = child.wait() {
                        exit_code = Some(st.exit_code() as i32);
                    }
                    break;
                }
                std::thread::sleep(REAP_POLL);
            }
        }
    }
    if let Some(dir) = cs.zdotdir.take() {
        remove_zdotdir_safe(dir);
    }
    exit_code
}

#[cfg(unix)]
mod imp {
    use super::*;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    pub type PollFd = OwnedFd;
    pub type WakeRx = OwnedFd;
    pub type WakeTx = Option<OwnedFd>;
    pub struct PtyWriter(OwnedFd, OwnedFd);

    pub fn make_pty_writer(
        m: &dyn MasterPty,
        wake_rx: &WakeRx,
    ) -> Result<PtyWriter, HostErrorCode> {
        let fd = make_poll_fd(m)?;
        let fl = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) };
        if fl < 0
            || unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, fl | libc::O_NONBLOCK) } < 0
        {
            return Err(HostErrorCode::IoFatal);
        }
        Ok(PtyWriter(
            fd,
            wake_rx.try_clone().map_err(|_| HostErrorCode::IoFatal)?,
        ))
    }

    pub fn write_pty(w: &mut PtyWriter, rem: &[u8]) -> Result<(), HostErrorCode> {
        write_pty_with_timeout(w, rem, PTY_WRITE_TIMEOUT)
    }

    pub fn write_pty_with_timeout(
        w: &mut PtyWriter,
        mut rem: &[u8],
        timeout: Duration,
    ) -> Result<(), HostErrorCode> {
        let deadline = Instant::now() + timeout;
        while !rem.is_empty() {
            let n = unsafe { libc::write(w.0.as_raw_fd(), rem.as_ptr().cast(), rem.len()) };
            if n > 0 {
                rem = &rem[n as usize..];
                continue;
            }
            if n == 0 {
                return Err(HostErrorCode::IoFatal);
            }
            match std::io::Error::last_os_error().raw_os_error() {
                Some(libc::EINTR) => continue,
                Some(libc::EAGAIN) => {
                    wait_writable_until(w.0.as_raw_fd(), w.1.as_raw_fd(), deadline)?
                }
                Some(libc::EIO | libc::EPIPE | libc::EBADF) => {
                    return Err(HostErrorCode::SessionClosed)
                }
                _ => return Err(HostErrorCode::IoFatal),
            }
        }
        Ok(())
    }

    fn wait_writable_until(
        fd: std::os::fd::RawFd,
        wake: std::os::fd::RawFd,
        deadline: Instant,
    ) -> Result<(), HostErrorCode> {
        let mut p = [
            libc::pollfd {
                fd,
                events: libc::POLLOUT,
                revents: 0,
            },
            libc::pollfd {
                fd: wake,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(HostErrorCode::Timeout);
            }
            let wait_ms = remaining.as_millis().clamp(1, i32::MAX as u128) as libc::c_int;
            p[0].revents = 0;
            p[1].revents = 0;
            let rc = unsafe { libc::poll(p.as_mut_ptr(), 2, wait_ms) };
            if rc < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            if rc < 0 {
                return Err(HostErrorCode::IoFatal);
            }
            if rc == 0 {
                if Instant::now() >= deadline {
                    return Err(HostErrorCode::Timeout);
                }
                continue;
            }
            if p[1].revents != 0
                || (p[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0
            {
                return Err(HostErrorCode::SessionClosed);
            }
            return Ok(());
        }
    }

    pub(crate) fn make_poll_fd_raw(
        raw: Option<std::os::fd::RawFd>,
    ) -> Result<PollFd, HostErrorCode> {
        let raw = raw.ok_or(HostErrorCode::IoFatal)?;
        let fd = unsafe { libc::fcntl(raw, libc::F_DUPFD_CLOEXEC, 0) };
        if fd < 0 {
            return Err(HostErrorCode::IoFatal);
        }
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    pub fn make_poll_fd(m: &dyn MasterPty) -> Result<PollFd, HostErrorCode> {
        make_poll_fd_raw(m.as_raw_fd())
    }

    pub fn make_wake_pipe() -> Result<(WakeRx, WakeTx), HostErrorCode> {
        let mut fds = [-1i32; 2];
        #[cfg(target_os = "linux")]
        {
            if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
                return Err(HostErrorCode::IoFatal);
            }
            let rx = unsafe { OwnedFd::from_raw_fd(fds[0]) };
            let tx = unsafe { OwnedFd::from_raw_fd(fds[1]) };
            Ok((rx, Some(tx)))
        }
        #[cfg(not(target_os = "linux"))]
        {
            if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
                return Err(HostErrorCode::IoFatal);
            }
            let rx = unsafe { OwnedFd::from_raw_fd(fds[0]) };
            let tx = unsafe { OwnedFd::from_raw_fd(fds[1]) };
            for fd in [rx.as_raw_fd(), tx.as_raw_fd()] {
                if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
                    return Err(HostErrorCode::IoFatal);
                }
                let fl = unsafe { libc::fcntl(fd, libc::F_GETFL) };
                if fl < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, fl | libc::O_NONBLOCK) } < 0 {
                    return Err(HostErrorCode::IoFatal);
                }
            }
            Ok((rx, Some(tx)))
        }
    }

    pub fn trigger_wake(tx: &Mutex<WakeTx>) {
        if let Some(fd) = tx.lock().take() {
            // Write a wake byte before closing so `wake_rx` becomes permanently POLLIN-ready
            // even if a concurrent fork/posix_spawn inherited `wake_tx` before FD_CLOEXEC took
            // effect on platforms without atomic pipe2 (e.g., macOS).
            let byte = [1u8];
            loop {
                let rc = unsafe { libc::write(fd.as_raw_fd(), byte.as_ptr().cast(), 1) };
                if rc >= 0 {
                    break;
                }
                if std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
                    break;
                }
            }
            drop(fd);
        }
    }

    pub(crate) fn fg_pgrp_raw(raw: Option<std::os::fd::RawFd>) -> Option<u32> {
        let p = unsafe { libc::tcgetpgrp(raw?) };
        (p > 1).then_some(p as u32)
    }

    pub fn fg_pgrp(m: &dyn MasterPty) -> Option<u32> {
        fg_pgrp_raw(m.as_raw_fd())
    }

    pub fn flush_pty(m: &dyn MasterPty) {
        if let Some(fd) = m.as_raw_fd() {
            unsafe { libc::tcflush(fd, libc::TCIOFLUSH) };
        }
    }

    pub(crate) fn signal_pgroups_with(
        shell_pid: Option<u32>,
        fg_pgrp: Option<u32>,
        force: bool,
        my_pid: i32,
        my_pgrp: i32,
        mut kill_fn: impl FnMut(i32, libc::c_int),
    ) {
        let mut targets = [fg_pgrp, shell_pid];
        if targets[0] == targets[1] {
            targets[1] = None;
        }
        for pid in targets.into_iter().flatten() {
            if let Ok(p) = i32::try_from(pid) {
                // POSIX kill(-1, sig) broadcasts to every process of the UID; require p > 1.
                if p > 1 && p != my_pgrp && p != my_pid {
                    if force {
                        kill_fn(-p, libc::SIGKILL);
                    } else {
                        kill_fn(-p, libc::SIGHUP);
                        kill_fn(-p, libc::SIGCONT);
                    }
                }
            }
        }
    }

    pub fn signal_pgroups(shell_pid: Option<u32>, fg_pgrp: Option<u32>, force: bool) {
        let my_pid = unsafe { libc::getpid() };
        let my_pgrp = unsafe { libc::getpgrp() };
        signal_pgroups_with(
            shell_pid,
            fg_pgrp,
            force,
            my_pid,
            my_pgrp,
            |pgid, sig| unsafe {
                libc::kill(pgid, sig);
            },
        );
    }

    pub fn sample_fg(fd: &PollFd) -> Option<FgCandidate> {
        crate::vt_state::sample_fg_candidate(Some(fd.as_raw_fd()))
    }

    pub(crate) fn is_pty_drained_raw(raw: Option<std::os::fd::RawFd>) -> bool {
        let Some(fd) = raw else {
            return false;
        };
        let mut unread: libc::c_int = 0;
        #[cfg(target_os = "macos")]
        let req = libc::TIOCOUTQ;
        #[cfg(not(target_os = "macos"))]
        let req = libc::FIONREAD;
        if unsafe { libc::ioctl(fd, req, &mut unread) } != 0 || unread != 0 {
            return false;
        }
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        loop {
            let rc = unsafe { libc::poll(&mut pfd, 1, 0) };
            if rc < 0 {
                if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                return false;
            }
            return rc == 0 && pfd.revents == 0;
        }
    }

    pub fn is_pty_drained(m: &dyn MasterPty) -> bool {
        is_pty_drained_raw(m.as_raw_fd())
    }

    pub fn wait_readable(fd: &PollFd, wake_rx: &WakeRx) -> bool {
        let mut pfds = [
            libc::pollfd {
                fd: fd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: wake_rx.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        loop {
            pfds[0].revents = 0;
            pfds[1].revents = 0;
            let rc = unsafe { libc::poll(pfds.as_mut_ptr(), 2, -1) };
            if rc < 0 {
                if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                return false;
            }
            if rc == 0 {
                continue;
            }
            return pfds[1].revents == 0
                && pfds[0].revents != 0
                && (pfds[0].revents & libc::POLLNVAL) == 0;
        }
    }
}

#[cfg(not(unix))]
mod imp {
    use super::*;
    pub type PollFd = ();
    pub type WakeRx = ();
    pub type WakeTx = ();
    pub type PtyWriter = Box<dyn std::io::Write + Send>;
    pub fn make_pty_writer(m: &dyn MasterPty, _: &WakeRx) -> Result<PtyWriter, HostErrorCode> {
        m.take_writer().map_err(|_| HostErrorCode::IoFatal)
    }
    pub fn write_pty(w: &mut PtyWriter, bytes: &[u8]) -> Result<(), HostErrorCode> {
        write_pty_with_timeout(w, bytes, PTY_WRITE_TIMEOUT)
    }
    pub fn write_pty_with_timeout(
        w: &mut PtyWriter,
        bytes: &[u8],
        _timeout: Duration,
    ) -> Result<(), HostErrorCode> {
        w.write_all(bytes).map_err(|_| HostErrorCode::IoFatal)?;
        w.flush().map_err(|_| HostErrorCode::IoFatal)
    }
    pub fn make_poll_fd(_: &dyn MasterPty) -> Result<PollFd, HostErrorCode> {
        Ok(())
    }
    pub fn make_wake_pipe() -> Result<(WakeRx, WakeTx), HostErrorCode> {
        Ok(((), ()))
    }
    pub fn trigger_wake(_: &Mutex<WakeTx>) {}
    pub fn fg_pgrp(_: &dyn MasterPty) -> Option<u32> {
        None
    }
    pub fn flush_pty(_: &dyn MasterPty) {}
    pub fn signal_pgroups(_: Option<u32>, _: Option<u32>, _: bool) {}
    pub fn sample_fg(_: &PollFd) -> Option<FgCandidate> {
        None
    }
    pub fn is_pty_drained(_: &dyn MasterPty) -> bool {
        false
    }
    pub fn wait_readable(_: &PollFd, _: &WakeRx) -> bool {
        true
    }
}

pub use imp::*;
