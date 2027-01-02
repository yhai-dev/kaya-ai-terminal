//! 客户端受控注册表锁与单宿主认证长连接（`HostConn` + 解耦事件泵）。

use super::transport::{
    ensure_dir_0700, is_process_alive_with_start, read_regular_0600, read_token_file_0600,
    recv_frame_with_fd, send_frame, verify_dir_0700, verify_peer_uid_and_pid,
};
use kaya_pty_protocol::{
    registry_lock_path, registry_path, ControlRequest, ControlResponse, FrameKind, HostErrorCode,
    HostEvent, HostId, HostRole, RegistryManifest, SessionSummary, PTY_HOST_PROTOCOL_VERSION,
};
use parking_lot::Mutex;
use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::net::Shutdown;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

const MAX_REGISTRY_BYTES: u64 = 1024 * 1024;
const READER_SLICE: Duration = Duration::from_millis(250);
#[allow(dead_code)]
pub(crate) const DEFAULT_RPC_TIMEOUT: Duration = Duration::from_secs(5);

#[allow(dead_code)]
pub(crate) type HostEventCallback = Arc<dyn Fn(HostId, HostEvent) + Send + Sync>;
pub(crate) type HostDisconnectCallback = Arc<dyn Fn(HostId) + Send + Sync>;

#[allow(dead_code)]
pub(crate) struct ClientRegLock(File);

#[allow(dead_code)]
impl ClientRegLock {
    pub(crate) fn acquire(control_dir: &Path) -> Result<Self, HostErrorCode> {
        ensure_dir_0700(control_dir)?;
        let f = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
            .open(registry_lock_path(control_dir))
            .map_err(|_| HostErrorCode::IoFatal)?;
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(f.as_raw_fd(), &mut st) } != 0
            || (st.st_mode & libc::S_IFMT) != libc::S_IFREG
            || st.st_uid != unsafe { libc::geteuid() }
        {
            return Err(HostErrorCode::AuthFailed);
        }
        let fl = unsafe { libc::fcntl(f.as_raw_fd(), libc::F_GETFL) };
        if fl < 0
            || unsafe { libc::fcntl(f.as_raw_fd(), libc::F_SETFL, fl & !libc::O_NONBLOCK) } < 0
        {
            return Err(HostErrorCode::IoFatal);
        }
        if (st.st_mode & 0o077) != 0 && unsafe { libc::fchmod(f.as_raw_fd(), 0o600) } != 0 {
            return Err(HostErrorCode::IoFatal);
        }
        while unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) } != 0 {
            if std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
                return Err(HostErrorCode::IoFatal);
            }
        }
        Ok(Self(f))
    }
}

#[allow(dead_code)]
pub(crate) fn load_live_manifest_strict(
    control_dir: &Path,
) -> Result<RegistryManifest, HostErrorCode> {
    let mut manifest = match read_regular_0600(&registry_path(control_dir), MAX_REGISTRY_BYTES) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| HostErrorCode::InvalidFrame)?,
        Err(HostErrorCode::NotFound) => RegistryManifest::default(),
        Err(e) => return Err(e),
    };
    manifest
        .hosts
        .retain(|h| is_process_alive_with_start(h.pid, h.started_at));
    Ok(manifest)
}

#[allow(dead_code)]
pub(crate) fn load_live_manifest(control_dir: &Path) -> Result<RegistryManifest, HostErrorCode> {
    match load_live_manifest_strict(control_dir) {
        Ok(m) => Ok(m),
        Err(HostErrorCode::InvalidFrame) => Ok(RegistryManifest::default()),
        Err(e) => Err(e),
    }
}

#[allow(dead_code)]
pub(crate) fn write_manifest_atomic(
    control_dir: &Path,
    manifest: &RegistryManifest,
) -> Result<(), HostErrorCode> {
    verify_dir_0700(control_dir)?;
    let bytes = serde_json::to_vec_pretty(manifest).map_err(|_| HostErrorCode::Internal)?;
    let tmp = control_dir.join(format!(
        ".registry.cli.{}.tmp",
        uuid::Uuid::new_v4().simple()
    ));
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&tmp)
        .map_err(|_| HostErrorCode::IoFatal)?;
    if unsafe { libc::fchmod(f.as_raw_fd(), 0o600) } != 0
        || f.write_all(&bytes).is_err()
        || f.sync_all().is_err()
    {
        let _ = std::fs::remove_file(&tmp);
        return Err(HostErrorCode::IoFatal);
    }
    drop(f);
    if std::fs::rename(&tmp, registry_path(control_dir)).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return Err(HostErrorCode::IoFatal);
    }
    Ok(())
}

fn verify_socket_path(socket_path: &Path) -> Result<(), HostErrorCode> {
    if !super::has_clean_path_segments(socket_path) {
        return Err(HostErrorCode::InvalidId);
    }
    verify_dir_0700(socket_path.parent().ok_or(HostErrorCode::InvalidId)?)?;
    let meta = std::fs::symlink_metadata(socket_path).map_err(|e| {
        if e.kind() == ErrorKind::NotFound {
            HostErrorCode::IoFatal
        } else {
            HostErrorCode::AuthFailed
        }
    })?;
    let ft = meta.file_type();
    if ft.is_symlink() || !ft.is_socket() || meta.uid() != unsafe { libc::geteuid() } {
        return Err(HostErrorCode::AuthFailed);
    }
    Ok(())
}

struct RpcPipe {
    write_stream: UnixStream,
    resp_rx: mpsc::Receiver<Result<(ControlResponse, Option<OwnedFd>), HostErrorCode>>,
}

#[allow(dead_code)]
pub(crate) struct HostConn {
    pub host_id: HostId,
    pub role: HostRole,
    pub binary_version: String,
    pub binary_sha256: String,
    pub initial_sessions: Vec<SessionSummary>,
    rpc: Mutex<RpcPipe>,
    alive: Arc<AtomicBool>,
    explicit_close: Arc<AtomicBool>,
    workers: Mutex<Vec<JoinHandle<()>>>,
}

#[allow(dead_code)]
impl HostConn {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn connect(
        socket_path: &Path,
        token_path: &Path,
        expected_host_id: &HostId,
        expected_pid: Option<u32>,
        expected_started_at: Option<u64>,
        expected_sha256: Option<&str>,
        client_version: &str,
        on_event: HostEventCallback,
    ) -> Result<Arc<Self>, HostErrorCode> {
        Self::connect_with_disconnect(
            socket_path,
            token_path,
            expected_host_id,
            expected_pid,
            expected_started_at,
            expected_sha256,
            client_version,
            on_event,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn connect_with_disconnect(
        socket_path: &Path,
        token_path: &Path,
        expected_host_id: &HostId,
        expected_pid: Option<u32>,
        expected_started_at: Option<u64>,
        expected_sha256: Option<&str>,
        client_version: &str,
        on_event: HostEventCallback,
        on_disconnect: Option<HostDisconnectCallback>,
    ) -> Result<Arc<Self>, HostErrorCode> {
        verify_socket_path(socket_path)?;
        let token = read_token_file_0600(token_path)?;
        let stream = UnixStream::connect(socket_path).map_err(|_| HostErrorCode::IoFatal)?;
        stream
            .set_read_timeout(Some(DEFAULT_RPC_TIMEOUT))
            .map_err(|_| HostErrorCode::IoFatal)?;
        stream
            .set_write_timeout(Some(Duration::from_secs(10)))
            .map_err(|_| HostErrorCode::IoFatal)?;
        let peer_pid = verify_peer_uid_and_pid(&stream, expected_pid)?;
        if let Some(started) = expected_started_at {
            if !is_process_alive_with_start(peer_pid, started) {
                return Err(HostErrorCode::AuthFailed);
            }
        }
        let hello = serde_json::to_vec(&ControlRequest::Hello {
            client_version: client_version.to_owned(),
            protocol_min: PTY_HOST_PROTOCOL_VERSION,
            protocol_max: PTY_HOST_PROTOCOL_VERSION,
            auth_token: token,
        })
        .map_err(|_| HostErrorCode::Internal)?;
        send_frame(&stream, FrameKind::ControlReq, &hello)?;
        let frame = recv_frame_with_fd(&stream)?.ok_or(HostErrorCode::AuthFailed)?;
        if frame.kind != FrameKind::ControlResp || frame.fd.is_some() {
            return Err(HostErrorCode::InvalidFrame);
        }
        let ack: ControlResponse =
            serde_json::from_slice(&frame.payload).map_err(|_| HostErrorCode::InvalidFrame)?;
        let (host_id, binary_version, binary_sha256, role, initial_sessions) = match ack {
            ControlResponse::HelloAck {
                host_id,
                protocol_version,
                binary_version,
                binary_sha256,
                role,
                sessions,
            } if protocol_version == PTY_HOST_PROTOCOL_VERSION && &host_id == expected_host_id => {
                if let Some(exp) = expected_sha256 {
                    if !binary_sha256.eq_ignore_ascii_case(exp) {
                        return Err(HostErrorCode::AuthFailed);
                    }
                }
                (host_id, binary_version, binary_sha256, role, sessions)
            }
            ControlResponse::Error { code, .. } => return Err(code),
            _ => return Err(HostErrorCode::AuthFailed),
        };

        stream
            .set_read_timeout(Some(READER_SLICE))
            .map_err(|_| HostErrorCode::IoFatal)?;
        let write_stream = stream.try_clone().map_err(|_| HostErrorCode::IoFatal)?;
        let (resp_tx, resp_rx) = mpsc::channel();
        let (ev_tx, ev_rx) = mpsc::channel::<HostEvent>();
        let alive = Arc::new(AtomicBool::new(true));
        let explicit_close = Arc::new(AtomicBool::new(false));
        let (e_hid, d_hid, r_alive, r_explicit) = (
            host_id.clone(),
            host_id.clone(),
            Arc::clone(&alive),
            Arc::clone(&explicit_close),
        );
        let ev_worker = thread::Builder::new()
            .name("pty-host-cli-ev".into())
            .spawn(move || {
                while let Ok(ev) = ev_rx.recv() {
                    on_event(e_hid.clone(), ev);
                }
            })
            .map_err(|_| HostErrorCode::IoFatal)?;
        let reader = match thread::Builder::new()
            .name("pty-host-cli-rx".into())
            .spawn(move || {
                while r_alive.load(SeqCst) {
                    let err = match recv_frame_with_fd(&stream) {
                        Ok(Some(f)) if f.kind == FrameKind::ControlResp => {
                            match serde_json::from_slice::<ControlResponse>(&f.payload) {
                                Ok(r) => {
                                    if resp_tx.send(Ok((r, f.fd))).is_ok() {
                                        continue;
                                    }
                                    break;
                                }
                                Err(_) => HostErrorCode::InvalidFrame,
                            }
                        }
                        Ok(Some(f)) if f.kind == FrameKind::HostEvent => {
                            match serde_json::from_slice::<HostEvent>(&f.payload) {
                                Ok(ev) => {
                                    let _ = ev_tx.send(ev);
                                    continue;
                                }
                                Err(_) => HostErrorCode::InvalidFrame,
                            }
                        }
                        Ok(Some(_)) => HostErrorCode::InvalidFrame,
                        Ok(None) => HostErrorCode::SessionClosed,
                        Err(HostErrorCode::Timeout) => continue,
                        Err(e) => e,
                    };
                    r_alive.store(false, SeqCst);
                    let _ = resp_tx.send(Err(err));
                    break;
                }
                if !r_explicit.load(SeqCst) {
                    if let Some(cb) = on_disconnect {
                        cb(d_hid);
                    }
                }
            }) {
            Ok(h) => h,
            Err(_) => {
                let _ = write_stream.shutdown(Shutdown::Both);
                let _ = ev_worker.join();
                return Err(HostErrorCode::IoFatal);
            }
        };

        Ok(Arc::new(Self {
            host_id,
            role,
            binary_version,
            binary_sha256,
            initial_sessions,
            rpc: Mutex::new(RpcPipe {
                write_stream,
                resp_rx,
            }),
            alive,
            explicit_close,
            workers: Mutex::new(vec![reader, ev_worker]),
        }))
    }

    pub(crate) fn is_alive(&self) -> bool {
        self.alive.load(SeqCst)
    }

    pub(crate) fn is_explicitly_closed(&self) -> bool {
        self.explicit_close.load(SeqCst)
    }

    fn kill_pipe(&self, pipe: &RpcPipe) {
        self.alive.store(false, SeqCst);
        let _ = pipe.write_stream.shutdown(Shutdown::Both);
    }

    fn join_workers(&self) {
        let handles = std::mem::take(&mut *self.workers.lock());
        let me = thread::current().id();
        for h in handles {
            if h.thread().id() != me {
                let _ = h.join();
            }
        }
    }

    pub(crate) fn rpc(
        &self,
        req: &ControlRequest,
        timeout: Duration,
    ) -> Result<(ControlResponse, Option<OwnedFd>), HostErrorCode> {
        let pipe = self.rpc.lock();
        if !self.alive.load(SeqCst) {
            return Err(HostErrorCode::SessionClosed);
        }
        if let Ok(stale) = pipe.resp_rx.try_recv() {
            self.kill_pipe(&pipe);
            return Err(stale.err().unwrap_or(HostErrorCode::InvalidFrame));
        }
        let payload = serde_json::to_vec(req).map_err(|_| HostErrorCode::Internal)?;
        if let Err(e) = send_frame(&pipe.write_stream, FrameKind::ControlReq, &payload) {
            self.kill_pipe(&pipe);
            return Err(e);
        }
        match pipe.resp_rx.recv_timeout(timeout) {
            Ok(Ok(v)) => Ok(v),
            Ok(Err(e)) => {
                self.kill_pipe(&pipe);
                Err(e)
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.kill_pipe(&pipe);
                Err(HostErrorCode::Timeout)
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                self.kill_pipe(&pipe);
                Err(HostErrorCode::SessionClosed)
            }
        }
    }

    pub(crate) fn close_client(&self) {
        self.explicit_close.store(true, SeqCst);
        {
            let pipe = self.rpc.lock();
            if self.alive.load(SeqCst) && pipe.resp_rx.try_recv().is_err() {
                if let Ok(p) = serde_json::to_vec(&ControlRequest::DetachClient) {
                    if send_frame(&pipe.write_stream, FrameKind::ControlReq, &p).is_ok() {
                        let _ = pipe.resp_rx.recv_timeout(Duration::from_millis(500));
                    }
                }
            }
            self.kill_pipe(&pipe);
        }
        self.join_workers();
    }
}

impl Drop for HostConn {
    fn drop(&mut self) {
        self.explicit_close.store(true, SeqCst);
        {
            let pipe = self.rpc.lock();
            self.kill_pipe(&pipe);
        }
        self.join_workers();
    }
}
