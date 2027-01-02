#![allow(dead_code)]
//! L5c2 契约核心：宿主事件路由（`OutputChunk`/`AgyStatus`/`AgyQuery`/`SessionExited`）
//! 与基于 `(ui_rpc_lock, ui_gen)` 串行化的非破坏性溢出解绑。

#[cfg(unix)]
mod unix_events {
    use super::super::{
        hosted::unix_rt::{
            log_pty_host_health, retire_credit_token, HostedPaneState, HostedRuntimeCore,
            HostedRuntimeInner, SuspendedUiState,
        },
        hosted_scrollback::retire_hosted_scrollback,
        hosted_ui::HostedUiEvent,
    };
    use crate::pty_host_client::conn::{HostEventCallback, DEFAULT_RPC_TIMEOUT};
    use kaya_core::pty::{
        agy_status::{AgyDisplay, AgyQueryIdentity},
        FgDetectFd,
    };
    use kaya_pty_protocol::{
        AgyWireQuery, ControlRequest, HostEvent, HostId, HostSessionId, PaneId,
    };
    use parking_lot::Mutex;
    use std::sync::{atomic::Ordering::SeqCst, Arc, Weak};

    const MAX_EXITED_RECORD_CAP: usize = 4096;

    pub(crate) fn build_event_router(weak: Weak<HostedRuntimeCore>) -> HostEventCallback {
        Arc::new(move |hid, ev| handle_host_event(&weak, hid, ev))
    }

    fn pane_for<'a>(
        g: &'a HostedRuntimeInner,
        hid: &HostId,
        hs: &HostSessionId,
    ) -> Option<&'a HostedPaneState> {
        let pid = g.session_to_pane.get(&(hid.clone(), hs.clone()))?;
        g.panes
            .get(pid)
            .filter(|p| &p.host_id == hid && &p.host_session_id == hs)
    }

    fn spawn_serialized_overflow_detach(
        weak: Weak<HostedRuntimeCore>,
        pane_id: PaneId,
        host_id: HostId,
        host_session_id: HostSessionId,
        expected_gen: u64,
        ui_rpc_lock: Arc<Mutex<()>>,
    ) {
        let _ = std::thread::Builder::new()
            .name("pty-host-ovf-det".into())
            .spawn(move || {
                let _rpc_guard = ui_rpc_lock.lock();
                let Some(core) = weak.upgrade() else {
                    return;
                };
                let stale = {
                    let g = core.inner.lock();
                    !g.is_stopping()
                        && g.panes.get(&pane_id).is_some_and(|p| {
                            p.host_id == host_id
                                && p.host_session_id == host_session_id
                                && p.ui_gen == expected_gen
                                && !p.attaching_ui
                                && p.ui.is_none()
                        })
                };
                if stale {
                    if let Some(conn) = core.manager.conn_for_host(&host_id) {
                        let _ = conn.rpc(
                            &ControlRequest::DetachUi { host_session_id },
                            DEFAULT_RPC_TIMEOUT,
                        );
                    }
                }
                #[cfg(test)]
                core.overflow_detach_done.fetch_add(1, SeqCst);
            });
    }

    fn on_output_chunk(
        weak: &Weak<HostedRuntimeCore>,
        core: &Arc<HostedRuntimeCore>,
        host_id: HostId,
        hs: HostSessionId,
        host_seq: u64,
        data: Vec<u8>,
    ) {
        let mut overflow = None;
        let mut stale_susp = None;
        let history = {
            let mut g = core.inner.lock();
            if g.is_stopping() || g.cleared_hosts.contains(&host_id) {
                return;
            }
            let Some(pid) = g
                .session_to_pane
                .get(&(host_id.clone(), hs.clone()))
                .cloned()
            else {
                return;
            };
            let Some(p) = g
                .panes
                .get_mut(&pid)
                .filter(|p| p.host_id == host_id && p.host_session_id == hs)
            else {
                return;
            };
            if p.attaching_ui {
                p.push_pre_ui(host_seq, data);
                return;
            }
            let hist = (Arc::clone(&p.history_entry), Arc::clone(&p.history_seq));
            if p.ui
                .as_ref()
                .is_some_and(|u| !u.push_output(host_seq, data.clone()))
            {
                let taken = p.ui.take();
                let token = p.ui_credit_active.take();
                p.ui_emit_fn = None;
                p.ui_gen = p.ui_gen.wrapping_add(1);
                let (gen, lock) = (p.ui_gen, Arc::clone(&p.ui_rpc_lock));
                if let Some(u) = taken {
                    if u.is_active() {
                        let (gui_sid, ledger, emit_fn) = u.detach_preserving_ledger_seq();
                        g.gui_to_pane.remove(&gui_sid);
                        let prev = g.put_suspended(
                            core,
                            pid.clone(),
                            SuspendedUiState {
                                gui_session_id: gui_sid.clone(),
                                host_id: host_id.clone(),
                                host_session_id: hs.clone(),
                                ledger,
                                emit_fn,
                                suspended_at: std::time::Instant::now(),
                                healing: false,
                            },
                        );
                        stale_susp = prev.filter(|old| old.gui_session_id != gui_sid);
                        overflow = Some((None, token, pid, gen, lock));
                    } else {
                        g.gui_to_pane.remove(&u.gui_session_id);
                        overflow = Some((Some(u), token, pid, gen, lock));
                    }
                }
            }
            hist
        };
        let mut last = history.1.lock();
        if host_seq > *last {
            *last = host_seq;
            let _ = history
                .0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .feed(&data);
        }
        drop(last);
        if let Some(old) = stale_susp {
            old.ledger.close_session(&old.gui_session_id);
        }
        if let Some((unactivated_ui, token, pid, gen, rpc_lock)) = overflow {
            if let Some(u) = unactivated_ui {
                u.detach();
            } else {
                log_pty_host_health("warn", "ui_overflow_suspended", &host_id, Some(&pid));
            }
            retire_credit_token(core, token, &host_id, &hs);
            spawn_serialized_overflow_detach(Weak::clone(weak), pid, host_id, hs, gen, rpc_lock);
        }
    }

    pub(crate) fn on_agy_query_with(
        core: &Arc<HostedRuntimeCore>,
        host_id: &HostId,
        hs: &HostSessionId,
        query: AgyWireQuery,
        register_fn: impl FnOnce(
            &Mutex<AgyDisplay>,
            &AgyWireQuery,
            &FgDetectFd,
        ) -> Option<AgyQueryIdentity>,
    ) {
        let lookup = pane_for(&core.inner.lock(), host_id, hs).and_then(|p| {
            Some((
                p.pane_id.clone(),
                Arc::clone(&p.agy_display),
                p.fg_fd.as_ref().and_then(FgDetectFd::try_clone)?,
                p.ui.as_ref()
                    .filter(|u| u.is_active())
                    .map(|u| u.gui_session_id.clone())?,
            ))
        });
        let Some((pid, agy, fg, gui_sid)) = lookup else {
            return;
        };
        let Some(identity) = register_fn(&agy, &query, &fg) else {
            return;
        };
        let emit_fn = core
            .inner
            .lock()
            .panes
            .get(&pid)
            .filter(|p| {
                &p.host_id == host_id
                    && &p.host_session_id == hs
                    && p.ui
                        .as_ref()
                        .is_some_and(|u| u.gui_session_id == gui_sid && u.is_active())
            })
            .and_then(|p| p.ui_emit_fn.clone());
        if let Some(emit) = emit_fn {
            let _ = emit(HostedUiEvent {
                session_id: gui_sid,
                kind: "agy_query".into(),
                data: String::new(),
                seq: None,
                raw_bytes: None,
                agy_query: Some(identity),
            });
        }
    }

    pub(crate) fn on_session_exited(
        core: &Arc<HostedRuntimeCore>,
        host_id: HostId,
        hs: HostSessionId,
        pane_id: PaneId,
    ) {
        let key = (host_id.clone(), hs.clone());
        let (removed, pruned, extra_drain, exited_susp) = {
            let mut g = core.inner.lock();
            let pruned = g.prune_finished_draining();
            let record = !g.is_stopping() && !g.cleared_hosts.contains(&host_id);
            if record && !g.exited_sessions.contains(&key) {
                g.exited_sessions.push_front(key.clone());
                while g.exited_sessions.len() > MAX_EXITED_RECORD_CAP {
                    if let Some(evicted) = g.exited_sessions.pop_back() {
                        g.exited_pre_ui.remove(&evicted);
                    }
                }
            }
            for (k, cancelled) in g.inflight_attaches.values_mut() {
                if k == &key {
                    *cancelled = true;
                }
            }
            g.session_to_pane.remove(&key);
            let ok = g
                .panes
                .get(&pane_id)
                .is_some_and(|p| p.host_id == host_id && p.host_session_id == hs);
            let mut removed = ok.then(|| g.panes.remove(&pane_id)).flatten();
            let mut extra_drain = None;
            let mut exited_susp = None;
            if let Some(ref mut p) = removed {
                p.alive.store(false, SeqCst);
                let old_susp = g.take_suspended_matching(core, &pane_id, &host_id, &hs);
                if record && p.attaching_ui && (!p.pre_ui_buf.is_empty() || p.pre_ui_overflowed) {
                    let buffered = g
                        .exited_pre_ui
                        .values()
                        .filter(|(b, _)| !b.is_empty())
                        .count();
                    if buffered >= 64 {
                        for (b, lost) in g.exited_pre_ui.values_mut() {
                            if !b.is_empty() {
                                b.clear();
                                b.shrink_to_fit();
                                *lost = true;
                            }
                        }
                    }
                    let buf = std::mem::take(&mut p.pre_ui_buf);
                    g.exited_pre_ui.insert(key, (buf, p.pre_ui_overflowed));
                }
                if let Some(ui) = p.ui.take() {
                    let sid = ui.gui_session_id.clone();
                    g.gui_to_pane.remove(&sid);
                    // 原子交接 (panes, gui_to_pane) -> draining，消除 detach/close 竞态空窗；
                    // 若退场或已取消则移出锁外析构。
                    let drain = ui.finish_eof();
                    extra_drain = if !record || drain.is_cancelled() {
                        Some(drain)
                    } else {
                        g.draining.insert(sid, drain)
                    };
                    if let Some(s) = old_susp {
                        exited_susp = Some((s, false));
                    }
                } else if let Some(s) = old_susp {
                    exited_susp = Some((s, record));
                }
                g.boot_agents.remove(pane_id.as_str());
            }
            (removed, pruned, extra_drain, exited_susp)
        };
        drop((pruned, extra_drain));
        if let Some((s, emit_eof)) = exited_susp {
            s.ledger.close_session(&s.gui_session_id);
            if emit_eof {
                let _ = (s.emit_fn)(HostedUiEvent {
                    session_id: s.gui_session_id,
                    kind: "eof".into(),
                    data: String::new(),
                    seq: None,
                    raw_bytes: None,
                    agy_query: None,
                });
            }
        }
        let Some(mut pane) = removed else {
            return;
        };
        retire_hosted_scrollback(&pane.log_path, &pane.owner_id);
        retire_credit_token(
            core,
            pane.ui_credit_active.take(),
            &pane.host_id,
            &pane.host_session_id,
        );
        drop(pane.fg_fd.take());
    }

    pub(crate) fn handle_host_event(
        weak: &Weak<HostedRuntimeCore>,
        host_id: HostId,
        event: HostEvent,
    ) {
        let Some(core) = weak.upgrade() else {
            return;
        };
        match event {
            HostEvent::OutputChunk {
                host_session_id,
                host_seq,
                data,
                ..
            } => on_output_chunk(weak, &core, host_id, host_session_id, host_seq, data),
            HostEvent::AgyStatus {
                host_session_id,
                status,
            } => {
                let agy = pane_for(&core.inner.lock(), &host_id, &host_session_id)
                    .map(|p| Arc::clone(&p.agy_display));
                if let Some(agy) = agy {
                    agy.lock().record_hosted_status(&status);
                }
            }
            HostEvent::AgyQuery {
                host_session_id,
                query,
            } => on_agy_query_with(&core, &host_id, &host_session_id, query, |agy, q, fg| {
                agy.lock().register_hosted_query(q, fg)
            }),
            HostEvent::SessionExited {
                host_session_id,
                pane_id,
                ..
            } => on_session_exited(&core, host_id, host_session_id, pane_id),
            HostEvent::Unknown => {}
        }
    }
}

#[cfg(unix)]
pub(crate) use unix_events::{build_event_router, on_session_exited};
#[cfg(all(test, unix))]
pub(crate) use unix_events::{handle_host_event, on_agy_query_with};

#[cfg(test)]
#[path = "hosted_events_test.rs"]
mod tests;
