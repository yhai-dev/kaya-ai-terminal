#![allow(dead_code)]
//! L5c3b 契约核心：托管 UI 原子安装（`finish_ui_install`）、`pre_ui_buf` 有序排空与
//! 按 `host_seq` 串行化的历史/屏态同步原语。
//! 锁序：`ui_rpc_lock` -> `history_seq` -> `core.inner` -> 叶锁（`snaps.entries` / `ACTIVE`）。

use super::hosted::unix_rt::{retire_credit_token, HostedPaneState, HostedRuntimeCore};
use super::hosted::{HostedBackendAttached, HostedUiAttachOutcome};
use super::hosted_attach::cleanup_dead_pane_if_same;
use super::hosted_snapshot::{
    compose_live_snapshot_bytes, LiveAttachSnapshotStore, MAX_LIVE_SNAPSHOT_BYTES,
};
use super::hosted_ui::{HostedUiDispatcher, HostedUiEmitFn, HOSTED_UI_CHANNEL_BOUND};
use crate::pty_host_client::{
    conn::{HostConn, DEFAULT_RPC_TIMEOUT},
    HostPtyMaster,
};
use kaya_core::pty::{
    agy_status::AgyDisplay, parser_credit::ParserCreditLedger, TerminalHistoryEntry,
};
use kaya_pty_protocol::{
    AgyWireStatus, ControlRequest as Req, ControlResponse as Resp, HostErrorCode as ErrCode,
    HostId, HostSessionId, PaneId,
};
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::sync::Arc;
use uuid::Uuid;

const MAX_EXITED_CAP: usize = 4096;
const COALESCE_CHUNK: usize = 64 * 1024;

pub(crate) enum ReattachAttempt {
    Attached(HostedUiAttachOutcome),
    FallthroughFresh,
    Error(String),
}
pub(crate) type HistHandle = Arc<std::sync::Mutex<TerminalHistoryEntry>>;
pub(crate) type PaneSyncHandles = (
    HostPtyMaster,
    HistHandle,
    Arc<Mutex<u64>>,
    Arc<Mutex<AgyDisplay>>,
);

pub(crate) struct UiInstallArgs {
    pub pane_id: PaneId,
    pub host_id: HostId,
    pub host_session_id: HostSessionId,
    pub expected_gen: u64,
    pub snapshot_seq: u64,
    pub size: (u16, u16),
    pub reattached: bool,
    pub snap_bytes: Vec<u8>,
    pub vt_snap: Vec<u8>,
    pub agy_status: Option<AgyWireStatus>,
    pub handles: PaneSyncHandles,
    pub fresh_entry: Option<HostedBackendAttached>,
    pub previous_gui_session_id: Option<String>,
    pub ui: HostedUiDispatcher,
    pub emit_fn: HostedUiEmitFn,
    pub conn: Arc<HostConn>,
}

pub(crate) fn owner_key(hid: &HostId, hs: &HostSessionId) -> String {
    format!("{}:{}", hid.as_str(), hs.as_str())
}

pub(crate) fn reset_pre_ui(p: &mut HostedPaneState, attaching: bool) -> VecDeque<(u64, Vec<u8>)> {
    (p.attaching_ui, p.pre_ui_buf_bytes, p.pre_ui_overflowed) = (attaching, 0, false);
    p.ui_gen = p.ui_gen.wrapping_add(1);
    std::mem::take(&mut p.pre_ui_buf)
}

pub(crate) fn detach_if_alive(conn: &Arc<HostConn>, host_session_id: HostSessionId) {
    if conn.is_alive() {
        let _ = conn.rpc(&Req::DetachUi { host_session_id }, DEFAULT_RPC_TIMEOUT);
    }
}

pub(crate) fn push_initial_snapshot_chunks(ui: &HostedUiDispatcher, bytes: &[u8]) -> bool {
    bytes
        .chunks(COALESCE_CHUNK)
        .all(|c| ui.push_initial_bytes(c.to_vec()))
}

pub(crate) fn drain_pre_ui_into_ui(
    pre_ui: &VecDeque<(u64, Vec<u8>)>,
    snapshot_seq: u64,
    ui: &HostedUiDispatcher,
) -> bool {
    let (mut buf, mut last) = (Vec::new(), 0u64);
    for (seq, data) in pre_ui
        .iter()
        .filter(|(s, d)| *s > snapshot_seq && !d.is_empty())
    {
        if !buf.is_empty()
            && buf.len() + data.len() > COALESCE_CHUNK
            && !ui.push_output(last, std::mem::take(&mut buf))
        {
            return false;
        }
        if data.len() > COALESCE_CHUNK {
            if !data
                .chunks(COALESCE_CHUNK)
                .all(|s| ui.push_output(*seq, s.to_vec()))
            {
                return false;
            }
        } else {
            buf.extend_from_slice(data);
            last = *seq;
        }
    }
    buf.is_empty() || ui.push_output(last, buf)
}

pub(crate) fn sync_history(hist: &HistHandle, (c, r): (u16, u16), vt: &[u8]) {
    let mut h = hist.lock().unwrap_or_else(|e| e.into_inner());
    if vt.starts_with(b"\x1b[?1049h") {
        let _ = h.feed(vt);
    } else {
        // 含空恢复快照（宿主 vt100 panic 重置为主屏）：必须显式退出陈旧 alt-screen。
        if h.in_alt_screen() {
            let _ = h.feed(b"\x1b[?1049l");
        }
        if !vt.is_empty() {
            if h.live_grid_handle().is_none() {
                let _ = h.feed(b"");
            }
            if let Some(grid) = h.live_grid_handle() {
                let _ = grid.lock().feed(vt);
            }
        }
    }
    h.set_size(r, c);
}

pub(crate) fn replay_history(
    hist: &HistHandle,
    last_seq: &mut u64,
    pre: &VecDeque<(u64, Vec<u8>)>,
) {
    let mut h = hist.lock().unwrap_or_else(|e| e.into_inner());
    for (seq, data) in pre {
        if *seq > *last_seq && !data.is_empty() {
            *last_seq = *seq;
            let _ = h.feed(data);
        }
    }
}

/// 必须在持有窗格 `ui_rpc_lock`（且未持 `core.inner`）时调用；完成快照所有权发布、
/// `pre_ui_buf` 原子排空、按 `host_seq` 串行化历史同步或全量回滚。
pub(crate) fn finish_ui_install(
    core: &Arc<HostedRuntimeCore>,
    snaps: &LiveAttachSnapshotStore,
    a: UiInstallArgs,
) -> Result<HostedUiAttachOutcome, String> {
    finish_ui_install_epoch(core, snaps, a, None)
}

pub(crate) fn finish_ui_install_epoch(
    core: &Arc<HostedRuntimeCore>,
    snaps: &LiveAttachSnapshotStore,
    mut a: UiInstallArgs,
    expected_epoch: Option<u64>,
) -> Result<HostedUiAttachOutcome, String> {
    let (sid, mut ui) = (a.ui.gui_session_id.clone(), Some(a.ui));
    let gate = ui.as_ref().unwrap().activation_gate();
    let own = owner_key(&a.host_id, &a.host_session_id);
    let (master, hist, hist_seq, agy) = a.handles;
    let init_hist = if a.reattached {
        Vec::new()
    } else {
        std::mem::take(&mut a.snap_bytes)
    };
    let pub_snap = |bytes: Vec<u8>, repl: bool| -> Result<Option<String>, String> {
        if a.reattached {
            snaps.insert_owned(a.pane_id.as_str().to_owned(), own.clone(), bytes, repl)
        } else {
            Ok(None)
        }
    };
    let mut hseq = hist_seq.lock();
    // 0=installed, 1=exited, 2=overflow, 3=shutting_down, 4=superseded, 5=disconnected, 6=snap_err
    let mut old_susp = None;
    let (code, snap_id, err_msg, pre_hist, pre_ovf, pruned, start_epoch, dom) = {
        let mut g = core.inner.lock();
        let pruned = g.prune_finished_draining();
        let epoch = expected_epoch.unwrap_or(g.shutdown_epoch);
        let key = (a.host_id.clone(), a.host_session_id.clone());
        if g.is_stopped_or_stale(epoch) {
            g.exited_pre_ui.remove(&key);
            (3u8, None, None, VecDeque::new(), false, pruned, epoch, None)
        } else if let Some(p) = g.panes.get_mut(&a.pane_id).filter(|p| {
            p.host_id == a.host_id
                && p.host_session_id == a.host_session_id
                && p.ui_gen == a.expected_gen
                && p.attaching_ui
        }) {
            let (ovf, pre) = (p.pre_ui_overflowed, reset_pre_ui(p, false));
            if !a.conn.is_alive() {
                (5, None, None, pre, ovf, pruned, epoch, None)
            } else if ovf
                || ui.as_ref().unwrap().is_finished()
                || !drain_pre_ui_into_ui(&pre, a.snapshot_seq, ui.as_ref().unwrap())
            {
                (2, None, None, pre, ovf, pruned, epoch, None)
            } else {
                match pub_snap(a.snap_bytes, true) {
                    Ok(snap_id) => {
                        let tok = Arc::new(Mutex::new(true));
                        let dom = Arc::clone(&p.domain);
                        (p.ui, p.ui_emit_fn, p.ui_credit_active) =
                            (ui.take(), Some(a.emit_fn), Some(Arc::clone(&tok)));
                        g.gui_to_pane
                            .insert(sid.clone(), (a.pane_id.clone(), key.0, key.1, tok));
                        old_susp = g.take_suspended(core, &a.pane_id);
                        (0, snap_id, None, pre, false, pruned, epoch, Some(dom))
                    }
                    Err(e) => (6, None, Some(e), pre, false, pruned, epoch, None),
                }
            }
        } else if !g.panes.contains_key(&a.pane_id) && g.exited_sessions.contains(&key) {
            let (pre, ovf) = g.exited_pre_ui.remove(&key).unwrap_or_default();
            if ovf
                || ui.as_ref().unwrap().is_finished()
                || !drain_pre_ui_into_ui(&pre, a.snapshot_seq, ui.as_ref().unwrap())
            {
                (2, None, None, pre, ovf, pruned, epoch, None)
            } else {
                match pub_snap(a.snap_bytes, false) {
                    Ok(snap_id) => (1, snap_id, None, pre, false, pruned, epoch, None),
                    Err(e) => (6, None, Some(e), pre, false, pruned, epoch, None),
                }
            }
        } else {
            g.exited_pre_ui.remove(&key);
            (4, None, None, VecDeque::new(), false, pruned, epoch, None)
        }
    };
    drop(pruned);
    if let Some(su) = old_susp.filter(|su| su.gui_session_id != sid) {
        su.ledger.close_session(&su.gui_session_id);
    }
    if matches!(code, 0 | 1 | 2 | 5 | 6) {
        if code <= 1 {
            master.update_cached_size(a.size.0, a.size.1);
            if let Some(st) = a.agy_status.as_ref() {
                agy.lock().record_hosted_status(st);
            }
        }
        if !init_hist.is_empty() {
            let mut h = hist.lock().unwrap_or_else(|e| e.into_inner());
            let _ = h.feed(&init_hist);
            h.set_size(a.size.1, a.size.0);
        } else {
            sync_history(&hist, a.size, &a.vt_snap);
        }
        *hseq = (*hseq).max(a.snapshot_seq);
        if pre_ovf {
            if let Some(max_s) = pre_hist.iter().map(|(s, _)| *s).max() {
                *hseq = (*hseq).max(max_s);
            }
        } else if !pre_hist.is_empty() {
            replay_history(&hist, &mut hseq, &pre_hist);
        }
    }
    drop(hseq);
    if code == 1 {
        let drain = ui.take().unwrap().finish_eof();
        let (err, p2, extra) = {
            let mut g = core.inner.lock();
            let p2 = g.prune_finished_draining();
            if g.is_stopped_or_stale(start_epoch) {
                gate.cancel();
                (Some("pty_host_shutting_down"), p2, Some(drain))
            } else if g.panes.contains_key(&a.pane_id) || !gate.activate() {
                gate.cancel();
                (Some("pty_host_attach_superseded"), p2, Some(drain))
            } else {
                (None, p2, g.draining.insert(sid.clone(), drain))
            }
        };
        drop((p2, extra));
        if let Some(msg) = err {
            if let Some(id) = snap_id.as_deref() {
                snaps.discard(id);
            }
            return Err(msg.into());
        }
    }
    if code == 0 {
        let (err, dropped_drain, ghost_susp) = {
            let mut g = core.inner.lock();
            let stopping = g.is_stopped_or_stale(start_epoch);
            let own = !stopping
                && (g.panes.get(&a.pane_id).is_some_and(|p| {
                    p.host_id == a.host_id
                        && p.host_session_id == a.host_session_id
                        && p.ui.as_ref().is_some_and(|u| u.gui_session_id == sid)
                }) || (!g.panes.contains_key(&a.pane_id) && g.draining.contains_key(&sid)));
            if own && gate.activate() {
                (None, None, None)
            } else {
                gate.cancel();
                let d = g.draining.remove(&sid);
                let su = g
                    .suspended_ui
                    .get(&a.pane_id)
                    .is_some_and(|s| s.gui_session_id == sid)
                    .then(|| g.take_suspended(core, &a.pane_id))
                    .flatten();
                let msg = if stopping {
                    "pty_host_shutting_down"
                } else {
                    "pty_host_attach_superseded"
                };
                (Some(msg), d, su)
            }
        };
        drop(dropped_drain);
        if let Some(su) = ghost_susp {
            su.ledger.close_session(&su.gui_session_id);
        }
        if let Some(msg) = err {
            if let Some(id) = snap_id.as_deref() {
                snaps.discard(id);
            }
            return Err(msg.into());
        }
    }
    if code <= 1 {
        return Ok(HostedUiAttachOutcome {
            gui_session_id: sid,
            reattached: a.reattached,
            live_snapshot_id: snap_id,
            domain: dom,
            fresh_entry: a.fresh_entry,
            previous_gui_session_id: a.previous_gui_session_id,
        });
    }
    ui.take().into_iter().for_each(HostedUiDispatcher::detach);
    if matches!(code, 2 | 5 | 6) {
        snaps.discard_for_owner(a.pane_id.as_str(), &own);
    }
    if matches!(code, 2 | 6) {
        detach_if_alive(&a.conn, a.host_session_id);
    }
    Err(err_msg.unwrap_or_else(|| {
        match code {
            2 => "pty_host_ui_drain_overflow",
            3 => "pty_host_shutting_down",
            5 => "pty_host_disconnected",
            _ => "pty_host_attach_superseded",
        }
        .into()
    }))
}

pub(crate) fn try_reattach_existing(
    core: &Arc<HostedRuntimeCore>,
    pane_id: &PaneId,
    size: (u16, u16),
    scrollback_enabled: Option<bool>,
    ledger: Arc<ParserCreditLedger>,
    emit_fn: HostedUiEmitFn,
    snaps: &LiveAttachSnapshotStore,
) -> ReattachAttempt {
    try_reattach_existing_epoch(
        core,
        pane_id,
        size,
        scrollback_enabled,
        None,
        ledger,
        emit_fn,
        snaps,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn try_reattach_existing_epoch(
    core: &Arc<HostedRuntimeCore>,
    pane_id: &PaneId,
    size: (u16, u16),
    scrollback_enabled: Option<bool>,
    expected_epoch: Option<u64>,
    ledger: Arc<ParserCreditLedger>,
    emit_fn: HostedUiEmitFn,
    snaps: &LiveAttachSnapshotStore,
) -> ReattachAttempt {
    try_reattach_impl(
        core,
        pane_id,
        size,
        scrollback_enabled,
        expected_epoch,
        ledger,
        emit_fn,
        snaps,
        HOSTED_UI_CHANNEL_BOUND,
        &mut || {},
        &mut || {},
        false,
        || {},
    )
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn try_reattach_existing_with_hooks(
    core: &Arc<HostedRuntimeCore>,
    pane_id: &PaneId,
    size: (u16, u16),
    ledger: Arc<ParserCreditLedger>,
    emit_fn: HostedUiEmitFn,
    snaps: &LiveAttachSnapshotStore,
    ui_bound: usize,
    on_lock_peeked: &mut dyn FnMut(),
    on_post_ack: &mut dyn FnMut(),
    inject_spawn_fail: bool,
    before_finish: impl FnOnce(),
) -> ReattachAttempt {
    try_reattach_impl(
        core,
        pane_id,
        size,
        None,
        None,
        ledger,
        emit_fn,
        snaps,
        ui_bound,
        on_lock_peeked,
        on_post_ack,
        inject_spawn_fail,
        before_finish,
    )
}

#[allow(clippy::too_many_arguments)]
fn try_reattach_impl(
    core: &Arc<HostedRuntimeCore>,
    pane_id: &PaneId,
    (cols, rows): (u16, u16),
    scrollback_enabled: Option<bool>,
    expected_epoch: Option<u64>,
    ledger: Arc<ParserCreditLedger>,
    emit_fn: HostedUiEmitFn,
    snaps: &LiveAttachSnapshotStore,
    ui_bound: usize,
    on_lock_peeked: &mut dyn FnMut(),
    on_post_ack: &mut dyn FnMut(),
    inject_spawn_fail: bool,
    before_finish: impl FnOnce(),
) -> ReattachAttempt {
    let start_epoch = {
        let g = core.inner.lock();
        let Some(cur) = g.epoch_if_running() else {
            return ReattachAttempt::Error("pty_host_shutting_down".into());
        };
        if expected_epoch.is_some_and(|e| e != cur) {
            return ReattachAttempt::Error("pty_host_shutting_down".into());
        }
        cur
    };
    loop {
        let lock = {
            let g = core.inner.lock();
            if g.is_stopped_or_stale(start_epoch) {
                return ReattachAttempt::Error("pty_host_shutting_down".into());
            }
            match g.panes.get(pane_id) {
                Some(p) => Arc::clone(&p.ui_rpc_lock),
                None => return ReattachAttempt::FallthroughFresh,
            }
        };
        on_lock_peeked();
        let _rpc_guard = lock.lock();
        let (hid, hs, handles, gen, prev_sid, old_ui, old_tok, old_susp) = {
            let mut g = core.inner.lock();
            if g.is_stopped_or_stale(start_epoch) {
                return ReattachAttempt::Error("pty_host_shutting_down".into());
            }
            let Some(p) = g.panes.get_mut(pane_id) else {
                return ReattachAttempt::FallthroughFresh;
            };
            if !Arc::ptr_eq(&p.ui_rpc_lock, &lock) {
                continue;
            }
            let (old_ui, old_tok) = (p.ui.take(), p.ui_credit_active.take());
            p.ui_emit_fn = None;
            let _ = reset_pre_ui(p, true);
            let h: PaneSyncHandles = (
                p.master.clone(),
                Arc::clone(&p.history_entry),
                Arc::clone(&p.history_seq),
                Arc::clone(&p.agy_display),
            );
            let (hid, hs, gen) = (p.host_id.clone(), p.host_session_id.clone(), p.ui_gen);
            let old_susp = g.take_suspended_matching(core, pane_id, &hid, &hs);
            let prev = old_ui
                .as_ref()
                .map(|u| u.gui_session_id.clone())
                .or_else(|| old_susp.as_ref().map(|su| su.gui_session_id.clone()));
            if let Some(ref sid) = prev {
                g.gui_to_pane.remove(sid);
            }
            (hid, hs, h, gen, prev, old_ui, old_tok, old_susp)
        };
        old_ui.into_iter().for_each(HostedUiDispatcher::detach);
        if let Some(su) = old_susp {
            su.ledger.close_session(&su.gui_session_id);
        }
        if old_tok.is_some() {
            retire_credit_token(core, old_tok, &hid, &hs);
        }
        let own = owner_key(&hid, &hs);
        let fail = |det: Option<&Arc<HostConn>>, sync: Option<(u64, &[u8])>, msg: String| {
            let mut hseq = handles.2.lock();
            let (matched, ovf, pre) = {
                let mut g = core.inner.lock();
                g.exited_pre_ui.remove(&(hid.clone(), hs.clone()));
                g.panes
                    .get_mut(pane_id)
                    .filter(|p| p.host_id == hid && p.host_session_id == hs && p.ui_gen == gen)
                    .map(|p| (true, p.pre_ui_overflowed, reset_pre_ui(p, false)))
                    .unwrap_or((false, false, VecDeque::new()))
            };
            if matched {
                if let Some((s_seq, vt)) = sync {
                    sync_history(&handles.1, (cols, rows), vt);
                    *hseq = (*hseq).max(s_seq);
                }
                if ovf {
                    if let Some(max_s) = pre.iter().map(|(s, _)| *s).max() {
                        *hseq = (*hseq).max(max_s);
                    }
                } else if !pre.is_empty() {
                    replay_history(&handles.1, &mut hseq, &pre);
                }
            }
            drop(hseq);
            snaps.discard_for_owner(pane_id.as_str(), &own);
            if let Some(c) = det {
                detach_if_alive(c, hs.clone());
            }
            ReattachAttempt::Error(msg)
        };
        let Some(conn) = core.manager.conn_for_host(&hid) else {
            return fail(None, None, "pty_host_disconnected".into());
        };
        let on_session_gone = || {
            snaps.discard_for_owner(pane_id.as_str(), &own);
            cleanup_dead_pane_if_same(core, pane_id, &hid, &hs);
            core.manager.unregister_pane_if_match(pane_id, &hid, &hs);
            let (shutting_down, replaced) = {
                let mut g = core.inner.lock();
                let key = (hid.clone(), hs.clone());
                g.exited_pre_ui.remove(&key);
                if g.is_stopped_or_stale(start_epoch) {
                    (true, false)
                } else {
                    if !g.exited_sessions.contains(&key) {
                        g.exited_sessions.push_front(key);
                        while g.exited_sessions.len() > MAX_EXITED_CAP {
                            if let Some(ev) = g.exited_sessions.pop_back() {
                                g.exited_pre_ui.remove(&ev);
                            }
                        }
                    }
                    (false, g.panes.contains_key(pane_id))
                }
            };
            if shutting_down {
                ReattachAttempt::Error("pty_host_shutting_down".into())
            } else if replaced {
                ReattachAttempt::Error("pty_host_attach_superseded".into())
            } else {
                ReattachAttempt::FallthroughFresh
            }
        };
        if let Some(enabled) = scrollback_enabled {
            let sb = Req::SetScrollbackPersistence {
                host_session_id: hs.clone(),
                enabled,
            };
            match conn.rpc(&sb, DEFAULT_RPC_TIMEOUT) {
                Ok((Resp::Ok, _)) => {
                    if let Some(p) = core
                        .inner
                        .lock()
                        .panes
                        .get(pane_id)
                        .filter(|p| p.host_id == hid && p.host_session_id == hs)
                    {
                        p.scrollback_enabled
                            .store(enabled, std::sync::atomic::Ordering::SeqCst);
                    }
                }
                Ok((Resp::Error { code, .. }, _))
                    if matches!(code, ErrCode::NotFound | ErrCode::SessionClosed) =>
                {
                    return on_session_gone();
                }
                Ok((Resp::Error { code, .. }, _)) | Err(code) => {
                    let det = prev_sid.as_ref().map(|_| &conn);
                    return fail(
                        det,
                        None,
                        format!("pty_host_set_scrollback_failed:{code:?}"),
                    );
                }
                Ok(_) => {
                    let det = prev_sid.as_ref().map(|_| &conn);
                    return fail(det, None, "pty_host_set_scrollback_invalid_resp".into());
                }
            }
        }
        let req = Req::AttachUi {
            host_session_id: hs.clone(),
            cols,
            rows,
        };
        let (snap_seq, tail, vt, agy_st) = match conn.rpc(&req, DEFAULT_RPC_TIMEOUT) {
            Ok((
                Resp::AttachUiAck {
                    host_session_id: a,
                    snapshot_seq: s,
                    primary_scrollback_tail: t,
                    vt_state_snapshot: v,
                    agy_status: g,
                },
                _,
            )) if a == hs => (s, t, v, g),
            Ok((
                Resp::Error {
                    code: ErrCode::NotFound | ErrCode::SessionClosed,
                    ..
                },
                _,
            )) => return on_session_gone(),
            Ok((Resp::Error { code: c, .. }, _)) | Err(c) => {
                let det = (c == ErrCode::Timeout).then_some(&conn);
                return fail(det, None, format!("pty_host_attach_ui_failed:{c:?}"));
            }
            Ok(_) => return fail(Some(&conn), None, "pty_host_attach_ui_invalid_resp".into()),
        };
        on_post_ack();
        let snap_bytes = match compose_live_snapshot_bytes(&tail, &vt, MAX_LIVE_SNAPSHOT_BYTES) {
            Ok(b) => b,
            Err(e) => return fail(Some(&conn), Some((snap_seq, &vt)), e),
        };
        if inject_spawn_fail {
            return fail(
                Some(&conn),
                Some((snap_seq, &vt)),
                "hosted_ui_dispatcher_spawn_failed".into(),
            );
        }
        let ui = match HostedUiDispatcher::spawn_staged_with_bound(
            Uuid::new_v4().to_string(),
            snap_seq,
            ui_bound,
            ledger,
            Arc::clone(&emit_fn),
        ) {
            Ok(u) => u,
            Err(e) => return fail(Some(&conn), Some((snap_seq, &vt)), e),
        };
        before_finish();
        let args = UiInstallArgs {
            pane_id: pane_id.clone(),
            host_id: hid,
            host_session_id: hs,
            expected_gen: gen,
            snapshot_seq: snap_seq,
            size: (cols, rows),
            reattached: true,
            snap_bytes,
            vt_snap: vt,
            agy_status: agy_st,
            handles,
            fresh_entry: None,
            previous_gui_session_id: prev_sid,
            ui,
            emit_fn,
            conn,
        };
        return finish_ui_install_epoch(core, snaps, args, Some(start_epoch))
            .map_or_else(ReattachAttempt::Error, ReattachAttempt::Attached);
    }
}

#[cfg(test)]
#[path = "hosted_reattach_test.rs"]
mod tests;
