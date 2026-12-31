//! L8 real-binary end-to-end reboot recovery integration test for `kaya-pty-host`.
//! Spawns the compiled `kaya-pty-host` daemon binary in an isolated temp workspace,
//! verifies `0700`/`0600` filesystem permissions, live shell persistence across client
//! disconnect, Phase-1 `AttachBackend` `SCM_RIGHTS` `tcgetpgrp`, Phase-2 `AttachUi`
//! `vt100` screen restoration + same-PID live I/O, and clean `ShutdownAll` daemon exit.

#![cfg(unix)]

use kaya_pty_host::ipc::{recv_frame_with_fd, send_frame_with_fd};
use kaya_pty_protocol::{
    registry_path, socket_path_for, token_file_path, ControlRequest, ControlResponse, FrameKind,
    HostEvent, HostId, PaneId, PTY_HOST_PROTOCOL_VERSION,
};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct DaemonGuard(Option<Child>);

impl Drop for DaemonGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            if child.try_wait().ok().flatten().is_none() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }
}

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

fn send_req(stream: &UnixStream, req: &ControlRequest) {
    let payload = serde_json::to_vec(req).unwrap();
    send_frame_with_fd(stream, FrameKind::ControlReq, &payload, None).unwrap();
}

fn recv_resp(stream: &UnixStream) -> (ControlResponse, Option<OwnedFd>, Vec<HostEvent>) {
    let mut events = Vec::new();
    loop {
        let f = recv_frame_with_fd(stream)
            .unwrap()
            .expect("expected control frame");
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

fn connect_hello(sock: &Path, token: &str) -> (UnixStream, ControlResponse) {
    let s = UnixStream::connect(sock).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    send_req(
        &s,
        &ControlRequest::Hello {
            client_version: env!("CARGO_PKG_VERSION").into(),
            protocol_min: PTY_HOST_PROTOCOL_VERSION,
            protocol_max: PTY_HOST_PROTOCOL_VERSION,
            auth_token: token.into(),
        },
    );
    let (resp, _, _) = recv_resp(&s);
    (s, resp)
}

#[test]
fn real_daemon_binary_survives_client_disconnect_reattaches_same_pid_and_exits_on_shutdown_all() {
    let bin = env!("CARGO_BIN_EXE_kaya-pty-host");
    let tmp = tempfile::tempdir().unwrap();
    let control_dir = tmp.path().join("ctrl");
    let runtime_dir = tmp.path().join("rt");
    let terminal_dir = tmp.path().join("term");
    let host_id = "h-real-bin-e2e";
    let sha = "a".repeat(64);

    let child = Command::new(bin)
        .args([
            "--host-id",
            host_id,
            "--control-dir",
            control_dir.to_str().unwrap(),
            "--runtime-dir",
            runtime_dir.to_str().unwrap(),
            "--terminal-dir",
            terminal_dir.to_str().unwrap(),
            "--binary-version",
            env!("CARGO_PKG_VERSION"),
            "--binary-sha256",
            &sha,
            "--idle-grace-ms",
            "200",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn compiled kaya-pty-host binary");
    let mut daemon = DaemonGuard(Some(child));

    let hid = HostId::parse(host_id).unwrap();
    let reg_path = registry_path(&control_dir);
    let token_path = token_file_path(&control_dir, &hid);
    let sock_path = socket_path_for(&runtime_dir, &hid).unwrap();
    assert!(
        wait_until(Duration::from_secs(5), || {
            reg_path.is_file() && token_path.is_file() && sock_path.exists()
        }),
        "kaya-pty-host failed to publish registry, token, and socket"
    );

    // Security permissions verification: 0700 control/runtime dirs, 0600 token & registry files.
    assert_eq!(
        std::fs::metadata(&control_dir)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert_eq!(
        std::fs::metadata(&runtime_dir)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert_eq!(
        std::fs::metadata(&token_path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        std::fs::metadata(&reg_path).unwrap().permissions().mode() & 0o777,
        0o600
    );

    let token = std::fs::read_to_string(&token_path)
        .unwrap()
        .trim()
        .to_owned();
    assert_eq!(token.len(), 64);

    // Client #1 connects, creates a live shell session, and runs a command + delayed output.
    let (c1, hello1) = connect_hello(&sock_path, &token);
    assert!(matches!(hello1, ControlResponse::HelloAck { .. }));

    let pane = PaneId::parse("pane-real-bin").unwrap();
    send_req(
        &c1,
        &ControlRequest::CreateSession {
            pane_id: pane.clone(),
            host_session_id: None,
            shell: "/bin/sh".into(),
            args: vec![],
            cwd: Some(tmp.path().to_string_lossy().into_owned()),
            env: vec![("TERM".into(), "xterm-256color".into())],
            zdotdir_path: None,
            cols: 80,
            rows: 24,
            scrollback_enabled: true,
        },
    );
    let (create_ack, create_fd, _) = recv_resp(&c1);
    let (hs_id, shell_pid) = match create_ack {
        ControlResponse::CreateSessionAck {
            host_session_id,
            shell_pid,
            ..
        } => (host_session_id, shell_pid.expect("shell_pid")),
        other => panic!("unexpected CreateSession response: {other:?}"),
    };
    let fd1 = create_fd.expect("CreateSessionAck must carry SCM_RIGHTS FgDetectFd");
    assert!(unsafe { libc::tcgetpgrp(fd1.as_raw_fd()) } > 0);
    drop(fd1);

    send_req(
        &c1,
        &ControlRequest::WriteInput {
            host_session_id: hs_id.clone(),
            request_id: 1,
            data: b"printf 'REAL_PRE_DETACH=%s\\r\\n' \"$$\"; (sleep 0.12; printf 'REAL_WHILE_DETACHED\\r\\n') &\r".to_vec(),
        },
    );
    assert_eq!(recv_resp(&c1).0, ControlResponse::Ok);

    // Simulate Kaya client exit (detach without killing host process or PTY).
    send_req(&c1, &ControlRequest::DetachClient);
    assert_eq!(recv_resp(&c1).0, ControlResponse::Ok);
    drop(c1);

    std::thread::sleep(Duration::from_millis(350));
    // Daemon process MUST still be running (session alive keeps idle grace from expiring).
    assert!(daemon.0.as_mut().unwrap().try_wait().unwrap().is_none());

    // Client #2 reconnects: verifies live session listing, Phase-1 AttachBackend SCM_RIGHTS fd,
    // Phase-2 AttachUi vt100 screen restoration, and same shell PID responding to live input!
    let (c2, hello2) = connect_hello(&sock_path, &token);
    match hello2 {
        ControlResponse::HelloAck { sessions, .. } => {
            assert_eq!(sessions.len(), 1);
            assert_eq!(sessions[0].pane_id, pane);
            assert!(sessions[0].alive);
        }
        other => panic!("unexpected HelloAck after reconnect: {other:?}"),
    }

    send_req(&c2, &ControlRequest::AttachBackend { pane_id: pane });
    let (be_ack, be_fd, _) = recv_resp(&c2);
    let fd2 = be_fd.expect("AttachBackendAck must carry SCM_RIGHTS FgDetectFd");
    assert!(unsafe { libc::tcgetpgrp(fd2.as_raw_fd()) } > 0);
    drop(fd2);
    match be_ack {
        ControlResponse::AttachBackendAck {
            screen_text_seed, ..
        } => {
            assert!(
                screen_text_seed.contains("REAL_WHILE_DETACHED"),
                "expected REAL_WHILE_DETACHED in backend seed: {screen_text_seed:?}"
            );
        }
        other => panic!("unexpected AttachBackendAck: {other:?}"),
    }

    send_req(
        &c2,
        &ControlRequest::AttachUi {
            host_session_id: hs_id.clone(),
            cols: 80,
            rows: 24,
        },
    );
    let (ui_ack, _, _) = recv_resp(&c2);
    match ui_ack {
        ControlResponse::AttachUiAck {
            primary_scrollback_tail,
            vt_state_snapshot,
            ..
        } => {
            let mut parser = vt100::Parser::new(24, 80, 1000);
            parser.process(&primary_scrollback_tail);
            parser.process(&vt_state_snapshot);
            let screen = parser.screen().contents();
            assert!(screen.contains(&format!("REAL_PRE_DETACH={shell_pid}")));
            assert!(screen.contains("REAL_WHILE_DETACHED"));
        }
        other => panic!("unexpected AttachUiAck: {other:?}"),
    }

    // Send post-reattach command and verify SAME shell PID responds on the live stream!
    let expected_post = format!("REAL_POST_REATTACH={shell_pid}");
    send_req(
        &c2,
        &ControlRequest::WriteInput {
            host_session_id: hs_id,
            request_id: 2,
            data: b"printf 'REAL_POST_REATTACH=%s\\r\\n' \"$$\"\r".to_vec(),
        },
    );
    let (w_ack, _, mut evs) = recv_resp(&c2);
    assert_eq!(w_ack, ControlResponse::Ok);
    let mut live_buf = Vec::new();
    for ev in evs.drain(..) {
        if let HostEvent::OutputChunk { data, .. } = ev {
            live_buf.extend_from_slice(&data);
        }
    }
    let deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < deadline && !String::from_utf8_lossy(&live_buf).contains(&expected_post)
    {
        if let Some(frame) = recv_frame_with_fd(&c2).unwrap() {
            if frame.kind == FrameKind::HostEvent {
                if let Ok(HostEvent::OutputChunk { data, .. }) =
                    serde_json::from_slice::<HostEvent>(&frame.payload)
                {
                    live_buf.extend_from_slice(&data);
                }
            }
        }
    }
    assert!(
        String::from_utf8_lossy(&live_buf).contains(&expected_post),
        "expected same shell pid {shell_pid} after reattach, got {:?}",
        String::from_utf8_lossy(&live_buf)
    );

    // Explicit ShutdownAll terminates the shell and lets the daemon exit cleanly after idle grace.
    send_req(&c2, &ControlRequest::ShutdownAll { timeout_ms: 3000 });
    match recv_resp(&c2).0 {
        ControlResponse::ShutdownAck { closed_sessions } => assert_eq!(closed_sessions, 1),
        other => panic!("unexpected ShutdownAck: {other:?}"),
    }
    drop(c2);

    assert!(
        wait_until(Duration::from_secs(5), || {
            daemon.0.as_mut().unwrap().try_wait().unwrap().is_some()
        }),
        "kaya-pty-host daemon did not exit cleanly after ShutdownAll"
    );
    let status = daemon.0.take().unwrap().wait().unwrap();
    assert!(status.success(), "daemon exited with {status}");
}
