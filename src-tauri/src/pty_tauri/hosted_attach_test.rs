#[cfg(not(unix))]
#[test]
fn disabled_backend_attach_stub_returns_empty() {
    let rt = crate::pty_tauri::hosted::HostedRuntime::disabled();
    let catalog = kaya_core::agents::catalog::load_catalog_from(None);
    assert!(rt.backend_attach_surviving_sessions(&catalog).is_empty());
}

#[cfg(unix)]
mod unix_tests {
    use super::super::{attach_one_surviving_with_hook, cleanup_dead_pane_if_same};
    use crate::pty_host_client::conn::{write_manifest_atomic, ClientRegLock, DEFAULT_RPC_TIMEOUT};
    use crate::pty_host_client::manager::{PtyHostManager, PtyHostPaths};
    use crate::pty_host_client::transport::{ensure_dir_0700, recv_frame_with_fd, send_frame};
    use crate::pty_host_client::PtyHostArtifact;
    use crate::pty_tauri::hosted::HostedRuntime;
    use crate::pty_tauri::hosted_events::handle_host_event;
    use crate::pty_tauri::hosted_scrollback::lookup_hosted_scrollback;
    use crate::pty_tauri::hosted_snapshot::PtyHostMode;
    use kaya_pty_host::server::{HostServer, HostServerConfig};
    use kaya_pty_protocol::{
        socket_path_for, token_file_path, ControlRequest, ControlResponse, FrameKind,
        HostErrorCode, HostEvent, HostId, HostRecord, HostRole, HostSessionId, PaneId,
        RegistryManifest, ScrollbackOffset, SessionSummary, PTY_HOST_PROTOCOL_VERSION,
    };
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;
    use std::path::PathBuf;
    use std::sync::atomic::Ordering::SeqCst;
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::{Duration, Instant};

    fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
        let dl = Instant::now() + timeout;
        while Instant::now() < dl {
            if pred() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        pred()
    }

    #[test]
    fn phase1_backend_attach_zero_sigwinch_preserves_alt_screen_and_two_pane_cleanup_isolation() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = PtyHostPaths {
            control_dir: tmp.path().join("ctrl-p1a"),
            runtime_dir: tmp.path().join("rt-p1a"),
            terminal_dir: tmp.path().join("term-p1a"),
        };
        let sha = "d".repeat(64);
        let host_id = HostId::parse("h-p1a").unwrap();
        let host = HostServer::start(HostServerConfig {
            host_id: host_id.clone(),
            binary_version: "1.2.0".into(),
            binary_sha256: sha.clone(),
            control_dir: paths.control_dir.clone(),
            runtime_dir: paths.runtime_dir.clone(),
            terminal_dir: paths.terminal_dir.clone(),
            idle_grace: Duration::from_secs(30),
            initial_role: HostRole::Primary,
        })
        .unwrap();

        let pane_a = PaneId::parse("pane-p1-main").unwrap();
        let pane_b = PaneId::parse("pane-p1-alt").unwrap();
        let winch_file = tmp.path().join("winch.cnt");
        let log_a = paths.terminal_dir.join("pane-p1-main.log");
        let log_b = paths.terminal_dir.join("pane-p1-alt.log");

        // Spawn TWO surviving sessions: pane_a (normal shell) + pane_b (alt-screen fullscreen TUI).
        let pid_a = {
            let boot_mgr = PtyHostManager::new(
                paths.clone(),
                Some(PtyHostArtifact {
                    source_path: PathBuf::from("/never-spawned"),
                    sha256: sha.clone(),
                    version: "1.2.0".into(),
                }),
                "4.0.0".into(),
                Arc::new(|_, _| {}),
            );
            boot_mgr.connect_existing_and_ensure_primary().unwrap();
            let conn = boot_mgr.primary_conn().unwrap();
            let spawn_pane = |pid: &PaneId, cols: u16, rows: u16| {
                let (ack, _) = conn
                    .rpc(
                        &ControlRequest::CreateSession {
                            pane_id: pid.clone(),
                            host_session_id: None,
                            shell: "/bin/sh".into(),
                            args: vec![],
                            cwd: None,
                            env: vec![],
                            zdotdir_path: None,
                            cols,
                            rows,
                            scrollback_enabled: true,
                        },
                        DEFAULT_RPC_TIMEOUT,
                    )
                    .unwrap();
                match ack {
                    ControlResponse::CreateSessionAck {
                        host_session_id,
                        shell_pid,
                        ..
                    } => (host_session_id, shell_pid),
                    other => panic!("unexpected ack: {other:?}"),
                }
            };
            let (hs_a, pid_a) = spawn_pane(&pane_a, 92, 31);
            let (hs_b, _) = spawn_pane(&pane_b, 80, 24);
            let cmd_a = format!(
                "SURV_VAR=OK_99; trap 'echo W >> \"{}\"' WINCH; printf '%s%s\\n' 'P1_' 'READY'\n",
                winch_file.display()
            );
            let _ = conn.rpc(
                &ControlRequest::WriteInput {
                    host_session_id: hs_a,
                    request_id: 1,
                    data: cmd_a.into_bytes(),
                },
                DEFAULT_RPC_TIMEOUT,
            );
            // Put pane_b into alternate screen with distinctive TUI banner.
            let cmd_b = b"printf '\\033[?1049h\\033[2J\\033[1;1H%s%s\\r\\n%s%s' 'ALT_' 'TUI_ROW1' 'ALT_' 'TUI_ROW2'\n";
            let _ = conn.rpc(
                &ControlRequest::WriteInput {
                    host_session_id: hs_b,
                    request_id: 1,
                    data: cmd_b.to_vec(),
                },
                DEFAULT_RPC_TIMEOUT,
            );
            assert!(wait_until(Duration::from_secs(3), || {
                std::fs::read_to_string(&log_a)
                    .map(|s| s.contains("P1_READY"))
                    .unwrap_or(false)
                    && std::fs::read_to_string(&log_b)
                        .map(|s| s.contains("ALT_TUI_ROW2"))
                        .unwrap_or(false)
            }));
            boot_mgr.detach_all_clients();
            pid_a
        };

        // Restart client & run Phase 1 AttachBackend.
        let rt = HostedRuntime::new_enabled(
            paths.clone(),
            Some(PtyHostArtifact {
                source_path: PathBuf::from("/never-spawned"),
                sha256: sha,
                version: "1.2.0".into(),
            }),
            "4.0.0".into(),
        );
        let catalog = kaya_core::agents::catalog::load_catalog_from(None);
        let attached = rt.backend_attach_surviving_sessions(&catalog);
        assert_eq!(attached.len(), 2);
        let item_a = attached
            .iter()
            .find(|x| x.pane_id == "pane-p1-main")
            .unwrap();
        let item_b = attached
            .iter()
            .find(|x| x.pane_id == "pane-p1-alt")
            .unwrap();

        // Primary shell checks (size, SCM_RIGHTS FgDetectFd, tcgetpgrp, seeded history, zero SIGWINCH).
        assert_eq!(item_a.shell_pid, pid_a);
        assert_eq!((item_a.cols, item_a.rows), (92, 31));
        assert!(item_a.fg_fd.as_ref().is_some_and(|f| f.is_real_pty_fd()));
        {
            use std::os::fd::AsRawFd;
            let fg_pgrp =
                unsafe { libc::tcgetpgrp(item_a.fg_fd.as_ref().unwrap().as_fd().as_raw_fd()) };
            assert!(fg_pgrp > 0);
        }
        assert!(!item_a.history_entry.lock().unwrap().in_alt_screen());
        assert!(item_a
            .history_entry
            .lock()
            .unwrap()
            .tail(4096)
            .0
            .contains("P1_READY"));

        // [B1] Alternate-screen pane restores in_alt_screen() == true, screen_snapshot() contains TUI,
        //      and ordinary history tail() does NOT contain TUI contents!
        {
            let hb = item_b.history_entry.lock().unwrap();
            assert!(
                hb.in_alt_screen(),
                "alt-screen pane must restore alt_screen state"
            );
            let snap = hb
                .screen_snapshot()
                .expect("alt-screen pane must expose screen_snapshot()");
            assert!(
                snap.text.contains("ALT_TUI_ROW1") && snap.text.contains("ALT_TUI_ROW2"),
                "screen_snapshot must contain TUI rows, got: {:?}",
                snap.text
            );
            let ordinary = hb.tail(4096).0;
            assert!(
                !ordinary.contains("ALT_TUI_ROW1") && !ordinary.contains("ALT_TUI_ROW2"),
                "TUI alt-screen text must NEVER pollute ordinary history buffer, got: {ordinary:?}"
            );
        }

        std::thread::sleep(Duration::from_millis(80));
        assert!(!winch_file.exists(), "Phase 1 must send zero SIGWINCH");
        assert!(rt.backend_attach_surviving_sessions(&catalog).is_empty());

        // [B4] Two-pane mismatch cleanup: passing (pane_a, host_id, hs_b) must NOT remove pane_b's
        //      session_to_pane reverse route!
        let core = Arc::clone(rt.core.as_ref().unwrap());
        let weak_core = Arc::downgrade(&core);
        let hs_a = core
            .inner
            .lock()
            .panes
            .get(&pane_a)
            .unwrap()
            .host_session_id
            .clone();
        let hs_b = core
            .inner
            .lock()
            .panes
            .get(&pane_b)
            .unwrap()
            .host_session_id
            .clone();
        cleanup_dead_pane_if_same(&core, &pane_a, &host_id, &hs_b);
        assert!(item_a.alive.load(SeqCst));
        assert!(item_b.alive.load(SeqCst));
        assert_eq!(
            core.inner
                .lock()
                .session_to_pane
                .get(&(host_id.clone(), hs_b.clone())),
            Some(&pane_b),
            "mismatched cleanup on pane_a must NOT delete pane_b's session_to_pane route"
        );
        // Verify pane_b STILL receives routed OutputChunk events!
        handle_host_event(
            &weak_core,
            host_id.clone(),
            HostEvent::OutputChunk {
                host_session_id: hs_b.clone(),
                host_seq: 99,
                data: b"\r\nB_STILL_ROUTED".to_vec(),
                offset: ScrollbackOffset::default(),
            },
        );
        assert!(item_b
            .history_entry
            .lock()
            .unwrap()
            .screen_snapshot()
            .unwrap()
            .text
            .contains("B_STILL_ROUTED"));

        // Matching cleanup removes only pane_a and retires its scrollback.
        cleanup_dead_pane_if_same(&core, &pane_a, &host_id, &hs_a);
        assert!(!item_a.alive.load(SeqCst));
        assert!(item_b.alive.load(SeqCst));
        assert!(lookup_hosted_scrollback(&log_a, Some(item_a.domain.registration_id())).is_none());
        assert!(lookup_hosted_scrollback(&log_b, Some(item_b.domain.registration_id())).is_some());

        // HostPtyWriter still reaches pane_b cleanly.
        item_b
            .writer
            .lock()
            .write_all(b"printf '%s%s\\n' 'B_' 'ALIVE'\n")
            .unwrap();
        assert!(wait_until(Duration::from_secs(3), || {
            std::fs::read_to_string(&log_b)
                .map(|s| s.contains("B_ALIVE"))
                .unwrap_or(false)
        }));

        let mgr_shutdown = Arc::clone(&core.manager);
        drop(attached);
        drop(core);
        drop(rt);
        mgr_shutdown.connect_existing_and_ensure_primary().unwrap();
        let _ = mgr_shutdown.shutdown_all(1500);
        assert!(wait_until(Duration::from_secs(3), || host.is_finished()));
        host.join();
    }

    #[test]
    fn rejected_overlapping_attachment_never_erases_valid_scrollback_registration() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = PtyHostPaths {
            control_dir: tmp.path().join("ctrl-b2"),
            runtime_dir: tmp.path().join("rt-b2"),
            terminal_dir: tmp.path().join("term-b2"),
        };
        let sha = "a".repeat(64);
        let host_id = HostId::parse("h-b2").unwrap();
        let host = HostServer::start(HostServerConfig {
            host_id: host_id.clone(),
            binary_version: "1.2.0".into(),
            binary_sha256: sha.clone(),
            control_dir: paths.control_dir.clone(),
            runtime_dir: paths.runtime_dir.clone(),
            terminal_dir: paths.terminal_dir.clone(),
            idle_grace: Duration::from_secs(30),
            initial_role: HostRole::Primary,
        })
        .unwrap();

        let pane_id = PaneId::parse("pane-b2-race").unwrap();
        let summary = {
            let boot_mgr = PtyHostManager::new(
                paths.clone(),
                Some(PtyHostArtifact {
                    source_path: PathBuf::from("/never-spawned"),
                    sha256: sha.clone(),
                    version: "1.2.0".into(),
                }),
                "4.0.0".into(),
                Arc::new(|_, _| {}),
            );
            boot_mgr.connect_existing_and_ensure_primary().unwrap();
            let conn = boot_mgr.primary_conn().unwrap();
            let (ack, _) = conn
                .rpc(
                    &ControlRequest::CreateSession {
                        pane_id: pane_id.clone(),
                        host_session_id: None,
                        shell: "/bin/sh".into(),
                        args: vec![],
                        cwd: None,
                        env: vec![],
                        zdotdir_path: None,
                        cols: 80,
                        rows: 24,
                        scrollback_enabled: true,
                    },
                    DEFAULT_RPC_TIMEOUT,
                )
                .unwrap();
            let hs = match ack {
                ControlResponse::CreateSessionAck {
                    host_session_id, ..
                } => host_session_id,
                other => panic!("unexpected ack: {other:?}"),
            };
            boot_mgr.detach_all_clients();
            SessionSummary {
                host_session_id: hs,
                pane_id: pane_id.clone(),
                alive: true,
                shell_pid: None,
                cols: 80,
                rows: 24,
                has_alt_screen: false,
            }
        };

        let rt = HostedRuntime::new_enabled(
            paths.clone(),
            Some(PtyHostArtifact {
                source_path: PathBuf::from("/never-spawned"),
                sha256: sha,
                version: "1.2.0".into(),
            }),
            "4.0.0".into(),
        );
        let core = Arc::clone(rt.core.as_ref().unwrap());
        let _ = core.manager.connect_existing_and_ensure_primary().unwrap();

        // Thread 1 starts attach and stalls right before commit; Thread 2 completes attach and
        // installs the valid scrollback registration; Thread 1 resumes, is rejected, and MUST NOT
        // overwrite or erase Thread 2's scrollback registration!
        let gate = Arc::new((Mutex::new((false, false)), Condvar::new()));
        struct Release(Arc<(Mutex<(bool, bool)>, Condvar)>);
        impl Drop for Release {
            fn drop(&mut self) {
                let mut st = self.0 .0.lock().unwrap_or_else(|e| e.into_inner());
                st.1 = true;
                self.0 .1.notify_all();
            }
        }
        let g1 = Arc::clone(&gate);
        let c1 = Arc::clone(&core);
        let s1 = summary.clone();
        let t1 = std::thread::spawn(move || {
            let cat = kaya_core::agents::catalog::load_catalog_from(None);
            attach_one_surviving_with_hook(&c1, s1, &cat, || {
                let mut st = g1.0.lock().unwrap_or_else(|e| e.into_inner());
                st.0 = true;
                g1.1.notify_all();
                let dl = Instant::now() + Duration::from_secs(5);
                while !st.1 {
                    let rem = dl.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        break;
                    }
                    st =
                        g1.1.wait_timeout(st, rem)
                            .unwrap_or_else(|e| e.into_inner())
                            .0;
                }
            })
        });
        let _rel = Release(Arc::clone(&gate));
        {
            let mut st = gate.0.lock().unwrap();
            let dl = Instant::now() + Duration::from_secs(3);
            while !st.0 {
                let rem = dl.saturating_duration_since(Instant::now());
                assert!(!rem.is_zero(), "thread 1 never reached pre-commit barrier");
                st = gate.1.wait_timeout(st, rem).unwrap().0;
            }
        }

        // Thread 2 wins the attach and registers its valid scrollback owner.
        let cat = kaya_core::agents::catalog::load_catalog_from(None);
        let winner = attach_one_surviving_with_hook(&core, summary, &cat, || {})
            .expect("winning attachment must succeed");
        let log_path = paths.terminal_dir.join("pane-b2-race.log");
        let winner_owner = winner.domain.registration_id().to_owned();
        assert!(lookup_hosted_scrollback(&log_path, Some(&winner_owner)).is_some());

        // Release Thread 1 -> must return None AND leave winner's scrollback registration intact!
        {
            let mut st = gate.0.lock().unwrap();
            st.1 = true;
            gate.1.notify_all();
        }
        assert!(t1.join().unwrap().is_none());
        assert!(
            lookup_hosted_scrollback(&log_path, Some(&winner_owner)).is_some(),
            "rejected overlapping attachment must NOT overwrite or erase winning scrollback owner"
        );

        let mgr_shutdown = Arc::clone(&core.manager);
        drop(winner);
        drop(core);
        drop(rt);
        mgr_shutdown.connect_existing_and_ensure_primary().unwrap();
        let _ = mgr_shutdown.shutdown_all(1500);
        assert!(wait_until(Duration::from_secs(3), || host.is_finished()));
        host.join();
    }

    #[test]
    fn attach_backend_not_found_clears_stale_manager_mapping_from_hello_event_gap() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = PtyHostPaths {
            control_dir: tmp.path().join("ctrl-b3"),
            runtime_dir: tmp.path().join("rt-b3"),
            terminal_dir: tmp.path().join("term-b3"),
        };
        ensure_dir_0700(&paths.control_dir).unwrap();
        ensure_dir_0700(&paths.runtime_dir).unwrap();
        ensure_dir_0700(&paths.terminal_dir).unwrap();

        let host_id = HostId::parse("h-b3").unwrap();
        let sha = "b".repeat(64);
        let tok_path = token_file_path(&paths.control_dir, &host_id);
        std::fs::write(&tok_path, "c".repeat(64)).unwrap();
        std::fs::set_permissions(&tok_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let sock_path = socket_path_for(&paths.runtime_dir, &host_id).unwrap();
        let listener = UnixListener::bind(&sock_path).unwrap();
        let pid = std::process::id();
        let started_at = kaya_pty_host::vt_state::process_started_at(pid as i32).max(1);
        {
            let _lk = ClientRegLock::acquire(&paths.control_dir).unwrap();
            write_manifest_atomic(
                &paths.control_dir,
                &RegistryManifest {
                    schema_version: 1,
                    hosts: vec![HostRecord {
                        host_id: host_id.clone(),
                        protocol_version: PTY_HOST_PROTOCOL_VERSION,
                        binary_version: "1.2.0".into(),
                        binary_sha256: sha.clone(),
                        pid,
                        started_at,
                        socket_path: sock_path.to_string_lossy().into_owned(),
                        token_file: tok_path.to_string_lossy().into_owned(),
                        role: HostRole::Primary,
                    }],
                },
            )
            .unwrap();
        }
        let ghost_pane = PaneId::parse("pane-b3-ghost").unwrap();
        let ghost_hs = HostSessionId::parse("hs-b3-ghost").unwrap();
        let (hid_srv, sha_srv, gp_srv, ghs_srv) = (
            host_id.clone(),
            sha.clone(),
            ghost_pane.clone(),
            ghost_hs.clone(),
        );
        let srv = std::thread::spawn(move || {
            let Ok((stream, _)) = listener.accept() else {
                return;
            };
            while let Ok(Some(frame)) = recv_frame_with_fd(&stream) {
                let Ok(req) = serde_json::from_slice::<ControlRequest>(&frame.payload) else {
                    break;
                };
                let resp = match req {
                    ControlRequest::Hello { .. } => ControlResponse::HelloAck {
                        protocol_version: PTY_HOST_PROTOCOL_VERSION,
                        host_id: hid_srv.clone(),
                        binary_version: "1.2.0".into(),
                        binary_sha256: sha_srv.clone(),
                        role: HostRole::Primary,
                        sessions: vec![SessionSummary {
                            host_session_id: ghs_srv.clone(),
                            pane_id: gp_srv.clone(),
                            alive: true,
                            shell_pid: Some(999),
                            cols: 80,
                            rows: 24,
                            has_alt_screen: false,
                        }],
                    },
                    ControlRequest::AttachBackend { .. } => ControlResponse::Error {
                        code: HostErrorCode::NotFound,
                        message: "exited during Hello->subscribe gap".into(),
                    },
                    ControlRequest::DetachClient => {
                        let _ = send_frame(
                            &stream,
                            FrameKind::ControlResp,
                            &serde_json::to_vec(&ControlResponse::Ok).unwrap(),
                        );
                        break;
                    }
                    _ => ControlResponse::Ok,
                };
                if send_frame(
                    &stream,
                    FrameKind::ControlResp,
                    &serde_json::to_vec(&resp).unwrap(),
                )
                .is_err()
                {
                    break;
                }
            }
        });

        let rt = HostedRuntime::new_enabled(
            paths,
            Some(PtyHostArtifact {
                source_path: PathBuf::from("/unused"),
                sha256: sha,
                version: "1.2.0".into(),
            }),
            "4.0.0".into(),
        );
        let catalog = kaya_core::agents::catalog::load_catalog_from(None);
        assert!(rt.backend_attach_surviving_sessions(&catalog).is_empty());
        assert!(
            rt.live_pane_ids().is_empty(),
            "NotFound on AttachBackend must prune stale pane from manager live_pane_ids"
        );
        let dto = rt.status_dto();
        assert_eq!(dto.mode, PtyHostMode::Hosted);
        assert_eq!(dto.live_sessions, 0);
        assert!(rt
            .core
            .as_ref()
            .unwrap()
            .manager
            .conn_for_pane(&ghost_pane)
            .is_none());
        assert!(rt
            .core
            .as_ref()
            .unwrap()
            .inner
            .lock()
            .exited_sessions
            .contains(&(host_id, ghost_hs)));

        // Also verify missing artifact degrades cleanly.
        let deg_paths = PtyHostPaths {
            control_dir: tmp.path().join("ctrl-deg"),
            runtime_dir: tmp.path().join("rt-deg"),
            terminal_dir: tmp.path().join("term-deg"),
        };
        let rt_deg = HostedRuntime::new_enabled(deg_paths, None, "4.0.0".into());
        assert!(rt_deg
            .backend_attach_surviving_sessions(&catalog)
            .is_empty());
        assert_eq!(rt_deg.status_dto().mode, PtyHostMode::Degraded);
        assert!(rt_deg.status_dto().degraded_reason.is_some());

        drop(rt);
        let _ = srv.join();
    }

    #[test]
    fn alt_screen_transitions_between_hello_and_attach_backend_match_ack_atomically() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = PtyHostPaths {
            control_dir: tmp.path().join("ctrl-b1t"),
            runtime_dir: tmp.path().join("rt-b1t"),
            terminal_dir: tmp.path().join("term-b1t"),
        };
        let sha = "e".repeat(64);
        let host_id = HostId::parse("h-b1t").unwrap();
        let host = HostServer::start(HostServerConfig {
            host_id,
            binary_version: "1.2.0".into(),
            binary_sha256: sha.clone(),
            control_dir: paths.control_dir.clone(),
            runtime_dir: paths.runtime_dir.clone(),
            terminal_dir: paths.terminal_dir.clone(),
            idle_grace: Duration::from_secs(30),
            initial_role: HostRole::Primary,
        })
        .unwrap();

        let pane_enter = PaneId::parse("pane-enter-alt").unwrap();
        let pane_leave = PaneId::parse("pane-leave-alt").unwrap();
        let log_enter = paths.terminal_dir.join("pane-enter-alt.log");
        let log_leave = paths.terminal_dir.join("pane-leave-alt.log");

        // Initial state before Hello: pane_enter is primary, pane_leave is in alt-screen.
        let (hs_enter, hs_leave) = {
            let boot_mgr = PtyHostManager::new(
                paths.clone(),
                Some(PtyHostArtifact {
                    source_path: PathBuf::from("/never-spawned"),
                    sha256: sha.clone(),
                    version: "1.2.0".into(),
                }),
                "4.0.0".into(),
                Arc::new(|_, _| {}),
            );
            boot_mgr.connect_existing_and_ensure_primary().unwrap();
            let conn = boot_mgr.primary_conn().unwrap();
            let spawn = |pid: &PaneId| match conn
                .rpc(
                    &ControlRequest::CreateSession {
                        pane_id: pid.clone(),
                        host_session_id: None,
                        shell: "/bin/sh".into(),
                        args: vec![],
                        cwd: None,
                        env: vec![],
                        zdotdir_path: None,
                        cols: 80,
                        rows: 24,
                        scrollback_enabled: true,
                    },
                    DEFAULT_RPC_TIMEOUT,
                )
                .unwrap()
                .0
            {
                ControlResponse::CreateSessionAck {
                    host_session_id, ..
                } => host_session_id,
                other => panic!("unexpected ack: {other:?}"),
            };
            let hs_e = spawn(&pane_enter);
            let hs_l = spawn(&pane_leave);
            let _ = conn.rpc(
                &ControlRequest::WriteInput {
                    host_session_id: hs_e.clone(),
                    request_id: 1,
                    data: b"printf '%s%s\\n' 'INIT_' 'PRIM'\n".to_vec(),
                },
                DEFAULT_RPC_TIMEOUT,
            );
            let _ = conn.rpc(
                &ControlRequest::WriteInput {
                    host_session_id: hs_l.clone(),
                    request_id: 1,
                    data: b"printf '\\033[?1049h\\033[2J\\033[1;1H%s%s' 'INIT_' 'ALT'\n".to_vec(),
                },
                DEFAULT_RPC_TIMEOUT,
            );
            assert!(wait_until(Duration::from_secs(3), || {
                std::fs::read_to_string(&log_enter)
                    .map(|s| s.contains("INIT_PRIM"))
                    .unwrap_or(false)
                    && std::fs::read_to_string(&log_leave)
                        .map(|s| s.contains("INIT_ALT"))
                        .unwrap_or(false)
            }));
            boot_mgr.detach_all_clients();
            (hs_e, hs_l)
        };

        let rt = HostedRuntime::new_enabled(
            paths,
            Some(PtyHostArtifact {
                source_path: PathBuf::from("/never-spawned"),
                sha256: sha,
                version: "1.2.0".into(),
            }),
            "4.0.0".into(),
        );
        let core = Arc::clone(rt.core.as_ref().unwrap());
        let summaries = core.manager.connect_existing_and_ensure_primary().unwrap();
        let sum_enter = summaries
            .iter()
            .find(|s| s.pane_id == pane_enter)
            .unwrap()
            .clone();
        let sum_leave = summaries
            .iter()
            .find(|s| s.pane_id == pane_leave)
            .unwrap()
            .clone();
        assert!(!sum_enter.has_alt_screen, "Hello captured primary mode");
        assert!(sum_leave.has_alt_screen, "Hello captured alt-screen mode");

        // Flip BOTH panes' screen modes AFTER Hello and BEFORE AttachBackend!
        let conn = core.manager.primary_conn().unwrap();
        let _ = conn.rpc(
            &ControlRequest::WriteInput {
                host_session_id: hs_enter,
                request_id: 2,
                data: b"printf '\\033[?1049h\\033[2J\\033[1;1H%s%s' 'NOW_' 'IN_ALT'\n".to_vec(),
            },
            DEFAULT_RPC_TIMEOUT,
        );
        let _ = conn.rpc(
            &ControlRequest::WriteInput {
                host_session_id: hs_leave,
                request_id: 2,
                data: b"printf '\\033[?1049l\\r\\n%s%s\\n' 'NOW_' 'IN_PRIMARY'\n".to_vec(),
            },
            DEFAULT_RPC_TIMEOUT,
        );
        assert!(wait_until(Duration::from_secs(3), || {
            std::fs::read_to_string(&log_enter)
                .map(|s| s.contains("NOW_IN_ALT"))
                .unwrap_or(false)
                && std::fs::read_to_string(&log_leave)
                    .map(|s| s.contains("NOW_IN_PRIMARY"))
                    .unwrap_or(false)
        }));

        let cat = kaya_core::agents::catalog::load_catalog_from(None);
        let att_enter = attach_one_surviving_with_hook(&core, sum_enter, &cat, || {}).unwrap();
        let att_leave = attach_one_surviving_with_hook(&core, sum_leave, &cat, || {}).unwrap();

        // Direction A: Hello=primary -> AttachBackendAck=alt-screen (no history contamination).
        {
            let he = att_enter.history_entry.lock().unwrap();
            assert!(he.in_alt_screen());
            assert!(he.screen_snapshot().unwrap().text.contains("NOW_IN_ALT"));
            assert!(!he.tail(4096).0.contains("NOW_IN_ALT"));
        }
        // Direction B: Hello=alt-screen -> AttachBackendAck=primary (restored as primary history).
        {
            let hl = att_leave.history_entry.lock().unwrap();
            assert!(!hl.in_alt_screen());
            assert!(hl.screen_snapshot().is_none());
            assert!(hl.tail(4096).0.contains("NOW_IN_PRIMARY"));
        }

        let mgr_shutdown = Arc::clone(&core.manager);
        drop((att_enter, att_leave, core, rt));
        mgr_shutdown.connect_existing_and_ensure_primary().unwrap();
        let _ = mgr_shutdown.shutdown_all(1500);
        assert!(wait_until(Duration::from_secs(3), || host.is_finished()));
        host.join();
    }

    #[test]
    fn transport_disconnect_during_attach_does_not_tombstone_and_allows_reconnect() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = PtyHostPaths {
            control_dir: tmp.path().join("ctrl-n1"),
            runtime_dir: tmp.path().join("rt-n1"),
            terminal_dir: tmp.path().join("term-n1"),
        };
        ensure_dir_0700(&paths.control_dir).unwrap();
        ensure_dir_0700(&paths.runtime_dir).unwrap();
        ensure_dir_0700(&paths.terminal_dir).unwrap();

        let host_id = HostId::parse("h-n1").unwrap();
        let sha = "f".repeat(64);
        let tok_path = token_file_path(&paths.control_dir, &host_id);
        std::fs::write(&tok_path, "9".repeat(64)).unwrap();
        std::fs::set_permissions(&tok_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let sock_path = socket_path_for(&paths.runtime_dir, &host_id).unwrap();
        let listener = UnixListener::bind(&sock_path).unwrap();
        let pid = std::process::id();
        let started_at = kaya_pty_host::vt_state::process_started_at(pid as i32).max(1);
        {
            let _lk = ClientRegLock::acquire(&paths.control_dir).unwrap();
            write_manifest_atomic(
                &paths.control_dir,
                &RegistryManifest {
                    schema_version: 1,
                    hosts: vec![HostRecord {
                        host_id: host_id.clone(),
                        protocol_version: PTY_HOST_PROTOCOL_VERSION,
                        binary_version: "1.2.0".into(),
                        binary_sha256: sha.clone(),
                        pid,
                        started_at,
                        socket_path: sock_path.to_string_lossy().into_owned(),
                        token_file: tok_path.to_string_lossy().into_owned(),
                        role: HostRole::Primary,
                    }],
                },
            )
            .unwrap();
        }
        let pane = PaneId::parse("pane-n1-rec").unwrap();
        let hs = HostSessionId::parse("hs-n1-same").unwrap();
        let (hid_s, sha_s, p_s, hs_s) = (host_id.clone(), sha.clone(), pane.clone(), hs.clone());
        let srv = std::thread::spawn(move || {
            for attempt in 0..2 {
                let Ok((stream, _)) = listener.accept() else {
                    return;
                };
                while let Ok(Some(frame)) = recv_frame_with_fd(&stream) {
                    let Ok(req) = serde_json::from_slice::<ControlRequest>(&frame.payload) else {
                        break;
                    };
                    let resp = match req {
                        ControlRequest::Hello { .. } => ControlResponse::HelloAck {
                            protocol_version: PTY_HOST_PROTOCOL_VERSION,
                            host_id: hid_s.clone(),
                            binary_version: "1.2.0".into(),
                            binary_sha256: sha_s.clone(),
                            role: HostRole::Primary,
                            sessions: vec![SessionSummary {
                                host_session_id: hs_s.clone(),
                                pane_id: p_s.clone(),
                                alive: true,
                                shell_pid: Some(4242),
                                cols: 80,
                                rows: 24,
                                has_alt_screen: false,
                            }],
                        },
                        ControlRequest::AttachBackend { .. } if attempt == 0 => {
                            // Drop connection abruptly -> client rpc returns Err(SessionClosed).
                            break;
                        }
                        ControlRequest::AttachBackend { .. } => ControlResponse::AttachBackendAck {
                            host_session_id: hs_s.clone(),
                            shell_pid: Some(4242),
                            cols: 80,
                            rows: 24,
                            screen_text_seed: "RECONNECTED_OK".into(),
                            has_alt_screen: false,
                            offset: ScrollbackOffset::default(),
                            agy_status: None,
                        },
                        ControlRequest::DetachClient => {
                            let _ = send_frame(
                                &stream,
                                FrameKind::ControlResp,
                                &serde_json::to_vec(&ControlResponse::Ok).unwrap(),
                            );
                            break;
                        }
                        _ => ControlResponse::Ok,
                    };
                    if send_frame(
                        &stream,
                        FrameKind::ControlResp,
                        &serde_json::to_vec(&resp).unwrap(),
                    )
                    .is_err()
                    {
                        break;
                    }
                }
            }
        });

        let rt = HostedRuntime::new_enabled(
            paths,
            Some(PtyHostArtifact {
                source_path: PathBuf::from("/unused"),
                sha256: sha,
                version: "1.2.0".into(),
            }),
            "4.0.0".into(),
        );
        let cat = kaya_core::agents::catalog::load_catalog_from(None);
        // Attempt 1: transport drops during AttachBackend -> must NOT tombstone!
        assert!(rt.backend_attach_surviving_sessions(&cat).is_empty());
        assert!(
            !rt.core
                .as_ref()
                .unwrap()
                .inner
                .lock()
                .exited_sessions
                .contains(&(host_id, hs.clone())),
            "transport disconnect must NOT tombstone surviving session generation"
        );
        // Attempt 2: reconnect rediscovers the SAME (host_id, hs) and attaches cleanly!
        let reconnected = rt.backend_attach_surviving_sessions(&cat);
        assert_eq!(reconnected.len(), 1);
        assert_eq!(reconnected[0].pane_id, pane.as_str());
        assert_eq!(reconnected[0].host_session_id, hs.as_str());
        assert!(reconnected[0]
            .history_entry
            .lock()
            .unwrap()
            .tail(4096)
            .0
            .contains("RECONNECTED_OK"));

        drop((reconnected, rt));
        let _ = srv.join();
    }

    #[test]
    fn session_exited_before_commit_rejects_insertion_without_scrollback_or_routing() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = PtyHostPaths {
            control_dir: tmp.path().join("ctrl-n2"),
            runtime_dir: tmp.path().join("rt-n2"),
            terminal_dir: tmp.path().join("term-n2"),
        };
        let sha = "7".repeat(64);
        let host_id = HostId::parse("h-n2").unwrap();
        let host = HostServer::start(HostServerConfig {
            host_id: host_id.clone(),
            binary_version: "1.2.0".into(),
            binary_sha256: sha.clone(),
            control_dir: paths.control_dir.clone(),
            runtime_dir: paths.runtime_dir.clone(),
            terminal_dir: paths.terminal_dir.clone(),
            idle_grace: Duration::from_secs(30),
            initial_role: HostRole::Primary,
        })
        .unwrap();

        let pane_id = PaneId::parse("pane-n2-exit").unwrap();
        let log_path = paths.terminal_dir.join("pane-n2-exit.log");
        {
            let boot_mgr = PtyHostManager::new(
                paths.clone(),
                Some(PtyHostArtifact {
                    source_path: PathBuf::from("/never-spawned"),
                    sha256: sha.clone(),
                    version: "1.2.0".into(),
                }),
                "4.0.0".into(),
                Arc::new(|_, _| {}),
            );
            boot_mgr.connect_existing_and_ensure_primary().unwrap();
            let conn = boot_mgr.primary_conn().unwrap();
            let _ = conn
                .rpc(
                    &ControlRequest::CreateSession {
                        pane_id: pane_id.clone(),
                        host_session_id: None,
                        shell: "/bin/sh".into(),
                        args: vec![],
                        cwd: None,
                        env: vec![],
                        zdotdir_path: None,
                        cols: 80,
                        rows: 24,
                        scrollback_enabled: true,
                    },
                    DEFAULT_RPC_TIMEOUT,
                )
                .unwrap();
            boot_mgr.detach_all_clients();
        }

        let rt = HostedRuntime::new_enabled(
            paths,
            Some(PtyHostArtifact {
                source_path: PathBuf::from("/never-spawned"),
                sha256: sha,
                version: "1.2.0".into(),
            }),
            "4.0.0".into(),
        );
        let core = Arc::clone(rt.core.as_ref().unwrap());
        let weak_core = Arc::downgrade(&core);
        let summary = core
            .manager
            .connect_existing_and_ensure_primary()
            .unwrap()
            .into_iter()
            .find(|s| s.pane_id == pane_id)
            .unwrap();
        let hs = summary.host_session_id.clone();

        // Inject SessionExited in pre-commit hook while conn is still alive, !shutting_down,
        // and !panes.contains_key -> ONLY `g.exited_sessions.contains(&key)` rejects insertion!
        let cat = kaya_core::agents::catalog::load_catalog_from(None);
        let res = attach_one_surviving_with_hook(&core, summary, &cat, || {
            handle_host_event(
                &weak_core,
                host_id.clone(),
                HostEvent::SessionExited {
                    host_session_id: hs.clone(),
                    pane_id: pane_id.clone(),
                    exit_code: Some(0),
                },
            );
        });
        assert!(
            res.is_none(),
            "SessionExited before commit must reject pane insertion"
        );
        {
            let g = core.inner.lock();
            assert!(!g.panes.contains_key(&pane_id));
            assert!(!g.session_to_pane.contains_key(&(host_id, hs)));
        }
        assert!(
            lookup_hosted_scrollback(&log_path, None).is_none(),
            "rejected exited session must NOT leave scrollback registration"
        );

        let mgr_shutdown = Arc::clone(&core.manager);
        drop((core, rt));
        mgr_shutdown.connect_existing_and_ensure_primary().unwrap();
        let _ = mgr_shutdown.shutdown_all(1500);
        assert!(wait_until(Duration::from_secs(3), || host.is_finished()));
        host.join();
    }
}
