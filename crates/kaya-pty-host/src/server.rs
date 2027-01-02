use crate::ipc::{
    bind_secure_unix_listener, ct_eq, ensure_secure_dir_0700, generate_auth_token_hex,
    is_valid_auth_token, recv_frame_with_fd, send_frame_with_fd, verify_peer_uid,
    verify_secure_dir_0700,
};
use crate::registry::{read_host_role, write_token_file, RegistryLock};
pub use crate::server_dispatch::HostServerConfig;
use crate::server_dispatch::{
    after_writer_event, dispatch_request_with_gates, err_resp, send_resp, ConnGateMap, ConnUiGate,
    ServerState, SessionTable,
};
use crate::vt_state::process_started_at;
use kaya_pty_protocol::{
    socket_path_for, token_file_path, ControlRequest as Req, ControlResponse as Resp, FrameKind,
    HostErrorCode as ErrCode, HostEvent, HostId, HostRecord, HostRole, HostSessionId,
    PTY_HOST_PROTOCOL_VERSION,
};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::io::ErrorKind;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::SeqCst},
    mpsc, Arc,
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const HELLO_TIMEOUT: Duration = Duration::from_secs(5);
const READ_SLICE: Duration = Duration::from_millis(200);
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
const EVENT_QUEUE_CAP: usize = 1024;

#[cfg(test)]
pub(crate) static TEST_WRITE_TIMEOUT_BY_HOST: std::sync::LazyLock<
    Mutex<HashMap<HostId, Duration>>,
> = std::sync::LazyLock::new(Default::default);

pub struct HostServerHandle {
    pub host_id: HostId,
    pub socket_path: PathBuf,
    pub token_path: PathBuf,
    pub auth_token: String,
    shutdown: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl HostServerHandle {
    pub fn request_shutdown(&self) {
        self.shutdown.store(true, SeqCst);
    }
    pub fn is_finished(&self) -> bool {
        self.finished.load(SeqCst)
    }
    pub fn join(mut self) {
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

impl Drop for HostServerHandle {
    fn drop(&mut self) {
        self.shutdown.store(true, SeqCst);
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

pub struct HostServer;

impl HostServer {
    pub fn start(cfg: HostServerConfig) -> Result<HostServerHandle, ErrCode> {
        Self::start_with_shutdown(cfg, Arc::new(AtomicBool::new(false)))
    }

    pub fn start_with_shutdown(
        cfg: HostServerConfig,
        shutdown: Arc<AtomicBool>,
    ) -> Result<HostServerHandle, ErrCode> {
        ensure_secure_dir_0700(&cfg.control_dir)?;
        ensure_secure_dir_0700(&cfg.runtime_dir)?;
        ensure_secure_dir_0700(&cfg.terminal_dir)?;

        let auth_token = generate_auth_token_hex()?;
        let socket_path = socket_path_for(&cfg.runtime_dir, &cfg.host_id)?;
        let token_path = token_file_path(&cfg.control_dir, &cfg.host_id);
        let lock = RegistryLock::acquire(&cfg.control_dir)?;
        let manifest = lock.load_pruned(&cfg.control_dir, &cfg.runtime_dir)?;
        if manifest
            .hosts
            .iter()
            .any(|h| h.host_id == cfg.host_id || Path::new(&h.socket_path) == socket_path)
        {
            return Err(ErrCode::AlreadyExists);
        }
        write_token_file(&token_path, &auth_token)?;

        let listener = bind_secure_unix_listener(&socket_path)
            .inspect_err(|_| remove_typed(&cfg.control_dir, &token_path, false))?;
        let cleanup_both = || {
            remove_typed(&cfg.runtime_dir, &socket_path, true);
            remove_typed(&cfg.control_dir, &token_path, false);
        };
        if listener.set_nonblocking(true).is_err() {
            drop(listener);
            cleanup_both();
            return Err(ErrCode::IoFatal);
        }

        let pid = std::process::id();
        let record = HostRecord {
            host_id: cfg.host_id.clone(),
            protocol_version: PTY_HOST_PROTOCOL_VERSION,
            binary_version: cfg.binary_version.clone(),
            binary_sha256: cfg.binary_sha256.clone(),
            pid,
            started_at: process_started_at(pid as i32).max(1),
            socket_path: socket_path.to_string_lossy().into_owned(),
            token_file: token_path.to_string_lossy().into_owned(),
            role: cfg.initial_role,
        };
        if let Err(e) = lock.register_host(&cfg.control_dir, &cfg.runtime_dir, record) {
            drop(listener);
            cleanup_both();
            return Err(e);
        }

        let host_id = cfg.host_id.clone();
        let (ctrl_dir, rt_dir) = (cfg.control_dir.clone(), cfg.runtime_dir.clone());
        let state = Arc::new(ServerState {
            cfg,
            auth_token: auth_token.clone(),
            sessions: Mutex::new(SessionTable::default()),
            clients: Mutex::new(HashMap::new()),
            next_conn_id: AtomicU64::new(0),
            connected_clients: AtomicUsize::new(0),
            shutdown: Arc::clone(&shutdown),
        });
        let finished = Arc::new(AtomicBool::new(false));
        let done = Arc::clone(&finished);
        let thread = thread::Builder::new()
            .name("pty-host-accept".into())
            .spawn(move || run_accept_loop(listener, state, done))
            .map_err(|_| {
                let _ = lock.unregister_host(&ctrl_dir, &rt_dir, &host_id);
                remove_typed(&rt_dir, &socket_path, true);
                remove_typed(&ctrl_dir, &token_path, false);
                ErrCode::IoFatal
            })?;
        drop(lock);

        Ok(HostServerHandle {
            host_id,
            socket_path,
            token_path,
            auth_token,
            shutdown,
            finished,
            thread: Some(thread),
        })
    }
}

struct FinishGuard(Arc<AtomicBool>);
impl Drop for FinishGuard {
    fn drop(&mut self) {
        self.0.store(true, SeqCst);
    }
}

struct ClientGuard(Arc<ServerState>);
impl Drop for ClientGuard {
    fn drop(&mut self) {
        self.0.connected_clients.fetch_sub(1, SeqCst);
    }
}

fn remove_typed(dir: &Path, path: &Path, expect_socket: bool) {
    if verify_secure_dir_0700(dir).is_ok()
        && std::fs::symlink_metadata(path).is_ok_and(|m| {
            let ft = m.file_type();
            !ft.is_symlink()
                && if expect_socket {
                    ft.is_socket()
                } else {
                    ft.is_file()
                }
        })
    {
        let _ = std::fs::remove_file(path);
    }
}

fn run_accept_loop(listener: UnixListener, state: Arc<ServerState>, finished: Arc<AtomicBool>) {
    let _done = FinishGuard(finished);
    let mut idle_since: Option<Instant> = None;
    let mut conns: Vec<JoinHandle<()>> = Vec::new();

    while !state.shutdown.load(SeqCst) {
        loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    state.connected_clients.fetch_add(1, SeqCst);
                    let (g, st) = (ClientGuard(Arc::clone(&state)), Arc::clone(&state));
                    if let Ok(h) = thread::Builder::new()
                        .name("pty-host-conn".into())
                        .spawn(move || handle_connection(stream, st, g))
                    {
                        conns.push(h);
                    }
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        conns.retain(|h| !h.is_finished());

        let has_work = {
            let t = state.sessions.lock();
            !t.by_id.is_empty() || !t.creating.is_empty()
        };
        if has_work {
            idle_since = None;
        } else if read_host_role(&state.cfg.control_dir, &state.cfg.host_id)
            == Some(HostRole::Draining)
        {
            break;
        } else if state.connected_clients.load(SeqCst) == 0 {
            if idle_since.get_or_insert_with(Instant::now).elapsed() >= state.cfg.idle_grace {
                break;
            }
        } else {
            idle_since = None;
        }
        thread::sleep(Duration::from_millis(40));
    }

    state.shutdown.store(true, SeqCst);
    drop(listener);
    for h in conns {
        let _ = h.join();
    }
    let rem = state.drain_all_sessions();
    thread::scope(|scope| {
        for s in rem {
            let bg = Arc::clone(&s);
            let budget = Duration::from_secs(2);
            if thread::Builder::new()
                .name("pty-host-reap".into())
                .spawn_scoped(scope, move || bg.close_and_reap(budget))
                .is_err()
            {
                s.close_and_reap(budget);
            }
        }
    });
    if let Ok(l) = RegistryLock::acquire(&state.cfg.control_dir) {
        let _ = l.unregister_host(
            &state.cfg.control_dir,
            &state.cfg.runtime_dir,
            &state.cfg.host_id,
        );
        if let Ok(sock) = socket_path_for(&state.cfg.runtime_dir, &state.cfg.host_id) {
            remove_typed(&state.cfg.runtime_dir, &sock, true);
        }
        let tok = token_file_path(&state.cfg.control_dir, &state.cfg.host_id);
        remove_typed(&state.cfg.control_dir, &tok, false);
    }
}

fn recv_hello(stream: &UnixStream, shutdown: &AtomicBool) -> Result<Req, ErrCode> {
    let deadline = Instant::now() + HELLO_TIMEOUT;
    loop {
        if shutdown.load(SeqCst) {
            return Err(ErrCode::SessionClosed);
        }
        match recv_frame_with_fd(stream) {
            Ok(Some(f)) if f.kind == FrameKind::ControlReq => {
                return serde_json::from_slice(&f.payload).map_err(|_| ErrCode::InvalidFrame);
            }
            Ok(Some(_)) => return Err(ErrCode::InvalidFrame),
            Ok(None) => return Err(ErrCode::AuthFailed),
            Err(ErrCode::Timeout) if Instant::now() < deadline => continue,
            Err(e) => return Err(e),
        }
    }
}

fn handle_connection(stream: UnixStream, state: Arc<ServerState>, _guard: ClientGuard) {
    #[cfg(test)]
    let w_timeout = TEST_WRITE_TIMEOUT_BY_HOST
        .lock()
        .get(&state.cfg.host_id)
        .copied()
        .unwrap_or(WRITE_TIMEOUT);
    #[cfg(not(test))]
    let w_timeout = WRITE_TIMEOUT;
    if stream.set_nonblocking(false).is_err()
        || verify_peer_uid(&stream).is_err()
        || stream.set_read_timeout(Some(READ_SLICE)).is_err()
        || stream.set_write_timeout(Some(w_timeout)).is_err()
    {
        return;
    }
    let Ok(w_stream) = stream.try_clone() else {
        return;
    };
    if w_stream.set_write_timeout(Some(w_timeout)).is_err() {
        return;
    }
    let wl = Arc::new(Mutex::new(w_stream));
    let send_e = |c, m| {
        let _ = send_resp(&wl, &err_resp(c, m), None);
    };

    match recv_hello(&stream, &state.shutdown) {
        Ok(Req::Hello {
            protocol_min,
            protocol_max,
            auth_token,
            ..
        }) => {
            if !is_valid_auth_token(&auth_token)
                || !ct_eq(auth_token.as_bytes(), state.auth_token.as_bytes())
            {
                return send_e(ErrCode::AuthFailed, "invalid token");
            }
            if protocol_min > PTY_HOST_PROTOCOL_VERSION || protocol_max < PTY_HOST_PROTOCOL_VERSION
            {
                return send_e(ErrCode::ProtocolUnsupported, "unsupported protocol");
            }
        }
        Ok(_) => return send_e(ErrCode::AuthFailed, "hello required"),
        Err(_) => return,
    }

    let role = read_host_role(&state.cfg.control_dir, &state.cfg.host_id)
        .unwrap_or(state.cfg.initial_role);
    let sessions = state
        .sessions
        .lock()
        .by_id
        .values()
        .map(|s| s.summary())
        .collect();
    let ack = Resp::HelloAck {
        host_id: state.cfg.host_id.clone(),
        protocol_version: PTY_HOST_PROTOCOL_VERSION,
        binary_version: state.cfg.binary_version.clone(),
        binary_sha256: state.cfg.binary_sha256.clone(),
        role,
        sessions,
    };
    if send_resp(&wl, &ack, None).is_err() {
        return;
    }

    let (ev_tx, ev_rx) = mpsc::sync_channel::<HostEvent>(EVENT_QUEUE_CAP);
    let conn_gates: Arc<ConnGateMap> = Arc::new(Mutex::new(HashMap::new()));
    let conn_closed = Arc::new(AtomicBool::new(false));
    let conn_id = state.next_conn_id.fetch_add(1, SeqCst) + 1;
    state.clients.lock().insert(conn_id, ev_tx.clone());
    let (w_lock, w_gates, w_tx, w_closed) = (
        Arc::clone(&wl),
        Arc::clone(&conn_gates),
        ev_tx.clone(),
        Arc::clone(&conn_closed),
    );
    let Ok(writer) = thread::Builder::new()
        .name("pty-host-writer".into())
        .spawn(move || {
            while let Ok(ev) = ev_rx.recv() {
                if w_closed.load(SeqCst) {
                    break;
                }
                if !matches!(ev, HostEvent::Unknown) {
                    let ok = serde_json::to_vec(&ev).is_ok_and(|p| {
                        let w = w_lock.lock();
                        send_frame_with_fd(&w, FrameKind::HostEvent, &p, None)
                            .or_else(|e| {
                                let _ = w.shutdown(std::net::Shutdown::Both);
                                Err(e)
                            })
                            .is_ok()
                    });
                    if !ok {
                        break;
                    }
                }
                after_writer_event(&w_gates, &w_tx, &ev);
            }
        })
    else {
        state.clients.lock().remove(&conn_id);
        let _ = stream.shutdown(std::net::Shutdown::Both);
        return;
    };

    let mut attached: HashMap<HostSessionId, Arc<ConnUiGate>> = HashMap::new();
    while !state.shutdown.load(SeqCst) {
        let f = match recv_frame_with_fd(&stream) {
            Ok(Some(f)) => f,
            Err(ErrCode::Timeout) => continue,
            _ => break,
        };
        if f.kind != FrameKind::ControlReq {
            send_e(ErrCode::InvalidFrame, "bad frame kind");
            break;
        }
        let Ok(req) = serde_json::from_slice::<Req>(&f.payload) else {
            if send_resp(&wl, &err_resp(ErrCode::InvalidFrame, "bad json"), None).is_err() {
                break;
            }
            continue;
        };
        if !dispatch_request_with_gates(&state, &wl, &mut attached, Some(&conn_gates), &ev_tx, req)
        {
            break;
        }
    }

    conn_closed.store(true, SeqCst);
    state.clients.lock().remove(&conn_id);
    conn_gates.lock().clear();
    for (hs_id, gate) in attached {
        gate.detached.store(true, SeqCst);
        if let Ok(s) = state.by_id(&hs_id) {
            s.detach_ui(gate.ui_id.load(SeqCst));
        }
    }
    let _ = ev_tx.try_send(HostEvent::Unknown);
    drop(ev_tx);
    let _ = writer.join();
}
