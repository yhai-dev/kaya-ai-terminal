#![allow(dead_code)]
//! L5c3a 契约核心：Phase 1 `AttachBackend` 启动期静默附着（零 `SIGWINCH`、同步 `FgDetectFd`
//! 与前台 agent 快照），以及 Phase 2 共用的窗格构建与代次隔离清理原语。

#[cfg(unix)]
mod unix_attach {
    use super::super::{
        hosted::{
            unix_rt::{
                make_hosted_writer_for_core, retire_credit_token, HostedPaneState,
                HostedRuntimeCore,
            },
            HostedBackendAttached,
        },
        hosted_scrollback::{
            register_hosted_scrollback, retire_hosted_scrollback, try_lock_hosted_scrollback_path,
        },
    };
    use crate::pty_host_client::{conn::DEFAULT_RPC_TIMEOUT, HostPtyMaster};
    use kaya_core::{
        agents::{
            catalog::Catalog,
            running::{foreground_agent_outcome, DetectOutcome},
        },
        pty::{
            agy_status::AgyDisplay, pane_writer::PaneWriteDomain, FgDetectFd, TerminalHistoryEntry,
        },
    };
    use kaya_pty_protocol::*;
    use parking_lot::Mutex;
    use std::collections::VecDeque;
    use std::os::fd::OwnedFd;
    use std::sync::{
        atomic::{AtomicBool, Ordering::SeqCst},
        Arc,
    };
    use uuid::Uuid;

    const MAX_EXITED_RECORD_CAP: usize = 4096;

    pub(crate) struct PaneBuildSpec<'a> {
        pub pane_id: PaneId,
        pub host_id: HostId,
        pub hs: HostSessionId,
        pub shell_pid: Option<u32>,
        pub cols: u16,
        pub rows: u16,
        pub scrollback_enabled: bool,
        pub attaching_ui: bool,
        pub has_alt_screen: bool,
        pub maybe_fd: Option<OwnedFd>,
        pub screen_seed: &'a str,
        pub agy_status: Option<&'a AgyWireStatus>,
        pub detected_agent_id: Option<String>,
    }

    pub(crate) fn build_pane_resources(
        core: &Arc<HostedRuntimeCore>,
        spec: PaneBuildSpec<'_>,
    ) -> (HostedPaneState, HostedBackendAttached) {
        let alive = Arc::new(AtomicBool::new(true));
        let fg_fd = spec
            .maybe_fd
            .map(|fd| FgDetectFd::from_owned_with_shell_pid(fd, spec.shell_pid));
        let mut entry = TerminalHistoryEntry::new(Arc::clone(&alive));
        entry.set_size(spec.rows, spec.cols);
        if spec.has_alt_screen {
            let _ = entry.feed(b"\x1b[?1049h");
        }
        if !spec.screen_seed.is_empty() {
            let normalized = if spec.has_alt_screen {
                spec.screen_seed.replace('\x1b', "").replace('\n', "\r\n")
            } else {
                spec.screen_seed.replace('\n', "\r\n")
            };
            let _ = entry.feed(normalized.as_bytes());
        }
        let history_entry = Arc::new(std::sync::Mutex::new(entry));
        let mut disp = AgyDisplay::default();
        if let Some(st) = spec.agy_status {
            disp.record_hosted_status(st);
        }
        let agy_display = Arc::new(Mutex::new(disp));
        let (master, domain) = (
            HostPtyMaster::new(spec.cols, spec.rows),
            PaneWriteDomain::new(),
        );
        let owner_id = domain.registration_id().to_owned();
        let writer = make_hosted_writer_for_core(
            core,
            spec.host_id.clone(),
            spec.hs.clone(),
            Arc::clone(&alive),
        );
        let scrollback_enabled = Arc::new(AtomicBool::new(spec.scrollback_enabled));
        let log_path = core
            .paths
            .terminal_dir
            .join(format!("{}.log", spec.pane_id.as_str()));
        let pane_state = HostedPaneState {
            pane_id: spec.pane_id.clone(),
            host_id: spec.host_id,
            host_session_id: spec.hs.clone(),
            log_path,
            owner_id,
            domain: Arc::clone(&domain),
            writer: Arc::clone(&writer),
            shell_pid: spec.shell_pid,
            alive: Arc::clone(&alive),
            master: master.clone(),
            agy_display: Arc::clone(&agy_display),
            history_entry: Arc::clone(&history_entry),
            history_seq: Arc::new(Mutex::new(0)),
            fg_fd: fg_fd.as_ref().and_then(FgDetectFd::try_clone),
            scrollback_enabled: Arc::clone(&scrollback_enabled),
            ui_rpc_lock: Arc::new(Mutex::new(())),
            ui_gen: 0,
            attaching_ui: spec.attaching_ui,
            pre_ui_buf: VecDeque::new(),
            pre_ui_buf_bytes: 0,
            pre_ui_overflowed: false,
            ui: None,
            ui_emit_fn: None,
            ui_credit_active: None,
        };
        let attached = HostedBackendAttached {
            pane_id: spec.pane_id.as_str().to_owned(),
            backend_session_id: format!("hosted-bg-{}", Uuid::new_v4()),
            host_session_id: spec.hs.as_str().to_owned(),
            shell_pid: spec.shell_pid,
            cols: spec.cols,
            rows: spec.rows,
            alive,
            domain,
            writer,
            master: Box::new(master),
            agy_display,
            history_entry,
            fg_fd,
            scrollback_enabled,
            detected_agent_id: spec.detected_agent_id,
        };
        (pane_state, attached)
    }

    pub(crate) fn cleanup_dead_pane_if_same(
        core: &Arc<HostedRuntimeCore>,
        pane_id: &PaneId,
        host_id: &HostId,
        hs: &HostSessionId,
    ) {
        let (removed, old_susp) = {
            let mut g = core.inner.lock();
            let ok = g
                .panes
                .get(pane_id)
                .is_some_and(|p| &p.host_id == host_id && &p.host_session_id == hs);
            let removed = ok.then(|| g.panes.remove(pane_id)).flatten();
            let mut old_susp = None;
            if let Some(ref p) = removed {
                g.session_to_pane.remove(&(host_id.clone(), hs.clone()));
                p.alive.store(false, SeqCst);
                if let Some(ref u) = p.ui {
                    g.gui_to_pane.remove(&u.gui_session_id);
                }
                old_susp = g.take_suspended_matching(core, pane_id, host_id, hs);
                if let Some(ref s) = old_susp {
                    g.gui_to_pane.remove(&s.gui_session_id);
                }
                g.boot_agents.remove(pane_id.as_str());
            }
            (removed, old_susp)
        };
        if let Some(s) = old_susp {
            s.ledger.close_session(&s.gui_session_id);
        }
        if let Some(mut p) = removed {
            retire_hosted_scrollback(&p.log_path, &p.owner_id);
            retire_credit_token(core, p.ui_credit_active.take(), host_id, hs);
            if let Some(u) = p.ui.take() {
                u.detach();
            }
            drop(p.fg_fd.take());
        }
    }

    struct InflightAttachGuard<'a>(&'a Arc<HostedRuntimeCore>, u64);
    impl Drop for InflightAttachGuard<'_> {
        fn drop(&mut self) {
            self.0.inner.lock().inflight_attaches.remove(&self.1);
        }
    }

    pub(crate) fn attach_one_surviving_with_hook(
        core: &Arc<HostedRuntimeCore>,
        summary: SessionSummary,
        catalog: &Catalog,
        before_commit: impl FnOnce(),
    ) -> Option<HostedBackendAttached> {
        attach_one_surviving_epoch(core, summary, catalog, None, before_commit)
    }

    fn attach_one_surviving_epoch(
        core: &Arc<HostedRuntimeCore>,
        summary: SessionSummary,
        catalog: &Catalog,
        expected_epoch: Option<u64>,
        before_commit: impl FnOnce(),
    ) -> Option<HostedBackendAttached> {
        if !summary.alive || core.inner.lock().panes.contains_key(&summary.pane_id) {
            return None;
        }
        let (conn, expected_hs) = core.manager.conn_for_pane(&summary.pane_id)?;
        if expected_hs != summary.host_session_id {
            return None;
        }
        let pre_key = (conn.host_id.clone(), expected_hs.clone());
        let attach_state = {
            let mut g = core.inner.lock();
            let epoch = expected_epoch.unwrap_or(g.shutdown_epoch);
            if g.is_stopped_or_stale(epoch)
                || g.pending_orphan_closes.contains(&pre_key)
                || g.exited_sessions.contains(&pre_key)
            {
                None
            } else {
                let tok = g.next_attach_token;
                g.next_attach_token = tok.wrapping_add(1);
                g.inflight_attaches.insert(tok, (pre_key.clone(), false));
                Some((tok, epoch))
            }
        };
        let Some((attach_token, epoch)) = attach_state else {
            core.manager
                .unregister_session_if_match(&pre_key.0, &pre_key.1);
            return None;
        };
        let _inflight = InflightAttachGuard(core, attach_token);
        let req = ControlRequest::AttachBackend {
            pane_id: summary.pane_id.clone(),
        };
        let (
            host_session_id,
            shell_pid,
            cols,
            rows,
            screen_text_seed,
            has_alt_screen,
            agy_status,
            maybe_fd,
        ) = match conn.rpc(&req, DEFAULT_RPC_TIMEOUT) {
            Ok((
                ControlResponse::AttachBackendAck {
                    host_session_id,
                    shell_pid,
                    cols,
                    rows,
                    screen_text_seed,
                    has_alt_screen,
                    agy_status,
                    ..
                },
                maybe_fd,
            )) => (
                host_session_id,
                shell_pid,
                cols,
                rows,
                screen_text_seed,
                has_alt_screen,
                agy_status,
                maybe_fd,
            ),
            Ok((
                ControlResponse::Error {
                    code: HostErrorCode::NotFound | HostErrorCode::SessionClosed,
                    ..
                },
                _,
            )) => {
                core.manager.unregister_pane_if_match(
                    &summary.pane_id,
                    &conn.host_id,
                    &expected_hs,
                );
                let mut g = core.inner.lock();
                let key = (conn.host_id.clone(), expected_hs);
                g.exited_pre_ui.remove(&key);
                if !g.is_stopped_or_stale(epoch)
                    && !g.cleared_hosts.contains(&key.0)
                    && !g.exited_sessions.contains(&key)
                {
                    g.exited_sessions.push_front(key);
                    while g.exited_sessions.len() > MAX_EXITED_RECORD_CAP {
                        if let Some(ev) = g.exited_sessions.pop_back() {
                            g.exited_pre_ui.remove(&ev);
                        }
                    }
                }
                return None;
            }
            _ => return None,
        };
        if host_session_id != expected_hs {
            return None;
        }
        let fg_probe = maybe_fd.map(|fd| FgDetectFd::from_owned_with_shell_pid(fd, shell_pid));
        let detected =
            fg_probe
                .as_ref()
                .and_then(|fd| match foreground_agent_outcome(fd, catalog) {
                    DetectOutcome::Agent(agent) => Some(agent.agent_id),
                    _ => None,
                });
        let (mut pane_state, mut attached) = build_pane_resources(
            core,
            PaneBuildSpec {
                pane_id: summary.pane_id.clone(),
                host_id: conn.host_id.clone(),
                hs: host_session_id.clone(),
                shell_pid,
                cols,
                rows,
                scrollback_enabled: true,
                attaching_ui: false,
                has_alt_screen,
                maybe_fd: None,
                screen_seed: &screen_text_seed,
                agy_status: agy_status.as_ref(),
                detected_agent_id: detected.clone(),
            },
        );
        pane_state.fg_fd = fg_probe.as_ref().and_then(FgDetectFd::try_clone);
        attached.fg_fd = fg_probe;
        before_commit();

        let (log_path, owner_id) = (pane_state.log_path.clone(), pane_state.owner_id.clone());
        let Ok(_path_guard) = try_lock_hosted_scrollback_path(&log_path) else {
            drop(attached.fg_fd.take());
            return None;
        };
        let key = (conn.host_id.clone(), host_session_id.clone());
        let inserted = {
            let mut g = core.inner.lock();
            let cancelled = g
                .inflight_attaches
                .remove(&attach_token)
                .map_or(true, |(_, c)| c);
            if cancelled
                || g.is_stopped_or_stale(epoch)
                || g.panes.contains_key(&summary.pane_id)
                || g.exited_sessions.contains(&key)
                || g.pending_orphan_closes.contains(&key)
                || !conn.is_alive()
            {
                false
            } else {
                // 锁序：PATH_LIFECYCLE_GATE -> core.inner -> ACTIVE（叶锁，仅校验通过后才登记）。
                g.cleared_hosts.retain(|h| h != &conn.host_id);
                register_hosted_scrollback(
                    log_path,
                    owner_id,
                    summary.pane_id.clone(),
                    conn.host_id.clone(),
                    host_session_id,
                    Arc::clone(&core.manager),
                );
                g.session_to_pane.insert(key, summary.pane_id.clone());
                if let Some(ref aid) = detected {
                    g.boot_agents
                        .insert(summary.pane_id.as_str().to_owned(), aid.clone());
                }
                g.panes.insert(summary.pane_id, pane_state);
                true
            }
        };
        if !inserted {
            drop(attached.fg_fd.take());
            return None;
        }
        Some(attached)
    }

    fn prune_disconnected_panes_locked(
        core: &Arc<HostedRuntimeCore>,
        snaps: Option<&super::super::hosted_snapshot::LiveAttachSnapshotStore>,
    ) {
        let candidates: Vec<(PaneId, HostId, HostSessionId)> = {
            let g = core.inner.lock();
            if g.is_stopping() {
                return;
            }
            g.panes
                .values()
                .map(|p| {
                    (
                        p.pane_id.clone(),
                        p.host_id.clone(),
                        p.host_session_id.clone(),
                    )
                })
                .collect()
        };
        for (pid, hid, hs) in candidates {
            let alive = core
                .manager
                .conn_for_host(&hid)
                .filter(|c| c.is_alive())
                .is_some();
            if !alive {
                if let Some(s) = snaps {
                    s.discard_for_owner(
                        pid.as_str(),
                        &super::super::hosted_reattach::owner_key(&hid, &hs),
                    );
                }
                cleanup_dead_pane_if_same(core, &pid, &hid, &hs);
                core.manager.unregister_pane_if_match(&pid, &hid, &hs);
            }
        }
    }

    pub(crate) fn backend_attach_surviving_sessions(
        core: &Arc<HostedRuntimeCore>,
        catalog: &Catalog,
    ) -> Vec<HostedBackendAttached> {
        backend_attach_surviving_sessions_with_snaps(core, catalog, None)
    }

    pub(crate) fn backend_attach_surviving_sessions_with_snaps(
        core: &Arc<HostedRuntimeCore>,
        catalog: &Catalog,
        snaps: Option<&super::super::hosted_snapshot::LiveAttachSnapshotStore>,
    ) -> Vec<HostedBackendAttached> {
        let Some(start_epoch) = core.inner.lock().epoch_if_running() else {
            return Vec::new();
        };
        super::super::hosted_reconcile::reconcile_pending_orphans(core);
        let tagged = {
            let _cg = core.connect_gate.lock();
            if core.inner.lock().is_stopped_or_stale(start_epoch) {
                return Vec::new();
            }
            prune_disconnected_panes_locked(core, snaps);
            let res = core.manager.connect_existing_and_ensure_primary_tagged();
            let (stop, sd) = {
                let g = core.inner.lock();
                (g.is_stopped_or_stale(start_epoch), g.shutting_down)
            };
            if stop {
                if sd {
                    core.manager.detach_all_clients();
                }
                return Vec::new();
            }
            match res {
                Ok(list) => {
                    core.inner.lock().last_error = None;
                    list
                }
                Err(code) => {
                    core.inner.lock().last_error =
                        Some(format!("pty_host_connect_failed:{code:?}"));
                    return Vec::new();
                }
            }
        };
        let summaries = super::super::hosted_reconcile::filter_blocked_discoveries(core, tagged);
        summaries
            .into_iter()
            .filter_map(|(_, s)| {
                attach_one_surviving_epoch(core, s, catalog, Some(start_epoch), || {})
            })
            .collect()
    }
}

#[cfg(all(test, unix))]
pub(crate) use unix_attach::attach_one_surviving_with_hook;
#[cfg(unix)]
#[allow(unused_imports)]
pub(crate) use unix_attach::{
    backend_attach_surviving_sessions, backend_attach_surviving_sessions_with_snaps,
    build_pane_resources, cleanup_dead_pane_if_same, PaneBuildSpec,
};

#[cfg(test)]
#[path = "hosted_attach_test.rs"]
mod tests;
