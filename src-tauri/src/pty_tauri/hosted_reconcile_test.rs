#[cfg(unix)]
mod unix_tests {
    use super::super::{
        ensure_primary_serialized, ensure_primary_with_epoch, filter_blocked_discoveries,
        has_pending_orphan_for_pane, reap_or_enqueue_orphan, reap_or_enqueue_pane_orphan,
        reconcile_pending_orphans, record_exited_or_shutting_down, record_exited_or_stale,
        PrimaryConnectErr,
    };
    use crate::pty_host_client::conn::{write_manifest_atomic, ClientRegLock, DEFAULT_RPC_TIMEOUT};
    use crate::pty_host_client::manager::PtyHostPaths;
    use crate::pty_host_client::transport::{ensure_dir_0700, recv_frame_with_fd, send_frame};
    use crate::pty_host_client::PtyHostArtifact;
    use crate::pty_tauri::hosted::HostedRuntime;
    use crate::pty_tauri::hosted_attach::attach_one_surviving_with_hook;
    use crate::pty_tauri::hosted_scrollback::lookup_hosted_scrollback;
    use kaya_core::agents::catalog::Catalog;
    use kaya_pty_host::server::{HostServer, HostServerConfig, HostServerHandle};
    use kaya_pty_protocol::{
        registry_path, socket_path_for, token_file_path, ControlRequest, ControlResponse,
        FrameKind, HostErrorCode, HostId, HostRecord, HostRole, HostSessionId, PaneId,
        RegistryManifest, SessionSummary, PTY_HOST_PROTOCOL_VERSION,
    };
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
    use std::sync::{mpsc, Arc, Mutex};
    use std::time::{Duration, Instant};

    fn start_real_server(
        tmp: &tempfile::TempDir,
        tag: &str,
    ) -> (PtyHostPaths, PtyHostArtifact, HostId, HostServerHandle) {
        let paths = PtyHostPaths {
            control_dir: tmp.path().join(format!("ctrl-{tag}")),
            runtime_dir: tmp.path().join(format!("rt-{tag}")),
            terminal_dir: tmp.path().join(format!("term-{tag}")),
        };
        let sha = "d".repeat(64);
        let hid = HostId::parse(&format!("h-{tag}")).unwrap();
        let server = HostServer::start(HostServerConfig {
            host_id: hid.clone(),
            binary_version: "1.2.0".into(),
            binary_sha256: sha.clone(),
            control_dir: paths.control_dir.clone(),
            runtime_dir: paths.runtime_dir.clone(),
            terminal_dir: paths.terminal_dir.clone(),
            idle_grace: Duration::from_secs(60),
            initial_role: HostRole::Primary,
        })
        .unwrap();
        let art = PtyHostArtifact {
            source_path: PathBuf::from("/nonexistent/kaya-pty-host"),
            sha256: sha,
            version: "1.2.0".into(),
        };
        (paths, art, hid, server)
    }

    fn write_manifest_single(
        paths: &PtyHostPaths,
        hid: &HostId,
        sha: &str,
    ) -> (PathBuf, UnixListener) {
        ensure_dir_0700(&paths.control_dir).unwrap();
        ensure_dir_0700(&paths.runtime_dir).unwrap();
        ensure_dir_0700(&paths.terminal_dir).unwrap();
        let tok_path = token_file_path(&paths.control_dir, hid);
        std::fs::write(&tok_path, "a".repeat(64)).unwrap();
        std::fs::set_permissions(&tok_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let sock_path = socket_path_for(&paths.runtime_dir, hid).unwrap();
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
                        host_id: hid.clone(),
                        protocol_version: PTY_HOST_PROTOCOL_VERSION,
                        binary_version: "1.2.0".into(),
                        binary_sha256: sha.to_owned(),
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
        (sock_path, listener)
    }

    #[test]
    fn b1_teardown_serializes_fallback_reconcile_dial_and_blocks_queued_items() {
        // [B1] + P2: Paused fallback `dial_manifest_host` holds ONLY `connect_gate` (NOT
        // `manager.connect_lock`!), proving `teardown_blocking` genuinely waits on `connect_gate`,
        // server-side open connection count drops to 0 before teardown returns, and queued item #2
        // initiates ZERO subsequent connections.
        let tmp = tempfile::tempdir().unwrap();
        let sha = "e".repeat(64);
        let hid = HostId::parse("h-b1-fb").unwrap();
        let paths = PtyHostPaths {
            control_dir: tmp.path().join("ctrl-b1"),
            runtime_dir: tmp.path().join("rt-b1"),
            terminal_dir: tmp.path().join("term-b1"),
        };
        let (_sock, listener) = write_manifest_single(&paths, &hid, &sha);
        let accepted = Arc::new(AtomicUsize::new(0));
        let open_conns = Arc::new(AtomicUsize::new(0));
        let (hello_in_tx, hello_in_rx) = mpsc::channel();
        let (hello_go_tx, hello_go_rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let (acc_s, open_s, stop_s, hid_s, sha_s) = (
            Arc::clone(&accepted),
            Arc::clone(&open_conns),
            Arc::clone(&stop),
            hid.clone(),
            sha.clone(),
        );
        listener.set_nonblocking(true).unwrap();
        let srv = std::thread::spawn(move || {
            let mut hs = Vec::new();
            let hello_in = Mutex::new(Some(hello_in_tx));
            let hello_go = Arc::new(Mutex::new(Some(hello_go_rx)));
            while !stop_s.load(SeqCst) {
                let Ok((stream, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                };
                stream.set_nonblocking(false).unwrap();
                acc_s.fetch_add(1, SeqCst);
                open_s.fetch_add(1, SeqCst);
                let in_tx = hello_in.lock().unwrap().take();
                let go_rx = hello_go.lock().unwrap().take();
                let (open_c, hid_c, sha_c) = (Arc::clone(&open_s), hid_s.clone(), sha_s.clone());
                hs.push(std::thread::spawn(move || {
                    while let Ok(Some(frame)) = recv_frame_with_fd(&stream) {
                        let Ok(req) = serde_json::from_slice::<ControlRequest>(&frame.payload)
                        else {
                            break;
                        };
                        match req {
                            ControlRequest::Hello { .. } => {
                                if let Some(tx) = in_tx.as_ref() {
                                    let _ = tx.send(());
                                }
                                if let Some(rx) = go_rx.as_ref() {
                                    let _ = rx.recv_timeout(Duration::from_secs(5));
                                }
                                let resp = ControlResponse::HelloAck {
                                    protocol_version: PTY_HOST_PROTOCOL_VERSION,
                                    host_id: hid_c.clone(),
                                    binary_version: "1.2.0".into(),
                                    binary_sha256: sha_c.clone(),
                                    role: HostRole::Primary,
                                    sessions: vec![],
                                };
                                let _ = send_frame(
                                    &stream,
                                    FrameKind::ControlResp,
                                    &serde_json::to_vec(&resp).unwrap(),
                                );
                            }
                            ControlRequest::CloseSession { .. } => {
                                let _ = send_frame(
                                    &stream,
                                    FrameKind::ControlResp,
                                    &serde_json::to_vec(&ControlResponse::Ok).unwrap(),
                                );
                            }
                            ControlRequest::DetachClient => {
                                let _ = send_frame(
                                    &stream,
                                    FrameKind::ControlResp,
                                    &serde_json::to_vec(&ControlResponse::Ok).unwrap(),
                                );
                                break;
                            }
                            _ => break,
                        }
                    }
                    open_c.fetch_sub(1, SeqCst);
                }));
            }
            for h in hs {
                let _ = h.join();
            }
        });

        let art = PtyHostArtifact {
            source_path: PathBuf::from("/nonexistent/kaya-pty-host"),
            sha256: sha,
            version: "1.2.0".into(),
        };
        let rt = HostedRuntime::new_enabled(paths, Some(art), "1.2.0".into());
        let core = Arc::clone(rt.core.as_ref().unwrap());
        {
            let mut g = core.inner.lock();
            g.pending_orphan_closes
                .insert((hid.clone(), HostSessionId::parse("hs-b1-1").unwrap()));
            g.pending_orphan_closes
                .insert((hid.clone(), HostSessionId::parse("hs-b1-2").unwrap()));
        }
        let core_rec = Arc::clone(&core);
        let t_rec = std::thread::spawn(move || reconcile_pending_orphans(&core_rec));

        // Wait until item #1 is paused inside fallback dial Hello (holding connect_gate ONLY).
        assert!(hello_in_rx.recv_timeout(Duration::from_secs(3)).is_ok());
        assert_eq!(open_conns.load(SeqCst), 1);

        let (td_done_tx, td_done_rx) = mpsc::channel();
        let core_td = Arc::clone(&core);
        let t_td = std::thread::spawn(move || {
            core_td.teardown_blocking();
            let _ = td_done_tx.send(());
        });
        let dl = Instant::now() + Duration::from_secs(2);
        while !core.inner.lock().shutting_down && Instant::now() < dl {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(core.inner.lock().shutting_down);
        assert!(
            td_done_rx.recv_timeout(Duration::from_millis(80)).is_err(),
            "teardown_blocking MUST wait strictly on connect_gate while fallback dial is active"
        );

        let _ = hello_go_tx.send(());
        t_rec.join().unwrap();
        assert!(td_done_rx.recv_timeout(Duration::from_secs(3)).is_ok());
        t_td.join().unwrap();

        // Wait briefly for server connection handler to observe EOF after DetachClient.
        let dl2 = Instant::now() + Duration::from_secs(2);
        while open_conns.load(SeqCst) > 0 && Instant::now() < dl2 {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            open_conns.load(SeqCst),
            0,
            "server must have ZERO open connections after teardown_blocking returns"
        );
        assert_eq!(
            accepted.load(SeqCst),
            1,
            "queued orphan #2 must NOT open a second connection after shutdown"
        );
        assert_eq!(core.manager.status_snapshot().active_host_count, 0);

        // Also test ensure_primary_serialized paused before connect_gate returns ShuttingDown cleanly.
        assert_eq!(
            ensure_primary_serialized(&core, || {}).err(),
            Some(PrimaryConnectErr::ShuttingDown)
        );
        drop((core, rt));
        stop.store(true, SeqCst);
        let _ = srv.join();
    }

    #[test]
    fn b2_b4_b5_orphan_commit_race_eviction_boundary_and_rediscovery_filter() {
        let tmp = tempfile::tempdir().unwrap();
        let (paths, art, hid, server) = start_real_server(&tmp, "b245");

        // Seed 3 sessions on real host: pane-keep, pane-b2 (already committed before reap),
        // and pane-b5 (paused in before_commit while 4,100 tombstones evict exited_sessions!).
        let rt1 = HostedRuntime::new_enabled(paths.clone(), Some(art.clone()), "1.2.0".into());
        let core1 = Arc::clone(rt1.core.as_ref().unwrap());
        core1.manager.connect_existing_and_ensure_primary().unwrap();
        let c1 = core1.manager.primary_conn().unwrap();
        let hs_keep = HostSessionId::parse("hs-keep-survive").unwrap();
        let hs_b2 = HostSessionId::parse("hs-b2-committed").unwrap();
        let hs_b5 = HostSessionId::parse("hs-b5-evicted").unwrap();
        for (p, hs) in [
            ("pane-keep-survive", &hs_keep),
            ("pane-b2-committed", &hs_b2),
            ("pane-b5-evicted", &hs_b5),
        ] {
            let (resp, fd) = c1
                .rpc(
                    &ControlRequest::CreateSession {
                        pane_id: PaneId::parse(p).unwrap(),
                        host_session_id: Some(hs.clone()),
                        shell: "/bin/sh".into(),
                        args: vec!["-c".into(), "sleep 30".into()],
                        cwd: None,
                        env: vec![],
                        zdotdir_path: None,
                        cols: 80,
                        rows: 24,
                        scrollback_enabled: false,
                    },
                    DEFAULT_RPC_TIMEOUT,
                )
                .unwrap();
            drop(fd);
            assert!(matches!(resp, ControlResponse::CreateSessionAck { .. }));
        }
        drop((c1, core1, rt1));

        // P2: Suppress event router (no-op callback) so SessionExited NEVER satisfies assertions
        // independently of orphan reconciliation!
        let rt2 =
            HostedRuntime::new_with_event_router(paths.clone(), Some(art), "1.2.0".into(), |_| {
                Arc::new(|_, _| {})
            });
        let core2 = Arc::clone(rt2.core.as_ref().unwrap());
        let c2 = ensure_primary_serialized(&core2, || {}).unwrap();
        assert!(c2.is_alive());

        // [B2]: Attach commits pane-b2-committed BEFORE reap_or_enqueue_orphan runs (with zero
        // SessionExited delivered!) -> reap MUST atomically clean up panes, session_to_pane,
        // scrollback ownership, AND manager route!
        let pane_b2 = PaneId::parse("pane-b2-committed").unwrap();
        let att_b2 = attach_one_surviving_with_hook(
            &core2,
            SessionSummary {
                host_session_id: hs_b2.clone(),
                pane_id: pane_b2.clone(),
                alive: true,
                shell_pid: None,
                cols: 80,
                rows: 24,
                has_alt_screen: false,
            },
            &Catalog::default(),
            || {},
        )
        .expect("b2 attach must commit before reap");
        let log_b2 = paths.terminal_dir.join("pane-b2-committed.log");
        assert!(lookup_hosted_scrollback(&log_b2, None).is_some());
        drop(att_b2);
        assert!(reap_or_enqueue_orphan(&core2, hid.clone(), hs_b2.clone()));
        assert!(!core2.inner.lock().panes.contains_key(&pane_b2));
        assert!(!core2
            .inner
            .lock()
            .session_to_pane
            .contains_key(&(hid.clone(), hs_b2.clone())));
        assert!(
            lookup_hosted_scrollback(&log_b2, None).is_none(),
            "committed orphan scrollback ownership must be retired"
        );
        assert!(core2.manager.conn_for_pane(&pane_b2).is_none());

        // [B5]: In-flight attach pauses at before_commit -> orphan closes hs_b5 AND 4,100 other
        // tombstones completely evict (hid, hs_b5) from exited_sessions (with zero SessionExited!)
        // -> commit MUST STILL be rejected via inflight_attaches cancellation!
        let pane_b5 = PaneId::parse("pane-b5-evicted").unwrap();
        let core_h = Arc::clone(&core2);
        let hid_h = hid.clone();
        let hs_h = hs_b5.clone();
        let res_b5 = attach_one_surviving_with_hook(
            &core2,
            SessionSummary {
                host_session_id: hs_b5.clone(),
                pane_id: pane_b5.clone(),
                alive: true,
                shell_pid: None,
                cols: 80,
                rows: 24,
                has_alt_screen: false,
            },
            &Catalog::default(),
            move || {
                assert!(reap_or_enqueue_orphan(&core_h, hid_h.clone(), hs_h.clone()));
                // Evict (hid_h, hs_h) from 4096-entry exited_sessions ring!
                let mut g = core_h.inner.lock();
                for i in 0..4100 {
                    g.exited_sessions.push_front((
                        hid_h.clone(),
                        HostSessionId::parse(&format!("hs-evict-{i}")).unwrap(),
                    ));
                }
                g.exited_sessions.truncate(4096);
                assert!(!g.exited_sessions.contains(&(hid_h, hs_h)));
                assert!(g.pending_orphan_closes.is_empty());
            },
        );
        assert!(
            res_b5.is_none(),
            "eviction-independent inflight cancel must block stale attach resurrection"
        );
        assert!(!core2.inner.lock().panes.contains_key(&pane_b5));
        assert!(core2.inner.lock().inflight_attaches.is_empty());

        // [B4]: Rediscovered orphan MUST be removed from manager routing & live_pane_ids while
        // preserving replacement session on same pane_id!
        let pane_rep = PaneId::parse("pane-b4-rep").unwrap();
        let hs_old = HostSessionId::parse("hs-b4-old-orphan").unwrap();
        let hs_new = HostSessionId::parse("hs-b4-new-live").unwrap();
        core2
            .inner
            .lock()
            .pending_orphan_closes
            .insert((hid.clone(), hs_old.clone()));
        // Case 4a: manager maps pane_rep -> old orphan => filter unregisters it from live_pane_ids.
        core2
            .manager
            .register_pane(pane_rep.clone(), hid.clone(), hs_old.clone());
        let kept = filter_blocked_discoveries(
            &core2,
            vec![(
                hid.clone(),
                SessionSummary {
                    host_session_id: hs_old.clone(),
                    pane_id: pane_rep.clone(),
                    alive: true,
                    shell_pid: None,
                    cols: 80,
                    rows: 24,
                    has_alt_screen: false,
                },
            )],
        );
        assert!(kept.is_empty());
        assert!(core2.manager.conn_for_pane(&pane_rep).is_none());
        assert!(!core2
            .manager
            .status_snapshot()
            .live_pane_ids
            .contains(&"pane-b4-rep".to_string()));
        // Case 4b: manager maps pane_rep -> replacement hs_new => filtering hs_old preserves hs_new!
        core2
            .manager
            .register_pane(pane_rep.clone(), hid.clone(), hs_new.clone());
        let _ = filter_blocked_discoveries(
            &core2,
            vec![(
                hid.clone(),
                SessionSummary {
                    host_session_id: hs_old.clone(),
                    pane_id: pane_rep.clone(),
                    alive: true,
                    shell_pid: None,
                    cols: 80,
                    rows: 24,
                    has_alt_screen: false,
                },
            )],
        );
        assert_eq!(
            core2.manager.conn_for_pane(&pane_rep).map(|(_, hs)| hs),
            Some(hs_new)
        );
        core2
            .inner
            .lock()
            .pending_orphan_closes
            .remove(&(hid, hs_old));

        // Only pane-keep-survive attaches cleanly!
        let attached = rt2.backend_attach_surviving_sessions(&Catalog::default());
        assert_eq!(attached.len(), 1);
        assert_eq!(attached[0].pane_id, "pane-keep-survive");

        drop((attached, c2));
        let _ = core2.manager.shutdown_all(1500);
        drop((core2, rt2));
        server.request_shutdown();
        server.join();
    }

    #[test]
    fn b3_malformed_registry_never_overwritten_by_working_artifact_spawn_and_recovers() {
        let tmp = tempfile::tempdir().unwrap();
        let (paths, _art, hid, server) = start_real_server(&tmp, "b3corrupt");
        // Create a real executable script artifact with valid SHA-256 so spawn_primary WOULD run
        // if admission used permissive manifest decoding!
        let fake_bin = tmp.path().join("fake-kaya-pty-host");
        let spawn_marker = tmp.path().join("spawned.marker");
        let script = format!(
            "#!/bin/sh\necho spawned > \"{}\"\nexit 1\n",
            spawn_marker.display()
        );
        std::fs::write(&fake_bin, script.as_bytes()).unwrap();
        std::fs::set_permissions(&fake_bin, std::fs::Permissions::from_mode(0o700)).unwrap();
        let bin_sha: String = Sha256::digest(script.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let working_art = PtyHostArtifact {
            source_path: fake_bin,
            sha256: bin_sha,
            version: "1.2.0".into(),
        };

        // Seed hs1 + hs2 on real host, then close client conn.
        let seed = HostedRuntime::new_enabled(paths.clone(), None, "1.2.0".into());
        let c = seed
            .core
            .as_ref()
            .unwrap()
            .manager
            .dial_manifest_host(&hid)
            .unwrap()
            .unwrap();
        let hs1 = HostSessionId::parse("hs-b3-orphan").unwrap();
        let hs2 = HostSessionId::parse("hs-b3-keep").unwrap();
        for (p, hs) in [("pane-b3-orp", &hs1), ("pane-b3-keep", &hs2)] {
            let (resp, fd) = c
                .rpc(
                    &ControlRequest::CreateSession {
                        pane_id: PaneId::parse(p).unwrap(),
                        host_session_id: Some(hs.clone()),
                        shell: "/bin/sh".into(),
                        args: vec!["-c".into(), "sleep 30".into()],
                        cwd: None,
                        env: vec![],
                        zdotdir_path: None,
                        cols: 80,
                        rows: 24,
                        scrollback_enabled: false,
                    },
                    DEFAULT_RPC_TIMEOUT,
                )
                .unwrap();
            drop(fd);
            assert!(matches!(resp, ControlResponse::CreateSessionAck { .. }));
        }
        c.close_client();
        drop(seed);

        let rt = HostedRuntime::new_enabled(paths.clone(), Some(working_art), "1.2.0".into());
        let core = Arc::clone(rt.core.as_ref().unwrap());

        // Corrupt registry.json while real host is still running!
        let reg = registry_path(&paths.control_dir);
        let saved = std::fs::read(&reg).unwrap();
        let corrupt = b"{malformed-registry-json";
        std::fs::write(&reg, corrupt).unwrap();

        assert!(!reap_or_enqueue_orphan(&core, hid.clone(), hs1.clone()));
        assert!(core
            .inner
            .lock()
            .pending_orphan_closes
            .contains(&(hid.clone(), hs1.clone())));

        // Repeated connection attempts with a working artifact MUST fail strictly with InvalidFrame,
        // MUST NOT spawn a replacement host or overwrite registry.json, and MUST keep hs1 queued!
        for _ in 0..2 {
            assert!(matches!(
                ensure_primary_serialized(&core, || {}),
                Err(PrimaryConnectErr::Unavailable(ref m)) if m.contains("InvalidFrame")
            ));
            assert!(rt
                .backend_attach_surviving_sessions(&Catalog::default())
                .is_empty());
        }
        assert!(
            !spawn_marker.exists(),
            "working artifact must NEVER spawn over a corrupt manifest"
        );
        assert_eq!(std::fs::read(&reg).unwrap(), corrupt);
        assert!(core
            .inner
            .lock()
            .pending_orphan_closes
            .contains(&(hid.clone(), hs1.clone())));

        // Restore valid manifest -> reconcile reaps ONLY hs1, leaving hs2 intact!
        std::fs::write(&reg, &saved).unwrap();
        reconcile_pending_orphans(&core);
        assert!(core.inner.lock().pending_orphan_closes.is_empty());
        let probe = core.manager.dial_manifest_host(&hid).unwrap().unwrap();
        let live_ids: Vec<_> = probe
            .initial_sessions
            .iter()
            .filter(|s| s.alive)
            .map(|s| s.host_session_id.clone())
            .collect();
        probe.close_client();
        assert!(!live_ids.contains(&hs1));
        assert!(live_ids.contains(&hs2));

        let _ = core.manager.connect_existing_and_ensure_primary();
        let _ = core.manager.shutdown_all(1500);
        drop((core, rt));
        server.request_shutdown();
        server.join();
    }

    #[test]
    fn b6_failed_close_retains_beyond_256_blocks_attach_zero_rpc_and_recovers_all() {
        let tmp = tempfile::tempdir().unwrap();
        let sha = "c".repeat(64);
        let hid = HostId::parse("h-retry-close").unwrap();
        let paths = PtyHostPaths {
            control_dir: tmp.path().join("ctrl-rc"),
            runtime_dir: tmp.path().join("rt-rc"),
            terminal_dir: tmp.path().join("term-rc"),
        };
        let (_sock, listener) = write_manifest_single(&paths, &hid, &sha);
        let fail_close = Arc::new(AtomicBool::new(true));
        let closed_targets = Arc::new(Mutex::new(Vec::<HostSessionId>::new()));
        let attach_reqs = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let (fc, ct, ar, st, hid_s, sha_s) = (
            Arc::clone(&fail_close),
            Arc::clone(&closed_targets),
            Arc::clone(&attach_reqs),
            Arc::clone(&stop),
            hid.clone(),
            sha.clone(),
        );
        listener.set_nonblocking(true).unwrap();
        let srv = std::thread::spawn(move || {
            let mut conns = Vec::new();
            while !st.load(SeqCst) {
                let Ok((stream, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                };
                stream.set_nonblocking(false).unwrap();
                let (fc, ct, ar, hid_c, sha_c) = (
                    Arc::clone(&fc),
                    Arc::clone(&ct),
                    Arc::clone(&ar),
                    hid_s.clone(),
                    sha_s.clone(),
                );
                conns.push(std::thread::spawn(move || {
                    while let Ok(Some(frame)) = recv_frame_with_fd(&stream) {
                        let Ok(req) = serde_json::from_slice::<ControlRequest>(&frame.payload)
                        else {
                            break;
                        };
                        match req {
                            ControlRequest::Hello { .. } => {
                                let resp = ControlResponse::HelloAck {
                                    protocol_version: PTY_HOST_PROTOCOL_VERSION,
                                    host_id: hid_c.clone(),
                                    binary_version: "1.2.0".into(),
                                    binary_sha256: sha_c.clone(),
                                    role: HostRole::Primary,
                                    sessions: vec![],
                                };
                                let _ = send_frame(
                                    &stream,
                                    FrameKind::ControlResp,
                                    &serde_json::to_vec(&resp).unwrap(),
                                );
                            }
                            ControlRequest::AttachBackend { .. } => {
                                ar.fetch_add(1, SeqCst);
                                let _ = send_frame(
                                    &stream,
                                    FrameKind::ControlResp,
                                    &serde_json::to_vec(&ControlResponse::Error {
                                        code: HostErrorCode::NotFound,
                                        message: "unexpected attach".into(),
                                    })
                                    .unwrap(),
                                );
                            }
                            ControlRequest::CloseSession { host_session_id } => {
                                ct.lock().unwrap().push(host_session_id);
                                let resp = if fc.load(SeqCst) {
                                    ControlResponse::Error {
                                        code: HostErrorCode::Busy,
                                        message: "transient busy".into(),
                                    }
                                } else {
                                    ControlResponse::Ok
                                };
                                let _ = send_frame(
                                    &stream,
                                    FrameKind::ControlResp,
                                    &serde_json::to_vec(&resp).unwrap(),
                                );
                            }
                            ControlRequest::DetachClient => {
                                let _ = send_frame(
                                    &stream,
                                    FrameKind::ControlResp,
                                    &serde_json::to_vec(&ControlResponse::Ok).unwrap(),
                                );
                                break;
                            }
                            _ => break,
                        }
                    }
                }));
            }
            for h in conns {
                let _ = h.join();
            }
        });

        let art = PtyHostArtifact {
            source_path: PathBuf::from("/nonexistent/kaya-pty-host"),
            sha256: sha,
            version: "1.2.0".into(),
        };
        let rt = HostedRuntime::new_enabled(paths, Some(art), "1.2.0".into());
        let core = Arc::clone(rt.core.as_ref().unwrap());
        core.manager.connect_existing_and_ensure_primary().unwrap();

        let mut expected_ids = Vec::with_capacity(257);
        {
            let mut g = core.inner.lock();
            for i in 0..256 {
                let id = HostSessionId::parse(&format!("hs-pre-{i}")).unwrap();
                expected_ids.push(id.clone());
                g.pending_orphan_closes.insert((hid.clone(), id));
            }
        }
        let hs257 = HostSessionId::parse("hs-busy-257").unwrap();
        expected_ids.push(hs257.clone());
        let pane257 = PaneId::parse("pane-busy-257").unwrap();
        assert!(!reap_or_enqueue_pane_orphan(
            &core,
            Some(&pane257),
            hid.clone(),
            hs257.clone()
        ));
        assert_eq!(core.inner.lock().pending_orphan_closes.len(), 257);
        assert!(has_pending_orphan_for_pane(&core, &pane257));
        assert_eq!(closed_targets.lock().unwrap().as_slice(), &[hs257.clone()]);

        // 257th orphan blocked from AttachBackend with ZERO AttachBackend RPCs AND route cleared!
        core.manager
            .register_pane(pane257.clone(), hid.clone(), hs257.clone());
        let blocked = attach_one_surviving_with_hook(
            &core,
            SessionSummary {
                host_session_id: hs257.clone(),
                pane_id: pane257.clone(),
                alive: true,
                shell_pid: None,
                cols: 80,
                rows: 24,
                has_alt_screen: false,
            },
            &Catalog::default(),
            || {},
        );
        assert!(blocked.is_none());
        assert_eq!(
            attach_reqs.load(SeqCst),
            0,
            "blocked orphan must NEVER issue an AttachBackend RPC"
        );
        assert!(
            core.manager.conn_for_pane(&pane257).is_none(),
            "blocked attach guard must remove orphan route from manager"
        );
        assert!(
            has_pending_orphan_for_pane(&core, &pane257),
            "pending_orphan_panes must keep pane257 blocked even after manager route is removed"
        );

        // Allow CloseSession to succeed -> reconcile recovers ALL 257 with exact target multiset!
        fail_close.store(false, SeqCst);
        reconcile_pending_orphans(&core);
        assert!(core.inner.lock().pending_orphan_closes.is_empty());
        assert!(!has_pending_orphan_for_pane(&core, &pane257));
        let got = closed_targets.lock().unwrap().clone();
        assert_eq!(got.len(), 258, "1 initial Busy + 257 recovered closes");
        for id in &expected_ids {
            let want = if id == &hs257 { 2 } else { 1 };
            assert_eq!(got.iter().filter(|x| *x == id).count(), want, "id={id:?}");
        }

        drop((core, rt));
        stop.store(true, SeqCst);
        let _ = srv.join();
    }

    #[test]
    fn record_exited_tombstone_and_pending_orphan_panes_backfill_fallback_and_teardown() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = PtyHostPaths {
            control_dir: tmp.path().join("ctrl-l5c3e"),
            runtime_dir: tmp.path().join("rt-l5c3e"),
            terminal_dir: tmp.path().join("term-l5c3e"),
        };
        let rt = HostedRuntime::new_enabled(paths, None, "1.2.0".into());
        let core = Arc::clone(rt.core.as_ref().unwrap());
        let hid = HostId::parse("h-l5c3e-prim").unwrap();

        // 1. record_exited_or_shutting_down: normal dedup, exited_pre_ui clear, 4096 eviction.
        let hs0 = HostSessionId::parse("hs-rec-0").unwrap();
        let k0 = (hid.clone(), hs0.clone());
        {
            let mut g = core.inner.lock();
            g.exited_pre_ui.insert(
                k0.clone(),
                (
                    std::collections::VecDeque::from([(1, b"x".to_vec())]),
                    false,
                ),
            );
        }
        assert!(!record_exited_or_shutting_down(&core, k0.clone()));
        assert!(!record_exited_or_shutting_down(&core, k0.clone()));
        {
            let g = core.inner.lock();
            assert_eq!(g.exited_sessions.len(), 1);
            assert!(!g.exited_pre_ui.contains_key(&k0));
        }
        // Fill 4096 more entries -> k0 evicted together with any exited_pre_ui entry!
        {
            let mut g = core.inner.lock();
            g.exited_pre_ui
                .insert(k0.clone(), (std::collections::VecDeque::new(), true));
        }
        for i in 1..=4096usize {
            let k = (
                hid.clone(),
                HostSessionId::parse(&format!("hs-rec-{i}")).unwrap(),
            );
            assert!(!record_exited_or_shutting_down(&core, k));
        }
        {
            let g = core.inner.lock();
            assert_eq!(g.exited_sessions.len(), 4096);
            assert!(!g.exited_sessions.contains(&k0));
            assert!(!g.exited_pre_ui.contains_key(&k0));
        }

        // 2. filter_blocked_discoveries backfills pending_orphan_panes from pending_orphan_closes.
        let hs_bf = HostSessionId::parse("hs-bf").unwrap();
        let p_bf = PaneId::parse("pane-bf").unwrap();
        core.inner
            .lock()
            .pending_orphan_closes
            .insert((hid.clone(), hs_bf.clone()));
        assert!(!has_pending_orphan_for_pane(&core, &p_bf));
        let kept = filter_blocked_discoveries(
            &core,
            vec![(
                hid.clone(),
                SessionSummary {
                    host_session_id: hs_bf.clone(),
                    pane_id: p_bf.clone(),
                    alive: true,
                    shell_pid: None,
                    cols: 80,
                    rows: 24,
                    has_alt_screen: false,
                },
            )],
        );
        assert!(kept.is_empty());
        assert!(has_pending_orphan_for_pane(&core, &p_bf));

        // 3. reap_or_enqueue_orphan (pane_id=None) populates pending_orphan_panes via session_to_pane.
        // Use an unreachable corrupt manifest so try_close_on_host returns false and retains the orphan!
        ensure_dir_0700(&core.paths.control_dir).unwrap();
        std::fs::write(registry_path(&core.paths.control_dir), b"{broken").unwrap();
        let hs_fb = HostSessionId::parse("hs-fb").unwrap();
        let p_fb = PaneId::parse("pane-fb").unwrap();
        core.inner
            .lock()
            .session_to_pane
            .insert((hid.clone(), hs_fb.clone()), p_fb.clone());
        assert!(!reap_or_enqueue_orphan(&core, hid.clone(), hs_fb.clone()));
        assert!(has_pending_orphan_for_pane(&core, &p_fb));

        // 4. teardown_blocking clears pending_orphan_panes AND record_exited_or_shutting_down
        // returns true while clearing exited_pre_ui and suppressing new tombstones!
        core.teardown_blocking();
        assert!(!has_pending_orphan_for_pane(&core, &p_bf));
        assert!(!has_pending_orphan_for_pane(&core, &p_fb));
        assert!(core.inner.lock().pending_orphan_panes.is_empty());
        let k_sd = (hid, HostSessionId::parse("hs-after-sd").unwrap());
        core.inner
            .lock()
            .exited_pre_ui
            .insert(k_sd.clone(), (std::collections::VecDeque::new(), true));
        assert!(record_exited_or_shutting_down(&core, k_sd.clone()));
        assert!(!core.inner.lock().exited_pre_ui.contains_key(&k_sd));
        assert!(!core.inner.lock().exited_sessions.contains(&k_sd));
        drop((core, rt));
    }

    #[test]
    fn cleared_hosts_short_circuits_orphan_reap_and_epoch_barrier_rejects_stale_connect() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = PtyHostPaths {
            control_dir: tmp.path().join("ctrl-ep"),
            runtime_dir: tmp.path().join("rt-ep"),
            terminal_dir: tmp.path().join("term-ep"),
        };
        ensure_dir_0700(&paths.control_dir).unwrap();
        // Corrupt registry guarantees any manifest dial would fail if cleared_hosts did NOT short-circuit!
        std::fs::write(registry_path(&paths.control_dir), b"{broken").unwrap();
        let rt = HostedRuntime::new_enabled(paths, None, "1.2.0".into());
        let core = Arc::clone(rt.core.as_ref().unwrap());
        let hid = HostId::parse("h-cleared-1").unwrap();
        let hs = HostSessionId::parse("hs-cleared-1").unwrap();
        let pid = PaneId::parse("pane-cleared-1").unwrap();

        // 1. record_cleared_host is bounded at 1024 and causes reap_or_enqueue_pane_orphan to return
        // true immediately without touching pending_orphan_closes/panes or dialing corrupt manifest!
        {
            let mut g = core.inner.lock();
            for i in 0..1030 {
                g.record_cleared_host(HostId::parse(&format!("h-cap-{i}")).unwrap());
            }
            assert_eq!(g.cleared_hosts.len(), 1024);
            g.record_cleared_host(hid.clone());
        }
        assert!(reap_or_enqueue_pane_orphan(
            &core,
            Some(&pid),
            hid.clone(),
            hs.clone()
        ));
        assert!(!has_pending_orphan_for_pane(&core, &pid));
        assert!(core.inner.lock().pending_orphan_closes.is_empty());
        assert!(!core.inner.lock().exited_sessions.contains(&(hid, hs)));

        // 2. Entry-epoch mismatch & shutdown_all_active reject ensure_primary_with_epoch cleanly!
        let cur_epoch = core.inner.lock().epoch_if_running().unwrap();
        assert_eq!(
            ensure_primary_with_epoch(&core, Some(cur_epoch.wrapping_add(1)), || {}).err(),
            Some(PrimaryConnectErr::ShuttingDown)
        );
        core.inner.lock().shutdown_all_active = true;
        assert!(core.inner.lock().epoch_if_running().is_none());
        assert_eq!(
            ensure_primary_with_epoch(&core, None, || {}).err(),
            Some(PrimaryConnectErr::ShuttingDown)
        );
        core.inner.lock().shutdown_all_active = false;

        // 3. Epoch bump inside before_connect (simulating shutdown_all completing while contending on
        // connect_gate) rejects ensure_primary_with_epoch without spawning a daemon!
        let core_ep = Arc::clone(&core);
        assert_eq!(
            ensure_primary_with_epoch(&core, Some(cur_epoch), move || {
                let mut g = core_ep.inner.lock();
                g.shutdown_epoch = g.shutdown_epoch.wrapping_add(1);
            })
            .err(),
            Some(PrimaryConnectErr::ShuttingDown)
        );

        // 4. [B4] record_exited_or_stale suppresses tombstones on stale epoch, shutdown_all_active,
        // and cleared_hosts while cleaning exited_pre_ui.
        let hid_b4 = HostId::parse("h-b4-stale").unwrap();
        let hs_b4 = HostSessionId::parse("hs-b4-stale").unwrap();
        let k_b4 = (hid_b4.clone(), hs_b4);
        let ep_now = core.inner.lock().shutdown_epoch;
        core.inner
            .lock()
            .exited_pre_ui
            .insert(k_b4.clone(), (std::collections::VecDeque::new(), true));
        assert!(record_exited_or_stale(
            &core,
            k_b4.clone(),
            Some(ep_now.wrapping_add(1))
        ));
        assert!(!core.inner.lock().exited_pre_ui.contains_key(&k_b4));
        assert!(!core.inner.lock().exited_sessions.contains(&k_b4));
        core.inner.lock().record_cleared_host(hid_b4);
        assert!(record_exited_or_stale(&core, k_b4.clone(), Some(ep_now)));
        assert!(!core.inner.lock().exited_sessions.contains(&k_b4));

        // 5. [B3] When shutdown_all_active flips true mid-connect (with shutting_down == false),
        // ensure_primary_with_epoch returns ShuttingDown WITHOUT detaching core.manager so
        // shutdown_all_hosts can still close the connected host!
        let p_b3 = PtyHostPaths {
            control_dir: tmp.path().join("ctrl-b3"),
            runtime_dir: tmp.path().join("rt-b3"),
            terminal_dir: tmp.path().join("term-b3"),
        };
        ensure_dir_0700(&p_b3.control_dir).unwrap();
        ensure_dir_0700(&p_b3.runtime_dir).unwrap();
        ensure_dir_0700(&p_b3.terminal_dir).unwrap();
        let sha_b3 = "5".repeat(64);
        let hid_b3 = HostId::parse("h-b3-keep").unwrap();
        let tok_b3 = token_file_path(&p_b3.control_dir, &hid_b3);
        std::fs::write(&tok_b3, "a".repeat(64)).unwrap();
        std::fs::set_permissions(&tok_b3, std::fs::Permissions::from_mode(0o600)).unwrap();
        let sock_b3 = socket_path_for(&p_b3.runtime_dir, &hid_b3).unwrap();
        let lis_b3 = UnixListener::bind(&sock_b3).unwrap();
        let pid_b3 = std::process::id();
        let started_b3 = kaya_pty_host::vt_state::process_started_at(pid_b3 as i32).max(1);
        {
            let _lk = ClientRegLock::acquire(&p_b3.control_dir).unwrap();
            write_manifest_atomic(
                &p_b3.control_dir,
                &RegistryManifest {
                    schema_version: 1,
                    hosts: vec![HostRecord {
                        host_id: hid_b3.clone(),
                        protocol_version: PTY_HOST_PROTOCOL_VERSION,
                        binary_version: "1.2.0".into(),
                        binary_sha256: sha_b3.clone(),
                        pid: pid_b3,
                        started_at: started_b3,
                        socket_path: sock_b3.to_string_lossy().into_owned(),
                        token_file: tok_b3.to_string_lossy().into_owned(),
                        role: HostRole::Primary,
                    }],
                },
            )
            .unwrap();
        }
        let rt_b3 = HostedRuntime::new_enabled(
            p_b3,
            Some(PtyHostArtifact {
                source_path: PathBuf::from("/unused"),
                sha256: sha_b3.clone(),
                version: "1.2.0".into(),
            }),
            "1.2.0".into(),
        );
        let core_b3 = Arc::clone(rt_b3.core.as_ref().unwrap());
        let core_srv = Arc::clone(&core_b3);
        let (hb3_s, sb3_s) = (hid_b3.clone(), sha_b3);
        let srv_b3 = std::thread::spawn(move || {
            let Ok((stream, _)) = lis_b3.accept() else {
                return;
            };
            while let Ok(Some(f)) = recv_frame_with_fd(&stream) {
                let Ok(req) = serde_json::from_slice::<ControlRequest>(&f.payload) else {
                    break;
                };
                match req {
                    ControlRequest::Hello { .. } => {
                        // Flip shutdown_all_active mid-connect (shutting_down remains false)!
                        core_srv.inner.lock().shutdown_all_active = true;
                        let r = ControlResponse::HelloAck {
                            protocol_version: PTY_HOST_PROTOCOL_VERSION,
                            host_id: hb3_s.clone(),
                            binary_version: "1.2.0".into(),
                            binary_sha256: sb3_s.clone(),
                            role: HostRole::Primary,
                            sessions: vec![],
                        };
                        let _ = send_frame(
                            &stream,
                            FrameKind::ControlResp,
                            &serde_json::to_vec(&r).unwrap(),
                        );
                    }
                    ControlRequest::ShutdownAll { .. } => {
                        let r = ControlResponse::ShutdownAck { closed_sessions: 1 };
                        let _ = send_frame(
                            &stream,
                            FrameKind::ControlResp,
                            &serde_json::to_vec(&r).unwrap(),
                        );
                    }
                    ControlRequest::DetachClient => {
                        let _ = send_frame(
                            &stream,
                            FrameKind::ControlResp,
                            &serde_json::to_vec(&ControlResponse::Ok).unwrap(),
                        );
                        break;
                    }
                    _ => {}
                }
            }
        });
        assert_eq!(
            ensure_primary_with_epoch(&core_b3, None, || {}).err(),
            Some(PrimaryConnectErr::ShuttingDown)
        );
        // Manager MUST retain hid_b3 (not detached!) so shutdown_all_hosts closes it!
        let (n_b3, closed_b3, _) = core_b3.manager.shutdown_all_hosts(1000);
        assert_eq!(n_b3, 1);
        assert_eq!(closed_b3, vec![hid_b3]);
        drop((core_b3, rt_b3));
        let _ = srv_b3.join();

        // 6. teardown_blocking clears cleared_hosts cleanly.
        core.teardown_blocking();
        assert!(core.inner.lock().cleared_hosts.is_empty());
        drop((core, rt));
    }
}
