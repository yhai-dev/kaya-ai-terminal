#![allow(dead_code)]
//! L5c1 契约核心：托管 PTY 运行时状态结构、`HostPtyWriter` 分块写入与只读查询入口。
//! 锁序不变量：绝不持 `inner` 锁执行 UDS RPC、`HostedUiDispatcher::detach`、
//! `HostedUiDrainHandle` 析构、`PtyHostManager` 内部锁或 `ui_rpc_lock`。

use kaya_core::pty::{
    agy_status::AgyDisplay, pane_writer::PaneWriteDomain, session::SharedWriter, FgDetectFd,
    TerminalHistoryEntry,
};
use parking_lot::Mutex;
use portable_pty::MasterPty;
use std::sync::{atomic::AtomicBool, Arc};

#[derive(Clone, Debug)]
pub(crate) struct HostedCreateParams {
    pub pane_id: String,
    pub shell: String,
    pub args: Vec<String>,
    pub cwd: Option<String>,
    pub env: Vec<(String, String)>,
    pub zdotdir_path: Option<String>,
    pub cols: u16,
    pub rows: u16,
    pub scrollback_enabled: bool,
}

pub(crate) struct HostedBackendAttached {
    pub pane_id: String,
    pub backend_session_id: String,
    pub host_session_id: String,
    pub shell_pid: Option<u32>,
    pub cols: u16,
    pub rows: u16,
    pub alive: Arc<AtomicBool>,
    pub domain: Arc<PaneWriteDomain>,
    pub writer: SharedWriter,
    pub master: Box<dyn MasterPty + Send>,
    pub agy_display: Arc<Mutex<AgyDisplay>>,
    pub history_entry: Arc<std::sync::Mutex<TerminalHistoryEntry>>,
    pub fg_fd: Option<FgDetectFd>,
    pub scrollback_enabled: Arc<AtomicBool>,
    pub detected_agent_id: Option<String>,
}

pub(crate) struct HostedUiAttachOutcome {
    pub gui_session_id: String,
    pub reattached: bool,
    pub live_snapshot_id: Option<String>,
    pub domain: Option<Arc<PaneWriteDomain>>,
    pub fresh_entry: Option<HostedBackendAttached>,
    pub previous_gui_session_id: Option<String>,
}

pub(crate) enum HostedCreateOutcome {
    Attached(HostedUiAttachOutcome),
    FallbackInProcess,
    Error(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum HostedPaneGuiState {
    LiveGui(String),
    AttachingUi,
    LiveBackend,
    Gone,
}

#[derive(Clone)]
pub(crate) enum HostedCloseMode {
    Any,
    GuiOnly,
    BackendOnly(Option<Arc<PaneWriteDomain>>),
    GuiOrUnattached,
}

/// 客户端侧 `zdotdir_path` 精确所有权守卫：在 `CreateSessionAck` 交付给宿主前（或
/// 传输失败且已同步确认宿主无活会话时）负责清理临时 init 目录；移交宿主后 `disarm()`。
pub(crate) struct ZdotdirCleanupGuard(Option<std::path::PathBuf>);
impl ZdotdirCleanupGuard {
    pub(crate) fn from_opt(path: Option<&str>) -> Self {
        Self(path.map(std::path::PathBuf::from))
    }
    pub(crate) fn disarm(&mut self) {
        self.0 = None;
    }
}
impl Drop for ZdotdirCleanupGuard {
    fn drop(&mut self) {
        if let Some(dir) = self.0.take() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

#[cfg(unix)]
pub(crate) mod unix_rt {
    use super::super::{
        hosted_credit::HostedFlowCreditSender,
        hosted_scrollback::retire_hosted_scrollback,
        hosted_snapshot::{PtyHostMode, PtyHostStatusDto},
        hosted_ui::{HostedUiDispatcher, HostedUiDrainHandle, HostedUiEmitFn},
    };
    use crate::pty_host_client::{
        conn::{HostDisconnectCallback, HostEventCallback, DEFAULT_RPC_TIMEOUT},
        manager::{PtyHostManager, PtyHostPaths},
        HostPtyMaster, HostPtyWriter, PtyHostArtifact, WriteDispatchFn, HOST_WRITE_CHUNK_BYTES,
    };
    use kaya_core::pty::{
        agy_status::AgyDisplay, pane_writer::PaneWriteDomain, session::SharedWriter, FgDetectFd,
        TerminalHistoryEntry,
    };
    use kaya_pty_protocol::{ControlRequest, ControlResponse, HostId, HostSessionId, PaneId};
    use parking_lot::Mutex;
    use std::collections::{HashMap, HashSet, VecDeque};
    use std::path::PathBuf;
    use std::sync::{
        atomic::{AtomicBool, AtomicU64, Ordering::SeqCst},
        Arc, Weak,
    };

    pub(crate) const PRE_UI_BUF_MAX_BYTES: usize = 512 * 1024;
    pub(crate) const PASSIVE_HEAL_COOLDOWN: std::time::Duration =
        std::time::Duration::from_millis(250);

    pub(crate) struct SuspendedUiState {
        pub gui_session_id: String,
        pub host_id: HostId,
        pub host_session_id: HostSessionId,
        pub ledger: Arc<kaya_core::pty::parser_credit::ParserCreditLedger>,
        pub emit_fn: HostedUiEmitFn,
        pub suspended_at: std::time::Instant,
        pub healing: bool,
    }

    pub(crate) struct HostedPaneState {
        pub pane_id: PaneId,
        pub host_id: HostId,
        pub host_session_id: HostSessionId,
        pub log_path: PathBuf,
        pub owner_id: String,
        pub domain: Arc<PaneWriteDomain>,
        pub writer: SharedWriter,
        pub shell_pid: Option<u32>,
        pub alive: Arc<AtomicBool>,
        pub master: HostPtyMaster,
        pub agy_display: Arc<Mutex<AgyDisplay>>,
        pub history_entry: Arc<std::sync::Mutex<TerminalHistoryEntry>>,
        pub history_seq: Arc<Mutex<u64>>,
        pub fg_fd: Option<FgDetectFd>,
        pub scrollback_enabled: Arc<AtomicBool>,
        pub ui_rpc_lock: Arc<Mutex<()>>,
        pub ui_gen: u64,
        pub attaching_ui: bool,
        pub pre_ui_buf: VecDeque<(u64, Vec<u8>)>,
        pub pre_ui_buf_bytes: usize,
        pub pre_ui_overflowed: bool,
        pub ui: Option<HostedUiDispatcher>,
        pub ui_emit_fn: Option<HostedUiEmitFn>,
        pub ui_credit_active: Option<Arc<Mutex<bool>>>,
    }

    impl HostedPaneState {
        pub(crate) fn push_pre_ui(&mut self, host_seq: u64, data: Vec<u8>) {
            if data.is_empty() {
                return;
            }
            if data.len() > PRE_UI_BUF_MAX_BYTES {
                self.pre_ui_buf.clear();
                self.pre_ui_overflowed = true;
                let tail = data[data.len() - PRE_UI_BUF_MAX_BYTES..].to_vec();
                self.pre_ui_buf_bytes = tail.len();
                self.pre_ui_buf.push_back((host_seq, tail));
                return;
            }
            while self.pre_ui_buf_bytes + data.len() > PRE_UI_BUF_MAX_BYTES {
                let Some((_, dropped)) = self.pre_ui_buf.pop_front() else {
                    break;
                };
                self.pre_ui_buf_bytes = self.pre_ui_buf_bytes.saturating_sub(dropped.len());
                self.pre_ui_overflowed = true;
            }
            self.pre_ui_buf_bytes += data.len();
            self.pre_ui_buf.push_back((host_seq, data));
        }
    }

    #[derive(Default)]
    pub(crate) struct HostedRuntimeInner {
        pub shutting_down: bool,
        pub shutdown_all_active: bool,
        pub shutdown_epoch: u64,
        pub last_error: Option<String>,
        pub panes: HashMap<PaneId, HostedPaneState>,
        pub suspended_ui: HashMap<PaneId, SuspendedUiState>,
        pub session_to_pane: HashMap<(HostId, HostSessionId), PaneId>,
        pub gui_to_pane: HashMap<String, (PaneId, HostId, HostSessionId, Arc<Mutex<bool>>)>,
        pub boot_agents: HashMap<String, String>,
        pub draining: HashMap<String, HostedUiDrainHandle>,
        pub exited_sessions: VecDeque<(HostId, HostSessionId)>,
        pub exited_pre_ui: HashMap<(HostId, HostSessionId), (VecDeque<(u64, Vec<u8>)>, bool)>,
        pub pending_orphan_closes: HashSet<(HostId, HostSessionId)>,
        pub pending_orphan_panes: HashMap<(HostId, HostSessionId), PaneId>,
        pub cleared_hosts: VecDeque<HostId>,
        pub inflight_attaches: HashMap<u64, ((HostId, HostSessionId), bool)>,
        pub next_attach_token: u64,
    }

    impl HostedRuntimeInner {
        pub(crate) fn is_stopping(&self) -> bool {
            self.shutting_down || self.shutdown_all_active
        }
        pub(crate) fn epoch_if_running(&self) -> Option<u64> {
            (!self.is_stopping()).then_some(self.shutdown_epoch)
        }
        pub(crate) fn is_stopped_or_stale(&self, epoch: u64) -> bool {
            self.is_stopping() || self.shutdown_epoch != epoch
        }
        pub(crate) fn record_cleared_host(&mut self, hid: HostId) {
            if !self.cleared_hosts.contains(&hid) {
                self.cleared_hosts.push_back(hid);
                if self.cleared_hosts.len() > 1024 {
                    self.cleared_hosts.pop_front();
                }
            }
        }
        pub(crate) fn prune_finished_draining(&mut self) -> Vec<HostedUiDrainHandle> {
            let done: Vec<String> = self
                .draining
                .iter()
                .filter_map(|(k, h)| h.is_finished().then(|| k.clone()))
                .collect();
            done.into_iter()
                .filter_map(|k| self.draining.remove(&k))
                .collect()
        }
        pub(crate) fn suspended_matching(&self, p: &HostedPaneState) -> Option<&SuspendedUiState> {
            self.suspended_ui
                .get(&p.pane_id)
                .filter(|s| s.host_id == p.host_id && s.host_session_id == p.host_session_id)
        }
        pub(crate) fn put_suspended(
            &mut self,
            core: &HostedRuntimeCore,
            pid: PaneId,
            st: SuspendedUiState,
        ) -> Option<SuspendedUiState> {
            let prev = self.suspended_ui.insert(pid, st);
            core.suspended_count.store(self.suspended_ui.len(), SeqCst);
            prev
        }
        pub(crate) fn take_suspended(
            &mut self,
            core: &HostedRuntimeCore,
            pid: &PaneId,
        ) -> Option<SuspendedUiState> {
            let prev = self.suspended_ui.remove(pid);
            core.suspended_count.store(self.suspended_ui.len(), SeqCst);
            prev
        }
        pub(crate) fn take_suspended_matching(
            &mut self,
            core: &HostedRuntimeCore,
            pid: &PaneId,
            hid: &HostId,
            hs: &HostSessionId,
        ) -> Option<SuspendedUiState> {
            self.suspended_ui
                .get(pid)
                .is_some_and(|s| &s.host_id == hid && &s.host_session_id == hs)
                .then(|| self.take_suspended(core, pid))
                .flatten()
        }
        pub(crate) fn drain_suspended(
            &mut self,
            core: &HostedRuntimeCore,
        ) -> Vec<SuspendedUiState> {
            core.suspended_count.store(0, SeqCst);
            self.suspended_ui.drain().map(|(_, s)| s).collect()
        }
    }

    pub(crate) struct HostedRuntimeCore {
        pub paths: PtyHostPaths,
        pub manager: Arc<PtyHostManager>,
        pub credit_sender: Arc<HostedFlowCreditSender>,
        pub connect_gate: Arc<Mutex<()>>,
        pub reconnecting_hosts: Mutex<HashMap<HostId, bool>>,
        pub suspended_count: std::sync::atomic::AtomicUsize,
        pub inner: Mutex<HostedRuntimeInner>,
        teardown_done: AtomicBool,
        #[cfg(test)]
        pub overflow_detach_done: std::sync::atomic::AtomicUsize,
        #[cfg(test)]
        pub reconnect_dial_count: std::sync::atomic::AtomicUsize,
        #[cfg(test)]
        pub reconnect_attach_ui_count: std::sync::atomic::AtomicUsize,
    }

    pub(crate) fn log_pty_host_health(
        level: &'static str,
        event: &'static str,
        host_id: &HostId,
        pane_id: Option<&PaneId>,
    ) {
        let pane_pfx = pane_id.map(|p| {
            let s = p.as_str();
            s[..s.char_indices().nth(8).map_or(s.len(), |(i, _)| i)].to_owned()
        });
        let payload = serde_json::json!({
            "event": event,
            "host": host_id.as_str(),
            "pane_prefix": pane_pfx,
        });
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            tauri::async_runtime::spawn(async move {
                let _ =
                    kaya_core::app_log::io::append_line("pty-host-health", level, payload).await;
            });
        }));
    }

    pub(crate) fn retire_credit_token(
        core: &HostedRuntimeCore,
        token: Option<Arc<Mutex<bool>>>,
        host_id: &HostId,
        hs: &HostSessionId,
    ) {
        if let Some(tok) = token {
            let mut active = tok.lock();
            *active = false;
            core.credit_sender.cancel(host_id, hs);
        } else {
            core.credit_sender.cancel(host_id, hs);
        }
    }

    pub(crate) fn note_credit_released_with_hook(
        core: &HostedRuntimeCore,
        sid: &str,
        frames: u64,
        bytes: u64,
        before_token_lock: impl FnOnce(),
    ) -> bool {
        let Some((_, hid, hs, token)) = core.inner.lock().gui_to_pane.get(sid).cloned() else {
            return false;
        };
        before_token_lock();
        let active = token.lock();
        if !*active {
            return false;
        }
        core.credit_sender
            .enqueue(hid, hs, u32::try_from(frames).unwrap_or(u32::MAX), bytes)
    }

    impl HostedRuntimeCore {
        fn drain_nonblocking(&self) {
            let (uis, susp, drains, retire) = {
                let mut g = self.inner.lock();
                g.shutting_down = true;
                g.session_to_pane.clear();
                g.gui_to_pane.clear();
                g.boot_agents.clear();
                g.exited_sessions.clear();
                g.exited_pre_ui.clear();
                g.pending_orphan_closes.clear();
                g.pending_orphan_panes.clear();
                g.cleared_hosts.clear();
                for (_, cancelled) in g.inflight_attaches.values_mut() {
                    *cancelled = true;
                }
                let susp = g.drain_suspended(self);
                let (mut uis, mut retire) = (Vec::new(), Vec::new());
                for (_, mut p) in g.panes.drain() {
                    uis.extend(p.ui.take());
                    retire.push((
                        p.log_path,
                        p.owner_id,
                        p.fg_fd,
                        p.ui_credit_active.take(),
                        p.host_id,
                        p.host_session_id,
                    ));
                }
                let drains: Vec<_> = g.draining.drain().map(|(_, h)| h).collect();
                (uis, susp, drains, retire)
            };
            uis.into_iter().for_each(HostedUiDispatcher::detach);
            for s in susp {
                s.ledger.close_session(&s.gui_session_id);
            }
            drop(drains);
            for (path, owner, fg, tok, hid, hs) in retire {
                retire_hosted_scrollback(&path, &owner);
                retire_credit_token(self, tok, &hid, &hs);
                drop(fg);
            }
        }
        pub(crate) fn teardown_blocking(&self) {
            self.drain_nonblocking();
            let _cg = self.connect_gate.lock();
            if !self.teardown_done.swap(true, SeqCst) {
                self.credit_sender.shutdown();
                self.manager.detach_all_clients();
            }
        }
    }

    impl Drop for HostedRuntimeCore {
        fn drop(&mut self) {
            self.drain_nonblocking();
            if !self.teardown_done.swap(true, SeqCst) {
                let (cg, credit, mgr) = (
                    Arc::clone(&self.connect_gate),
                    Arc::clone(&self.credit_sender),
                    Arc::clone(&self.manager),
                );
                let _ = std::thread::Builder::new()
                    .name("pty-host-teardown".into())
                    .spawn(move || {
                        let _cg = cg.lock();
                        credit.shutdown();
                        mgr.detach_all_clients();
                    });
            }
        }
    }

    fn reattach_active_ui_panes_for_host(
        core: &Arc<HostedRuntimeCore>,
        conn: &Arc<crate::pty_host_client::conn::HostConn>,
        hid: &HostId,
    ) {
        use super::super::hosted_reattach::{
            detach_if_alive, drain_pre_ui_into_ui, push_initial_snapshot_chunks, replay_history,
            reset_pre_ui, sync_history,
        };
        use kaya_pty_protocol::HostErrorCode as ErrCode;
        use portable_pty::MasterPty as _;

        let targets: Vec<_> = {
            let g = core.inner.lock();
            if g.is_stopping() {
                return;
            }
            g.panes
                .values()
                .filter(|p| {
                    &p.host_id == hid && p.alive.load(SeqCst) && p.ui.is_some() && !p.attaching_ui
                })
                .map(|p| {
                    (
                        p.pane_id.clone(),
                        p.host_session_id.clone(),
                        Arc::clone(&p.ui_rpc_lock),
                    )
                })
                .collect()
        };
        for (pid, hs, lock) in targets {
            let _rpc_guard = lock.lock();
            let prep = {
                let mut g = core.inner.lock();
                (!g.is_stopping() && conn.is_alive())
                    .then(|| g.panes.get_mut(&pid))
                    .flatten()
                    .filter(|p| {
                        &p.host_id == hid
                            && p.host_session_id == hs
                            && Arc::ptr_eq(&p.ui_rpc_lock, &lock)
                            && p.alive.load(SeqCst)
                            && p.ui.is_some()
                            && !p.attaching_ui
                    })
                    .map(|p| {
                        let sz = p.master.get_size().map_or((80, 24), |s| (s.cols, s.rows));
                        let _ = reset_pre_ui(p, true);
                        (
                            sz,
                            p.ui_gen,
                            Arc::clone(&p.history_entry),
                            Arc::clone(&p.history_seq),
                            Arc::clone(&p.agy_display),
                        )
                    })
            };
            let Some(((cols, rows), gen, hist, hist_seq, agy)) = prep else {
                continue;
            };
            #[cfg(test)]
            core.reconnect_attach_ui_count.fetch_add(1, SeqCst);
            let req = ControlRequest::AttachUi {
                host_session_id: hs.clone(),
                cols,
                rows,
            };
            match conn.rpc(&req, DEFAULT_RPC_TIMEOUT) {
                Ok((
                    ControlResponse::AttachUiAck {
                        snapshot_seq: sseq,
                        vt_state_snapshot: vt,
                        agy_status,
                        ..
                    },
                    _,
                )) => {
                    let mut hseq = hist_seq.lock();
                    let prev_hseq = *hseq;
                    let was_alt = sseq > prev_hseq
                        && hist
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .in_alt_screen();
                    let (pre, ovf, ovf_det) = {
                        let mut g = core.inner.lock();
                        let res = g
                            .panes
                            .get_mut(&pid)
                            .filter(|p| {
                                &p.host_id == hid
                                    && p.host_session_id == hs
                                    && p.ui_gen == gen
                                    && p.attaching_ui
                            })
                            .map(|p| {
                                let (ovf, pre) = (p.pre_ui_overflowed, reset_pre_ui(p, false));
                                let mut ok = !ovf;
                                if let Some(ref ui) = p.ui.as_ref().filter(|_| ok) {
                                    if sseq > prev_hseq {
                                        if was_alt && !vt.starts_with(b"\x1b[?1049h") {
                                            ok = push_initial_snapshot_chunks(ui, b"\x1b[?1049l");
                                        }
                                        if ok && !vt.is_empty() {
                                            ok = push_initial_snapshot_chunks(ui, &vt);
                                        }
                                    }
                                    ok = ok && drain_pre_ui_into_ui(&pre, sseq, ui);
                                }
                                let det = (!ok)
                                    .then(|| {
                                        p.ui_emit_fn = None;
                                        p.ui.take().map(|u| (u, p.ui_credit_active.take()))
                                    })
                                    .flatten();
                                (pre, ovf, det)
                            })
                            .unwrap_or_else(|| {
                                g.exited_pre_ui.remove(&(hid.clone(), hs.clone()));
                                (VecDeque::new(), false, None)
                            });
                        if let Some((ref u, _)) = res.2 {
                            g.gui_to_pane.remove(&u.gui_session_id);
                        }
                        res
                    };
                    if let Some(st) = agy_status.as_ref() {
                        agy.lock().record_hosted_status(st);
                    }
                    if sseq > prev_hseq {
                        sync_history(&hist, (cols, rows), &vt);
                    }
                    *hseq = (*hseq).max(sseq);
                    if ovf {
                        if let Some(max_s) = pre.iter().map(|(s, _)| *s).max() {
                            *hseq = (*hseq).max(max_s);
                        }
                    } else if !pre.is_empty() {
                        replay_history(&hist, &mut hseq, &pre);
                    }
                    drop(hseq);
                    if let Some((ui, tok)) = ovf_det {
                        ui.detach();
                        retire_credit_token(core, tok, hid, &hs);
                        detach_if_alive(conn, hs);
                    }
                }
                Ok((
                    ControlResponse::Error {
                        code: ErrCode::NotFound | ErrCode::SessionClosed,
                        ..
                    },
                    _,
                )) => {
                    if let Some(p) =
                        core.inner.lock().panes.get_mut(&pid).filter(|p| {
                            &p.host_id == hid && p.host_session_id == hs && p.ui_gen == gen
                        })
                    {
                        let _ = reset_pre_ui(p, false);
                    }
                    core.manager.unregister_pane_if_match(&pid, hid, &hs);
                    super::super::hosted_events::on_session_exited(core, hid.clone(), hs, pid);
                }
                _ => {
                    let mut g = core.inner.lock();
                    if let Some(p) = g.panes.get_mut(&pid).filter(|p| {
                        &p.host_id == hid
                            && p.host_session_id == hs
                            && p.ui_gen == gen
                            && p.attaching_ui
                    }) {
                        let _ = reset_pre_ui(p, false);
                    } else {
                        g.exited_pre_ui.remove(&(hid.clone(), hs.clone()));
                    }
                }
            }
        }
        let susp_pids: Vec<PaneId> = core
            .inner
            .lock()
            .suspended_ui
            .iter()
            .filter(|(_, s)| &s.host_id == hid)
            .map(|(pid, _)| pid.clone())
            .collect();
        for pid in susp_pids {
            heal_suspended_pane_with_conn(core, conn, &pid);
        }
    }

    pub(crate) fn heal_suspended_pane(core: &Arc<HostedRuntimeCore>, pid: &PaneId, passive: bool) {
        struct PassiveGuard<'a>(&'a HostedRuntimeCore, &'a PaneId, bool);
        impl Drop for PassiveGuard<'_> {
            fn drop(&mut self) {
                if self.2 {
                    if let Some(s) = self.0.inner.lock().suspended_ui.get_mut(self.1) {
                        s.healing = false;
                    }
                }
            }
        }
        let _pg = PassiveGuard(core, pid, passive);
        let hid = loop {
            let (hid, rem) = {
                let g = core.inner.lock();
                let Some(p) = (!g.is_stopping()).then(|| g.panes.get(pid)).flatten() else {
                    return;
                };
                let Some(s) = g.suspended_matching(p) else {
                    return;
                };
                if !p.alive.load(SeqCst) || p.ui.is_some() {
                    return;
                }
                let rem = if passive {
                    PASSIVE_HEAL_COOLDOWN.saturating_sub(s.suspended_at.elapsed())
                } else {
                    std::time::Duration::ZERO
                };
                (p.host_id.clone(), rem)
            };
            if rem.is_zero() {
                break hid;
            }
            std::thread::sleep(rem);
        };
        if let Some(conn) = core
            .manager
            .conn_for_host(&hid)
            .or_else(|| reconnect_live_host_and_reattach_ui(core, &hid))
        {
            heal_suspended_pane_with_conn(core, &conn, pid);
        }
    }

    fn heal_suspended_pane_with_conn(
        core: &Arc<HostedRuntimeCore>,
        conn: &Arc<crate::pty_host_client::conn::HostConn>,
        pid: &PaneId,
    ) {
        use super::super::hosted_reattach::{
            detach_if_alive, drain_pre_ui_into_ui, push_initial_snapshot_chunks, replay_history,
            reset_pre_ui, sync_history,
        };
        use super::super::hosted_ui::HOSTED_UI_CHANNEL_BOUND;
        use kaya_pty_protocol::HostErrorCode as ErrCode;
        use portable_pty::MasterPty as _;

        let Some(lock) = core
            .inner
            .lock()
            .panes
            .get(pid)
            .map(|p| Arc::clone(&p.ui_rpc_lock))
        else {
            return;
        };
        let _rpc_guard = lock.lock();
        let prep = {
            let mut g = core.inner.lock();
            (!g.is_stopping() && conn.is_alive())
                .then(|| {
                    let s = g.suspended_ui.get(pid)?;
                    let (hid, hs, sid, led, em) = (
                        s.host_id.clone(),
                        s.host_session_id.clone(),
                        s.gui_session_id.clone(),
                        Arc::clone(&s.ledger),
                        Arc::clone(&s.emit_fn),
                    );
                    let p = g.panes.get_mut(pid).filter(|p| {
                        p.host_id == hid
                            && p.host_session_id == hs
                            && Arc::ptr_eq(&p.ui_rpc_lock, &lock)
                            && p.alive.load(SeqCst)
                            && p.ui.is_none()
                            && !p.attaching_ui
                    })?;
                    let sz = p.master.get_size().map_or((80, 24), |s| (s.cols, s.rows));
                    let _ = reset_pre_ui(p, true);
                    Some((
                        hid,
                        hs,
                        sid,
                        led,
                        em,
                        sz,
                        p.ui_gen,
                        Arc::clone(&p.history_entry),
                        Arc::clone(&p.history_seq),
                        Arc::clone(&p.agy_display),
                    ))
                })
                .flatten()
        };
        let Some((hid, hs, sid, led, em, (cols, rows), gen, hist, hist_seq, agy)) = prep else {
            return;
        };
        let clear_att = |core: &HostedRuntimeCore| {
            let mut g = core.inner.lock();
            if let Some(p) = g.panes.get_mut(pid).filter(|p| {
                p.host_id == hid && p.host_session_id == hs && p.ui_gen == gen && p.attaching_ui
            }) {
                let _ = reset_pre_ui(p, false);
                if let Some(s) = g.suspended_ui.get_mut(pid) {
                    s.suspended_at = std::time::Instant::now();
                }
            } else {
                g.exited_pre_ui.remove(&(hid.clone(), hs.clone()));
            }
        };
        let req = ControlRequest::AttachUi {
            host_session_id: hs.clone(),
            cols,
            rows,
        };
        match conn.rpc(&req, DEFAULT_RPC_TIMEOUT) {
            Ok((
                ControlResponse::AttachUiAck {
                    host_session_id: ack_hs,
                    snapshot_seq: sseq,
                    vt_state_snapshot: vt,
                    agy_status,
                    ..
                },
                _,
            )) if ack_hs == hs => {
                let Ok(new_ui) = HostedUiDispatcher::spawn_staged_with_bound(
                    sid.clone(),
                    sseq,
                    HOSTED_UI_CHANNEL_BOUND,
                    led,
                    Arc::clone(&em),
                ) else {
                    clear_att(core);
                    detach_if_alive(conn, hs);
                    return;
                };
                let mut vt_buf = Vec::new();
                if !vt.is_empty() && !vt.starts_with(b"\x1b[?1049h") {
                    vt_buf.extend_from_slice(b"\x1b[?1049l");
                    vt_buf.extend_from_slice(&vt);
                }
                let snap_slice = if vt_buf.is_empty() { &vt[..] } else { &vt_buf };
                let snap_ok =
                    snap_slice.is_empty() || push_initial_snapshot_chunks(&new_ui, snap_slice);
                let mut hseq = hist_seq.lock();
                let (resumed, failed, keep_led, need_det, pre, ovf) = {
                    let mut g = core.inner.lock();
                    let still = g
                        .panes
                        .get(pid)
                        .and_then(|p| g.suspended_matching(p))
                        .is_some_and(|s| s.gui_session_id == sid);
                    let valid = !g.is_stopping()
                        && conn.is_alive()
                        && still
                        && g.panes.get(pid).is_some_and(|p| {
                            p.host_id == hid
                                && p.host_session_id == hs
                                && p.ui_gen == gen
                                && p.attaching_ui
                        });
                    if valid {
                        let (ovf, pre) = {
                            let p = g.panes.get_mut(pid).unwrap();
                            (p.pre_ui_overflowed, reset_pre_ui(p, false))
                        };
                        if snap_ok
                            && !ovf
                            && !new_ui.is_finished()
                            && drain_pre_ui_into_ui(&pre, sseq, &new_ui)
                            && new_ui.activation_gate().activate()
                        {
                            let tok = Arc::new(Mutex::new(true));
                            let p = g.panes.get_mut(pid).unwrap();
                            (p.ui, p.ui_emit_fn, p.ui_credit_active) =
                                (Some(new_ui), Some(em), Some(Arc::clone(&tok)));
                            g.gui_to_pane
                                .insert(sid, (pid.clone(), hid.clone(), hs.clone(), tok));
                            let _ = g.take_suspended(core, pid);
                            (true, None, true, false, pre, false)
                        } else {
                            if let Some(s) = g.suspended_ui.get_mut(pid) {
                                s.suspended_at = std::time::Instant::now();
                            }
                            (false, Some(new_ui), true, true, pre, ovf)
                        }
                    } else {
                        if let Some(p) = g.panes.get_mut(pid).filter(|p| {
                            p.host_id == hid
                                && p.host_session_id == hs
                                && p.ui_gen == gen
                                && p.attaching_ui
                        }) {
                            let _ = reset_pre_ui(p, false);
                        } else {
                            g.exited_pre_ui.remove(&(hid.clone(), hs.clone()));
                        }
                        (
                            false,
                            Some(new_ui),
                            still,
                            conn.is_alive(),
                            VecDeque::new(),
                            false,
                        )
                    }
                };
                if let Some(st) = agy_status.as_ref() {
                    agy.lock().record_hosted_status(st);
                }
                sync_history(&hist, (cols, rows), &vt);
                *hseq = (*hseq).max(sseq);
                if ovf {
                    if let Some(m) = pre.iter().map(|(s, _)| *s).max() {
                        *hseq = (*hseq).max(m);
                    }
                } else if !pre.is_empty() {
                    replay_history(&hist, &mut hseq, &pre);
                }
                drop(hseq);
                if resumed {
                    log_pty_host_health("info", "ui_overflow_resumed", &hid, Some(pid));
                } else if let Some(u) = failed {
                    if keep_led {
                        let _ = u.detach_preserving_ledger_seq();
                    } else {
                        u.detach();
                    }
                    if need_det {
                        detach_if_alive(conn, hs);
                    }
                }
            }
            Ok((
                ControlResponse::Error {
                    code: ErrCode::NotFound | ErrCode::SessionClosed,
                    ..
                },
                _,
            )) => {
                clear_att(core);
                core.manager.unregister_pane_if_match(pid, &hid, &hs);
                super::super::hosted_events::on_session_exited(core, hid, hs, pid.clone());
            }
            _ => clear_att(core),
        }
    }

    pub(crate) fn reconnect_live_host_and_reattach_ui(
        core: &Arc<HostedRuntimeCore>,
        hid: &HostId,
    ) -> Option<Arc<crate::pty_host_client::conn::HostConn>> {
        let blocked = || {
            let g = core.inner.lock();
            g.is_stopping() || g.cleared_hosts.contains(hid)
        };
        if blocked() {
            return None;
        }
        // 严格遵守 `ui_rpc_lock -> connect_gate` 锁序：先在 connect_gate 内双检/重连并完成
        // 发现过滤与失联退出快照，释放 connect_gate 后再收割孤儿、派发 EOF 并按窗格补发 AttachUi。
        let (conn, newly_connected, missing_panes) = {
            let _cg = core.connect_gate.lock();
            if blocked() {
                return None;
            }
            let (conn, newly) = match core.manager.conn_for_host(hid) {
                Some(existing) => (existing, false),
                None => core.manager.reconnect_live_host(hid)?,
            };
            let mut missing = Vec::new();
            if newly {
                let alive_ids: HashSet<_> = conn
                    .initial_sessions
                    .iter()
                    .filter(|s| s.alive)
                    .map(|s| &s.host_session_id)
                    .collect();
                let disc: Vec<_> = conn
                    .initial_sessions
                    .iter()
                    .filter(|s| s.alive)
                    .map(|s| (hid.clone(), s.clone()))
                    .collect();
                let keep = super::super::hosted_reconcile::filter_blocked_discoveries(core, disc);
                let unattached: Vec<_> = {
                    let g = core.inner.lock();
                    missing = g
                        .panes
                        .values()
                        .filter(|p| &p.host_id == hid && !alive_ids.contains(&p.host_session_id))
                        .map(|p| (p.pane_id.clone(), p.host_session_id.clone()))
                        .collect();
                    keep.into_iter()
                        .filter(|(h, s)| {
                            !g.session_to_pane
                                .contains_key(&(h.clone(), s.host_session_id.clone()))
                        })
                        .collect()
                };
                if !unattached.is_empty() {
                    core.manager.restore_pending(unattached);
                }
            }
            (conn, newly, missing)
        };
        if newly_connected {
            #[cfg(test)]
            core.reconnect_dial_count.fetch_add(1, SeqCst);
            log_pty_host_health("info", "uds_reconnected", hid, None);
            for (pid, hs) in missing_panes {
                core.manager.unregister_pane_if_match(&pid, hid, &hs);
                super::super::hosted_events::on_session_exited(core, hid.clone(), hs, pid);
            }
            super::super::hosted_reconcile::reconcile_pending_orphans(core);
            reattach_active_ui_panes_for_host(core, &conn, hid);
        }
        Some(conn)
    }

    fn dispatch_write_rpc(
        conn: &crate::pty_host_client::conn::HostConn,
        host_session_id: &HostSessionId,
        req_seq: &AtomicU64,
        bytes: &[u8],
    ) -> Result<(), String> {
        let req = ControlRequest::WriteInput {
            host_session_id: host_session_id.clone(),
            request_id: req_seq.fetch_add(1, SeqCst),
            data: bytes.to_vec(),
        };
        match conn.rpc(&req, DEFAULT_RPC_TIMEOUT) {
            Ok((ControlResponse::Ok, None)) => Ok(()),
            Ok((ControlResponse::Error { code, .. }, _)) => {
                Err(format!("pty_host_write_error:{code:?}"))
            }
            Err(code) => Err(format!("pty_host_write_rpc:{code:?}")),
            Ok(_) => Err("pty_host_write_invalid_resp".into()),
        }
    }

    pub(crate) fn make_hosted_writer_for_core(
        core: &Arc<HostedRuntimeCore>,
        host_id: HostId,
        host_session_id: HostSessionId,
        alive: Arc<AtomicBool>,
    ) -> SharedWriter {
        let (weak, req_seq) = (Arc::downgrade(core), AtomicU64::new(1));
        let dispatch: WriteDispatchFn = Arc::new(move |bytes: &[u8]| {
            if bytes.len() > HOST_WRITE_CHUNK_BYTES {
                return Err("pty_host_write_chunk_too_large".into());
            }
            let core = weak.upgrade().ok_or("pty_host_manager_dropped")?;
            let conn = core
                .manager
                .conn_for_host(&host_id)
                .or_else(|| reconnect_live_host_and_reattach_ui(&core, &host_id))
                .ok_or("pty_host_disconnected")?;
            if core.suspended_count.load(SeqCst) > 0 {
                let pid = core
                    .inner
                    .lock()
                    .session_to_pane
                    .get(&(host_id.clone(), host_session_id.clone()))
                    .cloned();
                if let Some(p) = pid {
                    heal_suspended_pane_with_conn(&core, &conn, &p);
                }
            }
            dispatch_write_rpc(&conn, &host_session_id, &req_seq, bytes)
        });
        Arc::new(Mutex::new(Box::new(HostPtyWriter::new(alive, dispatch))))
    }

    pub(crate) fn make_hosted_writer(
        manager: &Arc<PtyHostManager>,
        host_id: HostId,
        host_session_id: HostSessionId,
        alive: Arc<AtomicBool>,
    ) -> SharedWriter {
        let (weak, req_seq) = (Arc::downgrade(manager), AtomicU64::new(1));
        let dispatch: WriteDispatchFn = Arc::new(move |bytes: &[u8]| {
            if bytes.len() > HOST_WRITE_CHUNK_BYTES {
                return Err("pty_host_write_chunk_too_large".into());
            }
            let mgr = weak.upgrade().ok_or("pty_host_manager_dropped")?;
            let conn = mgr.conn_for_host(&host_id).ok_or("pty_host_disconnected")?;
            dispatch_write_rpc(&conn, &host_session_id, &req_seq, bytes)
        });
        Arc::new(Mutex::new(Box::new(HostPtyWriter::new(alive, dispatch))))
    }

    pub(crate) struct HostedRuntime {
        pub(crate) core: Option<Arc<HostedRuntimeCore>>,
    }
    impl Default for HostedRuntime {
        fn default() -> Self {
            Self::disabled()
        }
    }
    impl Drop for HostedRuntime {
        fn drop(&mut self) {
            if let Some(core) = self.core.as_ref() {
                core.teardown_blocking();
            }
        }
    }

    impl HostedRuntime {
        pub(crate) fn disabled() -> Self {
            Self { core: None }
        }
        pub(crate) fn new_with_event_router(
            paths: PtyHostPaths,
            artifact: Option<PtyHostArtifact>,
            client_version: String,
            build_router: impl FnOnce(Weak<HostedRuntimeCore>) -> HostEventCallback,
        ) -> Self {
            Self::new_with_callbacks(paths, artifact, client_version, build_router, |_| None)
        }

        fn new_with_callbacks(
            paths: PtyHostPaths,
            artifact: Option<PtyHostArtifact>,
            client_version: String,
            build_router: impl FnOnce(Weak<HostedRuntimeCore>) -> HostEventCallback,
            build_disconnect: impl FnOnce(Weak<HostedRuntimeCore>) -> Option<HostDisconnectCallback>,
        ) -> Self {
            let core = Arc::new_cyclic(|weak: &Weak<HostedRuntimeCore>| {
                let manager = Arc::new(PtyHostManager::new_with_disconnect(
                    paths.clone(),
                    artifact,
                    client_version,
                    build_router(Weak::clone(weak)),
                    build_disconnect(Weak::clone(weak)),
                ));
                let credit_sender = Arc::new(HostedFlowCreditSender::new(&manager));
                HostedRuntimeCore {
                    paths,
                    manager,
                    credit_sender,
                    connect_gate: Arc::new(Mutex::new(())),
                    reconnecting_hosts: Mutex::new(HashMap::new()),
                    suspended_count: std::sync::atomic::AtomicUsize::new(0),
                    inner: Mutex::new(HostedRuntimeInner::default()),
                    teardown_done: AtomicBool::new(false),
                    #[cfg(test)]
                    overflow_detach_done: std::sync::atomic::AtomicUsize::new(0),
                    #[cfg(test)]
                    reconnect_dial_count: std::sync::atomic::AtomicUsize::new(0),
                    #[cfg(test)]
                    reconnect_attach_ui_count: std::sync::atomic::AtomicUsize::new(0),
                }
            });
            Self { core: Some(core) }
        }

        pub(crate) fn new_enabled(
            paths: PtyHostPaths,
            artifact: Option<PtyHostArtifact>,
            ver: String,
        ) -> Self {
            Self::new_with_callbacks(
                paths,
                artifact,
                ver,
                super::super::hosted_events::build_event_router,
                |weak| {
                    Some(Arc::new(move |hid: HostId| {
                        let Some(core) = weak.upgrade() else { return };
                        {
                            let mut map = core.reconnecting_hosts.lock();
                            if let Some(pending) = map.get_mut(&hid) {
                                *pending = true;
                                return;
                            }
                            map.insert(hid.clone(), false);
                        }
                        drop(core);
                        let (w, h2) = (Weak::clone(&weak), hid.clone());
                        let spawned = std::thread::Builder::new()
                            .name("pty-host-reconn".into())
                            .spawn(move || {
                                struct Guard(Weak<HostedRuntimeCore>, HostId);
                                impl Drop for Guard {
                                    fn drop(&mut self) {
                                        if let Some(c) = self.0.upgrade() {
                                            c.reconnecting_hosts.lock().remove(&self.1);
                                        }
                                    }
                                }
                                let _g = Guard(Weak::clone(&w), h2.clone());
                                let mut logged = false;
                                for _round in 0..4 {
                                    let mut healed_conn = None;
                                    for ms in [25u64, 80, 200] {
                                        std::thread::sleep(std::time::Duration::from_millis(ms));
                                        let Some(c) = w.upgrade() else { return };
                                        let (terminate, all_attaching) = {
                                            let g = c.inner.lock();
                                            if g.is_stopping() || g.cleared_hosts.contains(&h2) {
                                                (true, false)
                                            } else {
                                                let mut any_alive = false;
                                                let mut any_ready = false;
                                                for p in g.panes.values().filter(|p| {
                                                    p.host_id == h2 && p.alive.load(SeqCst)
                                                }) {
                                                    any_alive = true;
                                                    if !p.attaching_ui {
                                                        any_ready = true;
                                                        break;
                                                    }
                                                }
                                                (!any_alive, any_alive && !any_ready)
                                            }
                                        };
                                        if terminate {
                                            return;
                                        }
                                        if all_attaching {
                                            continue;
                                        }
                                        if let Some(p) = c.reconnecting_hosts.lock().get_mut(&h2) {
                                            *p = false;
                                        }
                                        if !logged {
                                            logged = true;
                                            log_pty_host_health(
                                                "warn",
                                                "uds_unexpected_disconnect",
                                                &h2,
                                                None,
                                            );
                                        }
                                        if let Some(conn) = reconnect_live_host_and_reattach_ui(
                                            &c, &h2,
                                        )
                                        .filter(|conn| {
                                            conn.is_alive() || conn.is_explicitly_closed()
                                        }) {
                                            healed_conn = Some(conn);
                                            break;
                                        }
                                    }
                                    let Some(c) = w.upgrade() else { return };
                                    let mut map = c.reconnecting_hosts.lock();
                                    let pending = map.get(&h2).copied().unwrap_or(false);
                                    let conn_ok = healed_conn.as_ref().is_some_and(|conn| {
                                        conn.is_alive() || conn.is_explicitly_closed()
                                    });
                                    if !pending && (conn_ok || healed_conn.is_none()) {
                                        map.remove(&h2);
                                        return;
                                    }
                                }
                            });
                        if spawned.is_err() {
                            if let Some(c) = weak.upgrade() {
                                c.reconnecting_hosts.lock().remove(&hid);
                            }
                        }
                    }))
                },
            )
        }
        pub(crate) fn is_enabled(&self) -> bool {
            self.core.is_some()
        }
        pub(crate) fn backend_attach_surviving_sessions(
            &self,
            catalog: &kaya_core::agents::catalog::Catalog,
        ) -> Vec<super::HostedBackendAttached> {
            self.core
                .as_ref()
                .map(|c| super::super::hosted_attach::backend_attach_surviving_sessions(c, catalog))
                .unwrap_or_default()
        }
        pub(crate) fn note_credit_released(&self, sid: &str, frames: u64, bytes: u64) -> bool {
            self.core
                .as_ref()
                .is_some_and(|c| note_credit_released_with_hook(c, sid, frames, bytes, || {}))
        }
        pub(crate) fn notify_gui_consumer_ready(&self, gui_sid: &str) {
            let Some(core) = self
                .core
                .as_ref()
                .filter(|c| c.suspended_count.load(SeqCst) > 0)
            else {
                return;
            };
            let pid = {
                let mut g = core.inner.lock();
                let pid = (!g.is_stopping())
                    .then(|| {
                        g.suspended_ui
                            .iter()
                            .find(|(_, s)| s.gui_session_id == gui_sid)
                            .map(|(p, _)| p.clone())
                    })
                    .flatten();
                let Some(pid) = pid else { return };
                let ok = g
                    .panes
                    .get(&pid)
                    .is_some_and(|p| p.alive.load(SeqCst) && p.ui.is_none() && !p.attaching_ui);
                let Some(s) = g.suspended_ui.get_mut(&pid).filter(|s| ok && !s.healing) else {
                    return;
                };
                s.healing = true;
                pid
            };
            let (weak, p2) = (Arc::downgrade(core), pid.clone());
            if std::thread::Builder::new()
                .name("pty-host-ui-heal".into())
                .spawn(move || {
                    if let Some(c) = weak.upgrade() {
                        heal_suspended_pane(&c, &p2, true);
                    }
                })
                .is_err()
            {
                if let Some(s) = core.inner.lock().suspended_ui.get_mut(&pid) {
                    s.healing = false;
                }
            }
        }
        pub(crate) fn heal_on_window_focus(&self) {
            let Some(core) = self.core.as_ref() else {
                return;
            };
            let (mut hosts, pids) = {
                let g = core.inner.lock();
                if g.is_stopping() {
                    return;
                }
                let hs: HashSet<_> = g
                    .panes
                    .values()
                    .filter(|p| p.alive.load(SeqCst) && !g.cleared_hosts.contains(&p.host_id))
                    .map(|p| p.host_id.clone())
                    .collect();
                (hs, g.suspended_ui.keys().cloned().collect::<Vec<_>>())
            };
            hosts.retain(|hid| !core.manager.has_live_conn(hid));
            if hosts.is_empty() && pids.is_empty() {
                return;
            }
            let weak = Arc::downgrade(core);
            let _ = std::thread::Builder::new()
                .name("pty-host-focus-heal".into())
                .spawn(move || {
                    if let Some(c) = weak.upgrade() {
                        for hid in hosts {
                            let _ = reconnect_live_host_and_reattach_ui(&c, &hid);
                        }
                        for pid in pids {
                            heal_suspended_pane(&c, &pid, false);
                        }
                    }
                });
        }
        pub(crate) fn live_pane_ids(&self) -> Vec<String> {
            self.core
                .as_ref()
                .map(|c| c.manager.status_snapshot().live_pane_ids)
                .unwrap_or_default()
        }
        pub(crate) fn status_dto(&self) -> PtyHostStatusDto {
            let Some(core) = self.core.as_ref() else {
                return PtyHostStatusDto::in_process();
            };
            let snap = core.manager.status_snapshot();
            let live: HashSet<&str> = snap.live_pane_ids.iter().map(String::as_str).collect();
            let (live_pane_agents, local_err) = {
                let g = core.inner.lock();
                let agents = g
                    .boot_agents
                    .iter()
                    .filter(|(k, _)| live.contains(k.as_str()))
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                (agents, g.last_error.clone())
            };
            let mode = if snap.available {
                PtyHostMode::Hosted
            } else {
                PtyHostMode::Degraded
            };
            PtyHostStatusDto {
                mode,
                host_count: snap.active_host_count,
                live_sessions: snap.live_pane_ids.len(),
                live_pane_ids: snap.live_pane_ids,
                live_pane_agents,
                degraded_reason: (mode != PtyHostMode::Hosted)
                    .then(|| snap.last_error.or(local_err))
                    .flatten(),
            }
        }
    }
}

#[cfg(not(unix))]
mod stub_rt {
    use super::super::hosted_snapshot::PtyHostStatusDto;
    #[derive(Default)]
    pub(crate) struct HostedRuntime;
    impl HostedRuntime {
        pub(crate) fn disabled() -> Self {
            Self
        }
        pub(crate) fn is_enabled(&self) -> bool {
            false
        }
        pub(crate) fn backend_attach_surviving_sessions(
            &self,
            _: &kaya_core::agents::catalog::Catalog,
        ) -> Vec<super::HostedBackendAttached> {
            Vec::new()
        }
        pub(crate) fn note_credit_released(&self, _: &str, _: u64, _: u64) -> bool {
            false
        }
        pub(crate) fn notify_gui_consumer_ready(&self, _: &str) {}
        pub(crate) fn heal_on_window_focus(&self) {}
        pub(crate) fn live_pane_ids(&self) -> Vec<String> {
            Vec::new()
        }
        pub(crate) fn status_dto(&self) -> PtyHostStatusDto {
            PtyHostStatusDto::in_process()
        }
    }
}

#[cfg(not(unix))]
pub(crate) use stub_rt::HostedRuntime;
#[cfg(unix)]
pub(crate) use unix_rt::HostedRuntime;

impl HostedRuntime {
    pub(crate) fn try_create_or_attach_hosted(
        &self,
        params: HostedCreateParams,
        ledger: Arc<kaya_core::pty::parser_credit::ParserCreditLedger>,
        emit_fn: super::hosted_ui::HostedUiEmitFn,
        snaps: &super::hosted_snapshot::LiveAttachSnapshotStore,
    ) -> HostedCreateOutcome {
        let mut zdot_guard = ZdotdirCleanupGuard::from_opt(params.zdotdir_path.as_deref());
        let pane_id = match kaya_pty_protocol::PaneId::parse(&params.pane_id) {
            Ok(id) => id,
            Err(e) => return HostedCreateOutcome::Error(format!("invalid_pane_id:{e:?}")),
        };
        #[cfg(unix)]
        return match self.core.as_ref() {
            Some(c) => {
                zdot_guard.disarm();
                super::hosted_create::try_create_or_attach_hosted(
                    c, pane_id, params, ledger, emit_fn, snaps, None,
                )
            }
            None => HostedCreateOutcome::FallbackInProcess,
        };
        #[cfg(not(unix))]
        {
            let _ = (pane_id, params, ledger, emit_fn, snaps, &mut zdot_guard);
            HostedCreateOutcome::FallbackInProcess
        }
    }
}

type SnapStore = super::hosted_snapshot::LiveAttachSnapshotStore;

#[cfg(unix)]
impl HostedRuntime {
    pub(crate) fn detach_ui_by_gui_session_id(
        &self,
        sid: &str,
        snaps: &SnapStore,
    ) -> Option<String> {
        self.core
            .as_ref()
            .and_then(|c| super::hosted_lifecycle::detach_ui_by_gui_session_id(c, sid, snaps))
    }
    pub(crate) fn close_hosted_session(&self, target: &str, snaps: &SnapStore) -> bool {
        self.core
            .as_ref()
            .is_some_and(|c| super::hosted_lifecycle::close_hosted_session(c, target, snaps))
    }
    pub(crate) fn close_hosted_with_mode(
        &self,
        target: &str,
        mode: HostedCloseMode,
        snaps: &SnapStore,
    ) -> bool {
        self.core.as_ref().is_some_and(|c| {
            super::hosted_lifecycle::close_hosted_with_mode(c, target, mode, snaps)
        })
    }
    pub(crate) fn is_stopping(&self) -> bool {
        self.core
            .as_ref()
            .is_some_and(|c| c.inner.lock().is_stopping())
    }
    pub(crate) fn resize_hosted_pane(&self, sid: &str, c: u16, r: u16) -> Result<bool, String> {
        self.core.as_ref().map_or(Ok(false), |rt| {
            super::hosted_lifecycle::resize_hosted_pane(rt, sid, c, r)
        })
    }
    pub(crate) fn set_scrollback_persistence_all(&self, enabled: bool) {
        if let Some(c) = self.core.as_ref() {
            super::hosted_lifecycle::set_scrollback_persistence_all(c, enabled);
        }
    }
    pub(crate) fn detach_all_clients(&self) {
        if let Some(c) = self.core.as_ref() {
            super::hosted_lifecycle::detach_all_clients(c);
        }
    }
    pub(crate) fn shutdown_all(&self, snaps: &SnapStore, timeout_ms: u64) -> u32 {
        self.core.as_ref().map_or(0, |c| {
            super::hosted_lifecycle::shutdown_all(c, snaps, timeout_ms)
        })
    }
    fn peek_live_pane_identity(
        core: &unix_rt::HostedRuntimeCore,
        pid: &kaya_pty_protocol::PaneId,
    ) -> Option<(kaya_pty_protocol::HostId, kaya_pty_protocol::HostSessionId)> {
        let g = core.inner.lock();
        if g.is_stopping() {
            return None;
        }
        let p = g.panes.get(pid)?;
        p.alive
            .load(std::sync::atomic::Ordering::SeqCst)
            .then(|| (p.host_id.clone(), p.host_session_id.clone()))
    }

    pub(crate) fn backend_entry_for_pane(&self, pane_id: &str) -> Option<HostedBackendAttached> {
        let core = self.core.as_ref()?;
        let pid = kaya_pty_protocol::PaneId::parse(pane_id).ok()?;
        let (hid, hs) = Self::peek_live_pane_identity(core, &pid)?;
        let conn = core.manager.conn_for_host(&hid).filter(|c| c.is_alive())?;
        let out = {
            let g = core.inner.lock();
            if g.is_stopping() || !conn.is_alive() {
                None
            } else if let Some(p) = g.panes.get(&pid).filter(|p| {
                p.host_id == hid
                    && p.host_session_id == hs
                    && p.alive.load(std::sync::atomic::Ordering::SeqCst)
            }) {
                p.master.get_size().ok().map(|sz| HostedBackendAttached {
                    pane_id: pane_id.to_owned(),
                    backend_session_id: format!("hosted-bg-{}", uuid::Uuid::new_v4()),
                    host_session_id: p.host_session_id.as_str().to_owned(),
                    shell_pid: p.shell_pid,
                    cols: sz.cols,
                    rows: sz.rows,
                    alive: Arc::clone(&p.alive),
                    domain: Arc::clone(&p.domain),
                    writer: Arc::clone(&p.writer),
                    master: Box::new(p.master.clone()),
                    agy_display: Arc::clone(&p.agy_display),
                    history_entry: Arc::clone(&p.history_entry),
                    fg_fd: p.fg_fd.as_ref().and_then(FgDetectFd::try_clone),
                    scrollback_enabled: Arc::clone(&p.scrollback_enabled),
                    detected_agent_id: g.boot_agents.get(pane_id).cloned(),
                })
            } else {
                None
            }
        };
        drop(conn);
        out
    }
    fn pane_ui_state(
        g: &unix_rt::HostedRuntimeInner,
        p: &unix_rt::HostedPaneState,
    ) -> HostedPaneGuiState {
        if let Some(u) = &p.ui {
            HostedPaneGuiState::LiveGui(u.gui_session_id.clone())
        } else if let Some(s) = g.suspended_matching(p) {
            HostedPaneGuiState::LiveGui(s.gui_session_id.clone())
        } else if p.attaching_ui {
            HostedPaneGuiState::AttachingUi
        } else {
            HostedPaneGuiState::LiveBackend
        }
    }
    /// 仅查 `core.inner.panes` 的关闭态快照（不依赖 `conn.is_alive()`，以处理瞬时断连时的残留窗格）。
    pub(crate) fn pane_close_state(
        &self,
        pane_id: &str,
    ) -> Option<(Arc<PaneWriteDomain>, HostedPaneGuiState)> {
        let core = self.core.as_ref()?;
        let pid = kaya_pty_protocol::PaneId::parse(pane_id).ok()?;
        let g = core.inner.lock();
        (!g.is_stopping())
            .then(|| {
                g.panes
                    .get(&pid)
                    .map(|p| (Arc::clone(&p.domain), Self::pane_ui_state(&g, p)))
            })
            .flatten()
    }
    pub(crate) fn pane_state_snapshot(
        &self,
        pane_id: &str,
    ) -> Option<(Arc<PaneWriteDomain>, HostedPaneGuiState)> {
        let core = self.core.as_ref()?;
        let pid = kaya_pty_protocol::PaneId::parse(pane_id).ok()?;
        let (hid, hs) = Self::peek_live_pane_identity(core, &pid)?;
        let conn = core.manager.conn_for_host(&hid).filter(|c| c.is_alive())?;
        let snap = {
            let g = core.inner.lock();
            if g.is_stopping() || !conn.is_alive() {
                None
            } else {
                g.panes
                    .get(&pid)
                    .filter(|p| {
                        p.host_id == hid
                            && p.host_session_id == hs
                            && p.alive.load(std::sync::atomic::Ordering::SeqCst)
                    })
                    .map(|p| (Arc::clone(&p.domain), Self::pane_ui_state(&g, p)))
            }
        };
        drop(conn);
        snap
    }
    pub(crate) fn pane_gui_state(&self, pane_id: &str) -> HostedPaneGuiState {
        self.pane_state_snapshot(pane_id)
            .map_or(HostedPaneGuiState::Gone, |(_, st)| st)
    }
    pub(crate) fn pane_domain(&self, pane_id: &str) -> Option<Arc<PaneWriteDomain>> {
        self.pane_state_snapshot(pane_id).map(|(d, _)| d)
    }
    #[cfg(test)]
    pub(crate) fn test_credit_enqueued_totals(&self) -> (u64, u64) {
        self.core
            .as_ref()
            .map_or((0, 0), |c| c.credit_sender.test_enqueued_totals())
    }
}

#[cfg(not(unix))]
impl HostedRuntime {
    pub(crate) fn detach_ui_by_gui_session_id(&self, _: &str, _: &SnapStore) -> Option<String> {
        None
    }
    pub(crate) fn close_hosted_session(&self, _: &str, _: &SnapStore) -> bool {
        false
    }
    pub(crate) fn close_hosted_with_mode(
        &self,
        _: &str,
        _: HostedCloseMode,
        _: &SnapStore,
    ) -> bool {
        false
    }
    pub(crate) fn is_stopping(&self) -> bool {
        false
    }
    pub(crate) fn pane_close_state(
        &self,
        _: &str,
    ) -> Option<(Arc<PaneWriteDomain>, HostedPaneGuiState)> {
        None
    }
    pub(crate) fn resize_hosted_pane(&self, _: &str, _: u16, _: u16) -> Result<bool, String> {
        Ok(false)
    }
    pub(crate) fn set_scrollback_persistence_all(&self, _: bool) {}
    pub(crate) fn detach_all_clients(&self) {}
    pub(crate) fn shutdown_all(&self, _: &SnapStore, _: u64) -> u32 {
        0
    }
    pub(crate) fn backend_entry_for_pane(&self, _: &str) -> Option<HostedBackendAttached> {
        None
    }
    pub(crate) fn pane_state_snapshot(
        &self,
        _: &str,
    ) -> Option<(Arc<PaneWriteDomain>, HostedPaneGuiState)> {
        None
    }
    pub(crate) fn pane_gui_state(&self, _: &str) -> HostedPaneGuiState {
        HostedPaneGuiState::Gone
    }
    pub(crate) fn pane_domain(&self, _: &str) -> Option<Arc<PaneWriteDomain>> {
        None
    }
}

impl HostedRuntime {
    pub(crate) fn retry_connect(
        &self,
        catalog: &kaya_core::agents::catalog::Catalog,
    ) -> (
        super::hosted_snapshot::PtyHostStatusDto,
        Vec<HostedBackendAttached>,
    ) {
        let attached = self.backend_attach_surviving_sessions(catalog);
        (self.status_dto(), attached)
    }

    pub(crate) fn retry_connect_with_snapshots(
        &self,
        catalog: &kaya_core::agents::catalog::Catalog,
        snaps: &SnapStore,
    ) -> (
        super::hosted_snapshot::PtyHostStatusDto,
        Vec<HostedBackendAttached>,
    ) {
        #[cfg(unix)]
        let attached = self
            .core
            .as_ref()
            .map(|c| {
                super::hosted_attach::backend_attach_surviving_sessions_with_snaps(
                    c,
                    catalog,
                    Some(snaps),
                )
            })
            .unwrap_or_default();
        #[cfg(not(unix))]
        let attached = {
            let _ = snaps;
            self.backend_attach_surviving_sessions(catalog)
        };
        (self.status_dto(), attached)
    }
}

#[cfg(test)]
#[path = "hosted_test.rs"]
mod tests;
