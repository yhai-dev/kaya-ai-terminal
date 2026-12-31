use super::conn::*;
use kaya_pty_host::server::{HostServer, HostServerConfig};
use kaya_pty_protocol::{
    ControlRequest, ControlResponse, FrameKind, HostErrorCode, HostEvent, HostId, HostRecord,
    HostRole, PaneId, RegistryManifest, PTY_HOST_PROTOCOL_VERSION,
};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::sync::Arc;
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

fn setup_mock_server_dir(
    tmp: &std::path::Path,
    name: &str,
) -> (std::path::PathBuf, std::path::PathBuf) {
    let dir = tmp.join(name);
    super::transport::ensure_dir_0700(&dir).unwrap();
    let tok = dir.join(format!("token-{name}.key"));
    std::fs::write(&tok, "c".repeat(64)).unwrap();
    std::fs::set_permissions(&tok, std::fs::Permissions::from_mode(0o600)).unwrap();
    let sock = dir.join("mock.s");
    (sock, tok)
}

#[test]
fn client_reg_lock_and_manifest_io_prune_dead_and_reject_symlink_and_loose_dirs() {
    let tmp = tempfile::tempdir().unwrap();
    let ctrl = tmp.path().join("ctrl");

    {
        let _lock = ClientRegLock::acquire(&ctrl).unwrap();
        let m = load_live_manifest(&ctrl).unwrap();
        assert!(m.hosts.is_empty());

        let self_pid = std::process::id();
        let self_start = kaya_pty_host::vt_state::process_started_at(self_pid as i32).max(1);
        let manifest = RegistryManifest {
            schema_version: 1,
            hosts: vec![
                HostRecord {
                    host_id: HostId::parse("h-dead").unwrap(),
                    protocol_version: PTY_HOST_PROTOCOL_VERSION,
                    binary_version: "1.0.0".into(),
                    binary_sha256: "0".repeat(64),
                    pid: 999_999,
                    started_at: 1,
                    socket_path: "/tmp/dead.s".into(),
                    token_file: "/tmp/dead.key".into(),
                    role: HostRole::Primary,
                },
                HostRecord {
                    host_id: HostId::parse("h-live").unwrap(),
                    protocol_version: PTY_HOST_PROTOCOL_VERSION,
                    binary_version: "1.2.0".into(),
                    binary_sha256: "a".repeat(64),
                    pid: self_pid,
                    started_at: self_start,
                    socket_path: "/tmp/live.s".into(),
                    token_file: "/tmp/live.key".into(),
                    role: HostRole::Primary,
                },
            ],
        };
        write_manifest_atomic(&ctrl, &manifest).unwrap();
        let loaded = load_live_manifest(&ctrl).unwrap();
        assert_eq!(loaded.hosts.len(), 1);
        assert_eq!(loaded.hosts[0].host_id.as_str(), "h-live");
    }

    // Symlink at registry.lock is rejected fail-closed
    let sym_ctrl = tmp.path().join("sym-ctrl");
    std::fs::create_dir_all(&sym_ctrl).unwrap();
    let target = tmp.path().join("target.lock");
    std::fs::write(&target, b"").unwrap();
    std::os::unix::fs::symlink(&target, kaya_pty_protocol::registry_lock_path(&sym_ctrl)).unwrap();
    assert!(ClientRegLock::acquire(&sym_ctrl).is_err());

    // [B2] write_manifest_atomic rejects symlinked control_dir and loose 0o755 control_dir
    let sym_dir = tmp.path().join("sym-dir");
    std::os::unix::fs::symlink(&ctrl, &sym_dir).unwrap();
    assert_eq!(
        write_manifest_atomic(&sym_dir, &RegistryManifest::default()),
        Err(HostErrorCode::AuthFailed)
    );
    let loose_dir = tmp.path().join("loose-dir");
    std::fs::create_dir_all(&loose_dir).unwrap();
    std::fs::set_permissions(&loose_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(
        write_manifest_atomic(&loose_dir, &RegistryManifest::default()),
        Err(HostErrorCode::AuthFailed)
    );
}

#[test]
fn host_conn_validates_auth_socket_path_pumps_events_and_handles_reentrant_on_event() {
    let tmp = tempfile::tempdir().unwrap();
    let sha = "a".repeat(64);
    let hid = HostId::parse("h-conn").unwrap();
    let handle = HostServer::start(HostServerConfig {
        host_id: hid.clone(),
        binary_version: "1.2.0".into(),
        binary_sha256: sha.clone(),
        control_dir: tmp.path().join("ctrl"),
        runtime_dir: tmp.path().join("rt"),
        terminal_dir: tmp.path().join("term"),
        idle_grace: Duration::from_secs(5),
        initial_role: HostRole::Primary,
    })
    .unwrap();

    let noop: HostEventCallback = Arc::new(|_, _| {});
    let self_pid = std::process::id();
    let self_start = kaya_pty_host::vt_state::process_started_at(self_pid as i32).max(1);

    // 1. Mismatched SHA, PID, started_at ([B4]), and host_id all fail closed with AuthFailed
    assert_eq!(
        HostConn::connect(
            &handle.socket_path,
            &handle.token_path,
            &hid,
            Some(self_pid),
            Some(self_start),
            Some(&"b".repeat(64)),
            "4.0.0",
            Arc::clone(&noop),
        )
        .err(),
        Some(HostErrorCode::AuthFailed)
    );
    assert_eq!(
        HostConn::connect(
            &handle.socket_path,
            &handle.token_path,
            &hid,
            Some(self_pid + 999),
            Some(self_start),
            Some(&sha),
            "4.0.0",
            Arc::clone(&noop),
        )
        .err(),
        Some(HostErrorCode::AuthFailed)
    );
    #[cfg(target_os = "macos")]
    assert_eq!(
        HostConn::connect(
            &handle.socket_path,
            &handle.token_path,
            &hid,
            Some(self_pid),
            Some(self_start + 1),
            Some(&sha),
            "4.0.0",
            Arc::clone(&noop),
        )
        .err(),
        Some(HostErrorCode::AuthFailed)
    );
    assert_eq!(
        HostConn::connect(
            &handle.socket_path,
            &handle.token_path,
            &HostId::parse("h-wrong").unwrap(),
            Some(self_pid),
            Some(self_start),
            Some(&sha),
            "4.0.0",
            Arc::clone(&noop),
        )
        .err(),
        Some(HostErrorCode::AuthFailed)
    );

    // 2. [B2] Symlinked socket_path & loose 0o755 socket parent dir fail closed with AuthFailed
    let sym_sock_dir = tmp.path().join("sym-sock-dir");
    super::transport::ensure_dir_0700(&sym_sock_dir).unwrap();
    let sym_sock = sym_sock_dir.join("redir.s");
    std::os::unix::fs::symlink(&handle.socket_path, &sym_sock).unwrap();
    assert_eq!(
        HostConn::connect(
            &sym_sock,
            &handle.token_path,
            &hid,
            None,
            None,
            None,
            "4.0.0",
            Arc::clone(&noop),
        )
        .err(),
        Some(HostErrorCode::AuthFailed)
    );
    let loose_sock_dir = tmp.path().join("loose-sock-dir");
    std::fs::create_dir_all(&loose_sock_dir).unwrap();
    let loose_sock = loose_sock_dir.join("s.sock");
    let _loose_l = UnixListener::bind(&loose_sock).unwrap();
    std::fs::set_permissions(&loose_sock_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(
        HostConn::connect(
            &loose_sock,
            &handle.token_path,
            &hid,
            None,
            None,
            None,
            "4.0.0",
            Arc::clone(&noop),
        )
        .err(),
        Some(HostErrorCode::AuthFailed)
    );

    // 3. [B1] Re-entrant on_event invoking conn.rpc(...), conn.close_client(), and dropping Arc<HostConn>
    let slot: Arc<parking_lot::Mutex<Option<Arc<HostConn>>>> =
        Arc::new(parking_lot::Mutex::new(None));
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let slot_cb = Arc::clone(&slot);
    let done_cb = Arc::clone(&done);
    let conn = HostConn::connect(
        &handle.socket_path,
        &handle.token_path,
        &hid,
        Some(self_pid),
        Some(self_start),
        Some(&sha),
        "4.0.0",
        Arc::new(move |_, ev| {
            if let HostEvent::OutputChunk {
                host_session_id,
                data,
                ..
            } = ev
            {
                if data.windows(7).any(|w| w == b"PUMP_OK") {
                    if let Some(c) = slot_cb.lock().take() {
                        // Re-entrant RPC from inside on_event must succeed without deadlock
                        let (r, _) = c
                            .rpc(
                                &ControlRequest::FlowCredit {
                                    host_session_id,
                                    frames: 2,
                                    bytes: 1024,
                                },
                                DEFAULT_RPC_TIMEOUT,
                            )
                            .expect("re-entrant rpc inside on_event must succeed");
                        assert_eq!(r, ControlResponse::Ok);
                        // Re-entrant close_client + dropping last Arc<HostConn> must not deadlock/EDEADLK
                        c.close_client();
                        drop(c);
                        done_cb.store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                }
            }
        }),
    )
    .unwrap();
    *slot.lock() = Some(Arc::clone(&conn));

    let (ack, fd) = conn
        .rpc(
            &ControlRequest::CreateSession {
                pane_id: PaneId::parse("p-conn").unwrap(),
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
            DEFAULT_RPC_TIMEOUT,
        )
        .unwrap();
    assert!(fd.is_some());
    let hs_id = match ack {
        ControlResponse::CreateSessionAck {
            host_session_id, ..
        } => host_session_id,
        other => panic!("unexpected ack: {other:?}"),
    };
    let (ui_ack, _) = conn
        .rpc(
            &ControlRequest::AttachUi {
                host_session_id: hs_id.clone(),
                cols: 80,
                rows: 24,
            },
            DEFAULT_RPC_TIMEOUT,
        )
        .unwrap();
    assert!(matches!(ui_ack, ControlResponse::AttachUiAck { .. }));
    conn.rpc(
        &ControlRequest::WriteInput {
            host_session_id: hs_id,
            request_id: 1,
            data: b"printf 'PUMP_%s\\r\\n' 'OK'\r".to_vec(),
        },
        DEFAULT_RPC_TIMEOUT,
    )
    .unwrap();
    // Drop caller's Arc so on_event holds the LAST Arc<HostConn> when it runs close_client() + drop(c)
    drop(conn);
    assert!(wait_until(Duration::from_secs(3), || {
        done.load(std::sync::atomic::Ordering::SeqCst)
    }));

    handle.request_shutdown();
    handle.join();
}

#[test]
fn host_conn_fails_closed_on_timeout_unsolicited_resp_malformed_frame_and_peer_eof() {
    let tmp = tempfile::tempdir().unwrap();
    let self_pid = std::process::id();
    let noop: HostEventCallback = Arc::new(|_, _| {});
    let send_hello_ack = |s: &std::os::unix::net::UnixStream, hid: &HostId| {
        let _ = super::transport::recv_frame_with_fd(s).unwrap().unwrap();
        let ack = serde_json::to_vec(&ControlResponse::HelloAck {
            host_id: hid.clone(),
            protocol_version: PTY_HOST_PROTOCOL_VERSION,
            binary_version: "1.2.0".into(),
            binary_sha256: "d".repeat(64),
            role: HostRole::Primary,
            sessions: vec![],
        })
        .unwrap();
        super::transport::send_frame(s, FrameKind::ControlResp, &ack).unwrap();
    };

    // 1. Stalled server RPC timeout marks conn dead
    let (sock1, tok1) = setup_mock_server_dir(tmp.path(), "stall");
    let l1 = UnixListener::bind(&sock1).unwrap();
    let hid1 = HostId::parse("h-stall").unwrap();
    let hid1_s = hid1.clone();
    let srv1 = std::thread::spawn(move || {
        let (s, _) = l1.accept().unwrap();
        send_hello_ack(&s, &hid1_s);
        let _ = super::transport::recv_frame_with_fd(&s);
        std::thread::sleep(Duration::from_millis(200));
    });
    let c1 = HostConn::connect(
        &sock1,
        &tok1,
        &hid1,
        Some(self_pid),
        None,
        None,
        "4.0.0",
        Arc::clone(&noop),
    )
    .unwrap();
    assert_eq!(
        c1.rpc(&ControlRequest::DetachClient, Duration::from_millis(60))
            .err(),
        Some(HostErrorCode::Timeout)
    );
    assert!(!c1.is_alive());
    drop(c1);
    srv1.join().unwrap();

    // 2. [B3] Unsolicited ControlResp -> next rpc() fails closed with InvalidFrame & !is_alive()
    let (sock2, tok2) = setup_mock_server_dir(tmp.path(), "unsol");
    let l2 = UnixListener::bind(&sock2).unwrap();
    let hid2 = HostId::parse("h-unsol").unwrap();
    let hid2_s = hid2.clone();
    let srv2 = std::thread::spawn(move || {
        let (s, _) = l2.accept().unwrap();
        send_hello_ack(&s, &hid2_s);
        let extra = serde_json::to_vec(&ControlResponse::Ok).unwrap();
        super::transport::send_frame(&s, FrameKind::ControlResp, &extra).unwrap();
        std::thread::sleep(Duration::from_millis(250));
    });
    let c2 = HostConn::connect(
        &sock2,
        &tok2,
        &hid2,
        Some(self_pid),
        None,
        None,
        "4.0.0",
        Arc::clone(&noop),
    )
    .unwrap();
    std::thread::sleep(Duration::from_millis(60));
    assert_eq!(
        c2.rpc(&ControlRequest::DetachClient, DEFAULT_RPC_TIMEOUT)
            .err(),
        Some(HostErrorCode::InvalidFrame)
    );
    assert!(!c2.is_alive());
    drop(c2);
    srv2.join().unwrap();

    // 3. [B3] Malformed ControlResp JSON fails closed with InvalidFrame
    let (sock3, tok3) = setup_mock_server_dir(tmp.path(), "badjson");
    let l3 = UnixListener::bind(&sock3).unwrap();
    let hid3 = HostId::parse("h-badjson").unwrap();
    let hid3_s = hid3.clone();
    let srv3 = std::thread::spawn(move || {
        let (s, _) = l3.accept().unwrap();
        send_hello_ack(&s, &hid3_s);
        let _ = super::transport::recv_frame_with_fd(&s);
        super::transport::send_frame(&s, FrameKind::ControlResp, b"{not json").unwrap();
        std::thread::sleep(Duration::from_millis(100));
    });
    let c3 = HostConn::connect(
        &sock3,
        &tok3,
        &hid3,
        Some(self_pid),
        None,
        None,
        "4.0.0",
        Arc::clone(&noop),
    )
    .unwrap();
    assert_eq!(
        c3.rpc(&ControlRequest::DetachClient, DEFAULT_RPC_TIMEOUT)
            .err(),
        Some(HostErrorCode::InvalidFrame)
    );
    assert!(!c3.is_alive());
    drop(c3);
    srv3.join().unwrap();

    // 4. [B3] Peer EOF during in-flight rpc() returns SessionClosed (NOT Timeout)
    let (sock4, tok4) = setup_mock_server_dir(tmp.path(), "eof");
    let l4 = UnixListener::bind(&sock4).unwrap();
    let hid4 = HostId::parse("h-eof").unwrap();
    let hid4_s = hid4.clone();
    let srv4 = std::thread::spawn(move || {
        let (s, _) = l4.accept().unwrap();
        send_hello_ack(&s, &hid4_s);
        let _ = super::transport::recv_frame_with_fd(&s);
        drop(s);
    });
    let c4 = HostConn::connect(
        &sock4,
        &tok4,
        &hid4,
        Some(self_pid),
        None,
        None,
        "4.0.0",
        noop,
    )
    .unwrap();
    assert_eq!(
        c4.rpc(&ControlRequest::DetachClient, DEFAULT_RPC_TIMEOUT)
            .err(),
        Some(HostErrorCode::SessionClosed)
    );
    assert!(!c4.is_alive());
    drop(c4);
    srv4.join().unwrap();
}
