use crate::ipc::send_frame_with_fd;
use crate::session::{HostSession, SpawnSpec};
use crate::vt_state::EventSink;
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
    mpsc, Arc, Weak,
};
use std::time::{Duration, Instant};

/// 1 MiB raw cap (~4 MiB JSON worst-case < 8 MiB MAX_FRAME_BYTES).
pub const MAX_RANGE_READ_BYTES: usize = 1024 * 1024;
pub const PER_SESSION_EVENT_CAP: usize = 256;

pub struct ConnUiGate {
    pub session: Weak<HostSession>,
    pub ui_id: AtomicU64,
    pub attach_seq: AtomicU64,
    pub min_live_seq: AtomicU64,
    pub inflight: AtomicUsize,
    pub overflow_dirty: AtomicBool,
    pub detached: AtomicBool,
    pub track_inflight: bool,
}

impl ConnUiGate {
    fn new(s: &Arc<HostSession>, track_inflight: bool) -> Arc<Self> {
        Arc::new(Self {
            session: Arc::downgrade(s),
            ui_id: Default::default(),
            attach_seq: AtomicU64::new(u64::MAX),
            min_live_seq: Default::default(),
            inflight: Default::default(),
            overflow_dirty: Default::default(),
            detached: Default::default(),
            track_inflight,
        })
    }

    pub fn reserve(&self) -> bool {
        !self.track_inflight
            || self
                .inflight
                .fetch_update(SeqCst, SeqCst, |v| {
                    (v < PER_SESSION_EVENT_CAP).then_some(v + 1)
                })
                .is_ok()
    }

    fn release(&self) {
        if self.track_inflight {
            let _ = self
                .inflight
                .fetch_update(SeqCst, SeqCst, |v| Some(v.saturating_sub(1)));
        }
    }

    fn enqueue_resync(&self, tx: &mpsc::SyncSender<HostEvent>, uid: u64, ev: HostEvent) -> bool {
        let seq = match &ev {
            HostEvent::OutputChunk { host_seq, .. } => *host_seq,
            _ => 0,
        };
        if tx.try_send(ev).is_ok() {
            self.ui_id.store(uid, SeqCst);
            self.min_live_seq.fetch_max(seq, SeqCst);
            self.overflow_dirty.store(false, SeqCst);
            true
        } else {
            self.release();
            false
        }
    }

    pub fn try_flush_resync(&self, ev_tx: &mpsc::SyncSender<HostEvent>) -> bool {
        if self.detached.load(SeqCst) || !self.overflow_dirty.load(SeqCst) {
            return true;
        }
        let Some(s) = self.session.upgrade() else {
            self.detached.store(true, SeqCst);
            self.overflow_dirty.store(false, SeqCst);
            return true;
        };
        if self.inflight.load(SeqCst) > PER_SESSION_EVENT_CAP / 4 || !self.reserve() {
            return false;
        }
        let uid = self.ui_id.load(SeqCst);
        s.sync_ui_screen(
            uid,
            None,
            || !self.detached.load(SeqCst) && self.overflow_dirty.load(SeqCst),
            |id, ev| self.enqueue_resync(ev_tx, id, ev),
        )
        .unwrap_or_else(|| {
            self.release();
            if self.ui_id.load(SeqCst) == uid {
                self.overflow_dirty.store(false, SeqCst);
            }
            true
        })
    }
}

pub type GateMap = HashMap<HostSessionId, Arc<ConnUiGate>>;
pub type ConnGateMap = Mutex<GateMap>;

pub fn after_writer_event(gates: &ConnGateMap, tx: &mpsc::SyncSender<HostEvent>, ev: &HostEvent) {
    let dirty: Vec<_> = {
        let g = gates.lock();
        if let HostEvent::OutputChunk {
            host_session_id,
            host_seq,
            ..
        } = ev
        {
            if let Some(s) = g
                .get(host_session_id)
                .filter(|s| *host_seq > s.attach_seq.load(SeqCst))
            {
                s.release();
            }
        }
        g.values()
            .filter(|s| {
                s.overflow_dirty.load(SeqCst)
                    && !s.detached.load(SeqCst)
                    && s.inflight.load(SeqCst) <= PER_SESSION_EVENT_CAP / 4
            })
            .cloned()
            .collect()
    };
    for s in dirty {
        let _ = s.try_flush_resync(tx);
    }
}

pub(crate) fn make_ui_sink(tx: mpsc::SyncSender<HostEvent>, g: Arc<ConnUiGate>) -> EventSink {
    Arc::new(move |ev| match (g.detached.load(SeqCst), &ev) {
        (_, HostEvent::SessionExited { .. }) => true,
        (true, _) => false,
        (false, HostEvent::OutputChunk { host_seq, .. }) => {
            if g.overflow_dirty.load(SeqCst) || *host_seq <= g.min_live_seq.load(SeqCst) {
                return true;
            }
            let dirty = || {
                g.overflow_dirty.store(true, SeqCst);
                if g.track_inflight && g.inflight.load(SeqCst) <= PER_SESSION_EVENT_CAP / 4 {
                    let _ = tx.try_send(HostEvent::Unknown);
                }
                true
            };
            if !g.reserve() {
                return dirty();
            }
            match tx.try_send(ev) {
                Ok(()) => true,
                Err(mpsc::TrySendError::Full(_)) => (g.release(), dirty()).1,
                Err(mpsc::TrySendError::Disconnected(_)) => (g.release(), false).1,
            }
        }
        (false, _) => !matches!(tx.try_send(ev), Err(mpsc::TrySendError::Disconnected(_))),
    })
}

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

fn by_id_healed(
    state: &Arc<ServerState>,
    attached: &GateMap,
    id: &HostSessionId,
    ev_tx: &mpsc::SyncSender<HostEvent>,
) -> Result<Arc<HostSession>, ErrCode> {
    let s = state.by_id(id)?;
    if let Some(g) = attached.get(id) {
        let _ = g.try_flush_resync(ev_tx);
        if g.inflight.load(SeqCst) <= PER_SESSION_EVENT_CAP / 2 {
            let sink = make_ui_sink(ev_tx.clone(), Arc::clone(g));
            let _ = s.sync_ui_screen(
                g.ui_id.load(SeqCst),
                Some(sink),
                || !g.detached.load(SeqCst),
                |uid, ev| g.reserve() && g.enqueue_resync(ev_tx, uid, ev),
            );
        }
    }
    Ok(s)
}

fn retire_slot(
    attached: &mut GateMap,
    gates: Option<&Arc<ConnGateMap>>,
    id: &HostSessionId,
) -> Option<u64> {
    let _ = gates.map(|m| m.lock().remove(id));
    attached.remove(id).map(|g| {
        g.detached.store(true, SeqCst);
        g.ui_id.load(SeqCst)
    })
}

fn eval_request(
    state: &Arc<ServerState>,
    attached: &mut GateMap,
    conn_gates: Option<&Arc<ConnGateMap>>,
    ev_tx: &mpsc::SyncSender<HostEvent>,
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
            if let (Some(uid), Ok(s)) = (retire_slot(attached, conn_gates, &id), state.by_id(&id)) {
                s.detach_ui(uid);
            }
            Ok(ok)
        }
        Req::WriteInput {
            host_session_id: id,
            data,
            ..
        } => {
            by_id_healed(state, attached, &id, ev_tx)?.write_input(&data)?;
            Ok(ok)
        }
        Req::Resize {
            host_session_id: id,
            cols,
            rows,
        } => {
            by_id_healed(state, attached, &id, ev_tx)?.resize(cols, rows)?;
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
            let _ = retire_slot(attached, conn_gates, &id);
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
        Req::FlowCredit {
            host_session_id: id,
            ..
        } => {
            let _ = by_id_healed(state, attached, &id, ev_tx);
            Ok(ok)
        }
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
    attached: &mut GateMap,
    ev_tx: &mpsc::SyncSender<HostEvent>,
    req: Req,
) -> bool {
    dispatch_request_with_gates(state, wl, attached, None, ev_tx, req)
}

pub fn dispatch_request_with_gates(
    state: &Arc<ServerState>,
    wl: &Mutex<UnixStream>,
    attached: &mut GateMap,
    conn_gates: Option<&Arc<ConnGateMap>>,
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
            let gate = ConnUiGate::new(&s, conn_gates.is_some());
            let sink = make_ui_sink(ev_tx.clone(), Arc::clone(&gate));
            let w = wl.lock();
            let (g_hook, id_hook) = (Arc::clone(&gate), id.clone());
            let resp = match s.attach_ui_with_hook(cols, rows, sink, |ui_id, snap_seq| {
                g_hook.ui_id.store(ui_id, SeqCst);
                g_hook.attach_seq.store(snap_seq, SeqCst);
                g_hook.min_live_seq.store(snap_seq, SeqCst);
                if let Some(prev) = conn_gates.and_then(|g| g.lock().insert(id_hook, g_hook)) {
                    prev.detached.store(true, SeqCst);
                }
            }) {
                Ok((_, snap)) => {
                    if let Some(prev) = attached.insert(id.clone(), gate) {
                        prev.detached.store(true, SeqCst);
                    }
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
            let (resp, fd, keep) = eval_request(state, attached, conn_gates, ev_tx, other)
                .unwrap_or_else(|c| (err_resp(c, "request failed"), None, true));
            send_resp(wl, &resp, fd.as_ref().map(AsRawFd::as_raw_fd)).is_ok() && keep
        }
    }
}
