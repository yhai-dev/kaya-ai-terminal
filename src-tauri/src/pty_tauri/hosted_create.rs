#![allow(dead_code)]
//! L5c3f 契约核心：托管 PTY 创建与热接回统一编排（`try_create_or_attach_hosted`）。
//! 锁序：`PATH_LIFECYCLE_GATE` -> `ui_rpc_lock` -> `connect_gate` -> `history_seq` ->
//! `core.inner` / `manager.connect_lock` -> `manager.inner` / 叶锁（`ACTIVE` / `snaps.entries` / `UiActivationGate`）。

use super::hosted::{
    unix_rt::{HostedRuntimeCore, HostedRuntimeInner},
    HostedCreateOutcome as Out, HostedCreateParams, HostedUiAttachOutcome, ZdotdirCleanupGuard,
};
use super::{
    hosted_attach::*, hosted_reattach::*, hosted_reconcile::*, hosted_scrollback::*,
    hosted_snapshot::*, hosted_ui::*,
};
use crate::pty_host_client::conn::{HostConn, DEFAULT_RPC_TIMEOUT};
use kaya_core::pty::parser_credit::ParserCreditLedger;
use kaya_pty_protocol::{ControlRequest as Req, ControlResponse as Resp, HostErrorCode as ErrC, *};
use std::sync::Arc;
use uuid::Uuid;

#[cfg(test)]
pub(crate) const HOOK_AFTER_CREATE: u8 = 1;
#[cfg(test)]
pub(crate) const HOOK_BEFORE_ATTACH: u8 = 2;
#[cfg(test)]
pub(crate) const HOOK_BEFORE_FINISH: u8 = 3;
pub(crate) type CreateTestHook<'a> = (usize, &'a mut dyn FnMut(u8, &HostId, &HostSessionId));

fn same_live(c: &HostedRuntimeCore, p: &PaneId, h: &HostId, s: &HostSessionId) -> bool {
    c.inner
        .lock()
        .panes
        .get(p)
        .is_some_and(|x| (&x.host_id, &x.host_session_id) == (h, s))
}
fn gate_err(g: &HostedRuntimeInner, p: &PaneId) -> Option<&'static str> {
    if g.is_stopping() {
        Some("pty_host_shutting_down")
    } else if g.panes.contains_key(p) {
        Some("pty_host_pane_already_exists")
    } else {
        None
    }
}
fn reap_err(c: &Arc<HostedRuntimeCore>, p: &PaneId, h: HostId, s: HostSessionId, m: String) -> Out {
    reap_or_enqueue_pane_orphan(c, Some(p), h, s);
    Out::Error(m)
}
fn check_route(core: &HostedRuntimeCore, pid: &PaneId) -> Result<(), Out> {
    while let Some((c, hs)) = core.manager.conn_for_pane(pid) {
        let k = (c.host_id.clone(), hs);
        let (orp, ex) = {
            let mut g = core.inner.lock();
            let o = g.pending_orphan_closes.contains(&k);
            if o {
                g.pending_orphan_panes
                    .entry(k.clone())
                    .or_insert_with(|| pid.clone());
            }
            (o, g.exited_sessions.contains(&k))
        };
        if !orp && !ex {
            return Err(Out::Error("pty_host_pane_pending_backend_attach".into()));
        }
        core.manager.unregister_session_if_match(&k.0, &k.1);
        if orp {
            return Err(Out::Error("pty_host_orphan_cleanup_pending".into()));
        }
    }
    if has_pending_orphan_for_pane(core, pid) {
        return Err(Out::Error("pty_host_orphan_cleanup_pending".into()));
    }
    Ok(())
}
fn admit_fresh(
    core: &Arc<HostedRuntimeCore>,
    pid: &PaneId,
    sz: (u16, u16),
    sb: bool,
    led: &Arc<ParserCreditLedger>,
    emit: &HostedUiEmitFn,
    snaps: &LiveAttachSnapshotStore,
) -> Result<(HostedScrollbackPathGuard, Arc<HostConn>, u64), Out> {
    let start_epoch = core
        .inner
        .lock()
        .epoch_if_running()
        .ok_or_else(|| Out::Error("pty_host_shutting_down".into()))?;
    let log = core
        .paths
        .terminal_dir
        .join(format!("{}.log", pid.as_str()));
    for attempt in 0..2 {
        match try_reattach_existing_epoch(
            core,
            pid,
            sz,
            Some(sb),
            Some(start_epoch),
            Arc::clone(led),
            Arc::clone(emit),
            snaps,
        ) {
            ReattachAttempt::Attached(o) => return Err(Out::Attached(o)),
            ReattachAttempt::Error(e) => return Err(Out::Error(e)),
            ReattachAttempt::FallthroughFresh => {}
        }
        // [B1] 先持路径围栏再接入主宿主：被围栏路径即使主宿主不可用也严禁降级进程内。
        let guard = try_lock_hosted_scrollback_path(&log).map_err(Out::Error)?;
        {
            let g = core.inner.lock();
            if g.is_stopped_or_stale(start_epoch) {
                return Err(Out::Error("pty_host_shutting_down".into()));
            }
            if let Some(e) = gate_err(&g, pid) {
                if attempt == 0 && e == "pty_host_pane_already_exists" {
                    drop((g, guard));
                    continue;
                }
                return Err(Out::Error(e.into()));
            }
        }
        // [B2]/[B5] 经 connect_gate 接入主宿主；manager 仍持存活路由或未闭环孤儿则拒建/拒降级。
        let res = ensure_primary_with_epoch(core, Some(start_epoch), || {});
        if matches!(res, Err(PrimaryConnectErr::ShuttingDown)) {
            return Err(Out::Error("pty_host_shutting_down".into()));
        }
        check_route(core, pid)?;
        if core.inner.lock().is_stopped_or_stale(start_epoch) {
            return Err(Out::Error("pty_host_shutting_down".into()));
        }
        let Ok((conn, epoch)) = res else {
            return Err(Out::FallbackInProcess);
        };
        let g = core.inner.lock();
        if g.is_stopped_or_stale(epoch) {
            return Err(Out::Error("pty_host_shutting_down".into()));
        }
        if let Some(e) = gate_err(&g, pid) {
            return Err(Out::Error(e.into()));
        }
        return Ok((guard, conn, epoch));
    }
    Err(Out::Error("pty_host_pane_already_exists".into()))
}

pub(crate) fn try_create_or_attach_hosted(
    core: &Arc<HostedRuntimeCore>,
    pid: PaneId,
    p: HostedCreateParams,
    led: Arc<ParserCreditLedger>,
    emit: HostedUiEmitFn,
    snaps: &LiveAttachSnapshotStore,
    mut cfg: Option<CreateTestHook<'_>>,
) -> Out {
    let mut zdot_guard = ZdotdirCleanupGuard::from_opt(p.zdotdir_path.as_deref());
    let (cols, rows, sb) = (p.cols, p.rows, p.scrollback_enabled);
    let (path_guard, conn, epoch) =
        match admit_fresh(core, &pid, (cols, rows), sb, &led, &emit, snaps) {
            Ok(v) => v,
            Err(out) => return out,
        };
    // [B4] 客户端预生成幂等 host_session_id：CreateSessionAck 丢失时可跨断连清理并触发 retired_ids。
    let Ok(hs) = HostSessionId::parse(&format!("hs-{}", Uuid::new_v4().simple())) else {
        return Out::Error("invalid_host_session_id".into());
    };
    let hid = conn.host_id.clone();
    let req = Req::CreateSession {
        pane_id: pid.clone(),
        host_session_id: Some(hs.clone()),
        shell: p.shell,
        args: p.args,
        cwd: p.cwd,
        env: p.env,
        zdotdir_path: p.zdotdir_path,
        cols,
        rows,
        scrollback_enabled: sb,
    };
    let (shell_pid, maybe_fd) = match conn.rpc(&req, DEFAULT_RPC_TIMEOUT) {
        Ok((
            Resp::CreateSessionAck {
                host_session_id: a,
                shell_pid,
                ..
            },
            fd,
        )) if a == hs => {
            zdot_guard.disarm();
            (shell_pid, fd)
        }
        Ok((Resp::Error { code, .. }, _)) => {
            return Out::Error(format!("pty_host_create_failed:{code:?}"))
        }
        other => {
            let (msg, extra_reaped) = match other {
                Ok((
                    Resp::CreateSessionAck {
                        host_session_id: a, ..
                    },
                    fd,
                )) => {
                    drop(fd);
                    let ok_a = reap_or_enqueue_pane_orphan(core, Some(&pid), hid.clone(), a);
                    ("pty_host_create_session_id_mismatch".into(), ok_a)
                }
                Err(c) => (format!("pty_host_create_failed:{c:?}"), true),
                Ok((_, fd)) => {
                    drop(fd);
                    ("pty_host_create_invalid_resp".into(), true)
                }
            };
            let ok_hs = reap_or_enqueue_pane_orphan(core, Some(&pid), hid, hs);
            if !(extra_reaped && ok_hs) {
                zdot_guard.disarm();
            }
            return Out::Error(msg);
        }
    };
    let _ = cfg.as_mut().map(|(_, h)| h(1, &hid, &hs));
    let (ps, fresh_entry) = build_pane_resources(
        core,
        PaneBuildSpec {
            pane_id: pid.clone(),
            host_id: hid.clone(),
            hs: hs.clone(),
            shell_pid,
            cols,
            rows,
            scrollback_enabled: sb,
            attaching_ui: true,
            has_alt_screen: false,
            maybe_fd,
            screen_seed: "",
            agy_status: None,
            detected_agent_id: None,
        },
    );
    let (ui_rpc_lock, expected_gen) = (Arc::clone(&ps.ui_rpc_lock), ps.ui_gen);
    let _rpc_guard = ui_rpc_lock.lock();
    let (log_c, oid, key) = (
        ps.log_path.clone(),
        ps.owner_id.clone(),
        (hid.clone(), hs.clone()),
    );
    let handles: PaneSyncHandles = (
        ps.master.clone(),
        Arc::clone(&ps.history_entry),
        Arc::clone(&ps.history_seq),
        Arc::clone(&ps.agy_display),
    );
    let mut pane_slot = Some(ps);
    let commit_err = {
        let mut g = core.inner.lock();
        if g.is_stopped_or_stale(epoch) {
            Some(("pty_host_shutting_down", true))
        } else if let Some(e) = gate_err(&g, &pid) {
            Some((e, true))
        } else if g.exited_sessions.contains(&key) {
            g.exited_pre_ui.remove(&key);
            Some(("pty_host_session_exited_during_create", false))
        } else if !conn.is_alive() {
            Some(("pty_host_disconnected", true))
        } else {
            g.cleared_hosts.retain(|h| h != &hid);
            let m = Arc::clone(&core.manager);
            register_hosted_scrollback(log_c, oid, pid.clone(), hid.clone(), hs.clone(), m);
            g.session_to_pane.insert(key.clone(), pid.clone());
            g.panes.insert(pid.clone(), pane_slot.take().unwrap());
            None
        }
    };
    if let Some((msg, reap)) = commit_err {
        drop((pane_slot, fresh_entry));
        return if reap {
            reap_err(core, &pid, hid, hs, msg.into())
        } else {
            Out::Error(msg.into())
        };
    }
    core.manager
        .register_pane(pid.clone(), hid.clone(), hs.clone());
    if !same_live(core, &pid, &hid, &hs) {
        core.manager.unregister_pane_if_match(&pid, &hid, &hs);
    }
    drop(path_guard);
    let _ = cfg.as_mut().map(|(_, h)| h(2, &hid, &hs));

    let mut fresh_slot = Some(fresh_entry);
    let install: Result<HostedUiAttachOutcome, (bool, String)> = (|| {
        let bound = cfg.as_ref().map_or(HOSTED_UI_CHANNEL_BOUND, |c| c.0);
        let req = Req::AttachUi {
            host_session_id: hs.clone(),
            cols,
            rows,
        };
        let (s, t, v, agy) = match conn.rpc(&req, DEFAULT_RPC_TIMEOUT) {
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
            Ok((Resp::Error { code: c, .. }, _))
                if matches!(c, ErrC::NotFound | ErrC::SessionClosed) =>
            {
                let m = if record_exited_or_stale(core, key.clone(), Some(epoch)) {
                    "pty_host_shutting_down"
                } else {
                    "pty_host_session_exited_during_create"
                };
                return Err((false, m.into()));
            }
            Ok((Resp::Error { code: c, .. }, _)) | Err(c) => {
                return Err((true, format!("pty_host_attach_ui_failed:{c:?}")))
            }
            Ok(_) => return Err((true, "pty_host_attach_ui_invalid_resp".into())),
        };
        let comp = compose_live_snapshot_bytes(&t, &v, snaps.max_bytes()).map_err(|e| (true, e))?;
        let snap_bytes = if s > 0 { comp } else { Vec::new() };
        let ui = HostedUiDispatcher::spawn_staged_with_bound(
            Uuid::new_v4().to_string(),
            s,
            bound,
            led,
            Arc::clone(&emit),
        )
        .map_err(|e| (true, e))?;
        if !snap_bytes.is_empty() && !push_initial_snapshot_chunks(&ui, &snap_bytes) {
            ui.detach();
            return Err((true, "pty_host_ui_drain_overflow".into()));
        }
        let _ = cfg.as_mut().map(|(_, h)| h(3, &hid, &hs));
        let args = UiInstallArgs {
            pane_id: pid.clone(),
            host_id: hid.clone(),
            host_session_id: hs.clone(),
            expected_gen,
            snapshot_seq: s,
            size: (cols, rows),
            reattached: false,
            snap_bytes,
            vt_snap: v,
            agy_status: agy,
            handles,
            fresh_entry: fresh_slot.take(),
            previous_gui_session_id: None,
            ui,
            emit_fn: emit,
            conn,
        };
        finish_ui_install_epoch(core, snaps, args, Some(epoch)).map_err(|e| {
            (
                !(!same_live(core, &pid, &hid, &hs)
                    && core.inner.lock().exited_sessions.contains(&key)),
                e,
            )
        })
    })();
    match install {
        Ok(out) => {
            if !same_live(core, &pid, &hid, &hs) {
                core.manager.unregister_pane_if_match(&pid, &hid, &hs);
            }
            Out::Attached(out)
        }
        Err((reap, msg)) => {
            snaps.discard_for_owner(pid.as_str(), &owner_key(&hid, &hs));
            drop(fresh_slot);
            if reap {
                reap_or_enqueue_pane_orphan(core, Some(&pid), hid.clone(), hs.clone());
            }
            cleanup_dead_pane_if_same(core, &pid, &hid, &hs);
            core.manager.unregister_pane_if_match(&pid, &hid, &hs);
            Out::Error(msg)
        }
    }
}

#[cfg(test)]
#[path = "hosted_create_test.rs"]
mod tests;
