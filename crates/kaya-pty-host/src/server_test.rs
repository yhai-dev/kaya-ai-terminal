#[cfg(unix)]
mod unix_tests {
    use crate::ipc::{recv_frame_with_fd, send_frame_with_fd};
    use crate::registry::RegistryLock;
    use crate::server::{HostServer, HostServerConfig};
    use kaya_pty_protocol::{
        ControlRequest, ControlResponse, FrameKind, HostErrorCode, HostEvent, HostId, HostRole,
        PaneId, PTY_HOST_PROTOCOL_VERSION,
    };
    use std::os::fd::{AsRawFd, OwnedFd};
    use std::os::unix::net::UnixStream;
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

    fn send_req(stream: &UnixStream, req: &ControlRequest) {
        let payload = serde_json::to_vec(req).unwrap();
        send_frame_with_fd(stream, FrameKind::ControlReq, &payload, None).unwrap();
    }

    fn recv_resp(stream: &UnixStream) -> (ControlResponse, Option<OwnedFd>, Vec<HostEvent>) {
        let mut events = Vec::new();
        loop {
            let f = recv_frame_with_fd(stream).unwrap().expect("expected frame");
            match f.kind {
                FrameKind::ControlResp => {
                    let resp: ControlResponse = serde_json::from_slice(&f.payload).unwrap();
                    return (resp, f.fd, events);
                }
                FrameKind::HostEvent => {
                    events.push(serde_json::from_slice(&f.payload).unwrap());
                }
                _ => panic!("unexpected frame kind"),
            }
        }
    }

    fn connect_and_hello(sock: &std::path::Path, token: &str) -> (UnixStream, ControlResponse) {
        let s = UnixStream::connect(sock).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        send_req(
            &s,
            &ControlRequest::Hello {
                client_version: "1.2.0".into(),
                protocol_min: 1,
                protocol_max: 1,
                auth_token: token.into(),
            },
        );
        let (resp, _, _) = recv_resp(&s);
        (s, resp)
    }

    #[test]
    fn server_rejects_unauth_bad_token_bad_protocol_and_symlink_runtime_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let control = tmp.path().join("control");
        let term = tmp.path().join("terminal");

        let real_rt = tmp.path().join("real-rt");
        std::fs::create_dir_all(&real_rt).unwrap();
        let sym_rt = tmp.path().join("sym-rt");
        std::os::unix::fs::symlink(&real_rt, &sym_rt).unwrap();
        assert!(HostServer::start(HostServerConfig {
            host_id: HostId::parse("h-sym").unwrap(),
            binary_version: "1.2.0".into(),
            binary_sha256: "a".repeat(64),
            control_dir: control.clone(),
            runtime_dir: sym_rt,
            terminal_dir: term.clone(),
            idle_grace: Duration::from_secs(5),
            initial_role: HostRole::Primary,
        })
        .is_err());

        let rt = tmp.path().join("rt");
        let handle = HostServer::start(HostServerConfig {
            host_id: HostId::parse("h-auth").unwrap(),
            binary_version: "1.2.0".into(),
            binary_sha256: "a".repeat(64),
            control_dir: control,
            runtime_dir: rt,
            terminal_dir: term,
            idle_grace: Duration::from_secs(5),
            initial_role: HostRole::Primary,
        })
        .unwrap();

        // 1. Pre-Hello RPC rejected with AuthFailed and disconnected
        let s1 = UnixStream::connect(&handle.socket_path).unwrap();
        send_req(&s1, &ControlRequest::ShutdownAll { timeout_ms: 500 });
        let (r1, _, _) = recv_resp(&s1);
        assert!(matches!(
            r1,
            ControlResponse::Error {
                code: HostErrorCode::AuthFailed,
                ..
            }
        ));
        assert!(recv_frame_with_fd(&s1).unwrap().is_none());

        // 2. Bad CSPRNG token rejected with AuthFailed
        let (s2, r2) = connect_and_hello(&handle.socket_path, &"0".repeat(64));
        assert!(matches!(
            r2,
            ControlResponse::Error {
                code: HostErrorCode::AuthFailed,
                ..
            }
        ));
        assert!(recv_frame_with_fd(&s2).unwrap().is_none());

        // 3. Unsupported protocol version rejected with ProtocolUnsupported
        let s3 = UnixStream::connect(&handle.socket_path).unwrap();
        send_req(
            &s3,
            &ControlRequest::Hello {
                client_version: "2.0.0".into(),
                protocol_min: 99,
                protocol_max: 100,
                auth_token: handle.auth_token.clone(),
            },
        );
        let (r3, _, _) = recv_resp(&s3);
        assert!(matches!(
            r3,
            ControlResponse::Error {
                code: HostErrorCode::ProtocolUnsupported,
                ..
            }
        ));
        assert!(recv_frame_with_fd(&s3).unwrap().is_none());

        // 4. Unknown op and malformed JSON on authenticated conn return errors without crashing
        let (s4, r4) = connect_and_hello(&handle.socket_path, &handle.auth_token);
        assert!(matches!(
            r4,
            ControlResponse::HelloAck {
                protocol_version: PTY_HOST_PROTOCOL_VERSION,
                ..
            }
        ));
        send_frame_with_fd(
            &s4,
            FrameKind::ControlReq,
            br#"{"op":"future_op_v9"}"#,
            None,
        )
        .unwrap();
        assert!(matches!(
            recv_resp(&s4).0,
            ControlResponse::Error {
                code: HostErrorCode::ProtocolUnsupported,
                ..
            }
        ));
        send_frame_with_fd(&s4, FrameKind::ControlReq, b"{not json", None).unwrap();
        assert!(matches!(
            recv_resp(&s4).0,
            ControlResponse::Error {
                code: HostErrorCode::InvalidFrame,
                ..
            }
        ));
        drop(s4);
        handle.request_shutdown();
        handle.join();
    }

    #[test]
    fn server_end_to_end_detach_reconnect_scm_rights_idempotency_and_shutdown_all() {
        let tmp = tempfile::tempdir().unwrap();
        let control = tmp.path().join("control");
        let rt = tmp.path().join("rt");
        let term = tmp.path().join("terminal");
        let zdot = tmp.path().join("zdot-srv");
        std::fs::create_dir_all(&zdot).unwrap();

        let handle = HostServer::start(HostServerConfig {
            host_id: HostId::parse("h-e2e").unwrap(),
            binary_version: "1.2.0".into(),
            binary_sha256: "b".repeat(64),
            control_dir: control.clone(),
            runtime_dir: rt.clone(),
            terminal_dir: term.clone(),
            idle_grace: Duration::from_secs(5),
            initial_role: HostRole::Primary,
        })
        .unwrap();

        let (c1, _) = connect_and_hello(&handle.socket_path, &handle.auth_token);
        let pane = PaneId::parse("pane-e2e").unwrap();
        send_req(
            &c1,
            &ControlRequest::CreateSession {
                pane_id: pane.clone(),
                host_session_id: None,
                shell: "/bin/sh".into(),
                args: vec![],
                cwd: Some(tmp.path().to_string_lossy().into_owned()),
                env: vec![("TERM".into(), "xterm-256color".into())],
                zdotdir_path: Some(zdot.to_string_lossy().into_owned()),
                cols: 80,
                rows: 24,
                scrollback_enabled: true,
            },
        );
        let (create_ack, create_fd, _) = recv_resp(&c1);
        let hs_id = match create_ack {
            ControlResponse::CreateSessionAck {
                host_session_id,
                shell_pid,
                ..
            } => {
                assert!(shell_pid.is_some());
                host_session_id
            }
            other => panic!("unexpected create ack: {other:?}"),
        };
        let master_fd = create_fd.expect("CreateSessionAck must include SCM_RIGHTS fd");
        assert!(unsafe { libc::tcgetpgrp(master_fd.as_raw_fd()) } > 0);
        drop(master_fd);

        // Duplicate CreateSession on same pane_id returns AlreadyExists
        send_req(
            &c1,
            &ControlRequest::CreateSession {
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
            },
        );
        assert!(matches!(
            recv_resp(&c1).0,
            ControlResponse::Error {
                code: HostErrorCode::AlreadyExists,
                ..
            }
        ));

        // Write command that stays running & emits marker AFTER client 1 disconnects
        send_req(
            &c1,
            &ControlRequest::WriteInput {
                host_session_id: hs_id.clone(),
                request_id: 1,
                data:
                    b"printf 'BEFORE_DETACH\\r\\n'; (sleep 0.15; printf 'WHILE_DETACHED\\r\\n') &\r"
                        .to_vec(),
            },
        );
        assert_eq!(recv_resp(&c1).0, ControlResponse::Ok);

        // DetachClient cleanly disconnects without killing PTY
        send_req(&c1, &ControlRequest::DetachClient);
        assert_eq!(recv_resp(&c1).0, ControlResponse::Ok);
        drop(c1);

        std::thread::sleep(Duration::from_millis(350));

        // Second client reconnects: HelloAck lists live session, AttachBackend returns fd + seed
        let (c2, hello2) = connect_and_hello(&handle.socket_path, &handle.auth_token);
        match hello2 {
            ControlResponse::HelloAck { sessions, .. } => {
                assert_eq!(sessions.len(), 1);
                assert_eq!(sessions[0].pane_id, pane);
                assert!(sessions[0].alive);
            }
            other => panic!("unexpected hello2: {other:?}"),
        }
        send_req(
            &c2,
            &ControlRequest::AttachBackend {
                pane_id: pane.clone(),
            },
        );
        let (be_ack, be_fd, _) = recv_resp(&c2);
        let be_fd = be_fd.expect("AttachBackendAck must include SCM_RIGHTS fd");
        assert!(unsafe { libc::tcgetpgrp(be_fd.as_raw_fd()) } > 0);
        drop(be_fd);
        match be_ack {
            ControlResponse::AttachBackendAck {
                screen_text_seed, ..
            } => {
                assert!(screen_text_seed.contains("WHILE_DETACHED"));
            }
            other => panic!("unexpected backend ack: {other:?}"),
        }

        // AttachUi returns vt100 snapshot + live streaming strictly > snapshot_seq
        send_req(
            &c2,
            &ControlRequest::AttachUi {
                host_session_id: hs_id.clone(),
                cols: 80,
                rows: 24,
            },
        );
        let (ui_ack, _, _) = recv_resp(&c2);
        let snap_seq = match ui_ack {
            ControlResponse::AttachUiAck {
                snapshot_seq,
                primary_scrollback_tail,
                vt_state_snapshot,
                ..
            } => {
                let mut p = vt100::Parser::new(24, 80, 1000);
                p.process(&primary_scrollback_tail);
                p.process(&vt_state_snapshot);
                assert!(p.screen().contents().contains("WHILE_DETACHED"));
                snapshot_seq
            }
            other => panic!("unexpected ui ack: {other:?}"),
        };

        // Single-UI takeover: c3 attaches UI; dropping c2 must NOT detach c3
        let (c3, _) = connect_and_hello(&handle.socket_path, &handle.auth_token);
        send_req(
            &c3,
            &ControlRequest::AttachUi {
                host_session_id: hs_id.clone(),
                cols: 80,
                rows: 24,
            },
        );
        assert!(matches!(
            recv_resp(&c3).0,
            ControlResponse::AttachUiAck { .. }
        ));
        drop(c2);
        std::thread::sleep(Duration::from_millis(80));

        // c3 still receives live OutputChunk with host_seq > snap_seq
        send_req(
            &c3,
            &ControlRequest::WriteInput {
                host_session_id: hs_id.clone(),
                request_id: 2,
                data: b"printf 'LIVE_AFTER_%s\\r\\n' 'TAKEOVER'\r".to_vec(),
            },
        );
        let (w_resp, _, mut evs) = recv_resp(&c3);
        assert_eq!(w_resp, ControlResponse::Ok);
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline
            && !evs.iter().any(|e| match e {
                HostEvent::OutputChunk { data, .. } => {
                    data.windows(19).any(|w| w == b"LIVE_AFTER_TAKEOVER")
                }
                _ => false,
            })
        {
            if let Ok(Some(f)) = recv_frame_with_fd(&c3) {
                if f.kind == FrameKind::HostEvent {
                    evs.push(serde_json::from_slice(&f.payload).unwrap());
                }
            }
        }
        assert!(evs.iter().any(|e| matches!(
            e,
            HostEvent::OutputChunk { data, host_seq, .. }
                if *host_seq > snap_seq && data.windows(19).any(|w| w == b"LIVE_AFTER_TAKEOVER")
        )));

        // Query fence, ReadScrollbackRange, FlowCredit, idempotent DetachUi
        send_req(
            &c3,
            &ControlRequest::QueryScrollbackFence {
                host_session_id: hs_id.clone(),
            },
        );
        assert!(matches!(
            recv_resp(&c3).0,
            ControlResponse::ScrollbackFenceAck { .. }
        ));
        send_req(
            &c3,
            &ControlRequest::ReadScrollbackRange {
                pane_id: pane.clone(),
                baseline_monotonic_offset: 0,
                max_bytes: 8192,
            },
        );
        match recv_resp(&c3).0 {
            ControlResponse::ScrollbackRangeAck { chunk } => {
                assert!(chunk.data.windows(14).any(|w| w == b"WHILE_DETACHED"));
            }
            other => panic!("unexpected range ack: {other:?}"),
        }
        send_req(
            &c3,
            &ControlRequest::FlowCredit {
                host_session_id: hs_id.clone(),
                frames: 8,
                bytes: 4096,
            },
        );
        assert_eq!(recv_resp(&c3).0, ControlResponse::Ok);
        send_req(
            &c3,
            &ControlRequest::DetachUi {
                host_session_id: hs_id.clone(),
            },
        );
        assert_eq!(recv_resp(&c3).0, ControlResponse::Ok);
        send_req(
            &c3,
            &ControlRequest::DetachUi {
                host_session_id: hs_id.clone(),
            },
        );
        assert_eq!(recv_resp(&c3).0, ControlResponse::Ok);

        // ShutdownAll kills live session, cleans zdotdir, unlinks socket & token, and exits host
        let sock_path = handle.socket_path.clone();
        let tok_path = handle.token_path.clone();
        send_req(&c3, &ControlRequest::ShutdownAll { timeout_ms: 1500 });
        assert_eq!(
            recv_resp(&c3).0,
            ControlResponse::ShutdownAck { closed_sessions: 1 }
        );
        drop(c3);
        assert!(wait_until(Duration::from_secs(3), || handle.is_finished()));
        handle.join();
        assert!(!zdot.exists());
        assert!(!sock_path.exists());
        assert!(!tok_path.exists());
    }

    #[test]
    fn server_auto_exits_on_draining_last_session_and_on_idle_grace() {
        let tmp = tempfile::tempdir().unwrap();

        // 1. Draining host exits immediately once its last session closes (even while client stays connected)
        let c_drain = tmp.path().join("ctrl-drain");
        let rt_drain = tmp.path().join("rt-drain");
        let handle_d = HostServer::start(HostServerConfig {
            host_id: HostId::parse("h-drain").unwrap(),
            binary_version: "1.2.0".into(),
            binary_sha256: "c".repeat(64),
            control_dir: c_drain.clone(),
            runtime_dir: rt_drain.clone(),
            terminal_dir: tmp.path().join("term-drain"),
            idle_grace: Duration::from_secs(30),
            initial_role: HostRole::Primary,
        })
        .unwrap();
        let (conn, _) = connect_and_hello(&handle_d.socket_path, &handle_d.auth_token);
        send_req(
            &conn,
            &ControlRequest::CreateSession {
                pane_id: PaneId::parse("pane-d").unwrap(),
                host_session_id: None,
                shell: "/bin/sh".into(),
                args: vec![],
                cwd: None,
                env: vec![],
                zdotdir_path: None,
                cols: 80,
                rows: 24,
                scrollback_enabled: false,
            },
        );
        let hs_id = match recv_resp(&conn).0 {
            ControlResponse::CreateSessionAck {
                host_session_id, ..
            } => host_session_id,
            other => panic!("unexpected ack: {other:?}"),
        };
        {
            let lock = RegistryLock::acquire(&c_drain).unwrap();
            assert!(lock
                .mark_draining(&c_drain, &rt_drain, &handle_d.host_id)
                .unwrap());
        }
        send_req(
            &conn,
            &ControlRequest::CloseSession {
                host_session_id: hs_id.clone(),
            },
        );
        assert_eq!(recv_resp(&conn).0, ControlResponse::Ok);
        assert!(wait_until(Duration::from_secs(2), || handle_d.is_finished()));
        let sock_d = handle_d.socket_path.clone();
        drop(conn);
        handle_d.join();
        assert!(!sock_d.exists());

        // 2. Idle primary host with 0 sessions & 0 clients exits after idle_grace
        let handle_i = HostServer::start(HostServerConfig {
            host_id: HostId::parse("h-idle").unwrap(),
            binary_version: "1.2.0".into(),
            binary_sha256: "d".repeat(64),
            control_dir: tmp.path().join("ctrl-idle"),
            runtime_dir: tmp.path().join("rt-idle"),
            terminal_dir: tmp.path().join("term-idle"),
            idle_grace: Duration::from_millis(120),
            initial_role: HostRole::Primary,
        })
        .unwrap();
        let sock_i = handle_i.socket_path.clone();
        let tok_i = handle_i.token_path.clone();
        assert!(wait_until(Duration::from_secs(2), || handle_i.is_finished()));
        handle_i.join();
        assert!(!sock_i.exists());
        assert!(!tok_i.exists());
    }

    #[test]
    fn server_start_recovers_dead_host_id_rejects_live_duplicate_and_preserves_regular_file() {
        use crate::registry::{read_token_file, write_token_file};
        use kaya_pty_protocol::{socket_path_for, token_file_path, HostRecord};
        use std::os::unix::net::UnixListener;

        let tmp = tempfile::tempdir().unwrap();
        let ctrl = tmp.path().join("ctrl");
        let rt = tmp.path().join("rt");
        let term = tmp.path().join("term");

        // 1. Pre-seed dead HostRecord + stale socket/token for "h-recover"; start must NOT self-unlink
        let rec_id = HostId::parse("h-recover").unwrap();
        let stale_sock = socket_path_for(&rt, &rec_id).unwrap();
        let stale_tok = token_file_path(&ctrl, &rec_id);
        let lock = RegistryLock::acquire(&ctrl).unwrap();
        std::fs::create_dir_all(&rt).unwrap();
        std::fs::set_permissions(&rt, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
        let stale_listener = UnixListener::bind(&stale_sock).unwrap();
        drop(stale_listener);
        write_token_file(&stale_tok, &"1".repeat(64)).unwrap();
        lock.register_host(
            &ctrl,
            &rt,
            HostRecord {
                host_id: rec_id.clone(),
                protocol_version: PTY_HOST_PROTOCOL_VERSION,
                binary_version: "1.2.0".into(),
                binary_sha256: "a".repeat(64),
                pid: 999_999,
                started_at: 1,
                socket_path: stale_sock.to_string_lossy().into_owned(),
                token_file: stale_tok.to_string_lossy().into_owned(),
                role: HostRole::Primary,
            },
        )
        .unwrap();
        drop(lock);

        let recovered = HostServer::start(HostServerConfig {
            host_id: rec_id,
            binary_version: "1.2.0".into(),
            binary_sha256: "a".repeat(64),
            control_dir: ctrl.clone(),
            runtime_dir: rt.clone(),
            terminal_dir: term.clone(),
            idle_grace: Duration::from_secs(5),
            initial_role: HostRole::Primary,
        })
        .unwrap();
        assert!(recovered.socket_path.exists());
        assert!(recovered.token_path.exists());
        let (s_rec, r_rec) = connect_and_hello(&recovered.socket_path, &recovered.auth_token);
        assert!(matches!(r_rec, ControlResponse::HelloAck { .. }));
        drop(s_rec);
        recovered.request_shutdown();
        recovered.join();

        // 2. Duplicate live host_id returns AlreadyExists without clobbering live server
        let dup_id = HostId::parse("h-dup").unwrap();
        let live = HostServer::start(HostServerConfig {
            host_id: dup_id.clone(),
            binary_version: "1.2.0".into(),
            binary_sha256: "b".repeat(64),
            control_dir: ctrl.clone(),
            runtime_dir: rt.clone(),
            terminal_dir: term.clone(),
            idle_grace: Duration::from_secs(5),
            initial_role: HostRole::Primary,
        })
        .unwrap();
        let dup_err = HostServer::start(HostServerConfig {
            host_id: dup_id,
            binary_version: "1.2.0".into(),
            binary_sha256: "b".repeat(64),
            control_dir: ctrl.clone(),
            runtime_dir: rt.clone(),
            terminal_dir: term.clone(),
            idle_grace: Duration::from_secs(5),
            initial_role: HostRole::Primary,
        })
        .err();
        assert_eq!(dup_err, Some(HostErrorCode::AlreadyExists));
        assert!(live.socket_path.exists());
        assert_eq!(read_token_file(&live.token_path).unwrap(), live.auth_token);
        let (s_live, r_live) = connect_and_hello(&live.socket_path, &live.auth_token);
        assert!(matches!(r_live, ControlResponse::HelloAck { .. }));
        drop(s_live);
        live.request_shutdown();
        live.join();

        // 3. Regular file at socket_path returns AuthFailed, cleans token, preserves regular file
        let reg_id = HostId::parse("h-regfile").unwrap();
        let reg_sock = socket_path_for(&rt, &reg_id).unwrap();
        let reg_tok = token_file_path(&ctrl, &reg_id);
        std::fs::write(&reg_sock, b"do-not-delete").unwrap();
        let reg_err = HostServer::start(HostServerConfig {
            host_id: reg_id,
            binary_version: "1.2.0".into(),
            binary_sha256: "c".repeat(64),
            control_dir: ctrl,
            runtime_dir: rt,
            terminal_dir: term,
            idle_grace: Duration::from_secs(5),
            initial_role: HostRole::Primary,
        })
        .err();
        assert_eq!(reg_err, Some(HostErrorCode::AuthFailed));
        assert!(!reg_tok.exists());
        assert_eq!(std::fs::read(&reg_sock).unwrap(), b"do-not-delete");
    }

    #[test]
    fn server_shuts_down_stalled_client_socket_instead_of_half_open_zombie_and_preserves_sessions()
    {
        let host_id = HostId::parse("h-stall").unwrap();
        struct WriteTimeoutReset(HostId);
        impl Drop for WriteTimeoutReset {
            fn drop(&mut self) {
                crate::server::TEST_WRITE_TIMEOUT_BY_HOST
                    .lock()
                    .remove(&self.0);
            }
        }
        let _reset = WriteTimeoutReset(host_id.clone());
        crate::server::TEST_WRITE_TIMEOUT_BY_HOST
            .lock()
            .insert(host_id.clone(), Duration::from_millis(120));

        let tmp = tempfile::tempdir().unwrap();
        let handle = HostServer::start(HostServerConfig {
            host_id: host_id.clone(),
            binary_version: "1.2.0".into(),
            binary_sha256: "e".repeat(64),
            control_dir: tmp.path().join("ctrl"),
            runtime_dir: tmp.path().join("rt"),
            terminal_dir: tmp.path().join("term"),
            idle_grace: Duration::from_secs(10),
            initial_role: HostRole::Primary,
        })
        .unwrap();

        let (c1, _) = connect_and_hello(&handle.socket_path, &handle.auth_token);
        let rcvbuf: libc::c_int = 4096;
        unsafe {
            libc::setsockopt(
                c1.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_RCVBUF,
                (&rcvbuf as *const libc::c_int).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
        }
        let mut hs_ids = Vec::new();
        for name in ["pane-noisy-w", "pane-idle-w"] {
            send_req(
                &c1,
                &ControlRequest::CreateSession {
                    pane_id: PaneId::parse(name).unwrap(),
                    host_session_id: None,
                    shell: "/bin/sh".into(),
                    args: vec![],
                    cwd: None,
                    env: vec![],
                    zdotdir_path: None,
                    cols: 80,
                    rows: 24,
                    scrollback_enabled: false,
                },
            );
            let hs = match recv_resp(&c1).0 {
                ControlResponse::CreateSessionAck {
                    host_session_id, ..
                } => host_session_id,
                other => panic!("unexpected create ack: {other:?}"),
            };
            send_req(
                &c1,
                &ControlRequest::AttachUi {
                    host_session_id: hs.clone(),
                    cols: 80,
                    rows: 24,
                },
            );
            assert!(matches!(
                recv_resp(&c1).0,
                ControlResponse::AttachUiAck { .. }
            ));
            hs_ids.push(hs);
        }

        // Trigger heavy output on pane-noisy-w while c1 stops reading; wait deterministically
        // on a separate unattached control probe until >=64 KiB has entered run_reader_loop
        // before waiting >120ms for pty-host-writer's write timeout to fire.
        send_req(
            &c1,
            &ControlRequest::WriteInput {
                host_session_id: hs_ids[0].clone(),
                request_id: 1,
                data: b"dd if=/dev/zero bs=32768 count=16 2>/dev/null | tr '\\0' 'W'\r".to_vec(),
            },
        );
        assert_eq!(recv_resp(&c1).0, ControlResponse::Ok);
        {
            let (c_probe, _) = connect_and_hello(&handle.socket_path, &handle.auth_token);
            let fence_dl = Instant::now() + Duration::from_secs(5);
            let mut flooded = false;
            while Instant::now() < fence_dl {
                send_req(
                    &c_probe,
                    &ControlRequest::QueryScrollbackFence {
                        host_session_id: hs_ids[0].clone(),
                    },
                );
                if let ControlResponse::ScrollbackFenceAck { fence } = recv_resp(&c_probe).0 {
                    if fence.enqueued_bytes >= 65_536 {
                        flooded = true;
                        break;
                    }
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(
                flooded,
                "burst producer must enqueue >=64 KiB before stall window"
            );
        }
        std::thread::sleep(Duration::from_millis(240));

        // Drain whatever buffered bytes remain before EOF; socket MUST hit actual EOF/broken-pipe
        // (NEVER Timeout while staying half-open accepting new WriteInput RPCs with a dead writer!).
        // Ignore EINVAL on macOS when peer already called shutdown(Shutdown::Both) before setsockopt.
        let _ = c1.set_read_timeout(Some(Duration::from_millis(150)));
        let mut saw_closed = false;
        let dl = Instant::now() + Duration::from_millis(900);
        while Instant::now() < dl {
            match recv_frame_with_fd(&c1) {
                Ok(Some(_)) | Err(HostErrorCode::Timeout) => continue,
                Ok(None) | Err(_) => {
                    saw_closed = true;
                    break;
                }
            }
        }
        assert!(
            saw_closed,
            "stalled client socket must be shut down on writer failure instead of staying half-open"
        );
        // Any subsequent RPC on the shut-down c1 socket MUST fail instead of returning Ok.
        let follow_payload = serde_json::to_vec(&ControlRequest::WriteInput {
            host_session_id: hs_ids[1].clone(),
            request_id: 99,
            data: b"\r".to_vec(),
        })
        .unwrap();
        let rpc_failed = send_frame_with_fd(&c1, FrameKind::ControlReq, &follow_payload, None)
            .is_err()
            || !matches!(recv_frame_with_fd(&c1), Ok(Some(_)));
        assert!(
            rpc_failed,
            "subsequent RPC on shut-down client socket must fail immediately"
        );
        drop(c1);

        // Fresh client c2 reconnects: both sessions survived and stream live output immediately.
        crate::server::TEST_WRITE_TIMEOUT_BY_HOST
            .lock()
            .remove(&host_id);
        let (c2, _) = connect_and_hello(&handle.socket_path, &handle.auth_token);
        send_req(
            &c2,
            &ControlRequest::AttachUi {
                host_session_id: hs_ids[1].clone(),
                cols: 80,
                rows: 24,
            },
        );
        assert!(matches!(
            recv_resp(&c2).0,
            ControlResponse::AttachUiAck { .. }
        ));
        send_req(
            &c2,
            &ControlRequest::WriteInput {
                host_session_id: hs_ids[1].clone(),
                request_id: 2,
                data: b"printf 'IDLE_RECOVERED_%s\\r\\n' 'OK'\r".to_vec(),
            },
        );
        let (w_ack, _, mut evs) = recv_resp(&c2);
        assert_eq!(w_ack, ControlResponse::Ok);
        let dl2 = Instant::now() + Duration::from_secs(3);
        while Instant::now() < dl2
            && !evs.iter().any(|e| {
                matches!(
                    e,
                    HostEvent::OutputChunk { data, .. }
                        if data.windows(17).any(|w| w == b"IDLE_RECOVERED_OK")
                )
            })
        {
            if let Ok(Some(f)) = recv_frame_with_fd(&c2) {
                if f.kind == FrameKind::HostEvent {
                    evs.push(serde_json::from_slice(&f.payload).unwrap());
                }
            }
        }
        assert!(evs.iter().any(|e| matches!(
            e,
            HostEvent::OutputChunk { data, .. }
                if data.windows(17).any(|w| w == b"IDLE_RECOVERED_OK")
        )));
        send_req(&c2, &ControlRequest::ShutdownAll { timeout_ms: 1500 });
        let _ = recv_resp(&c2);
        drop(c2);
        handle.join();
    }

    #[test]
    fn noisy_session_burst_does_not_detach_sibling_or_self_and_auto_resyncs_screen_after_drain() {
        let tmp = tempfile::tempdir().unwrap();
        let handle = HostServer::start(HostServerConfig {
            host_id: HostId::parse("h-burst").unwrap(),
            binary_version: "1.2.0".into(),
            binary_sha256: "f".repeat(64),
            control_dir: tmp.path().join("ctrl"),
            runtime_dir: tmp.path().join("rt"),
            terminal_dir: tmp.path().join("term"),
            idle_grace: Duration::from_secs(10),
            initial_role: HostRole::Primary,
        })
        .unwrap();

        let (c1, _) = connect_and_hello(&handle.socket_path, &handle.auth_token);
        let rcvbuf: libc::c_int = 4096;
        unsafe {
            libc::setsockopt(
                c1.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_RCVBUF,
                (&rcvbuf as *const libc::c_int).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
        }
        let mut hs_ids = Vec::new();
        let mut init_snap_seq_a = 0u64;
        for (idx, name) in ["pane-burst-a", "pane-quiet-b"].into_iter().enumerate() {
            send_req(
                &c1,
                &ControlRequest::CreateSession {
                    pane_id: PaneId::parse(name).unwrap(),
                    host_session_id: None,
                    shell: "/bin/sh".into(),
                    args: vec![],
                    cwd: None,
                    env: vec![],
                    zdotdir_path: None,
                    cols: 80,
                    rows: 24,
                    scrollback_enabled: false,
                },
            );
            let hs = match recv_resp(&c1).0 {
                ControlResponse::CreateSessionAck {
                    host_session_id, ..
                } => host_session_id,
                other => panic!("unexpected create ack: {other:?}"),
            };
            send_req(
                &c1,
                &ControlRequest::AttachUi {
                    host_session_id: hs.clone(),
                    cols: 80,
                    rows: 24,
                },
            );
            match recv_resp(&c1).0 {
                ControlResponse::AttachUiAck { snapshot_seq, .. } => {
                    if idx == 0 {
                        init_snap_seq_a = snapshot_seq;
                    }
                }
                other => panic!("unexpected attach ack: {other:?}"),
            }
            hs_ids.push(hs);
        }

        // Emit >1.6 MiB of 1 KiB lines via built-in awk (>=1,600 PTY master reads on macOS 1 KiB
        // TTY quantum and >=400 on 4 KiB kernels, >> PER_SESSION_EVENT_CAP = 256) while c1 stays
        // unread, and synchronize deterministically via QueryScrollbackFence on a separate probe
        // socket instead of wall-clock sleep guessing.
        send_req(
            &c1,
            &ControlRequest::WriteInput {
                host_session_id: hs_ids[0].clone(),
                request_id: 1,
                data: b"awk 'BEGIN { p = sprintf(\"%01000d\", 0); for (i = 0; i < 1600; i++) printf \"BURST_%04d_%s\\n\", i, p; print \"BURST_FINAL_480\" }'\r".to_vec(),
            },
        );
        assert_eq!(recv_resp(&c1).0, ControlResponse::Ok);
        {
            let (c_probe, _) = connect_and_hello(&handle.socket_path, &handle.auth_token);
            let fence_dl = Instant::now() + Duration::from_secs(8);
            let mut burst_ingested = false;
            while Instant::now() < fence_dl {
                send_req(
                    &c_probe,
                    &ControlRequest::QueryScrollbackFence {
                        host_session_id: hs_ids[0].clone(),
                    },
                );
                if let ControlResponse::ScrollbackFenceAck { fence } = recv_resp(&c_probe).0 {
                    if fence.enqueued_bytes >= 1_600_000 && (fence.reader_busy_seq & 1) == 0 {
                        burst_ingested = true;
                        break;
                    }
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(
                burst_ingested,
                "burst producer must finish ingesting >=1.6 MiB and drain PTY reader before c1 resumes reading"
            );
        }

        // Now send input to quiet sibling pane-quiet-b AND drain all events from both panes.
        let mut all_events = Vec::new();
        send_req(
            &c1,
            &ControlRequest::WriteInput {
                host_session_id: hs_ids[1].clone(),
                request_id: 2,
                data: b"printf 'QUIET_SIBLING_%s\\r\\n' 'INTACT'\r".to_vec(),
            },
        );
        let (r_quiet, _, evs_q) = recv_resp(&c1);
        assert_eq!(r_quiet, ControlResponse::Ok);
        all_events.extend(evs_q);

        // Drain until both BURST_FINAL_480 (via resync/live) and QUIET_SIBLING_INTACT arrive,
        // asserting BOTH host_seq gap (per-session quota drop) AND vt100 screen resync chunk!
        c1.set_read_timeout(Some(Duration::from_millis(120)))
            .unwrap();
        let mut vt_a = vt100::Parser::new(24, 80, 100);
        let mut vt_b = vt100::Parser::new(24, 80, 100);
        let mut last_seq_a = init_snap_seq_a;
        let saw_seq_gap = std::cell::Cell::new(false);
        let saw_resync_frame = std::cell::Cell::new(false);
        let apply_evs = |evs: &[HostEvent],
                         vt_a: &mut vt100::Parser,
                         vt_b: &mut vt100::Parser,
                         last_a: &mut u64| {
            for e in evs {
                if let HostEvent::OutputChunk {
                    host_session_id,
                    host_seq,
                    data,
                    ..
                } = e
                {
                    if host_session_id == &hs_ids[0] {
                        assert!(
                            *host_seq > *last_a,
                            "host_seq on burst pane must remain strictly monotonic ({host_seq} <= {last_a})"
                        );
                        if *last_a > 0 && *host_seq > *last_a + 1 {
                            saw_seq_gap.set(true);
                        }
                        if data.starts_with(b"\x1b[?1049l") || data.starts_with(b"\x1b[?1049h") {
                            saw_resync_frame.set(true);
                        }
                        *last_a = *host_seq;
                        vt_a.process(data);
                    } else if host_session_id == &hs_ids[1] {
                        vt_b.process(data);
                    }
                }
            }
        };
        apply_evs(&all_events, &mut vt_a, &mut vt_b, &mut last_seq_a);

        let dl = Instant::now() + Duration::from_secs(5);
        while Instant::now() < dl
            && (!vt_a.screen().contents().contains("BURST_FINAL_480")
                || !vt_b.screen().contents().contains("QUIET_SIBLING_INTACT")
                || !saw_resync_frame.get())
        {
            if let Ok(Some(f)) = recv_frame_with_fd(&c1) {
                if f.kind == FrameKind::HostEvent {
                    let ev: HostEvent = serde_json::from_slice(&f.payload).unwrap();
                    apply_evs(
                        std::slice::from_ref(&ev),
                        &mut vt_a,
                        &mut vt_b,
                        &mut last_seq_a,
                    );
                }
            }
        }
        assert!(
            vt_b.screen().contents().contains("QUIET_SIBLING_INTACT"),
            "quiet sibling tab must never be detached by noisy tab burst"
        );
        assert!(
            saw_seq_gap.get(),
            "burst pane must hit per-session 256-slot quota and skip intermediate host_seq"
        );
        assert!(
            saw_resync_frame.get(),
            "burst pane must receive vt100 screen resync frame after backlog drains"
        );
        assert!(
            vt_a.screen().contents().contains("BURST_FINAL_480"),
            "noisy tab must auto-resync final screen state after queue drains without manual AttachUi"
        );

        // Verify pane-burst-a is STILL attached and echoes subsequent interactive input live!
        c1.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        send_req(
            &c1,
            &ControlRequest::WriteInput {
                host_session_id: hs_ids[0].clone(),
                request_id: 3,
                data: b"printf 'POST_BURST_%s\\r\\n' 'LIVE'\r".to_vec(),
            },
        );
        let (r_post, _, evs_post) = recv_resp(&c1);
        assert_eq!(r_post, ControlResponse::Ok);
        apply_evs(&evs_post, &mut vt_a, &mut vt_b, &mut last_seq_a);
        let dl2 = Instant::now() + Duration::from_secs(3);
        while Instant::now() < dl2 && !vt_a.screen().contents().contains("POST_BURST_LIVE") {
            if let Ok(Some(f)) = recv_frame_with_fd(&c1) {
                if f.kind == FrameKind::HostEvent {
                    let ev: HostEvent = serde_json::from_slice(&f.payload).unwrap();
                    apply_evs(
                        std::slice::from_ref(&ev),
                        &mut vt_a,
                        &mut vt_b,
                        &mut last_seq_a,
                    );
                }
            }
        }
        assert!(
            vt_a.screen().contents().contains("POST_BURST_LIVE"),
            "noisy tab must continue streaming subsequent interactive output live"
        );

        // Explicit DetachUi must never be mistakenly auto-rebound by WriteInput.
        send_req(
            &c1,
            &ControlRequest::DetachUi {
                host_session_id: hs_ids[0].clone(),
            },
        );
        assert_eq!(recv_resp(&c1).0, ControlResponse::Ok);
        send_req(
            &c1,
            &ControlRequest::WriteInput {
                host_session_id: hs_ids[0].clone(),
                request_id: 4,
                data: b"printf 'DETACHED_%s\\r\\n' 'SILENT'\r".to_vec(),
            },
        );
        let (r_det, _, evs_det) = recv_resp(&c1);
        assert_eq!(r_det, ControlResponse::Ok);
        let _ = c1.set_read_timeout(Some(Duration::from_millis(150)));
        let mut leaked_after_detach = evs_det.iter().any(|e| {
            matches!(e, HostEvent::OutputChunk { host_session_id, .. } if host_session_id == &hs_ids[0])
        });
        while let Ok(Some(f)) = recv_frame_with_fd(&c1) {
            if f.kind == FrameKind::HostEvent {
                let ev: HostEvent = serde_json::from_slice(&f.payload).unwrap();
                if matches!(ev, HostEvent::OutputChunk { ref host_session_id, .. } if host_session_id == &hs_ids[0])
                {
                    leaked_after_detach = true;
                }
            }
        }
        assert!(
            !leaked_after_detach,
            "explicit DetachUi must never be auto-rebound by WriteInput"
        );

        // Single-UI takeover by c2 must never be auto-rebound back to c1 when c1 sends WriteInput.
        c1.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        send_req(
            &c1,
            &ControlRequest::AttachUi {
                host_session_id: hs_ids[0].clone(),
                cols: 80,
                rows: 24,
            },
        );
        assert!(matches!(
            recv_resp(&c1).0,
            ControlResponse::AttachUiAck { .. }
        ));
        let (c2, _) = connect_and_hello(&handle.socket_path, &handle.auth_token);
        send_req(
            &c2,
            &ControlRequest::AttachUi {
                host_session_id: hs_ids[0].clone(),
                cols: 80,
                rows: 24,
            },
        );
        assert!(matches!(
            recv_resp(&c2).0,
            ControlResponse::AttachUiAck { .. }
        ));
        send_req(
            &c1,
            &ControlRequest::WriteInput {
                host_session_id: hs_ids[0].clone(),
                request_id: 5,
                data: b"printf 'TAKEOVER_%s\\r\\n' 'C2_ONLY'\r".to_vec(),
            },
        );
        let (r_take, _, evs_c1_take) = recv_resp(&c1);
        assert_eq!(r_take, ControlResponse::Ok);
        let _ = c1.set_read_timeout(Some(Duration::from_millis(120)));
        let mut c1_saw_takeover = evs_c1_take.iter().any(|e| {
            matches!(e, HostEvent::OutputChunk { host_session_id, data, .. }
                if host_session_id == &hs_ids[0] && data.windows(16).any(|w| w == b"TAKEOVER_C2_ONLY"))
        });
        while let Ok(Some(f)) = recv_frame_with_fd(&c1) {
            if f.kind == FrameKind::HostEvent {
                let ev: HostEvent = serde_json::from_slice(&f.payload).unwrap();
                if matches!(ev, HostEvent::OutputChunk { ref host_session_id, ref data, .. }
                    if host_session_id == &hs_ids[0] && data.windows(16).any(|w| w == b"TAKEOVER_C2_ONLY"))
                {
                    c1_saw_takeover = true;
                }
            }
        }
        assert!(
            !c1_saw_takeover,
            "old client c1 must never steal back UI stream after c2 single-UI takeover"
        );
        let mut c2_saw_takeover = false;
        let dl3 = Instant::now() + Duration::from_secs(3);
        while Instant::now() < dl3 && !c2_saw_takeover {
            if let Ok(Some(f)) = recv_frame_with_fd(&c2) {
                if f.kind == FrameKind::HostEvent {
                    let ev: HostEvent = serde_json::from_slice(&f.payload).unwrap();
                    if matches!(ev, HostEvent::OutputChunk { ref host_session_id, ref data, .. }
                        if host_session_id == &hs_ids[0] && data.windows(16).any(|w| w == b"TAKEOVER_C2_ONLY"))
                    {
                        c2_saw_takeover = true;
                    }
                }
            }
        }
        assert!(
            c2_saw_takeover,
            "new client c2 must receive output after single-UI takeover"
        );
        drop(c2);
        c1.set_read_timeout(Some(Duration::from_secs(3))).unwrap();

        send_req(&c1, &ControlRequest::ShutdownAll { timeout_ms: 1500 });
        let _ = recv_resp(&c1);
        drop(c1);
        handle.join();
    }
}
