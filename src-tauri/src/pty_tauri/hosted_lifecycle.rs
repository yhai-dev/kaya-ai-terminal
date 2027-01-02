#![allow(dead_code)]
//! L5c4/L5c4b 契约核心：托管 PTY 单窗格与全运行时控制面（UI 静默解绑、显式关会话、锁外 resize、
//! 滚动日志开关同步、全量静默断连与可复用 fail-closed `shutdown_all`）。
//! 锁序：`PATH_LIFECYCLE_GATE` -> `ui_rpc_lock` -> `connect_gate` -> `history_seq` ->
//! `core.inner` / `manager.connect_lock` -> `manager.inner` / `ClientRegLock` / 叶锁。

use super::hosted::{
    unix_rt::{retire_credit_token, HostedPaneState, HostedRuntimeCore, HostedRuntimeInner},
    HostedCloseMode,
};
use super::hosted_attach::cleanup_dead_pane_if_same;
use super::hosted_reattach::{detach_if_alive, owner_key};
use super::hosted_reconcile::{
    has_pending_orphan_for_pane, reap_active_pane_orphan_epoch, reap_unattached_pane_orphan_epoch,
    reconcile_pending_orphans_epoch,
};
use super::hosted_scrollback::{
    clear_hosted_scrollback_delete_fences_for_host_under, fenced_host_ids_under,
    retire_hosted_scrollback,
};
use super::hosted_snapshot::LiveAttachSnapshotStore;
use super::hosted_ui::HostedUiDispatcher;
use crate::pty_host_client::conn::{load_live_manifest_strict, ClientRegLock, DEFAULT_RPC_TIMEOUT};
use kaya_core::pty::PaneWriteDomain;
use kaya_pty_protocol::{
    ControlRequest as Req, ControlResponse as Resp, HostId, HostSessionId, PaneId,
};
use parking_lot::Mutex;
use std::{
    collections::HashSet,
    sync::{atomic::Ordering::SeqCst, Arc},
    time::Duration,
};

type PaneLock = (PaneId, HostId, HostSessionId, Arc<Mutex<()>>);

fn same_pane(
    g: &HostedRuntimeInner,
    p: &HostedPaneState,
    hid: &HostId,
    hs: &HostSessionId,
    sid: Option<&str>,
) -> bool {
    (&p.host_id, &p.host_session_id) == (hid, hs)
        && sid.is_none_or(|s| {
            p.ui.as_ref().is_some_and(|u| u.gui_session_id == s)
                || g.suspended_matching(p)
                    .is_some_and(|su| su.gui_session_id == s)
        })
}

fn lookup_gui_locked(g: &HostedRuntimeInner, sid: &str) -> Option<PaneLock> {
    let (p, h, s) = g
        .gui_to_pane
        .get(sid)
        .map(|(p, h, s, _)| (p.clone(), h.clone(), s.clone()))
        .or_else(|| {
            g.suspended_ui
                .iter()
                .find(|(_, su)| su.gui_session_id == sid)
                .map(|(p, su)| (p.clone(), su.host_id.clone(), su.host_session_id.clone()))
        })?;
    let x = g.panes.get(&p)?;
    same_pane(g, x, &h, &s, None).then(|| (p, h, s, Arc::clone(&x.ui_rpc_lock)))
}

fn peek_gui_lock(core: &HostedRuntimeCore, sid: &str, drop_drain: bool) -> Option<PaneLock> {
    let mut g = core.inner.lock();
    let pruned = g.prune_finished_draining();
    let hit = (!g.is_stopping())
        .then(|| lookup_gui_locked(&g, sid))
        .flatten();
    let d = if hit.is_none() {
        g.gui_to_pane.remove(sid);
        drop_drain.then(|| g.draining.remove(sid)).flatten()
    } else {
        None
    };
    drop(g);
    drop((pruned, d));
    hit
}

/// 按 `gui_session_id` 静默解绑前端 UI（零 `"eof"`、不杀宿主进程），返回所属 `pane_id`。
pub(crate) fn detach_ui_by_gui_session_id(
    core: &Arc<HostedRuntimeCore>,
    gui_sid: &str,
    snaps: &LiveAttachSnapshotStore,
) -> Option<String> {
    loop {
        let (pid, hid, hs, lock) = peek_gui_lock(core, gui_sid, true)?;
        let _rpc_guard = lock.lock();
        let (old_ui, old_tok, old_susp, drain) = {
            let mut g = core.inner.lock();
            let sd = g.is_stopping();
            let ok = !sd
                && g.panes
                    .get(&pid)
                    .is_some_and(|p| same_pane(&g, p, &hid, &hs, Some(gui_sid)));
            match g.panes.get_mut(&pid) {
                Some(p) if !Arc::ptr_eq(&p.ui_rpc_lock, &lock) => continue,
                Some(p) if ok => {
                    let (u, t) = (p.ui.take(), p.ui_credit_active.take());
                    p.ui_emit_fn = None;
                    p.ui_gen = p.ui_gen.wrapping_add(1);
                    let su = g.take_suspended_matching(core, &pid, &hid, &hs);
                    g.gui_to_pane.remove(gui_sid);
                    (u, t, su, g.draining.remove(gui_sid))
                }
                _ => {
                    g.gui_to_pane.remove(gui_sid);
                    let d = g.draining.remove(gui_sid);
                    drop(g);
                    drop(d);
                    return None;
                }
            }
        };
        drop(drain);
        old_ui.into_iter().for_each(HostedUiDispatcher::detach);
        if let Some(su) = old_susp {
            su.ledger.close_session(&su.gui_session_id);
        }
        retire_credit_token(core, old_tok, &hid, &hs);
        let pane_str = pid.as_str().to_owned();
        snaps.discard_for_owner(&pane_str, &owner_key(&hid, &hs));
        if let Some(conn) = core.manager.conn_for_host(&hid) {
            detach_if_alive(&conn, hs);
        }
        return Some(pane_str);
    }
}

fn backend_matches(
    g: &HostedRuntimeInner,
    p: &HostedPaneState,
    dom: Option<&Arc<PaneWriteDomain>>,
) -> bool {
    p.ui.is_none()
        && g.suspended_matching(p).is_none()
        && !p.attaching_ui
        && dom.is_none_or(|d| Arc::ptr_eq(&p.domain, d))
}

/// 显式关闭托管会话（接受 `gui_session_id` 或 `pane_id`）：退场期间拒绝以保留后台终端；
/// 持 `ui_rpc_lock` 串行化防误杀新代次，先发布孤儿标记并释放 `fg_fd` 再发 `CloseSession`。
pub(crate) fn close_hosted_session(
    core: &Arc<HostedRuntimeCore>,
    target: &str,
    snaps: &LiveAttachSnapshotStore,
) -> bool {
    close_hosted_session_impl(core, target, snaps, HostedCloseMode::Any, &mut || {})
}

pub(crate) fn close_hosted_with_mode(
    core: &Arc<HostedRuntimeCore>,
    target: &str,
    mode: HostedCloseMode,
    snaps: &LiveAttachSnapshotStore,
) -> bool {
    close_hosted_session_impl(core, target, snaps, mode, &mut || {})
}

#[cfg(test)]
pub(crate) fn close_hosted_session_with_unattached_hook(
    core: &Arc<HostedRuntimeCore>,
    target: &str,
    snaps: &LiveAttachSnapshotStore,
    mut before_unattached: impl FnMut(),
) -> bool {
    close_hosted_session_impl(
        core,
        target,
        snaps,
        HostedCloseMode::Any,
        &mut before_unattached,
    )
}

fn close_hosted_session_impl(
    core: &Arc<HostedRuntimeCore>,
    target: &str,
    snaps: &LiveAttachSnapshotStore,
    mode: HostedCloseMode,
    before_unattached: &mut dyn FnMut(),
) -> bool {
    let Some(start_epoch) = core.inner.lock().epoch_if_running() else {
        return false;
    };
    loop {
        let step = {
            let mut g = core.inner.lock();
            let pruned = g.prune_finished_draining();
            if g.is_stopped_or_stale(start_epoch) {
                drop(g);
                drop(pruned);
                return false;
            }
            let by_gui_hit = (!matches!(mode, HostedCloseMode::BackendOnly(_)))
                .then(|| lookup_gui_locked(&g, target).map(|(p, h, s, l)| (p, h, s, l, true)))
                .flatten();
            let (hit, unattached_pid) = if by_gui_hit.is_some() {
                (by_gui_hit, None)
            } else if matches!(mode, HostedCloseMode::GuiOnly)
                || (matches!(mode, HostedCloseMode::GuiOrUnattached)
                    && g.draining.contains_key(target))
            {
                (None, None)
            } else {
                let pid = PaneId::parse(target).ok();
                let exp_dom = match &mode {
                    HostedCloseMode::BackendOnly(d) => d.as_ref(),
                    _ => None,
                };
                match pid.as_ref().and_then(|p| g.panes.get(p)) {
                    Some(x)
                        if matches!(mode, HostedCloseMode::Any)
                            || backend_matches(&g, x, exp_dom) =>
                    {
                        (
                            Some((
                                pid.unwrap(),
                                x.host_id.clone(),
                                x.host_session_id.clone(),
                                Arc::clone(&x.ui_rpc_lock),
                                false,
                            )),
                            None,
                        )
                    }
                    Some(_) => (None, None),
                    None => (None, exp_dom.is_none().then_some(pid).flatten()),
                }
            };
            let d = (hit.is_none() && !matches!(mode, HostedCloseMode::BackendOnly(_)))
                .then(|| {
                    g.gui_to_pane.remove(target);
                    g.draining.remove(target)
                })
                .flatten();
            drop(g);
            let had_d = d.is_some();
            drop((pruned, d));
            match hit {
                Some(v) => Ok(v),
                None if had_d => return true,
                None => Err(unattached_pid),
            }
        };
        let (pid, hid, hs, lock, by_gui) = match step {
            Ok(v) => v,
            Err(Some(pid)) => {
                if core.inner.lock().is_stopped_or_stale(start_epoch) {
                    return false;
                }
                before_unattached();
                if let Some((c, hs)) = core.manager.conn_for_pane(&pid) {
                    let Some(ok) = reap_unattached_pane_orphan_epoch(
                        core,
                        &pid,
                        c.host_id.clone(),
                        hs,
                        start_epoch,
                    ) else {
                        continue;
                    };
                    return ok || !core.inner.lock().is_stopped_or_stale(start_epoch);
                }
                if has_pending_orphan_for_pane(core, &pid) {
                    reconcile_pending_orphans_epoch(core, Some(start_epoch));
                    return !core.inner.lock().is_stopped_or_stale(start_epoch);
                }
                return false;
            }
            Err(None) => return false,
        };
        let _rpc_guard = lock.lock();
        let (matched, stale_drain) = {
            let mut g = core.inner.lock();
            if g.is_stopped_or_stale(start_epoch) {
                return false;
            }
            let sid = by_gui.then_some(target);
            match g.panes.get(&pid) {
                Some(p) if !Arc::ptr_eq(&p.ui_rpc_lock, &lock) => continue,
                None if !by_gui
                    && matches!(
                        mode,
                        HostedCloseMode::Any
                            | HostedCloseMode::GuiOrUnattached
                            | HostedCloseMode::BackendOnly(None)
                    ) =>
                {
                    continue
                }
                Some(p)
                    if same_pane(&g, p, &hid, &hs, sid)
                        && (by_gui
                            || match &mode {
                                HostedCloseMode::Any | HostedCloseMode::GuiOnly => true,
                                HostedCloseMode::BackendOnly(dom) => {
                                    backend_matches(&g, p, dom.as_ref())
                                }
                                HostedCloseMode::GuiOrUnattached => backend_matches(&g, p, None),
                            }) =>
                {
                    (true, by_gui.then(|| g.draining.remove(target)).flatten())
                }
                _ => {
                    if by_gui {
                        g.gui_to_pane.remove(target);
                    }
                    (false, by_gui.then(|| g.draining.remove(target)).flatten())
                }
            }
        };
        let had_drain = stale_drain.is_some();
        drop(stale_drain);
        if !matched {
            return had_drain;
        }
        snaps.discard_for_owner(pid.as_str(), &owner_key(&hid, &hs));
        let ok =
            reap_active_pane_orphan_epoch(core, Some(&pid), hid.clone(), hs.clone(), start_epoch);
        cleanup_dead_pane_if_same(core, &pid, &hid, &hs);
        core.manager.unregister_pane_if_match(&pid, &hid, &hs);
        return ok || !core.inner.lock().is_stopped_or_stale(start_epoch);
    }
}

/// 持窗格 `ui_rpc_lock`（锁外执行 `Resize` RPC）串行化调整尺寸，防陈旧 `gui_sid` 误发 `SIGWINCH`
/// 或并发乱序覆写 `HostPtyMaster` / `TerminalHistoryEntry`。
pub(crate) fn resize_hosted_pane(
    core: &Arc<HostedRuntimeCore>,
    gui_sid: &str,
    cols: u16,
    rows: u16,
) -> Result<bool, String> {
    let mut tried_reconnect = false;
    let mut tried_heal = false;
    loop {
        let Some((pid, hid, hs, lock)) = peek_gui_lock(core, gui_sid, false) else {
            return Ok(false);
        };
        if !tried_heal
            && core.suspended_count.load(SeqCst) > 0
            && core
                .inner
                .lock()
                .suspended_ui
                .get(&pid)
                .is_some_and(|su| su.gui_session_id == gui_sid)
        {
            tried_heal = true;
            super::hosted::unix_rt::heal_suspended_pane(core, &pid, false);
        }
        let rpc_guard = lock.lock();
        let snap = {
            let g = core.inner.lock();
            if g.is_stopping() {
                return Ok(false);
            }
            match g.panes.get(&pid) {
                Some(p) if !Arc::ptr_eq(&p.ui_rpc_lock, &lock) => continue,
                Some(p) if same_pane(&g, p, &hid, &hs, Some(gui_sid)) => Some((
                    Arc::clone(&p.alive),
                    p.master.clone(),
                    Arc::clone(&p.history_entry),
                    Arc::clone(&p.history_seq),
                )),
                _ => None,
            }
        };
        let Some((alive, master, hist, hist_seq)) = snap else {
            return Ok(false);
        };
        if !alive.load(SeqCst) {
            return Err("session is not alive".into());
        }
        let Some(conn) = core.manager.conn_for_host(&hid) else {
            drop(rpc_guard);
            if !tried_reconnect {
                tried_reconnect = true;
                if super::hosted::unix_rt::reconnect_live_host_and_reattach_ui(core, &hid).is_some()
                {
                    continue;
                }
            }
            return Err("pty_host_disconnected".into());
        };
        let req = Req::Resize {
            host_session_id: hs,
            cols,
            rows,
        };
        match conn.rpc(&req, DEFAULT_RPC_TIMEOUT) {
            Ok((Resp::Ok, _)) => {}
            Ok((Resp::Error { code, .. }, _)) => {
                return Err(format!("pty_host_resize_failed:{code:?}"))
            }
            Err(c) => return Err(format!("pty_host_resize_rpc:{c:?}")),
            Ok(_) => return Err("pty_host_resize_invalid_resp".into()),
        }
        master.update_cached_size(cols, rows);
        let _hseq = hist_seq.lock();
        let _ = hist
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .set_size(rows, cols);
        return Ok(true);
    }
}

/// 逐窗格持 `ui_rpc_lock`（锁外发 RPC）同步 `SetScrollbackPersistence`，串行化 `try_reattach` 与并发开关。
pub(crate) fn set_scrollback_persistence_all(core: &Arc<HostedRuntimeCore>, enabled: bool) {
    let targets: Vec<_> = {
        let g = core.inner.lock();
        if g.is_stopping() {
            return;
        }
        g.panes
            .values()
            .map(|p| {
                let (f, lk) = (
                    Arc::clone(&p.scrollback_enabled),
                    Arc::clone(&p.ui_rpc_lock),
                );
                (
                    p.pane_id.clone(),
                    p.host_id.clone(),
                    p.host_session_id.clone(),
                    f,
                    lk,
                )
            })
            .collect()
    };
    for (pid, hid, hs, flag, lock) in targets {
        let _rpc_guard = lock.lock();
        let same = {
            let g = core.inner.lock();
            !g.is_stopping()
                && g.panes.get(&pid).is_some_and(|p| {
                    same_pane(&g, p, &hid, &hs, None) && Arc::ptr_eq(&p.ui_rpc_lock, &lock)
                })
        };
        if !same {
            continue;
        }
        let Some(conn) = core.manager.conn_for_host(&hid) else {
            continue;
        };
        let req = Req::SetScrollbackPersistence {
            host_session_id: hs,
            enabled,
        };
        if matches!(conn.rpc(&req, DEFAULT_RPC_TIMEOUT), Ok((Resp::Ok, _))) {
            flag.store(enabled, SeqCst);
        }
    }
}

/// 正常退出 Kaya：静默断连所有宿主（保留全部后台终端进程继续运行）。
pub(crate) fn detach_all_clients(core: &Arc<HostedRuntimeCore>) {
    core.teardown_blocking();
}

struct ShutdownAllGuard<'a>(&'a Arc<HostedRuntimeCore>);
impl Drop for ShutdownAllGuard<'_> {
    fn drop(&mut self) {
        self.0.inner.lock().shutdown_all_active = false;
    }
}

/// 显式结束全部后台终端：经 `connect_gate` 与 `shutdown_all_active`/`shutdown_epoch` 串行隔离在途建连与附着，
/// 释放本地句柄并向全部存活/清单宿主下发 `ShutdownAll`；仅清理本配置目录下已确认停止宿主的删除围栏
/// （未确认停止的宿主保留围栏并回填孤儿表），结束后恢复可复用状态。
pub(crate) fn shutdown_all(
    core: &Arc<HostedRuntimeCore>,
    snaps: &LiveAttachSnapshotStore,
    timeout_ms: u64,
) -> u32 {
    let _cg = core.connect_gate.lock();
    let (panes, susp, drains, prev_orphans, prev_panes, mut prev_exited) = {
        let mut g = core.inner.lock();
        if g.shutting_down {
            return 0;
        }
        g.shutdown_all_active = true;
        g.shutdown_epoch = g.shutdown_epoch.wrapping_add(1);
        g.session_to_pane.clear();
        g.gui_to_pane.clear();
        g.boot_agents.clear();
        let prev_exited: HashSet<_> = std::mem::take(&mut g.exited_sessions).into_iter().collect();
        g.exited_pre_ui.clear();
        g.inflight_attaches
            .values_mut()
            .for_each(|(_, c)| *c = true);
        let susp = g.drain_suspended(core);
        (
            g.panes.drain().map(|(_, p)| p).collect::<Vec<_>>(),
            susp,
            g.draining.drain().map(|(_, h)| h).collect::<Vec<_>>(),
            std::mem::take(&mut g.pending_orphan_closes),
            std::mem::take(&mut g.pending_orphan_panes),
            prev_exited,
        )
    };
    let _sd_guard = ShutdownAllGuard(core);
    for s in susp {
        s.ledger.close_session(&s.gui_session_id);
    }
    drop(drains);
    let mut tracked: Vec<(HostId, HostSessionId, Option<PaneId>)> =
        Vec::with_capacity(panes.len() + prev_orphans.len());
    for mut p in panes {
        p.alive.store(false, SeqCst);
        p.ui.take().into_iter().for_each(HostedUiDispatcher::detach);
        retire_hosted_scrollback(&p.log_path, &p.owner_id);
        retire_credit_token(
            core,
            p.ui_credit_active.take(),
            &p.host_id,
            &p.host_session_id,
        );
        snaps.discard_for_owner(
            p.pane_id.as_str(),
            &owner_key(&p.host_id, &p.host_session_id),
        );
        drop(p.fg_fd);
        tracked.push((p.host_id, p.host_session_id, Some(p.pane_id)));
    }
    tracked.extend(prev_orphans.into_iter().map(|k| {
        let pid = prev_panes.get(&k).cloned();
        (k.0, k.1, pid)
    }));
    let (mut total, closed_hosts, unclosed) = core.manager.shutdown_all_hosts(timeout_ms);
    tracked.extend(unclosed);
    let mut cleared: HashSet<HostId> = closed_hosts.into_iter().collect();
    let mut candidates: HashSet<HostId> = tracked.iter().map(|(h, _, _)| h.clone()).collect();
    candidates.extend(fenced_host_ids_under(&core.paths.terminal_dir));
    if let Ok(_lk) = ClientRegLock::acquire(&core.paths.control_dir) {
        if let Ok(m) = load_live_manifest_strict(&core.paths.control_dir) {
            candidates.extend(m.hosts.into_iter().map(|h| h.host_id));
        }
    }
    let wait = Duration::from_millis(timeout_ms.clamp(500, 10_000) + 1_000);
    let req = Req::ShutdownAll { timeout_ms };
    for hid in candidates {
        if cleared.contains(&hid) {
            continue;
        }
        match core.manager.dial_manifest_host(&hid) {
            Ok(None) => {
                cleared.insert(hid);
            }
            Ok(Some(c)) => {
                if let Ok((Resp::ShutdownAck { closed_sessions }, _)) = c.rpc(&req, wait) {
                    total = total.saturating_add(closed_sessions);
                    cleared.insert(hid);
                } else {
                    tracked.extend(c.initial_sessions.iter().filter(|s| s.alive).map(|s| {
                        (
                            c.host_id.clone(),
                            s.host_session_id.clone(),
                            Some(s.pane_id.clone()),
                        )
                    }));
                }
                c.close_client();
            }
            Err(_) => {}
        }
    }
    for hid in &cleared {
        clear_hosted_scrollback_delete_fences_for_host_under(&core.paths.terminal_dir, hid);
    }
    {
        let mut g = core.inner.lock();
        prev_exited.extend(g.exited_sessions.drain(..));
        g.exited_pre_ui.clear();
        g.pending_orphan_closes
            .retain(|(h, _)| !cleared.contains(h));
        g.pending_orphan_panes
            .retain(|(h, _), _| !cleared.contains(h));
        if !g.shutting_down {
            for hid in &cleared {
                g.record_cleared_host(hid.clone());
            }
            for (hid, hs, pid) in tracked {
                let k = (hid, hs);
                if !cleared.contains(&k.0) && !prev_exited.contains(&k) {
                    g.pending_orphan_closes.insert(k.clone());
                    if let Some(p) = pid {
                        g.pending_orphan_panes.insert(k, p);
                    }
                }
            }
        }
        g.shutdown_all_active = false;
    }
    total
}

#[cfg(test)]
#[path = "hosted_lifecycle_test.rs"]
mod tests;
