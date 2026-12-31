#[cfg(unix)]
mod unix_cli_tests {
    use kaya_pty_host::ipc::{recv_frame_with_fd, send_frame_with_fd};
    use kaya_pty_host::registry::read_token_file;
    use kaya_pty_protocol::{
        socket_path_for, token_file_path, ControlRequest, ControlResponse, FrameKind, HostId,
        PaneId, PTY_HOST_PROTOCOL_VERSION,
    };
    use std::os::unix::net::UnixStream;
    use std::process::Command;
    use std::time::{Duration, Instant};

    const BIN: &str = env!("CARGO_BIN_EXE_kaya-pty-host");

    fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if pred() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        pred()
    }

    #[test]
    fn cli_version_and_invalid_args() {
        let out = Command::new(BIN).arg("--version").output().unwrap();
        assert!(out.status.success());
        assert!(String::from_utf8_lossy(&out.stdout).contains("kaya-pty-host"));

        let bad = Command::new(BIN).arg("--unknown-flag").output().unwrap();
        assert!(!bad.status.success());

        let missing = Command::new(BIN).output().unwrap();
        assert!(!missing.status.success());

        let bad_sha = Command::new(BIN)
            .args([
                "--host-id",
                "h-badsha",
                "--control-dir",
                "/tmp/a",
                "--runtime-dir",
                "/tmp/b",
                "--terminal-dir",
                "/tmp/c",
                "--binary-sha256",
                "not-hex",
            ])
            .output()
            .unwrap();
        assert!(!bad_sha.status.success());
    }

    #[test]
    fn cli_daemonize_and_sigterm_exits_cleanly_and_cleans_artifacts() {
        let tmp = tempfile::tempdir().unwrap();
        let ctrl = tmp.path().join("ctrl-d");
        let rt = tmp.path().join("rt-d");
        let term = tmp.path().join("term-d");
        let host_id = HostId::parse("h-cli-sigterm").unwrap();

        let mut child = Command::new(BIN)
            .args([
                "--daemonize",
                "--host-id",
                host_id.as_str(),
                "--control-dir",
                &ctrl.to_string_lossy(),
                "--runtime-dir",
                &rt.to_string_lossy(),
                "--terminal-dir",
                &term.to_string_lossy(),
                "--idle-grace-ms",
                "30000",
            ])
            .spawn()
            .unwrap();

        let sock = socket_path_for(&rt, &host_id).unwrap();
        let tok_path = token_file_path(&ctrl, &host_id);
        assert!(wait_until(Duration::from_secs(3), || {
            sock.exists() && tok_path.exists()
        }));

        // Send SIGHUP first (must be ignored), then SIGTERM (must trigger clean exit)
        unsafe {
            assert_eq!(libc::kill(child.id() as i32, libc::SIGHUP), 0);
        }
        std::thread::sleep(Duration::from_millis(80));
        assert!(child.try_wait().unwrap().is_none());

        unsafe {
            assert_eq!(libc::kill(child.id() as i32, libc::SIGTERM), 0);
        }
        assert!(wait_until(Duration::from_secs(3), || {
            child.try_wait().unwrap().is_some()
        }));
        assert!(child.wait().unwrap().success());
        assert!(!sock.exists());
        assert!(!tok_path.exists());
    }

    #[test]
    fn cli_binary_starts_serves_rpc_and_exits_cleanly_on_shutdown_all() {
        let tmp = tempfile::tempdir().unwrap();
        let ctrl = tmp.path().join("ctrl");
        let rt = tmp.path().join("rt");
        let term = tmp.path().join("term");
        let host_id = HostId::parse("h-cli-smoke").unwrap();
        let sha = "e".repeat(64);

        let mut child = Command::new(BIN)
            .args([
                "--host-id",
                host_id.as_str(),
                "--control-dir",
                &ctrl.to_string_lossy(),
                "--runtime-dir",
                &rt.to_string_lossy(),
                "--terminal-dir",
                &term.to_string_lossy(),
                "--binary-version",
                "1.2.0",
                "--binary-sha256",
                &sha,
                "--idle-grace-ms",
                "5000",
            ])
            .spawn()
            .unwrap();

        let sock = socket_path_for(&rt, &host_id).unwrap();
        let tok_path = token_file_path(&ctrl, &host_id);
        assert!(wait_until(Duration::from_secs(3), || {
            sock.exists() && tok_path.exists()
        }));

        let token = read_token_file(&tok_path).unwrap();
        let stream = UnixStream::connect(&sock).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();

        let send = |req: &ControlRequest| {
            let payload = serde_json::to_vec(req).unwrap();
            send_frame_with_fd(&stream, FrameKind::ControlReq, &payload, None).unwrap();
        };
        let recv = || -> ControlResponse {
            let f = recv_frame_with_fd(&stream).unwrap().unwrap();
            assert_eq!(f.kind, FrameKind::ControlResp);
            serde_json::from_slice(&f.payload).unwrap()
        };

        send(&ControlRequest::Hello {
            client_version: "1.2.0".into(),
            protocol_min: 1,
            protocol_max: 1,
            auth_token: token,
        });
        match recv() {
            ControlResponse::HelloAck {
                protocol_version,
                binary_sha256,
                ..
            } => {
                assert_eq!(protocol_version, PTY_HOST_PROTOCOL_VERSION);
                assert_eq!(binary_sha256, sha);
            }
            other => panic!("unexpected hello ack: {other:?}"),
        }

        send(&ControlRequest::CreateSession {
            pane_id: PaneId::parse("p-cli").unwrap(),
            host_session_id: None,
            shell: "/bin/sh".into(),
            args: vec![],
            cwd: None,
            env: vec![],
            zdotdir_path: None,
            cols: 80,
            rows: 24,
            scrollback_enabled: false,
        });
        assert!(matches!(recv(), ControlResponse::CreateSessionAck { .. }));

        send(&ControlRequest::ShutdownAll { timeout_ms: 1500 });
        assert_eq!(recv(), ControlResponse::ShutdownAck { closed_sessions: 1 });
        drop(stream);

        assert!(wait_until(Duration::from_secs(3), || {
            child.try_wait().unwrap().is_some()
        }));
        assert!(child.wait().unwrap().success());
        assert!(!sock.exists());
        assert!(!tok_path.exists());
    }
}
