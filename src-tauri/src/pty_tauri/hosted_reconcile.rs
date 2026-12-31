#![allow(dead_code)]
//! L5c3d2 契约核心：退场串行化连接准入（`connect_gate`）与跨断连孤儿会话闭环清理。
//! 锁序：`connect_gate` -> `core.inner` / `manager.connect_lock` -> `manager.inner`。

use super::hosted::unix_rt::HostedRuntimeCore;
use super::hosted_attach::cleanup_dead_pane_if_same;
use crate::pty_host_client::conn::{HostConn, DEFAULT_RPC_TIMEOUT};
use kaya_pty_protocol::{
    ControlRequest as Req, ControlResponse as Resp, HostErrorCode as ErrCode, HostId,
    HostSessionId, PaneId, SessionSummary,
};
use std::{os::fd::OwnedFd, sync::Arc};

const MAX_EXITED_CAP: usize = 4096;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PrimaryConnectErr {
    ShuttingDown,
    Unavailable(String),
}

pub(crate) fn close_session_ack_ok(r: &Result<(Resp, Option<OwnedFd>), ErrCode>) -> bool {
    matches!(
        r,
        Ok((Resp::Ok, _))
            | Ok((
                Resp::Error {
                    code: ErrCode::NotFound | ErrCode::SessionClosed,
                    ..
                },
                _,
            ))
    )
}

fn try_close_on_host(
    core: &Arc<HostedRuntimeCore>,
    hid: &HostId,
    hs: &HostSessionId,
    allow_sd: bool,
    expected_epoch: Option<u64>,
) -> bool {
    let req = Req::CloseSession {
        host_session_id: hs.clone(),
    };
    let cg_guard = (!allow_sd).then(|| core.connect_gate.lock());
    {
        let g = core.inner.lock();
        let stale = expected_epoch.map_or(g.is_stopping(), |ep| g.is_stopped_or_stale(ep));
        if !allow_sd && stale {
            return false;
        }
        if g.cleared_hosts.contains(hid) {
            return true;
        }
    }
    if let Some(c) = core.manager.conn_for_host(hid) {
        let r = c.rpc(&req, DEFAULT_RPC_TIMEOUT);
        if close_session_ack_ok(&r) {
            return true;
        }
        if c.is_alive() {
            return false;
        }
    }
    // 临时回拨与 teardown_blocking 共享 connect_gate 串行化：退场期间禁止发起新回拨，
    // 已发起的临时连接必须在释放 connect_gate 前关闭，确保 teardown 返回后零遗留连接。
    let _cg = cg_guard.unwrap_or_else(|| core.connect_gate.lock());
    {
        let g = core.inner.lock();
        let stale = expected_epoch.map_or(g.is_stopping(), |ep| g.is_stopped_or_stale(ep));
        if !allow_sd && stale {
            return false;
        }
        if g.cleared_hosts.contains(hid) {
            return true;
        }
        if stale {
            return false;
        }
    }
    match core.manager.dial_manifest_host(hid) {
        Ok(None) => true,
        Ok(Some(c)) => {
            let ok = close_session_ack_ok(&c.rpc(&req, DEFAULT_RPC_TIMEOUT));
            c.close_client();
            ok
        }
        Err(_) => false,
    }
}

fn cancel_inflight_locked(
    g: &mut super::hosted::unix_rt::HostedRuntimeInner,
    k: &(HostId, HostSessionId),
) {
    for (ik, cancelled) in g.inflight_attaches.values_mut() {
        if ik == k {
            *cancelled = true;
        }
    }
}

fn cleanup_committed_if_any(core: &Arc<HostedRuntimeCore>, k: &(HostId, HostSessionId)) {
    let pid = core.inner.lock().session_to_pane.get(k).cloned();
    if let Some(pid) = pid {
        cleanup_dead_pane_if_same(core, &pid, &k.0, &k.1);
    }
}

fn finish_orphan_closed(core: &Arc<HostedRuntimeCore>, k: (HostId, HostSessionId)) {
    let committed_pid = {
        let mut g = core.inner.lock();
        g.pending_orphan_closes.remove(&k);
        g.pending_orphan_panes.remove(&k);
        g.exited_pre_ui.remove(&k);
        cancel_inflight_locked(&mut g, &k);
        if !g.is_stopping() && !g.cleared_hosts.contains(&k.0) && !g.exited_sessions.contains(&k) {
            g.exited_sessions.push_front(k.clone());
            while g.exited_sessions.len() > MAX_EXITED_CAP {
                if let Some(ev) = g.exited_sessions.pop_back() {
                    g.exited_pre_ui.remove(&ev);
                }
            }
        }
        g.session_to_pane.get(&k).cloned()
    };
    if let Some(pid) = committed_pid {
        cleanup_dead_pane_if_same(core, &pid, &k.0, &k.1);
    }
    core.manager.unregister_session_if_match(&k.0, &k.1);
}

pub(crate) fn has_pending_orphan_for_pane(core: &HostedRuntimeCore, pid: &PaneId) -> bool {
    let g = core.inner.lock();
    g.pending_orphan_panes
        .iter()
        .any(|(k, p)| p == pid && g.pending_orphan_closes.contains(k))
}

/// 若运行时已退场/跨代/宿主已清除返回 `true`，否则将 `k` 写入有界墓碑并返回 `false`。
pub(crate) fn record_exited_or_shutting_down(
    core: &HostedRuntimeCore,
    k: (HostId, HostSessionId),
) -> bool {
    record_exited_or_stale(core, k, None)
}

pub(crate) fn record_exited_or_stale(
    core: &HostedRuntimeCore,
    k: (HostId, HostSessionId),
    expected_epoch: Option<u64>,
) -> bool {
    let mut g = core.inner.lock();
    g.exited_pre_ui.remove(&k);
    let eff = expected_epoch.unwrap_or(g.shutdown_epoch);
    if g.is_stopped_or_stale(eff) || g.cleared_hosts.contains(&k.0) {
        return true;
    }
    if !g.exited_sessions.contains(&k) {
        g.exited_sessions.push_front(k);
        while g.exited_sessions.len() > MAX_EXITED_CAP {
            if let Some(ev) = g.exited_sessions.pop_back() {
                g.exited_pre_ui.remove(&ev);
            }
        }
    }
    false
}

/// 过滤被孤儿/已退出集合拦截的重连发现，并在锁外精确摘除其 manager 路由（不触碰替代代次）。
pub(crate) fn filter_blocked_discoveries(
    core: &Arc<HostedRuntimeCore>,
    list: Vec<(HostId, SessionSummary)>,
) -> Vec<(HostId, SessionSummary)> {
    let (mut keep, mut drop_keys) = (Vec::with_capacity(list.len()), Vec::new());
    {
        let mut g = core.inner.lock();
        for (hid, s) in list {
            let key = (hid.clone(), s.host_session_id.clone());
            if g.pending_orphan_closes.contains(&key) {
                g.pending_orphan_panes
                    .entry(key.clone())
                    .or_insert_with(|| s.pane_id.clone());
                drop_keys.push(key);
            } else if g.exited_sessions.contains(&key) {
                drop_keys.push(key);
            } else {
                keep.push((hid, s));
            }
        }
    }
    for (hid, hs) in drop_keys {
        core.manager.unregister_session_if_match(&hid, &hs);
    }
    keep
}

/// 跨断连孤儿清理：先发布 `(hid, hs)` 孤儿标记并取消在途 `AttachBackend` / 清理已提交窗格，
/// 再摘除 manager 路由并发送 `CloseSession { hs }`；确认关闭后写入墓碑。
pub(crate) fn reap_or_enqueue_orphan(
    core: &Arc<HostedRuntimeCore>,
    hid: HostId,
    hs: HostSessionId,
) -> bool {
    reap_or_enqueue_pane_orphan(core, None, hid, hs)
}

pub(crate) fn reap_or_enqueue_pane_orphan(
    core: &Arc<HostedRuntimeCore>,
    pane_id: Option<&PaneId>,
    hid: HostId,
    hs: HostSessionId,
) -> bool {
    reap_pane_opt(core, pane_id, hid, hs, true, None, false).unwrap_or(false)
}

pub(crate) fn reap_active_pane_orphan_epoch(
    core: &Arc<HostedRuntimeCore>,
    pane_id: Option<&PaneId>,
    hid: HostId,
    hs: HostSessionId,
    expected_epoch: u64,
) -> bool {
    reap_pane_opt(core, pane_id, hid, hs, false, Some(expected_epoch), false).unwrap_or(false)
}

/// 清理尚未提交到 `core.inner.panes` 的活跃路由：若跨 epoch 则立即中止（`Some(false)`），
/// 若同 epoch 内该窗格已提交进 `g.panes` 则返回 `None` 交由调用方回环持 `ui_rpc_lock` 串行化。
pub(crate) fn reap_unattached_pane_orphan_epoch(
    core: &Arc<HostedRuntimeCore>,
    pane_id: &PaneId,
    hid: HostId,
    hs: HostSessionId,
    expected_epoch: u64,
) -> Option<bool> {
    reap_pane_opt(
        core,
        Some(pane_id),
        hid,
        hs,
        false,
        Some(expected_epoch),
        true,
    )
}

fn reap_pane_opt(
    core: &Arc<HostedRuntimeCore>,
    pane_id: Option<&PaneId>,
    hid: HostId,
    hs: HostSessionId,
    allow_sd: bool,
    expected_epoch: Option<u64>,
    require_unattached: bool,
) -> Option<bool> {
    let k = (hid.clone(), hs.clone());
    let (committed_pid, already_cleared) = {
        let mut g = core.inner.lock();
        let stale = expected_epoch.map_or(g.is_stopping(), |ep| g.is_stopped_or_stale(ep));
        if !allow_sd && stale {
            return Some(false);
        }
        if require_unattached && pane_id.is_some_and(|p| g.panes.contains_key(p)) {
            return None;
        }
        if g.cleared_hosts.contains(&hid) {
            let pid = g.session_to_pane.get(&k).cloned();
            g.pending_orphan_closes.remove(&k);
            g.pending_orphan_panes.remove(&k);
            g.exited_pre_ui.remove(&k);
            cancel_inflight_locked(&mut g, &k);
            (pid, true)
        } else {
            let pid = g.session_to_pane.get(&k).cloned();
            if !g.shutting_down {
                g.pending_orphan_closes.insert(k.clone());
                if let Some(p) = pane_id.cloned().or_else(|| pid.clone()) {
                    g.pending_orphan_panes.insert(k.clone(), p);
                }
            }
            cancel_inflight_locked(&mut g, &k);
            (pid, false)
        }
    };
    if let Some(pid) = committed_pid {
        cleanup_dead_pane_if_same(core, &pid, &hid, &hs);
    }
    core.manager.unregister_session_if_match(&hid, &hs);
    if already_cleared {
        return Some(true);
    }
    let ok = try_close_on_host(core, &hid, &hs, allow_sd, expected_epoch);
    if ok {
        finish_orphan_closed(core, k);
    } else {
        cleanup_committed_if_any(core, &k);
    }
    Some(ok)
}

pub(crate) fn reconcile_pending_orphans(core: &Arc<HostedRuntimeCore>) {
    reconcile_pending_orphans_epoch(core, None);
}

pub(crate) fn reconcile_pending_orphans_epoch(
    core: &Arc<HostedRuntimeCore>,
    expected_epoch: Option<u64>,
) {
    let (start_epoch, items): (u64, Vec<_>) = {
        let g = core.inner.lock();
        let Some(ep) = g.epoch_if_running() else {
            return;
        };
        if expected_epoch.is_some_and(|e| e != ep) {
            return;
        }
        (ep, g.pending_orphan_closes.iter().cloned().collect())
    };
    for (hid, hs) in items {
        if core.inner.lock().is_stopped_or_stale(start_epoch) {
            break;
        }
        if try_close_on_host(core, &hid, &hs, false, Some(start_epoch)) {
            finish_orphan_closed(core, (hid, hs));
        }
    }
}

/// 与 `teardown_blocking` / `shutdown_all` 串行化获取主宿主连接并验证入口 `shutdown_epoch`。
pub(crate) fn ensure_primary_serialized(
    core: &Arc<HostedRuntimeCore>,
    before_connect: impl FnOnce(),
) -> Result<Arc<HostConn>, PrimaryConnectErr> {
    ensure_primary_with_epoch(core, None, before_connect).map(|(c, _)| c)
}

pub(crate) fn ensure_primary_with_epoch(
    core: &Arc<HostedRuntimeCore>,
    expected_epoch: Option<u64>,
    before_connect: impl FnOnce(),
) -> Result<(Arc<HostConn>, u64), PrimaryConnectErr> {
    let start_epoch = {
        let g = core.inner.lock();
        let Some(cur) = g.epoch_if_running() else {
            return Err(PrimaryConnectErr::ShuttingDown);
        };
        if expected_epoch.is_some_and(|e| e != cur) {
            return Err(PrimaryConnectErr::ShuttingDown);
        }
        cur
    };
    reconcile_pending_orphans(core);
    if core.inner.lock().is_stopped_or_stale(start_epoch) {
        return Err(PrimaryConnectErr::ShuttingDown);
    }
    if let Ok(c) = core.manager.primary_conn() {
        return if core.inner.lock().is_stopped_or_stale(start_epoch) {
            Err(PrimaryConnectErr::ShuttingDown)
        } else {
            Ok((c, start_epoch))
        };
    }
    before_connect();
    let _cg = core.connect_gate.lock();
    if core.inner.lock().is_stopped_or_stale(start_epoch) {
        return Err(PrimaryConnectErr::ShuttingDown);
    }
    if let Ok(c) = core.manager.primary_conn() {
        return Ok((c, start_epoch));
    }
    let res = core.manager.connect_existing_and_ensure_primary_tagged();
    let abort_if_stale = || {
        let (stop, sd) = {
            let g = core.inner.lock();
            (g.is_stopped_or_stale(start_epoch), g.shutting_down)
        };
        if stop && sd {
            core.manager.detach_all_clients();
        }
        stop
    };
    let err = match res {
        Ok(list) => {
            if abort_if_stale() {
                return Err(PrimaryConnectErr::ShuttingDown);
            }
            let keep = filter_blocked_discoveries(core, list);
            if !keep.is_empty() {
                core.manager.restore_pending(keep);
            }
            core.inner.lock().last_error = None;
            match core.manager.primary_conn() {
                Ok(c) => {
                    if abort_if_stale() {
                        return Err(PrimaryConnectErr::ShuttingDown);
                    }
                    return Ok((c, start_epoch));
                }
                Err(c) => format!("pty_host_primary_unavailable:{c:?}"),
            }
        }
        Err(c) => format!("pty_host_connect_failed:{c:?}"),
    };
    let mut g = core.inner.lock();
    if g.is_stopped_or_stale(start_epoch) {
        let sd = g.shutting_down;
        drop(g);
        if sd {
            core.manager.detach_all_clients();
        }
        return Err(PrimaryConnectErr::ShuttingDown);
    }
    g.last_error = Some(err.clone());
    Err(PrimaryConnectErr::Unavailable(err))
}

#[cfg(test)]
#[path = "hosted_reconcile_test.rs"]
mod tests;
