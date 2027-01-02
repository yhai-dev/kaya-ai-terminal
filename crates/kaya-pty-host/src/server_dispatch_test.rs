#[cfg(unix)]
mod unix_tests {
    use crate::ipc::{recv_frame_with_fd, send_frame_with_fd};
    use crate::server_dispatch::{
        dispatch_request, HostServerConfig, ServerState, SessionTable, MAX_RANGE_READ_BYTES,
    };
    use kaya_pty_protocol::{
        ControlRequest, ControlResponse, FrameKind, HostErrorCode, HostEvent, HostId, HostRole,
        HostSessionId, PaneId,
    };
    use parking_lot::Mutex;
    use std::collections::HashMap;
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize};
    use std::sync::{mpsc, Arc};
    use std::time::{Duration, Instant};

    fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if pred() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        pred()
    }

    fn make_state(tmp: &std::path::Path) -> Arc<ServerState> {
        let term = tmp.join("terminal");
        std::fs::create_dir_all(&term).unwrap();
        Arc::new(ServerState {
            cfg: HostServerConfig {
                host_id: HostId::parse("h-disp").unwrap(),
                binary_version: "1.2.0".into(),
                binary_sha256: "a".repeat(64),
                control_dir: tmp.join("ctrl"),
                runtime_dir: tmp.join("rt"),
                terminal_dir: term,
                idle_grace: Duration::from_secs(5),
                initial_role: HostRole::Primary,
            },
            auth_token: "a".repeat(64),
            sessions: Mutex::new(SessionTable::default()),
            clients: Mutex::new(HashMap::new()),
            next_conn_id: AtomicU64::new(1),
            connected_clients: AtomicUsize::new(1),
            shutdown: Arc::new(AtomicBool::new(false)),
        })
    }

    fn read_resp(cli: &UnixStream) -> (ControlResponse, Option<std::os::fd::OwnedFd>) {
        let f = recv_frame_with_fd(cli).unwrap().unwrap();
        assert_eq!(f.kind, FrameKind::ControlResp);
        (serde_json::from_slice(&f.payload).unwrap(), f.fd)
    }

    fn spawn_ev_writer(
        wl: Arc<Mutex<UnixStream>>,
        ev_rx: mpsc::Receiver<HostEvent>,
    ) -> std::thread::JoinHandle<()> {
        std::thread::spawn(move || {
            while let Ok(ev) = ev_rx.recv() {
                let bytes = serde_json::to_vec(&ev).unwrap();
                if send_frame_with_fd(&wl.lock(), FrameKind::HostEvent, &bytes, None).is_err() {
                    break;
                }
            }
        })
    }

    #[test]
    fn dispatch_covers_all_ops_attach_backend_close_flow_detach_and_range_cap() {
        let tmp = tempfile::tempdir().unwrap();
        let state = make_state(tmp.path());
        let (srv, cli) = UnixStream::pair().unwrap();
        cli.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let wl = Mutex::new(srv);
        let (ev_tx, _ev_rx) = mpsc::sync_channel::<HostEvent>(64);
        state.clients.lock().insert(1, ev_tx.clone());
        let mut attached = HashMap::new();

        // Duplicate Hello, Unknown op, missing AttachBackend
        assert!(dispatch_request(
            &state,
            &wl,
            &mut attached,
            &ev_tx,
            ControlRequest::Hello {
                client_version: "1".into(),
                protocol_min: 1,
                protocol_max: 1,
                auth_token: "a".repeat(64),
            }
        ));
        assert!(matches!(
            read_resp(&cli).0,
            ControlResponse::Error {
                code: HostErrorCode::InvalidFrame,
                ..
            }
        ));
        assert!(dispatch_request(
            &state,
            &wl,
            &mut attached,
            &ev_tx,
            ControlRequest::Unknown
        ));
        assert!(matches!(
            read_resp(&cli).0,
            ControlResponse::Error {
                code: HostErrorCode::ProtocolUnsupported,
                ..
            }
        ));
        assert!(dispatch_request(
            &state,
            &wl,
            &mut attached,
            &ev_tx,
            ControlRequest::AttachBackend {
                pane_id: PaneId::parse("pane-absent").unwrap()
            }
        ));
        assert!(matches!(
            read_resp(&cli).0,
            ControlResponse::Error {
                code: HostErrorCode::NotFound,
                ..
            }
        ));

        // DeleteScrollback on nonexistent idle pane succeeds without creating file; symlink rejects
        assert!(dispatch_request(
            &state,
            &wl,
            &mut attached,
            &ev_tx,
            ControlRequest::DeleteScrollback {
                pane_id: PaneId::parse("pane-idle-del").unwrap()
            }
        ));
        assert_eq!(read_resp(&cli).0, ControlResponse::Ok);
        assert!(!state.cfg.terminal_dir.join("pane-idle-del.log").exists());

        let target = tmp.path().join("outside.log");
        std::fs::write(&target, b"keep").unwrap();
        std::os::unix::fs::symlink(&target, state.cfg.terminal_dir.join("pane-sym.log")).unwrap();
        assert!(dispatch_request(
            &state,
            &wl,
            &mut attached,
            &ev_tx,
            ControlRequest::DeleteScrollback {
                pane_id: PaneId::parse("pane-sym").unwrap()
            }
        ));
        assert!(matches!(
            read_resp(&cli).0,
            ControlResponse::Error {
                code: HostErrorCode::AuthFailed,
                ..
            }
        ));
        assert!(target.exists());

        // Failed CreateSession cleans up creating set so subsequent CreateSession succeeds
        let pane = PaneId::parse("pane-disp").unwrap();
        assert!(dispatch_request(
            &state,
            &wl,
            &mut attached,
            &ev_tx,
            ControlRequest::CreateSession {
                pane_id: pane.clone(),
                host_session_id: None,
                shell: "/nonexistent/missing-shell".into(),
                args: vec![],
                cwd: None,
                env: vec![],
                zdotdir_path: None,
                cols: 80,
                rows: 24,
                scrollback_enabled: true,
            }
        ));
        assert!(matches!(
            read_resp(&cli).0,
            ControlResponse::Error {
                code: HostErrorCode::IoFatal,
                ..
            }
        ));
        assert!(state.sessions.lock().creating.is_empty());

        // CreateSession + SCM_RIGHTS + duplicate rejection
        assert!(dispatch_request(
            &state,
            &wl,
            &mut attached,
            &ev_tx,
            ControlRequest::CreateSession {
                pane_id: pane.clone(),
                host_session_id: None,
                shell: "/bin/sh".into(),
                args: vec![],
                cwd: Some(tmp.path().to_string_lossy().into_owned()),
                env: vec![],
                zdotdir_path: None,
                cols: 80,
                rows: 24,
                scrollback_enabled: true,
            }
        ));
        let (ack, fd) = read_resp(&cli);
        let hs_id = match ack {
            ControlResponse::CreateSessionAck {
                host_session_id, ..
            } => host_session_id,
            other => panic!("unexpected ack: {other:?}"),
        };
        assert!(unsafe { libc::tcgetpgrp(fd.unwrap().as_raw_fd()) } > 0);
        assert!(dispatch_request(
            &state,
            &wl,
            &mut attached,
            &ev_tx,
            ControlRequest::CreateSession {
                pane_id: pane.clone(),
                host_session_id: None,
                shell: "/bin/sh".into(),
                args: vec![],
                cwd: None,
                env: vec![],
                zdotdir_path: None,
                cols: 80,
                rows: 24,
                scrollback_enabled: true,
            }
        ));
        assert!(matches!(
            read_resp(&cli).0,
            ControlResponse::Error {
                code: HostErrorCode::AlreadyExists,
                ..
            }
        ));

        // WriteInput on live session + AttachBackend verification (SCM_RIGHTS + seed)
        assert!(dispatch_request(
            &state,
            &wl,
            &mut attached,
            &ev_tx,
            ControlRequest::WriteInput {
                host_session_id: hs_id.clone(),
                request_id: 1,
                data: b"stty -echo; dd if=/dev/zero bs=65536 count=20 2>/dev/null | tr '\\000' 'Q'; printf 'BIG_%s\\r\\n' 'END'\r".to_vec(),
            }
        ));
        assert_eq!(read_resp(&cli).0, ControlResponse::Ok);
        assert!(wait_until(Duration::from_secs(5), || {
            state
                .sessions
                .lock()
                .by_pane
                .get(&pane)
                .is_some_and(|s| s.backend_seed().screen_text.contains("BIG_END"))
        }));

        assert!(dispatch_request(
            &state,
            &wl,
            &mut attached,
            &ev_tx,
            ControlRequest::AttachBackend {
                pane_id: pane.clone()
            }
        ));
        let (be_ack, be_fd) = read_resp(&cli);
        assert!(unsafe { libc::tcgetpgrp(be_fd.unwrap().as_raw_fd()) } > 0);
        match be_ack {
            ControlResponse::AttachBackendAck {
                host_session_id,
                shell_pid,
                screen_text_seed,
                offset,
                ..
            } => {
                assert_eq!(host_session_id, hs_id);
                assert!(shell_pid.is_some());
                assert!(screen_text_seed.contains("BIG_END"));
                assert!(offset.monotonic_written > MAX_RANGE_READ_BYTES as u64);
            }
            other => panic!("unexpected backend ack: {other:?}"),
        }

        // ReadScrollbackRange > MAX_RANGE_READ_BYTES caps to MAX_RANGE_READ_BYTES with truncated=true.
        // Read concurrently on a separate thread because the ~4 MiB JSON frame exceeds socketpair buffer.
        let range_resp = std::thread::scope(|s| {
            let reader = s.spawn(|| read_resp(&cli).0);
            assert!(dispatch_request(
                &state,
                &wl,
                &mut attached,
                &ev_tx,
                ControlRequest::ReadScrollbackRange {
                    pane_id: pane.clone(),
                    baseline_monotonic_offset: 0,
                    max_bytes: usize::MAX,
                }
            ));
            reader.join().unwrap()
        });
        match range_resp {
            ControlResponse::ScrollbackRangeAck { chunk } => {
                assert_eq!(chunk.data.len(), MAX_RANGE_READ_BYTES);
                assert!(chunk.truncated_before_baseline);
            }
            other => panic!("unexpected range ack: {other:?}"),
        }

        // Resize, SetScrollbackPersistence, QueryScrollbackFence, FlowCredit, DetachClient
        assert!(dispatch_request(
            &state,
            &wl,
            &mut attached,
            &ev_tx,
            ControlRequest::Resize {
                host_session_id: hs_id.clone(),
                cols: 90,
                rows: 30,
            }
        ));
        assert_eq!(read_resp(&cli).0, ControlResponse::Ok);
        assert!(dispatch_request(
            &state,
            &wl,
            &mut attached,
            &ev_tx,
            ControlRequest::SetScrollbackPersistence {
                host_session_id: hs_id.clone(),
                enabled: false,
            }
        ));
        assert_eq!(read_resp(&cli).0, ControlResponse::Ok);
        assert!(dispatch_request(
            &state,
            &wl,
            &mut attached,
            &ev_tx,
            ControlRequest::QueryScrollbackFence {
                host_session_id: hs_id.clone(),
            }
        ));
        assert!(matches!(
            read_resp(&cli).0,
            ControlResponse::ScrollbackFenceAck { .. }
        ));
        assert!(dispatch_request(
            &state,
            &wl,
            &mut attached,
            &ev_tx,
            ControlRequest::FlowCredit {
                host_session_id: hs_id.clone(),
                frames: 4,
                bytes: 2048,
            }
        ));
        assert_eq!(read_resp(&cli).0, ControlResponse::Ok);

        // DetachClient returns false (close conn) while preserving live session
        assert!(!dispatch_request(
            &state,
            &wl,
            &mut attached,
            &ev_tx,
            ControlRequest::DetachClient
        ));
        assert_eq!(read_resp(&cli).0, ControlResponse::Ok);
        assert_eq!(state.sessions.lock().by_id.len(), 1);

        // CloseSession removes session and is idempotent on repeat
        assert!(dispatch_request(
            &state,
            &wl,
            &mut attached,
            &ev_tx,
            ControlRequest::CloseSession {
                host_session_id: hs_id.clone()
            }
        ));
        assert_eq!(read_resp(&cli).0, ControlResponse::Ok);
        assert!(state.sessions.lock().by_id.is_empty());
        assert!(state.sessions.lock().by_pane.is_empty());
        assert!(dispatch_request(
            &state,
            &wl,
            &mut attached,
            &ev_tx,
            ControlRequest::CloseSession {
                host_session_id: hs_id
            }
        ));
        assert_eq!(read_resp(&cli).0, ControlResponse::Ok);

        // Unknown session WriteInput -> NotFound; DetachUi -> idempotent Ok
        let missing = HostSessionId::parse("hs-missing").unwrap();
        assert!(dispatch_request(
            &state,
            &wl,
            &mut attached,
            &ev_tx,
            ControlRequest::WriteInput {
                host_session_id: missing.clone(),
                request_id: 2,
                data: b"x".to_vec(),
            }
        ));
        assert!(matches!(
            read_resp(&cli).0,
            ControlResponse::Error {
                code: HostErrorCode::NotFound,
                ..
            }
        ));
        assert!(dispatch_request(
            &state,
            &wl,
            &mut attached,
            &ev_tx,
            ControlRequest::DetachUi {
                host_session_id: missing
            }
        ));
        assert_eq!(read_resp(&cli).0, ControlResponse::Ok);
    }

    #[test]
    fn fast_exit_create_never_leaks_and_wire_orders_acks_before_events_with_single_exited() {
        let tmp = tempfile::tempdir().unwrap();
        let state = make_state(tmp.path());
        let (srv, cli) = UnixStream::pair().unwrap();
        cli.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let wl = Arc::new(Mutex::new(srv));
        let (ev_tx, ev_rx) = mpsc::sync_channel::<HostEvent>(256);
        state.clients.lock().insert(1, ev_tx.clone());
        let writer = spawn_ev_writer(Arc::clone(&wl), ev_rx);
        let mut attached = HashMap::new();

        // 1. Repeated fast-exiting CreateSession calls: never leak dead session or emit orphan/out-of-order SessionExited
        for i in 0..8 {
            let pane = PaneId::parse(&format!("pane-fast-{i}")).unwrap();
            assert!(dispatch_request(
                &state,
                &wl,
                &mut attached,
                &ev_tx,
                ControlRequest::CreateSession {
                    pane_id: pane,
                    host_session_id: None,
                    shell: "/bin/sh".into(),
                    args: vec!["-c".into(), "exit 0".into()],
                    cwd: None,
                    env: vec![],
                    zdotdir_path: None,
                    cols: 80,
                    rows: 24,
                    scrollback_enabled: false,
                }
            ));
            let first = recv_frame_with_fd(&cli).unwrap().unwrap();
            assert_eq!(
                first.kind,
                FrameKind::ControlResp,
                "CreateSessionAck/Error must strictly precede any HostEvent"
            );
            match serde_json::from_slice::<ControlResponse>(&first.payload).unwrap() {
                ControlResponse::CreateSessionAck {
                    host_session_id, ..
                } => {
                    let ev_frame = recv_frame_with_fd(&cli).unwrap().unwrap();
                    assert_eq!(ev_frame.kind, FrameKind::HostEvent);
                    match serde_json::from_slice::<HostEvent>(&ev_frame.payload).unwrap() {
                        HostEvent::SessionExited {
                            host_session_id: ex_id,
                            ..
                        } => assert_eq!(ex_id, host_session_id),
                        other => panic!("expected SessionExited, got {other:?}"),
                    }
                }
                ControlResponse::Error {
                    code: HostErrorCode::SessionClosed,
                    ..
                } => {}
                other => panic!("unexpected fast-exit response: {other:?}"),
            }
            assert!(wait_until(Duration::from_secs(2), || {
                let t = state.sessions.lock();
                t.by_id.is_empty() && t.by_pane.is_empty()
            }));
        }

        // 2. AttachUiAck strictly precedes post-snapshot OutputChunk, and natural exit emits exactly 1 SessionExited
        let pane_ui = PaneId::parse("pane-ui-order").unwrap();
        assert!(dispatch_request(
            &state,
            &wl,
            &mut attached,
            &ev_tx,
            ControlRequest::CreateSession {
                pane_id: pane_ui,
                host_session_id: None,
                shell: "/bin/sh".into(),
                args: vec![
                    "-c".into(),
                    "sleep 0.12; printf 'POST_SNAP\\r\\n'; exit 0".into(),
                ],
                cwd: None,
                env: vec![],
                zdotdir_path: None,
                cols: 80,
                rows: 24,
                scrollback_enabled: false,
            }
        ));
        let hs_id = match read_resp(&cli).0 {
            ControlResponse::CreateSessionAck {
                host_session_id, ..
            } => host_session_id,
            other => panic!("unexpected create: {other:?}"),
        };
        assert!(dispatch_request(
            &state,
            &wl,
            &mut attached,
            &ev_tx,
            ControlRequest::AttachUi {
                host_session_id: hs_id.clone(),
                cols: 80,
                rows: 24,
            }
        ));
        let f_ack = recv_frame_with_fd(&cli).unwrap().unwrap();
        assert_eq!(
            f_ack.kind,
            FrameKind::ControlResp,
            "AttachUiAck must strictly precede OutputChunk on the wire"
        );
        let snap_seq = match serde_json::from_slice::<ControlResponse>(&f_ack.payload).unwrap() {
            ControlResponse::AttachUiAck { snapshot_seq, .. } => snapshot_seq,
            other => panic!("unexpected ui ack: {other:?}"),
        };

        let mut saw_post = false;
        let mut exited_count = 0usize;
        cli.set_read_timeout(Some(Duration::from_millis(300)))
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            match recv_frame_with_fd(&cli) {
                Ok(Some(f)) if f.kind == FrameKind::HostEvent => {
                    match serde_json::from_slice::<HostEvent>(&f.payload).unwrap() {
                        HostEvent::OutputChunk { host_seq, data, .. } => {
                            assert!(host_seq > snap_seq);
                            if data.windows(9).any(|w| w == b"POST_SNAP") {
                                saw_post = true;
                            }
                        }
                        HostEvent::SessionExited {
                            host_session_id, ..
                        } => {
                            assert_eq!(host_session_id, hs_id);
                            exited_count += 1;
                        }
                        _ => {}
                    }
                }
                Err(HostErrorCode::Timeout) if exited_count > 0 => break,
                _ => {}
            }
        }
        assert!(saw_post, "expected post-snapshot OutputChunk");
        assert_eq!(
            exited_count, 1,
            "natural exit of attached session must emit exactly 1 SessionExited"
        );
        assert!(wait_until(Duration::from_secs(2), || {
            let t = state.sessions.lock();
            t.by_id.is_empty() && t.by_pane.is_empty()
        }));

        state.clients.lock().clear();
        drop(ev_tx);
        let _ = wl.lock().shutdown(std::net::Shutdown::Write);
        writer.join().unwrap();
    }

    #[test]
    fn shutdown_all_reaps_hup_ignoring_sessions_in_parallel_and_blocks_new_creates() {
        let tmp = tempfile::tempdir().unwrap();
        let state = make_state(tmp.path());
        let (srv, cli) = UnixStream::pair().unwrap();
        cli.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let wl = Mutex::new(srv);
        let (ev_tx, _ev_rx) = mpsc::sync_channel::<HostEvent>(64);
        let mut attached = HashMap::new();

        let mut zdots = Vec::new();
        for i in 0..3 {
            let z = tmp.path().join(format!("zdot-par-{i}"));
            std::fs::create_dir_all(&z).unwrap();
            zdots.push(z.clone());
            assert!(dispatch_request(
                &state,
                &wl,
                &mut attached,
                &ev_tx,
                ControlRequest::CreateSession {
                    pane_id: PaneId::parse(&format!("pane-par-{i}")).unwrap(),
                    host_session_id: None,
                    shell: "/bin/sh".into(),
                    args: vec!["-c".into(), "trap '' HUP; sleep 30".into()],
                    cwd: None,
                    env: vec![],
                    zdotdir_path: Some(z.to_string_lossy().into_owned()),
                    cols: 80,
                    rows: 24,
                    scrollback_enabled: false,
                }
            ));
            assert!(matches!(
                read_resp(&cli).0,
                ControlResponse::CreateSessionAck { .. }
            ));
        }

        // 3 HUP-ignoring sessions with 400ms timeout must reap concurrently (< 1000ms, NOT 1200ms+)
        let t0 = Instant::now();
        assert!(!dispatch_request(
            &state,
            &wl,
            &mut attached,
            &ev_tx,
            ControlRequest::ShutdownAll { timeout_ms: 400 }
        ));
        let elapsed = t0.elapsed();
        assert_eq!(
            read_resp(&cli).0,
            ControlResponse::ShutdownAck { closed_sessions: 3 }
        );
        assert!(
            elapsed < Duration::from_millis(1000),
            "ShutdownAll must reap in parallel (took {elapsed:?})"
        );
        for z in zdots {
            assert!(!z.exists(), "zdotdir must be cleaned up by ShutdownAll");
        }

        // CreateSession after ShutdownAll rejects with SessionClosed
        assert!(dispatch_request(
            &state,
            &wl,
            &mut attached,
            &ev_tx,
            ControlRequest::CreateSession {
                pane_id: PaneId::parse("pane-after-sd").unwrap(),
                host_session_id: None,
                shell: "/bin/sh".into(),
                args: vec![],
                cwd: None,
                env: vec![],
                zdotdir_path: None,
                cols: 80,
                rows: 24,
                scrollback_enabled: false,
            }
        ));
        assert!(matches!(
            read_resp(&cli).0,
            ControlResponse::Error {
                code: HostErrorCode::SessionClosed,
                ..
            }
        ));
    }

    #[test]
    fn client_chosen_host_session_id_and_inflight_create_cancellation() {
        use crate::server_dispatch::{handle_lifecycle_event, AFTER_RESERVE_HOOKS};
        use std::sync::mpsc as std_mpsc;
        let tmp = tempfile::tempdir().unwrap();
        let state = make_state(tmp.path());
        let (srv1, cli1) = UnixStream::pair().unwrap();
        let (srv2, cli2) = UnixStream::pair().unwrap();
        let wl1 = Arc::new(Mutex::new(srv1));
        let wl2 = Mutex::new(srv2);
        let (ev_tx1, _ev_rx1) = mpsc::sync_channel(16);
        let (ev_tx2, _ev_rx2) = mpsc::sync_channel(16);
        let mut att1 = HashMap::new();
        let mut att2 = HashMap::new();

        // [B1a] Cancel BEFORE reservation: Conn 2 closes hs_pre, then Conn 1 CreateSession rejects!
        let hs_pre = HostSessionId::parse("hs-cancel-before-reserve").unwrap();
        assert!(dispatch_request(
            &state,
            &wl2,
            &mut att2,
            &ev_tx2,
            ControlRequest::CloseSession {
                host_session_id: hs_pre.clone(),
            }
        ));
        assert_eq!(read_resp(&cli2).0, ControlResponse::Ok);
        assert!(dispatch_request(
            &state,
            &wl1,
            &mut att1,
            &ev_tx1,
            ControlRequest::CreateSession {
                pane_id: PaneId::parse("pane-pre-cancel").unwrap(),
                host_session_id: Some(hs_pre),
                shell: "/bin/sh".into(),
                args: vec!["-c".into(), "sleep 30".into()],
                cwd: None,
                env: vec![],
                zdotdir_path: None,
                cols: 80,
                rows: 24,
                scrollback_enabled: false,
            }
        ));
        assert!(matches!(
            read_resp(&cli1).0,
            ControlResponse::Error {
                code: HostErrorCode::SessionClosed,
                ..
            }
        ));
        assert!(state.sessions.lock().by_id.is_empty());
        assert!(state.sessions.lock().by_pane.is_empty());
        assert!(state.sessions.lock().creating.is_empty());

        // [B1b] Cancel DURING spawn (two real connections synchronized via AFTER_RESERVE_HOOK):
        let hs_mid = HostSessionId::parse("hs-cancel-during-spawn").unwrap();
        let (entered_tx, entered_rx) = std_mpsc::channel();
        let (go_tx, go_rx) = std_mpsc::channel();
        AFTER_RESERVE_HOOKS.lock().insert(
            hs_mid.clone(),
            Box::new(move || {
                let _ = entered_tx.send(());
                let _ = go_rx.recv_timeout(Duration::from_secs(5));
            }),
        );
        let st_t = Arc::clone(&state);
        let wl1_t = Arc::clone(&wl1);
        let ev_t = ev_tx1.clone();
        let hs_mid_t = hs_mid.clone();
        let t_create = std::thread::spawn(move || {
            let mut att = HashMap::new();
            dispatch_request(
                &st_t,
                &wl1_t,
                &mut att,
                &ev_t,
                ControlRequest::CreateSession {
                    pane_id: PaneId::parse("pane-mid-cancel").unwrap(),
                    host_session_id: Some(hs_mid_t),
                    shell: "/bin/sh".into(),
                    args: vec!["-c".into(), "sleep 30".into()],
                    cwd: None,
                    env: vec![],
                    zdotdir_path: None,
                    cols: 80,
                    rows: 24,
                    scrollback_enabled: false,
                },
            )
        });
        assert!(
            entered_rx.recv_timeout(Duration::from_secs(3)).is_ok(),
            "Conn 1 must pause right after reserve()"
        );
        assert!(state
            .sessions
            .lock()
            .creating
            .contains_key(&PaneId::parse("pane-mid-cancel").unwrap()));
        // Conn 2 sends CloseSession while Conn 1 is mid-create!
        assert!(dispatch_request(
            &state,
            &wl2,
            &mut att2,
            &ev_tx2,
            ControlRequest::CloseSession {
                host_session_id: hs_mid,
            }
        ));
        assert_eq!(read_resp(&cli2).0, ControlResponse::Ok);
        let _ = go_tx.send(());
        assert!(t_create.join().unwrap());
        assert!(matches!(
            read_resp(&cli1).0,
            ControlResponse::Error {
                code: HostErrorCode::SessionClosed,
                ..
            }
        ));
        assert!(state.sessions.lock().by_id.is_empty());
        assert!(state.sessions.lock().by_pane.is_empty());
        assert!(
            state.sessions.lock().creating.is_empty(),
            "CreatingGuard must clean up after cancelled spawn"
        );

        // [B2] Client-chosen hs1 -> close -> reuse rejected -> replacement hs2 survives delayed
        // SessionExited(hs1) and repeated CloseSession(hs1).
        let pane_rep = PaneId::parse("pane-replace-safe").unwrap();
        let hs1 = HostSessionId::parse("hs-client-gen1").unwrap();
        let hs2 = HostSessionId::parse("hs-client-gen2").unwrap();
        assert!(dispatch_request(
            &state,
            &wl1,
            &mut att1,
            &ev_tx1,
            ControlRequest::CreateSession {
                pane_id: pane_rep.clone(),
                host_session_id: Some(hs1.clone()),
                shell: "/bin/sh".into(),
                args: vec!["-c".into(), "sleep 30".into()],
                cwd: None,
                env: vec![],
                zdotdir_path: None,
                cols: 80,
                rows: 24,
                scrollback_enabled: false,
            }
        ));
        match read_resp(&cli1).0 {
            ControlResponse::CreateSessionAck {
                host_session_id, ..
            } => assert_eq!(host_session_id, hs1),
            other => panic!("unexpected: {other:?}"),
        }
        assert!(dispatch_request(
            &state,
            &wl1,
            &mut att1,
            &ev_tx1,
            ControlRequest::CreateSession {
                pane_id: PaneId::parse("pane-dup-active").unwrap(),
                host_session_id: Some(hs1.clone()),
                shell: "/bin/sh".into(),
                args: vec![],
                cwd: None,
                env: vec![],
                zdotdir_path: None,
                cols: 80,
                rows: 24,
                scrollback_enabled: false,
            }
        ));
        assert!(matches!(
            read_resp(&cli1).0,
            ControlResponse::Error {
                code: HostErrorCode::AlreadyExists,
                ..
            }
        ));
        assert!(dispatch_request(
            &state,
            &wl1,
            &mut att1,
            &ev_tx1,
            ControlRequest::CloseSession {
                host_session_id: hs1.clone(),
            }
        ));
        assert_eq!(read_resp(&cli1).0, ControlResponse::Ok);
        // Reusing retired hs1 MUST be rejected!
        assert!(dispatch_request(
            &state,
            &wl1,
            &mut att1,
            &ev_tx1,
            ControlRequest::CreateSession {
                pane_id: pane_rep.clone(),
                host_session_id: Some(hs1.clone()),
                shell: "/bin/sh".into(),
                args: vec![],
                cwd: None,
                env: vec![],
                zdotdir_path: None,
                cols: 80,
                rows: 24,
                scrollback_enabled: false,
            }
        ));
        assert!(matches!(
            read_resp(&cli1).0,
            ControlResponse::Error {
                code: HostErrorCode::SessionClosed,
                ..
            }
        ));
        // Create replacement hs2 on same pane_id
        assert!(dispatch_request(
            &state,
            &wl1,
            &mut att1,
            &ev_tx1,
            ControlRequest::CreateSession {
                pane_id: pane_rep.clone(),
                host_session_id: Some(hs2.clone()),
                shell: "/bin/sh".into(),
                args: vec!["-c".into(), "sleep 30".into()],
                cwd: None,
                env: vec![],
                zdotdir_path: None,
                cols: 80,
                rows: 24,
                scrollback_enabled: false,
            }
        ));
        assert!(matches!(
            read_resp(&cli1).0,
            ControlResponse::CreateSessionAck {
                host_session_id, ..
            } if host_session_id == hs2
        ));
        // Delayed SessionExited(hs1) + repeated CloseSession(hs1) MUST leave hs2 alive!
        handle_lifecycle_event(
            &state,
            HostEvent::SessionExited {
                host_session_id: hs1.clone(),
                pane_id: pane_rep.clone(),
                exit_code: Some(0),
            },
        );
        assert!(dispatch_request(
            &state,
            &wl2,
            &mut att2,
            &ev_tx2,
            ControlRequest::CloseSession {
                host_session_id: hs1,
            }
        ));
        assert_eq!(read_resp(&cli2).0, ControlResponse::Ok);
        assert_eq!(
            state
                .sessions
                .lock()
                .by_pane
                .get(&pane_rep)
                .map(|s| s.host_session_id.clone()),
            Some(hs2.clone())
        );
        assert!(state.sessions.lock().by_id.contains_key(&hs2));
        assert!(dispatch_request(
            &state,
            &wl1,
            &mut att1,
            &ev_tx1,
            ControlRequest::WriteInput {
                host_session_id: hs2.clone(),
                request_id: 1,
                data: b"echo ok\n".to_vec(),
            }
        ));
        assert_eq!(read_resp(&cli1).0, ControlResponse::Ok);
        assert!(dispatch_request(
            &state,
            &wl1,
            &mut att1,
            &ev_tx1,
            ControlRequest::CloseSession {
                host_session_id: hs2,
            }
        ));
        assert_eq!(read_resp(&cli1).0, ControlResponse::Ok);

        // [B2 natural-exit dead-eviction]: session dies (alive=false) BEFORE SessionExited fires;
        // replacing pane P evicts dead hs_dead AND MUST retire hs_dead so another pane Q cannot
        // reuse hs_dead and later lose its by_id entry when delayed SessionExited(hs_dead) arrives!
        let pane_nat = PaneId::parse("pane-nat-evict").unwrap();
        let hs_dead = HostSessionId::parse("hs-nat-dead-1").unwrap();
        let hs_rep = HostSessionId::parse("hs-nat-rep-2").unwrap();
        let (exit_gate_tx, exit_gate_rx) = std_mpsc::channel::<()>();
        let exit_gate_rx = Mutex::new(exit_gate_rx);
        let (died_tx, died_rx) = std_mpsc::channel::<()>();
        let (lc_done_tx, lc_done_rx) = std_mpsc::channel::<()>();
        let hs_dead_lc = hs_dead.clone();
        let pane_nat_lc = pane_nat.clone();
        let st_lc = Arc::clone(&state);
        let dead_sess = crate::session::HostSession::spawn(
            crate::session::SpawnSpec {
                pane_id: pane_nat.clone(),
                host_session_id: hs_dead.clone(),
                shell: "/bin/sh".into(),
                args: vec!["-c".into(), "exit 0".into()],
                cwd: None,
                env: vec![],
                zdotdir_path: None,
                cols: 80,
                rows: 24,
                scrollback_enabled: false,
                scrollback_cap_bytes: None,
            },
            state.cfg.terminal_dir.clone(),
            Arc::new(move |ev| {
                // Pause SessionExited right AFTER alive became false, BEFORE handle_lifecycle_event!
                let _ = died_tx.send(());
                let _ = exit_gate_rx.lock().recv_timeout(Duration::from_secs(5));
                handle_lifecycle_event(&st_lc, ev);
                let _ = lc_done_tx.send(());
                true
            }),
        )
        .unwrap();
        {
            let mut t = state.sessions.lock();
            t.by_pane.insert(pane_nat.clone(), Arc::clone(&dead_sess));
            t.by_id.insert(hs_dead.clone(), dead_sess);
        }
        assert!(
            died_rx.recv_timeout(Duration::from_secs(3)).is_ok(),
            "fast-exiting shell must become !is_alive() before SessionExited runs"
        );
        // Replace pane_nat with hs_rep -> reserve() evicts dead hs_dead and MUST retire hs_dead!
        assert!(dispatch_request(
            &state,
            &wl1,
            &mut att1,
            &ev_tx1,
            ControlRequest::CreateSession {
                pane_id: pane_nat.clone(),
                host_session_id: Some(hs_rep.clone()),
                shell: "/bin/sh".into(),
                args: vec!["-c".into(), "sleep 30".into()],
                cwd: None,
                env: vec![],
                zdotdir_path: None,
                cols: 80,
                rows: 24,
                scrollback_enabled: false,
            }
        ));
        assert!(matches!(
            read_resp(&cli1).0,
            ControlResponse::CreateSessionAck {
                host_session_id, ..
            } if host_session_id == hs_rep
        ));
        // Another pane Q attempting to reuse evicted hs_dead MUST be rejected with SessionClosed!
        assert!(dispatch_request(
            &state,
            &wl2,
            &mut att2,
            &ev_tx2,
            ControlRequest::CreateSession {
                pane_id: PaneId::parse("pane-q-reuse").unwrap(),
                host_session_id: Some(hs_dead_lc),
                shell: "/bin/sh".into(),
                args: vec![],
                cwd: None,
                env: vec![],
                zdotdir_path: None,
                cols: 80,
                rows: 24,
                scrollback_enabled: false,
            }
        ));
        assert!(matches!(
            read_resp(&cli2).0,
            ControlResponse::Error {
                code: HostErrorCode::SessionClosed,
                ..
            }
        ));
        // Release delayed SessionExited(hs_dead) and wait deterministically for handle_lifecycle_event!
        let _ = exit_gate_tx.send(());
        assert!(
            lc_done_rx.recv_timeout(Duration::from_secs(3)).is_ok(),
            "delayed SessionExited lifecycle handler must complete before checking replacement"
        );
        assert_eq!(
            state
                .sessions
                .lock()
                .by_pane
                .get(&pane_nat_lc)
                .map(|s| s.host_session_id.clone()),
            Some(hs_rep.clone())
        );
        assert!(state.sessions.lock().by_id.contains_key(&hs_rep));
        assert!(dispatch_request(
            &state,
            &wl1,
            &mut att1,
            &ev_tx1,
            ControlRequest::CloseSession {
                host_session_id: hs_rep,
            }
        ));
        assert_eq!(read_resp(&cli1).0, ControlResponse::Ok);
    }

    #[test]
    fn gate_monotonic_seq_filter_takeover_dirty_clear_and_auto_detached_full_queue_rebind_recovery()
    {
        use crate::server_dispatch::{dispatch_request_with_gates, ConnGateMap};
        use kaya_pty_protocol::ScrollbackOffset;
        use std::sync::atomic::Ordering::SeqCst;

        let tmp = tempfile::tempdir().unwrap();
        let state = make_state(tmp.path());
        let (srv1, cli1) = UnixStream::pair().unwrap();
        let (srv2, cli2) = UnixStream::pair().unwrap();
        cli1.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        cli2.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let (wl1, wl2) = (Mutex::new(srv1), Mutex::new(srv2));
        // Capacity-1 event queue for c1 to deterministically exercise full-queue rollback & drain.
        let (ev_tx1, ev_rx1) = mpsc::sync_channel::<HostEvent>(1);
        let (ev_tx2, _ev_rx2) = mpsc::sync_channel::<HostEvent>(16);
        let gates1: Arc<ConnGateMap> = Arc::new(Mutex::new(HashMap::new()));
        let gates2: Arc<ConnGateMap> = Arc::new(Mutex::new(HashMap::new()));
        let (mut att1, mut att2) = (HashMap::new(), HashMap::new());
        let hs = HostSessionId::parse("hs-gate-r2").unwrap();

        assert!(dispatch_request_with_gates(
            &state,
            &wl1,
            &mut att1,
            Some(&gates1),
            &ev_tx1,
            ControlRequest::CreateSession {
                pane_id: PaneId::parse("pane-gate-r2").unwrap(),
                host_session_id: Some(hs.clone()),
                shell: "/bin/sh".into(),
                args: vec![],
                cwd: None,
                env: vec![],
                zdotdir_path: None,
                cols: 80,
                rows: 24,
                scrollback_enabled: false,
            }
        ));
        assert!(matches!(
            read_resp(&cli1).0,
            ControlResponse::CreateSessionAck { .. }
        ));
        assert!(dispatch_request_with_gates(
            &state,
            &wl1,
            &mut att1,
            Some(&gates1),
            &ev_tx1,
            ControlRequest::AttachUi {
                host_session_id: hs.clone(),
                cols: 80,
                rows: 24,
            }
        ));
        assert!(matches!(
            read_resp(&cli1).0,
            ControlResponse::AttachUiAck { .. }
        ));
        while ev_rx1.try_recv().is_ok() {}

        let g1 = Arc::clone(att1.get(&hs).unwrap());
        let uid_init = g1.ui_id.load(SeqCst);
        let sess = state.sessions.lock().by_id.get(&hs).cloned().unwrap();

        // [B3] Simulate auto-detach of uid_init while ev_tx1 is FULL (1 dummy event occupying cap=1):
        // FlowCredit calls by_id_healed -> rebind enqueue fails -> must rollback next_ui_id so that
        // after draining ev_rx1, a subsequent FlowCredit succeeds in rebinding to uid_init + 1!
        sess.detach_ui(uid_init);
        ev_tx1
            .try_send(HostEvent::OutputChunk {
                host_session_id: hs.clone(),
                host_seq: 999_999,
                data: b"OCCUPY".to_vec(),
                offset: ScrollbackOffset::default(),
            })
            .unwrap();
        assert!(dispatch_request_with_gates(
            &state,
            &wl1,
            &mut att1,
            Some(&gates1),
            &ev_tx1,
            ControlRequest::FlowCredit {
                host_session_id: hs.clone(),
                frames: 1,
                bytes: 16,
            }
        ));
        assert_eq!(read_resp(&cli1).0, ControlResponse::Ok);
        assert_eq!(
            g1.ui_id.load(SeqCst),
            uid_init,
            "full-queue rebind failure must not advance gate.ui_id or corrupt next_ui_id"
        );
        // Drain occupying item and retry FlowCredit -> rebind now succeeds!
        let _ = ev_rx1.try_recv();
        assert!(dispatch_request_with_gates(
            &state,
            &wl1,
            &mut att1,
            Some(&gates1),
            &ev_tx1,
            ControlRequest::FlowCredit {
                host_session_id: hs.clone(),
                frames: 1,
                bytes: 16,
            }
        ));
        assert_eq!(read_resp(&cli1).0, ControlResponse::Ok);
        assert_eq!(
            g1.ui_id.load(SeqCst),
            uid_init + 1,
            "retry after queue drain must cleanly rebind to uid_init + 1"
        );
        let resync_ev = ev_rx1.try_recv().expect("rebind must enqueue resync chunk");
        let resync_seq = match resync_ev {
            HostEvent::OutputChunk { host_seq, .. } => host_seq,
            other => panic!("expected resync OutputChunk, got {other:?}"),
        };
        g1.inflight.store(0, SeqCst);

        // [B1] Stale OutputChunk with host_seq <= min_live_seq after overflow_dirty clears MUST be
        // dropped without entering ev_rx1, whereas host_seq > min_live_seq passes through!
        g1.min_live_seq.store(resync_seq + 50, SeqCst);
        g1.overflow_dirty.store(false, SeqCst);
        let sink = crate::server_dispatch::make_ui_sink(ev_tx1.clone(), Arc::clone(&g1));
        assert!(sink(HostEvent::OutputChunk {
            host_session_id: hs.clone(),
            host_seq: resync_seq + 50,
            data: b"STALE_PRE_RESYNC".to_vec(),
            offset: ScrollbackOffset::default(),
        }));
        assert!(
            ev_rx1.try_recv().is_err(),
            "stale chunk with host_seq <= min_live_seq must never enter ev_tx"
        );
        assert!(sink(HostEvent::OutputChunk {
            host_session_id: hs.clone(),
            host_seq: resync_seq + 51,
            data: b"FRESH_POST_RESYNC".to_vec(),
            offset: ScrollbackOffset::default(),
        }));
        assert!(matches!(
            ev_rx1.try_recv(),
            Ok(HostEvent::OutputChunk { host_seq, .. }) if host_seq == resync_seq + 51
        ));
        g1.inflight.store(0, SeqCst);

        // [B2] Single-UI takeover by c2 while c1 gate has overflow_dirty == true:
        // calling try_flush_resync on c1 gate MUST clear c1.overflow_dirty to false!
        g1.overflow_dirty.store(true, SeqCst);
        assert!(dispatch_request_with_gates(
            &state,
            &wl2,
            &mut att2,
            Some(&gates2),
            &ev_tx2,
            ControlRequest::AttachUi {
                host_session_id: hs.clone(),
                cols: 80,
                rows: 24,
            }
        ));
        assert!(matches!(
            read_resp(&cli2).0,
            ControlResponse::AttachUiAck { .. }
        ));
        assert!(g1.try_flush_resync(&ev_tx1));
        assert!(
            !g1.overflow_dirty.load(SeqCst),
            "superseded c1 gate must clear overflow_dirty so writer loop stops polling it"
        );

        assert!(dispatch_request_with_gates(
            &state,
            &wl2,
            &mut att2,
            Some(&gates2),
            &ev_tx2,
            ControlRequest::CloseSession {
                host_session_id: hs,
            }
        ));
        assert_eq!(read_resp(&cli2).0, ControlResponse::Ok);
    }
}
