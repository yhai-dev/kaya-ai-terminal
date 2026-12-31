use crate::ipc::send_frame_with_fd;
use crate::session::{HostSession, SpawnSpec};
use kaya_pty_protocol::{
    ControlRequest as Req, ControlResponse as Resp, FrameKind, HostErrorCode as ErrCode, HostEvent,
    HostId, HostRole, HostSessionId, PaneId,
};
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::SeqCst},
    mpsc, Arc,
};
use std::time::{Duration, Instant};

/// 1 MiB raw cap (~4 MiB JSON worst-case < 8 MiB MAX_FRAME_BYTES).
pub const MAX_RANGE_READ_BYTES: usize = 1024 * 1024;

pub struct HostServerConfig {
    pub host_id: HostId,
    pub binary_version: String,
    pub binary_sha256: String,
    pub control_dir: PathBuf,
    pub runtime_dir: PathBuf,
    pub terminal_dir: PathBuf,
    pub idle_grace: Duration,
    pub initial_role: HostRole,
}

#[derive(Default)]
pub struct SessionTable {
    pub by_pane: HashMap<PaneId, Arc<HostSession>>,
    pub by_id: HashMap<HostSessionId, Arc<HostSession>>,
    pub creating: HashMap<PaneId, HostSessionId>,
    pub retired_ids: HashSet<HostSessionId>,
}

pub struct ServerState {
    pub cfg: HostServerConfig,
    pub auth_token: String,
    pub sessions: Mutex<SessionTable>,
    pub clients: Mutex<HashMap<u64, mpsc::SyncSender<HostEvent>>>,
    pub next_conn_id: AtomicU64,
    pub connected_clients: AtomicUsize,
    pub shutdown: Arc<AtomicBool>,
}

impl ServerState {
    pub fn drain_all_sessions(&self) -> Vec<Arc<HostSession>> {
        let mut t = self.sessions.lock();
        t.by_pane.clear();
        t.by_id.drain().map(|(_, s)| s).collect()
    }
    pub(crate) fn by_id(&self, id: &HostSessionId) -> Result<Arc<HostSession>, ErrCode> {
        let t = self.sessions.lock();
        t.by_id.get(id).cloned().ok_or(ErrCode::NotFound)
    }
    fn by_pane(&self, p: &PaneId) -> Result<Arc<HostSession>, ErrCode> {
        let t = self.sessions.lock();
        t.by_pane.get(p).cloned().ok_or(ErrCode::NotFound)
    }
}

struct CreatingGuard<'a>(&'a Mutex<SessionTable>, PaneId, HostSessionId);
impl Drop for CreatingGuard<'_> {
    fn drop(&mut self) {
        let mut t = self.0.lock();
        if t.creating.get(&self.1) == Some(&self.2) {
            t.creating.remove(&self.1);
        }
    }
}

#[cfg(test)]
pub(crate) static AFTER_RESERVE_HOOKS: std::sync::LazyLock<
    Mutex<HashMap<HostSessionId, Box<dyn FnOnce() + Send>>>,
> = std::sync::LazyLock::new(Default::default);

fn send_resp_locked(stream: &UnixStream, resp: &Resp, fd: Option<RawFd>) -> Result<(), ErrCode> {
    let payload = serde_json::to_vec(resp).map_err(|_| ErrCode::Internal)?;
    send_frame_with_fd(stream, FrameKind::ControlResp, &payload, fd)
}

pub fn send_resp(wl: &Mutex<UnixStream>, resp: &Resp, fd: Option<RawFd>) -> Result<(), ErrCode> {
    send_resp_locked(&wl.lock(), resp, fd)
}

pub fn err_resp(code: ErrCode, msg: &str) -> Resp {
    Resp::Error {
        code,
        message: msg.to_owned(),
    }
}

fn send_err(wl: &Mutex<UnixStream>, code: ErrCode, msg: &str) -> bool {
    send_resp(wl, &err_resp(code, msg), None).is_ok()
}

pub fn handle_lifecycle_event(state: &Arc<ServerState>, ev: HostEvent) {
    if let HostEvent::SessionExited {
        host_session_id: id,
        pane_id: p,
        ..
    } = &ev
    {
        let mut t = state.sessions.lock();
        t.retired_ids.insert(id.clone());
        if t.by_pane.get(p).is_some_and(|s| &s.host_session_id == id) {
            t.by_pane.remove(p);
        }
        t.by_id.remove(id);
    }
    let targets: Vec<_> = state.clients.lock().values().cloned().collect();
    for tx in targets {
        let _ = tx.try_send(ev.clone());
    }
}

fn delete_idle_scrollback(dir: &Path, pane: &PaneId) -> Result<(), ErrCode> {
    if std::fs::symlink_metadata(dir).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(ErrCode::AuthFailed);
    }
    let path = dir.join(format!("{}.log", pane.as_str()));
    crate::scrollback::delete_idle_scrollback_file(&path).map_err(|e| match e.kind() {
        std::io::ErrorKind::WouldBlock => ErrCode::Busy,
        std::io::ErrorKind::InvalidInput => ErrCode::AuthFailed,
        _ if e.raw_os_error() == Some(libc::ELOOP) => ErrCode::AuthFailed,
        _ => ErrCode::IoFatal,
    })
}

fn handle_create(state: &Arc<ServerState>, wl: &Mutex<UnixStream>, spec: SpawnSpec) -> bool {
    let (pane_id, hs_id) = (spec.pane_id.clone(), spec.host_session_id.clone());
    let reserve = || {
        let mut t = state.sessions.lock();
        if state.shutdown.load(SeqCst) || t.retired_ids.contains(&hs_id) {
            return Err((ErrCode::SessionClosed, "shutting down or retired"));
        }
        if t.by_pane.get(&pane_id).is_some_and(|s| s.is_alive())
            || t.by_id.contains_key(&hs_id)
            || t.creating.contains_key(&pane_id)
            || t.creating.values().any(|id| id == &hs_id)
        {
            return Err((ErrCode::AlreadyExists, "pane or session exists"));
        }
        t.creating.insert(pane_id.clone(), hs_id.clone());
        if let Some(old) = t.by_pane.remove(&pane_id) {
            t.retired_ids.insert(old.host_session_id.clone());
            t.by_id.remove(&old.host_session_id);
        }
        Ok(CreatingGuard(
            &state.sessions,
            pane_id.clone(),
            hs_id.clone(),
        ))
    };
    let _creating = match reserve() {
        Ok(g) => g,
        Err((c, m)) => return send_err(wl, c, m),
    };
    #[cfg(test)]
    if let Some(hook) = AFTER_RESERVE_HOOKS.lock().remove(&hs_id) {
        hook();
    }
    let active = Arc::new(Mutex::new(false));
    let (lc, lc_active) = (Arc::clone(state), Arc::clone(&active));
    let on_lc = Arc::new(move |ev| {
        let is_active = *lc_active.lock();
        if is_active {
            handle_lifecycle_event(&lc, ev);
        }
        true
    });
    let s = match HostSession::spawn(spec, state.cfg.terminal_dir.clone(), on_lc) {
        Ok(s) => s,
        Err(c) => return send_err(wl, c, "spawn failed"),
    };
    let fd = match s.dup_master_fd() {
        Ok(fd) => fd,
        Err(c) => {
            s.close_and_reap(Duration::from_millis(500));
            return send_err(wl, c, "dup fd failed");
        }
    };
    let seed = s.backend_seed();
    // Hold wl -> sessions -> active so SessionExited never leaks or overtakes CreateSessionAck.
    let w = wl.lock();
    let mut t = state.sessions.lock();
    let mut reg = active.lock();
    if state.shutdown.load(SeqCst) || !s.is_alive() || t.retired_ids.contains(&hs_id) {
        drop((reg, t, w));
        s.close_and_reap(Duration::from_millis(500));
        return send_err(wl, ErrCode::SessionClosed, "session exited");
    }
    t.by_pane.insert(pane_id, Arc::clone(&s));
    t.by_id.insert(hs_id.clone(), s);
    *reg = true;
    drop((reg, t));
    let ack = Resp::CreateSessionAck {
        host_session_id: hs_id,
        shell_pid: seed.shell_pid,
        offset: seed.offset,
    };
    send_resp_locked(&w, &ack, Some(fd.as_raw_fd())).is_ok()
}

fn handle_shutdown_all(state: &Arc<ServerState>, timeout_ms: u64) -> Resp {
    state.shutdown.store(true, SeqCst);
    let deadline = Instant::now() + Duration::from_millis(timeout_ms.clamp(100, 10_000));
    while !state.sessions.lock().creating.is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(15));
    }
    let all = state.drain_all_sessions();
    let closed_sessions = all.len() as u32;
    let rem = deadline.saturating_duration_since(Instant::now());
    std::thread::scope(|scope| {
        for s in all {
            let bg = Arc::clone(&s);
            let spawned = std::thread::Builder::new()
                .name("pty-host-reap".into())
                .spawn_scoped(scope, move || bg.close_and_reap(rem));
            if spawned.is_err() {
                s.close_and_reap(rem);
            }
        }
    });
    Resp::ShutdownAck { closed_sessions }
}

fn eval_request(
    state: &Arc<ServerState>,
    attached: &mut HashMap<HostSessionId, u64>,
    req: Req,
) -> Result<(Resp, Option<OwnedFd>, bool), ErrCode> {
    let ok = (Resp::Ok, None, true);
    match req {
        Req::Hello { .. } => Err(ErrCode::InvalidFrame),
        Req::CreateSession { .. } | Req::AttachUi { .. } => Err(ErrCode::Internal),
        Req::AttachBackend { pane_id } => {
            let s = state.by_pane(&pane_id)?;
            if !s.is_alive() {
                return Err(ErrCode::NotFound);
            }
            let (fd, seed) = (s.dup_master_fd()?, s.backend_seed());
            let ack = Resp::AttachBackendAck {
                host_session_id: s.host_session_id.clone(),
                shell_pid: seed.shell_pid,
                cols: seed.cols,
                rows: seed.rows,
                screen_text_seed: seed.screen_text,
                has_alt_screen: seed.has_alt_screen,
                offset: seed.offset,
                agy_status: seed.agy_status,
            };
            Ok((ack, Some(fd), true))
        }
        Req::DetachUi {
            host_session_id: id,
        } => {
            if let Some((u, Ok(s))) = attached.remove(&id).map(|u| (u, state.by_id(&id))) {
                s.detach_ui(u);
            }
            Ok(ok)
        }
        Req::WriteInput {
            host_session_id: id,
            data,
            ..
        } => {
            state.by_id(&id)?.write_input(&data)?;
            Ok(ok)
        }
        Req::Resize {
            host_session_id: id,
            cols,
            rows,
        } => {
            state.by_id(&id)?.resize(cols, rows)?;
            Ok(ok)
        }
        Req::SetScrollbackPersistence {
            host_session_id: id,
            enabled,
        } => {
            state.by_id(&id)?.set_scrollback_persistence(enabled);
            Ok(ok)
        }
        Req::QueryScrollbackFence {
            host_session_id: id,
        } => {
            let fence = state.by_id(&id)?.query_scrollback_fence()?;
            Ok((Resp::ScrollbackFenceAck { fence }, None, true))
        }
        Req::ReadScrollbackRange {
            pane_id: p,
            baseline_monotonic_offset: b,
            max_bytes: m,
        } => {
            let chunk = state
                .by_pane(&p)?
                .read_scrollback_range(b, m.min(MAX_RANGE_READ_BYTES))?;
            Ok((Resp::ScrollbackRangeAck { chunk }, None, true))
        }
        Req::DeleteScrollback { pane_id: p } => {
            match state.by_pane(&p) {
                Ok(s) => s.delete_scrollback()?,
                Err(_) => delete_idle_scrollback(&state.cfg.terminal_dir, &p)?,
            }
            Ok(ok)
        }
        Req::CloseSession {
            host_session_id: id,
        } => {
            attached.remove(&id);
            let mut t = state.sessions.lock();
            t.retired_ids.insert(id.clone());
            let removed = t.by_id.remove(&id).inspect(|s| {
                t.by_pane.remove(&s.pane_id);
            });
            drop(t);
            if let Some(s) = removed {
                s.close_and_reap(Duration::from_secs(2));
            }
            Ok(ok)
        }
        Req::FlowCredit { .. } => Ok(ok),
        Req::DetachClient => Ok((Resp::Ok, None, false)),
        Req::ShutdownAll { timeout_ms } => {
            Ok((handle_shutdown_all(state, timeout_ms), None, false))
        }
        Req::Unknown => Err(ErrCode::ProtocolUnsupported),
    }
}

pub fn dispatch_request(
    state: &Arc<ServerState>,
    wl: &Mutex<UnixStream>,
    attached: &mut HashMap<HostSessionId, u64>,
    ev_tx: &mpsc::SyncSender<HostEvent>,
    req: Req,
) -> bool {
    match req {
        Req::CreateSession {
            pane_id,
            host_session_id,
            shell,
            args,
            cwd,
            env,
            zdotdir_path,
            cols,
            rows,
            scrollback_enabled,
        } => {
            let host_session_id = host_session_id.unwrap_or_else(|| {
                let id = format!("hs-{}", uuid::Uuid::new_v4().simple());
                HostSessionId::parse(&id).expect("uuid id")
            });
            handle_create(
                state,
                wl,
                SpawnSpec {
                    pane_id,
                    host_session_id,
                    shell,
                    args,
                    cwd,
                    env,
                    zdotdir_path: zdotdir_path.map(PathBuf::from),
                    cols,
                    rows,
                    scrollback_enabled,
                    scrollback_cap_bytes: None,
                },
            )
        }
        Req::AttachUi {
            host_session_id: id,
            cols,
            rows,
        } => {
            let Ok(s) = state.by_id(&id) else {
                return send_err(wl, ErrCode::NotFound, "no session");
            };
            let tx = ev_tx.clone();
            let sink = Arc::new(move |ev| {
                matches!(ev, HostEvent::SessionExited { .. }) || tx.try_send(ev).is_ok()
            });
            let w = wl.lock();
            let resp = match s.attach_ui(cols, rows, sink) {
                Ok((ui_id, snap)) => {
                    attached.insert(id.clone(), ui_id);
                    Resp::AttachUiAck {
                        host_session_id: id,
                        snapshot_seq: snap.snapshot_seq,
                        primary_scrollback_tail: snap.primary_scrollback_tail,
                        vt_state_snapshot: snap.vt_state_snapshot,
                        agy_status: snap.agy_status,
                    }
                }
                Err(c) => err_resp(c, "attach failed"),
            };
            send_resp_locked(&w, &resp, None).is_ok()
        }
        other => {
            let (resp, fd, keep) = eval_request(state, attached, other)
                .unwrap_or_else(|c| (err_resp(c, "request failed"), None, true));
            send_resp(wl, &resp, fd.as_ref().map(AsRawFd::as_raw_fd)).is_ok() && keep
        }
    }
}
