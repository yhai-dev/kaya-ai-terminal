use super::*;
use crate::pty_host_client::conn::DEFAULT_RPC_TIMEOUT;
use crate::pty_host_client::manager::{PtyHostManager, PtyHostPaths};
use crate::pty_host_client::PtyHostArtifact;
use kaya_pty_host::server::{HostServer, HostServerConfig};
use kaya_pty_protocol::{ControlRequest, ControlResponse, HostId, HostRole, HostSessionId, PaneId};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar};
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

fn wait_for_path_gate_waiter(timeout: Duration) -> bool {
    let (m, cv) = &*unix_bridge::PATH_LIFECYCLE_GATE;
    let dl = Instant::now() + timeout;
    let mut g = m.lock().unwrap_or_else(|e| e.into_inner());
    while g.2 == 0 {
        let rem = dl.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return false;
        }
        g = cv.wait_timeout(g, rem).unwrap_or_else(|e| e.into_inner()).0;
    }
    true
}

fn spawn_on_conn(
    conn: &crate::pty_host_client::conn::HostConn,
    pane_id: &PaneId,
    shell: &str,
    args: Vec<String>,
) -> HostSessionId {
    let (ack, _) = conn
        .rpc(
            &ControlRequest::CreateSession {
                pane_id: pane_id.clone(),
                host_session_id: None,
                shell: shell.into(),
                args,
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
    match ack {
        ControlResponse::CreateSessionAck {
            host_session_id, ..
        } => host_session_id,
        other => panic!("unexpected ack: {other:?}"),
    }
}

#[test]
fn trim_leading_utf8_continuations_strips_broken_multibyte_head() {
    let mid_char = "你好".as_bytes();
    assert_eq!(
        trim_leading_utf8_continuations(&mid_char[1..]),
        "好".as_bytes()
    );
    assert_eq!(trim_leading_utf8_continuations(b"ascii"), b"ascii");
}

#[test]
fn hosted_scrollback_bridge_enforces_owner_session_isolation_teardown_liveness_and_delete_outcomes()
{
    let tmp = tempfile::tempdir().unwrap();
    let paths = PtyHostPaths {
        control_dir: tmp.path().join("ctrl-sb"),
        runtime_dir: tmp.path().join("rt-sb"),
        terminal_dir: tmp.path().join("term-sb"),
    };
    let sha = "a".repeat(64);
    let host_id = HostId::parse("h-sb").unwrap();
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

    let mgr = Arc::new(PtyHostManager::new(
        paths.clone(),
        Some(PtyHostArtifact {
            source_path: PathBuf::from("/never-spawned"),
            sha256: sha,
            version: "1.2.0".into(),
        }),
        "4.0.0".into(),
        Arc::new(|_, _| {}),
    ));
    mgr.connect_existing_and_ensure_primary().unwrap();
    let conn = mgr.primary_conn().unwrap();
    let pane_id = PaneId::parse("pane-sb-bridge").unwrap();

    let hs_a = spawn_on_conn(&conn, &pane_id, "/bin/sh", vec![]);
    mgr.register_pane(pane_id.clone(), conn.host_id.clone(), hs_a.clone());
    let log_path = paths.terminal_dir.join("pane-sb-bridge.log");
    register_hosted_scrollback(
        log_path.clone(),
        "owner-a".into(),
        pane_id.clone(),
        host_id.clone(),
        hs_a.clone(),
        Arc::clone(&mgr),
    );
    assert!(lookup_hosted_scrollback(&log_path, Some("owner-wrong")).is_none());
    let handle_a = lookup_hosted_scrollback(&log_path, Some("owner-a")).unwrap();

    let _ = conn.rpc(
        &ControlRequest::WriteInput {
            host_session_id: hs_a.clone(),
            request_id: 1,
            data: b"printf '%s_%s\\n' 'BEFORE' 'MARK'\n".to_vec(),
        },
        DEFAULT_RPC_TIMEOUT,
    );
    let mut baseline = 0u64;
    assert!(wait_until(Duration::from_secs(3), || {
        let ok_txt = read_hosted_range_off_lock(&handle_a, 0, 8192)
            .map(|(s, _)| s.contains("BEFORE_MARK"))
            .unwrap_or(false);
        if !ok_txt {
            return false;
        }
        if let Some(f) = query_hosted_fence_off_lock(&handle_a) {
            if (f.reader_busy_seq & 1) == 0 && f.flushed_bytes == f.enqueued_bytes {
                baseline = f.offset.monotonic_written;
                return true;
            }
        }
        false
    }));

    let _ = conn.rpc(
        &ControlRequest::WriteInput {
            host_session_id: hs_a.clone(),
            request_id: 2,
            data: b"printf '%s_%s\\n' 'AFTER' 'MARK'\n".to_vec(),
        },
        DEFAULT_RPC_TIMEOUT,
    );
    assert!(wait_until(Duration::from_secs(3), || {
        read_hosted_range_off_lock(&handle_a, baseline, 8192)
            .map(|(s, _)| s.contains("AFTER_MARK"))
            .unwrap_or(false)
    }));
    let (delta, truncated) = read_hosted_range_off_lock(&handle_a, baseline, 8192).unwrap();
    assert!(delta.contains("AFTER_MARK"));
    assert!(!delta.contains("BEFORE_MARK"));
    assert!(!truncated);
    assert_eq!(
        read_hosted_range_off_lock(&handle_a, baseline, 0).unwrap(),
        (String::new(), false)
    );

    // Same-pane replacement: stale handle_a fails both fence & range
    let _ = conn.rpc(
        &ControlRequest::CloseSession {
            host_session_id: hs_a,
        },
        DEFAULT_RPC_TIMEOUT,
    );
    mgr.unregister_pane(&pane_id);
    retire_hosted_scrollback(&log_path, "owner-a");
    let hs_b = spawn_on_conn(&conn, &pane_id, "/bin/sh", vec![]);
    mgr.register_pane(pane_id.clone(), conn.host_id.clone(), hs_b.clone());
    register_hosted_scrollback(
        log_path.clone(),
        "owner-b".into(),
        pane_id.clone(),
        host_id.clone(),
        hs_b.clone(),
        Arc::clone(&mgr),
    );
    let _ = conn.rpc(
        &ControlRequest::WriteInput {
            host_session_id: hs_b.clone(),
            request_id: 3,
            data: b"printf '%s_%s\\n' 'SECRET' 'OWNER_B'\n".to_vec(),
        },
        DEFAULT_RPC_TIMEOUT,
    );
    let handle_b = lookup_hosted_scrollback(&log_path, Some("owner-b")).unwrap();
    assert!(wait_until(Duration::from_secs(3), || {
        read_hosted_range_off_lock(&handle_b, 0, 8192)
            .map(|(s, _)| s.contains("SECRET_OWNER_B"))
            .unwrap_or(false)
    }));
    assert!(query_hosted_fence_off_lock(&handle_a).is_none());
    assert_eq!(
        read_hosted_range_off_lock(&handle_a, 0, 8192).unwrap_err(),
        "hosted_scrollback_stale_owner"
    );

    // B2 natural exit liveness check through live HostServer + bridge
    let pane_td = PaneId::parse("pane-sb-teardown").unwrap();
    let hs_td = spawn_on_conn(
        &conn,
        &pane_td,
        "/bin/sh",
        vec!["-c".into(), "printf '%s_%s\\n' 'TD' 'READY'; exit 0".into()],
    );
    mgr.register_pane(pane_td.clone(), conn.host_id.clone(), hs_td.clone());
    let td_log = paths.terminal_dir.join("pane-sb-teardown.log");
    register_hosted_scrollback(
        td_log.clone(),
        "owner-td".into(),
        pane_td.clone(),
        host_id.clone(),
        hs_td.clone(),
        Arc::clone(&mgr),
    );
    let handle_td = lookup_hosted_scrollback(&td_log, Some("owner-td")).unwrap();
    assert!(wait_until(Duration::from_secs(3), || {
        query_hosted_fence_off_lock(&handle_td).is_none()
    }));
    assert_eq!(
        read_hosted_range_off_lock(&handle_td, 0, 8192).unwrap_err(),
        "hosted_scrollback_stale_owner"
    );
    retire_hosted_scrollback(&td_log, "owner-td");

    // B3 Case 1: delete after pane unregistration (SessionExited window) deletes idle file via host conn
    let _ = conn.rpc(
        &ControlRequest::CloseSession {
            host_session_id: hs_b,
        },
        DEFAULT_RPC_TIMEOUT,
    );
    mgr.unregister_pane(&pane_id);
    assert!(log_path.exists());
    assert_eq!(
        delete_hosted_scrollback_off_lock(&log_path),
        HostedDeleteOutcome::Deleted
    );
    assert!(!log_path.exists());

    // B3 Case 2: host error on DeleteScrollback (directory -> EISDIR) surfaces Failed
    std::fs::create_dir(&log_path).unwrap();
    let outcome = delete_hosted_scrollback_off_lock(&log_path);
    assert!(
        matches!(outcome, HostedDeleteOutcome::Failed(ref s) if s.contains("hosted_scrollback_delete_rejected:")),
        "expected Failed(rejected), got {outcome:?}"
    );
    std::fs::remove_dir(&log_path).unwrap();

    // B3 Case 3: disconnected host surfaces host_unavailable
    assert_eq!(mgr.shutdown_all(1500), 0);
    assert!(wait_until(Duration::from_secs(3), || host.is_finished()));
    host.join();
    assert_eq!(
        delete_hosted_scrollback_off_lock(&log_path),
        HostedDeleteOutcome::Failed("hosted_scrollback_delete_host_unavailable".to_owned())
    );

    // B3 Case 4: unhosted path returns NotHosted
    retire_hosted_scrollback(&log_path, "owner-wrong");
    assert!(lookup_hosted_scrollback(&log_path, Some("owner-b")).is_some());
    retire_hosted_scrollback(&log_path, "owner-b");
    assert_eq!(
        delete_hosted_scrollback_off_lock(&log_path),
        HostedDeleteOutcome::NotHosted
    );
}

#[test]
fn stale_and_inflight_delete_preserve_same_host_and_cross_host_replacement_logs() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = PtyHostPaths {
        control_dir: tmp.path().join("ctrl-xhost"),
        runtime_dir: tmp.path().join("rt-xhost"),
        terminal_dir: tmp.path().join("term-xhost"),
    };
    let sha_old = "1".repeat(64);
    let sha_new = "2".repeat(64);
    let h1_id = HostId::parse("h-old").unwrap();
    let h2_id = HostId::parse("h-new").unwrap();
    let host1 = HostServer::start(HostServerConfig {
        host_id: h1_id.clone(),
        binary_version: "1.1.0".into(),
        binary_sha256: sha_old.clone(),
        control_dir: paths.control_dir.clone(),
        runtime_dir: paths.runtime_dir.clone(),
        terminal_dir: paths.terminal_dir.clone(),
        idle_grace: Duration::from_secs(30),
        initial_role: HostRole::Primary,
    })
    .unwrap();

    // Seed active sessions on host1 BEFORE starting host2 Primary so host1 stays alive as Draining
    let seed_mgr = Arc::new(PtyHostManager::new(
        paths.clone(),
        Some(PtyHostArtifact {
            source_path: PathBuf::from("/never-spawned"),
            sha256: sha_old,
            version: "1.1.0".into(),
        }),
        "4.0.0".into(),
        Arc::new(|_, _| {}),
    ));
    seed_mgr.connect_existing_and_ensure_primary().unwrap();
    let seed_conn = seed_mgr.primary_conn().unwrap();
    let pane_same = PaneId::parse("pane-rep-same").unwrap();
    let pane_cross = PaneId::parse("pane-rep-cross").unwrap();
    let hs_same_a = spawn_on_conn(&seed_conn, &pane_same, "/bin/sh", vec![]);
    let hs_cross_a = spawn_on_conn(&seed_conn, &pane_cross, "/bin/sh", vec![]);
    seed_mgr.detach_all_clients();

    let host2 = HostServer::start(HostServerConfig {
        host_id: h2_id.clone(),
        binary_version: "1.2.0".into(),
        binary_sha256: sha_new.clone(),
        control_dir: paths.control_dir.clone(),
        runtime_dir: paths.runtime_dir.clone(),
        terminal_dir: paths.terminal_dir.clone(),
        idle_grace: Duration::from_secs(30),
        initial_role: HostRole::Primary,
    })
    .unwrap();

    let mgr = Arc::new(PtyHostManager::new(
        paths.clone(),
        Some(PtyHostArtifact {
            source_path: PathBuf::from("/never-spawned"),
            sha256: sha_new,
            version: "1.2.0".into(),
        }),
        "4.0.0".into(),
        Arc::new(|_, _| {}),
    ));
    mgr.connect_existing_and_ensure_primary().unwrap();
    let conn1 = mgr.conn_for_host(&h1_id).expect("draining host1");
    let conn2 = mgr.conn_for_host(&h2_id).expect("primary host2");

    // --- 1. Same-host barrier race: stale handle A vs replacement B on host1 ---
    let log_same = paths.terminal_dir.join("pane-rep-same.log");
    register_hosted_scrollback(
        log_same.clone(),
        "owner-same-a".into(),
        pane_same.clone(),
        h1_id.clone(),
        hs_same_a.clone(),
        Arc::clone(&mgr),
    );
    let handle_same_a = lookup_hosted_scrollback(&log_same, Some("owner-same-a")).unwrap();
    // Simulate B replacing A BEFORE stale delete acquires gate (even with handle_a already cloned!)
    let _ = conn1.rpc(
        &ControlRequest::CloseSession {
            host_session_id: hs_same_a,
        },
        DEFAULT_RPC_TIMEOUT,
    );
    let hs_same_b = {
        let _g = try_lock_hosted_scrollback_path(&log_same).unwrap();
        let hs = spawn_on_conn(&conn1, &pane_same, "/bin/sh", vec![]);
        mgr.register_pane(pane_same.clone(), h1_id.clone(), hs.clone());
        register_hosted_scrollback(
            log_same.clone(),
            "owner-same-b".into(),
            pane_same.clone(),
            h1_id.clone(),
            hs.clone(),
            Arc::clone(&mgr),
        );
        hs
    };
    let _ = conn1.rpc(
        &ControlRequest::WriteInput {
            host_session_id: hs_same_b.clone(),
            request_id: 1,
            data: b"printf '%s_%s\\n' 'SAME' 'SURVIVES'\n".to_vec(),
        },
        DEFAULT_RPC_TIMEOUT,
    );
    let handle_same_b = lookup_hosted_scrollback(&log_same, Some("owner-same-b")).unwrap();
    assert!(wait_until(Duration::from_secs(3), || {
        read_hosted_range_off_lock(&handle_same_b, 0, 8192)
            .map(|(s, _)| s.contains("SAME_SURVIVES"))
            .unwrap_or(false)
    }));
    assert_eq!(
        delete_hosted_scrollback_handle_off_lock(&handle_same_a),
        HostedDeleteOutcome::Failed("hosted_scrollback_stale_owner".to_owned())
    );
    // Even if ACTIVE_HOSTED_SCROLLBACK still erroneously pointed to A while manager switched to B,
    // delete_hosted_scrollback_off_lock must NOT fall through to conn_for_host(&h1_id) and wipe B!
    assert!(std::fs::read_to_string(&log_same)
        .unwrap()
        .contains("SAME_SURVIVES"));

    // --- 2. Cross-host barrier race: stale handle A (host1) vs replacement B (host2) ---
    let log_cross = paths.terminal_dir.join("pane-rep-cross.log");
    register_hosted_scrollback(
        log_cross.clone(),
        "owner-cross-a".into(),
        pane_cross.clone(),
        h1_id.clone(),
        hs_cross_a.clone(),
        Arc::clone(&mgr),
    );
    let handle_cross_a = lookup_hosted_scrollback(&log_cross, Some("owner-cross-a")).unwrap();
    let _ = conn1.rpc(
        &ControlRequest::CloseSession {
            host_session_id: hs_cross_a,
        },
        DEFAULT_RPC_TIMEOUT,
    );
    // Replacement B created on host2 (mgr.panes switches to host2; ACTIVE_HOSTED_SCROLLBACK not yet switched!)
    let hs_cross_b = spawn_on_conn(&conn2, &pane_cross, "/bin/sh", vec![]);
    mgr.register_pane(pane_cross.clone(), h2_id.clone(), hs_cross_b.clone());
    let _ = conn2.rpc(
        &ControlRequest::WriteInput {
            host_session_id: hs_cross_b.clone(),
            request_id: 2,
            data: b"printf '%s_%s\\n' 'CROSS' 'SURVIVES'\n".to_vec(),
        },
        DEFAULT_RPC_TIMEOUT,
    );
    assert!(wait_until(Duration::from_secs(3), || {
        std::fs::read_to_string(&log_cross)
            .map(|s| s.contains("CROSS_SURVIVES"))
            .unwrap_or(false)
    }));
    // Stale delete via path OR handle MUST detect manager points to host2 and abort (NO idle unlink on host1!)
    assert_eq!(
        delete_hosted_scrollback_off_lock(&log_cross),
        HostedDeleteOutcome::Failed("hosted_scrollback_stale_owner".to_owned())
    );
    assert_eq!(
        delete_hosted_scrollback_handle_off_lock(&handle_cross_a),
        HostedDeleteOutcome::Failed("hosted_scrollback_stale_owner".to_owned())
    );
    assert!(std::fs::read_to_string(&log_cross)
        .unwrap()
        .contains("CROSS_SURVIVES"));

    // --- 3. In-flight delete barrier: delete A holds path gate across RPC while replacement B waits ---
    register_hosted_scrollback(
        log_cross.clone(),
        "owner-cross-b".into(),
        pane_cross.clone(),
        h2_id.clone(),
        hs_cross_b.clone(),
        Arc::clone(&mgr),
    );
    let handle_cross_b = lookup_hosted_scrollback(&log_cross, Some("owner-cross-b")).unwrap();
    let barrier = Arc::new((std::sync::Mutex::new((false, false)), Condvar::new()));
    let b_del = Arc::clone(&barrier);
    let h_del = handle_cross_b.clone();
    let del_thread = std::thread::spawn(move || {
        unix_bridge::delete_handle_impl(
            &h_del,
            Duration::from_secs(2),
            Some(&move || {
                let mut g = b_del.0.lock().unwrap();
                g.0 = true;
                b_del.1.notify_all();
                while !g.1 {
                    g = b_del.1.wait(g).unwrap();
                }
            }),
        )
    });
    // Wait until delete thread holds path gate right before RPC
    {
        let mut g = barrier.0.lock().unwrap();
        let dl = Instant::now() + Duration::from_secs(2);
        while !g.0 {
            let rem = dl.saturating_duration_since(Instant::now());
            assert!(
                !rem.is_zero(),
                "delete thread never entered pre-RPC barrier"
            );
            g = barrier.1.wait_timeout(g, rem).unwrap().0;
        }
    }
    // Spawn replacement C on host1 attempting to acquire the same path gate
    let entered_c = Arc::new(AtomicUsize::new(0));
    let entered_c2 = Arc::clone(&entered_c);
    let log_c = log_cross.clone();
    let conn1_c = Arc::clone(&conn1);
    let pane_c = pane_cross.clone();
    let mgr_c = Arc::clone(&mgr);
    let h1_c = h1_id.clone();
    let rep_thread = std::thread::spawn(move || {
        let _g = try_lock_hosted_scrollback_path(&log_c).unwrap();
        entered_c2.store(1, Ordering::SeqCst);
        let hs_c = spawn_on_conn(&conn1_c, &pane_c, "/bin/sh", vec![]);
        mgr_c.register_pane(pane_c.clone(), h1_c.clone(), hs_c.clone());
        register_hosted_scrollback(
            log_c,
            "owner-cross-c".into(),
            pane_c,
            h1_c,
            hs_c.clone(),
            mgr_c,
        );
        let _ = conn1_c.rpc(
            &ControlRequest::WriteInput {
                host_session_id: hs_c,
                request_id: 9,
                data: b"printf '%s_%s\\n' 'AFTER_GATE' 'C_ALIVE'\n".to_vec(),
            },
            DEFAULT_RPC_TIMEOUT,
        );
    });
    // While delete holds the gate, replacement C MUST NOT enter critical section
    std::thread::sleep(Duration::from_millis(60));
    assert_eq!(entered_c.load(Ordering::SeqCst), 0);
    // Release delete barrier -> delete finishes -> replacement C runs -> C's log survives
    {
        let mut g = barrier.0.lock().unwrap();
        g.1 = true;
        barrier.1.notify_all();
    }
    assert_eq!(del_thread.join().unwrap(), HostedDeleteOutcome::Deleted);
    rep_thread.join().unwrap();
    assert!(wait_until(Duration::from_secs(3), || {
        std::fs::read_to_string(&log_cross)
            .map(|s| s.contains("AFTER_GATE_C_ALIVE"))
            .unwrap_or(false)
    }));

    // --- 4. R2 Interleaving 1: path-based delete arrives while B holds gate, waits behind B -> must NOT delete B ---
    let log_wait = paths.terminal_dir.join("pane-rep-same.log");
    let hold_gate = try_lock_hosted_scrollback_path(&log_wait).unwrap();
    // Spawn path-based delete while owner-same-b is still registered and B2 holds the gate
    let del_wait_log = log_wait.clone();
    let del_wait_thread =
        std::thread::spawn(move || delete_hosted_scrollback_off_lock(&del_wait_log));
    // Deterministically wait until del_wait_thread has captured owner-same-b and parked on hold_gate
    assert!(wait_for_path_gate_waiter(Duration::from_secs(2)));
    let _ = conn1.rpc(
        &ControlRequest::CloseSession {
            host_session_id: hs_same_b,
        },
        DEFAULT_RPC_TIMEOUT,
    );
    let hs_same_b2 = spawn_on_conn(&conn1, &pane_same, "/bin/sh", vec![]);
    mgr.register_pane(pane_same.clone(), h1_id.clone(), hs_same_b2.clone());
    register_hosted_scrollback(
        log_wait.clone(),
        "owner-same-b2".into(),
        pane_same.clone(),
        h1_id.clone(),
        hs_same_b2.clone(),
        Arc::clone(&mgr),
    );
    let _ = conn1.rpc(
        &ControlRequest::WriteInput {
            host_session_id: hs_same_b2,
            request_id: 11,
            data: b"printf '%s_%s\\n' 'B2' 'PROTECTED'\n".to_vec(),
        },
        DEFAULT_RPC_TIMEOUT,
    );
    assert!(wait_until(Duration::from_secs(3), || {
        std::fs::read_to_string(&log_wait)
            .map(|s| s.contains("B2_PROTECTED"))
            .unwrap_or(false)
    }));
    drop(hold_gate);
    assert_eq!(
        del_wait_thread.join().unwrap(),
        HostedDeleteOutcome::Failed("hosted_scrollback_stale_owner".into())
    );
    assert!(std::fs::read_to_string(&log_wait)
        .unwrap()
        .contains("B2_PROTECTED"));

    // --- 5. Host kernel flock defense-in-depth: host1 idle delete cannot unlink host2 live log ---
    let pane_flock = PaneId::parse("pane-flock-live").unwrap();
    let hs_flock = spawn_on_conn(&conn2, &pane_flock, "/bin/sh", vec![]);
    let _ = conn2.rpc(
        &ControlRequest::WriteInput {
            host_session_id: hs_flock,
            request_id: 12,
            data: b"printf '%s_%s\\n' 'FLOCK' 'LIVE'\n".to_vec(),
        },
        DEFAULT_RPC_TIMEOUT,
    );
    let log_flock = paths.terminal_dir.join("pane-flock-live.log");
    assert!(wait_until(Duration::from_secs(3), || {
        std::fs::read_to_string(&log_flock)
            .map(|s| s.contains("FLOCK_LIVE"))
            .unwrap_or(false)
    }));
    // Direct DeleteScrollback to host1 (where pane_flock is idle) must fail Busy and preserve host2's file
    let (flock_resp, _) = conn1
        .rpc(
            &ControlRequest::DeleteScrollback {
                pane_id: pane_flock,
            },
            DEFAULT_RPC_TIMEOUT,
        )
        .unwrap();
    assert!(
        matches!(
            flock_resp,
            ControlResponse::Error {
                code: kaya_pty_protocol::HostErrorCode::Busy,
                ..
            }
        ),
        "expected Busy from kernel flock protection, got {flock_resp:?}"
    );
    assert!(std::fs::read_to_string(&log_flock)
        .unwrap()
        .contains("FLOCK_LIVE"));

    retire_hosted_scrollback(&log_same, "owner-same-b2");
    retire_hosted_scrollback(&log_cross, "owner-cross-c");
    let _ = mgr.shutdown_all(1500);
    assert!(wait_until(Duration::from_secs(3), || host1.is_finished()
        && host2.is_finished()));
    host1.join();
    host2.join();
}

#[test]
fn ambiguous_delete_rpc_timeout_fences_replacement_until_host_terminates() {
    use crate::pty_host_client::conn::{write_manifest_atomic, ClientRegLock};
    use crate::pty_host_client::transport::{ensure_dir_0700, recv_frame_with_fd, send_frame};
    use kaya_pty_protocol::{
        socket_path_for, token_file_path, FrameKind, HostRecord, RegistryManifest,
        PTY_HOST_PROTOCOL_VERSION,
    };
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;

    let tmp = tempfile::tempdir().unwrap();
    let paths = PtyHostPaths {
        control_dir: tmp.path().join("ctrl-to"),
        runtime_dir: tmp.path().join("rt-to"),
        terminal_dir: tmp.path().join("term-to"),
    };
    ensure_dir_0700(&paths.control_dir).unwrap();
    ensure_dir_0700(&paths.runtime_dir).unwrap();
    ensure_dir_0700(&paths.terminal_dir).unwrap();

    let h_id = HostId::parse("h-timeout").unwrap();
    let sha = "9".repeat(64);
    let tok_path = token_file_path(&paths.control_dir, &h_id);
    std::fs::write(&tok_path, "d".repeat(64)).unwrap();
    std::fs::set_permissions(&tok_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let sock_path = socket_path_for(&paths.runtime_dir, &h_id).unwrap();
    let listener = UnixListener::bind(&sock_path).unwrap();
    let self_pid = std::process::id();
    let self_start = kaya_pty_host::vt_state::process_started_at(self_pid as i32).max(1);
    {
        let _lk = ClientRegLock::acquire(&paths.control_dir).unwrap();
        write_manifest_atomic(
            &paths.control_dir,
            &RegistryManifest {
                schema_version: 1,
                hosts: vec![HostRecord {
                    host_id: h_id.clone(),
                    protocol_version: PTY_HOST_PROTOCOL_VERSION,
                    binary_version: "1.2.0".into(),
                    binary_sha256: sha.clone(),
                    pid: self_pid,
                    started_at: self_start,
                    socket_path: sock_path.to_string_lossy().into_owned(),
                    token_file: tok_path.to_string_lossy().into_owned(),
                    role: HostRole::Primary,
                }],
            },
        )
        .unwrap();
    }

    let log_path = paths.terminal_dir.join("pane-fenced.log");
    std::fs::write(&log_path, b"OLD_SESSION_LOG").unwrap();
    let del_gate = Arc::new((std::sync::Mutex::new((false, false)), Condvar::new()));
    let dg_srv = Arc::clone(&del_gate);
    let h_srv = h_id.clone();
    let sha_srv = sha.clone();
    let log_srv = log_path.clone();
    let srv_thread = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let frame1 = recv_frame_with_fd(&stream).unwrap().unwrap();
        assert_eq!(frame1.kind, FrameKind::ControlReq);
        let _: ControlRequest = serde_json::from_slice(&frame1.payload).unwrap();
        let ack = ControlResponse::HelloAck {
            protocol_version: PTY_HOST_PROTOCOL_VERSION,
            host_id: h_srv,
            binary_version: "1.2.0".into(),
            binary_sha256: sha_srv,
            role: HostRole::Primary,
            sessions: vec![],
        };
        send_frame(
            &stream,
            FrameKind::ControlResp,
            &serde_json::to_vec(&ack).unwrap(),
        )
        .unwrap();
        // Receive DeleteScrollback and stall until client has timed out and tested the fence
        let frame2 = recv_frame_with_fd(&stream).unwrap().unwrap();
        assert_eq!(frame2.kind, FrameKind::ControlReq);
        assert!(matches!(
            serde_json::from_slice::<ControlRequest>(&frame2.payload).unwrap(),
            ControlRequest::DeleteScrollback { .. }
        ));
        {
            let mut g = dg_srv.0.lock().unwrap();
            g.0 = true;
            dg_srv.1.notify_all();
            while !g.1 {
                g = dg_srv.1.wait(g).unwrap();
            }
        }
        // Delayed server delete finally runs AFTER client RPC timed out!
        let _ = std::fs::remove_file(&log_srv);
    });

    let mgr = Arc::new(PtyHostManager::new(
        paths.clone(),
        Some(PtyHostArtifact {
            source_path: PathBuf::from("/never-spawned"),
            sha256: sha,
            version: "1.2.0".into(),
        }),
        "4.0.0".into(),
        Arc::new(|_, _| {}),
    ));
    mgr.connect_existing_and_ensure_primary().unwrap();
    let pane = PaneId::parse("pane-fenced").unwrap();
    let hs = HostSessionId::parse("hs-fenced-1").unwrap();
    mgr.register_pane(pane.clone(), h_id.clone(), hs.clone());
    register_hosted_scrollback(
        log_path.clone(),
        "owner-fenced".into(),
        pane.clone(),
        h_id.clone(),
        hs,
        Arc::clone(&mgr),
    );
    let handle = lookup_hosted_scrollback(&log_path, Some("owner-fenced")).unwrap();

    // Ambiguous RPC timeout MUST return Failed(Timeout) and leave path FENCED
    let res = unix_bridge::delete_handle_impl(&handle, Duration::from_millis(80), None);
    assert_eq!(
        res,
        HostedDeleteOutcome::Failed("hosted_scrollback_delete_rpc:Timeout".into())
    );
    // Replacement MUST be refused while delayed server delete is still unresolved
    assert_eq!(
        try_lock_hosted_scrollback_path(&log_path).err().as_deref(),
        Some("hosted_scrollback_delete_fenced")
    );
    // Wait until server confirmed receipt, then release delayed delete and let mock host terminate
    {
        let mut g = del_gate.0.lock().unwrap();
        let dl = Instant::now() + Duration::from_secs(2);
        while !g.0 {
            let rem = dl.saturating_duration_since(Instant::now());
            assert!(!rem.is_zero(), "mock host never received DeleteScrollback");
            g = del_gate.1.wait_timeout(g, rem).unwrap().0;
        }
        g.1 = true;
        del_gate.1.notify_all();
    }
    srv_thread.join().unwrap();
    assert!(
        !log_path.exists(),
        "delayed server delete completed before fence cleared"
    );

    // Wrong host ID cannot clear fence; confirmed dead host ID clears it and unblocks replacement
    let wrong = HostId::parse("h-other").unwrap();
    clear_hosted_scrollback_delete_fence(&log_path, &wrong);
    assert_eq!(
        try_lock_hosted_scrollback_path(&log_path).err().as_deref(),
        Some("hosted_scrollback_delete_fenced")
    );
    clear_hosted_scrollback_delete_fence(&log_path, &h_id);
    {
        let _g = try_lock_hosted_scrollback_path(&log_path).expect("fence cleared after host exit");
        std::fs::write(&log_path, b"REPLACEMENT_B_SAFE").unwrap();
    }
    assert_eq!(
        std::fs::read_to_string(&log_path).unwrap(),
        "REPLACEMENT_B_SAFE"
    );
    retire_hosted_scrollback(&log_path, "owner-fenced");
}

#[test]
fn inflight_fence_clear_tombstones_suppress_zombie_fence_and_scope_by_dir() {
    let tmp = tempfile::tempdir().unwrap();
    let dir_a = tmp.path().join("term-a");
    let dir_b = tmp.path().join("term-b");
    std::fs::create_dir_all(&dir_a).unwrap();
    std::fs::create_dir_all(&dir_b).unwrap();
    let p_a = normalize_scrollback_path(&dir_a.join("pane-a.log"));
    let p_b = normalize_scrollback_path(&dir_b.join("pane-b.log"));
    let hid_a = HostId::parse("h-tomb-a").unwrap();
    let hid_b = HostId::parse("h-tomb-b").unwrap();

    // 1. fenced_host_ids_under and clear_hosted_scrollback_delete_fences_for_host_under isolate dirs.
    {
        let mut g = unix_bridge::PATH_LIFECYCLE_GATE.0.lock().unwrap();
        g.1.insert(p_a.clone(), hid_a.clone());
        g.1.insert(p_b.clone(), hid_b.clone());
    }
    assert_eq!(fenced_host_ids_under(&dir_a), vec![hid_a.clone()]);
    assert_eq!(fenced_host_ids_under(&dir_b), vec![hid_b.clone()]);
    clear_hosted_scrollback_delete_fences_for_host_under(&dir_b, &hid_a);
    assert!(try_lock_hosted_scrollback_path(&p_a).is_err());
    clear_hosted_scrollback_delete_fences_for_host_under(&dir_a, &hid_a);
    drop(try_lock_hosted_scrollback_path(&p_a).expect("dir_a fence cleared"));
    assert!(try_lock_hosted_scrollback_path(&p_b).is_err());
    clear_hosted_scrollback_delete_fences_for_host_under(&dir_b, &hid_b);
    drop(try_lock_hosted_scrollback_path(&p_b).expect("dir_b fence cleared"));

    // 2. While path guard is held in g.0, clearing hid_a plants a tombstone in g.3 that is cleaned
    // unconditionally on path guard drop (zero leaks), and another host hid_b is unaffected.
    {
        let _guard = try_lock_hosted_scrollback_path(&p_a).unwrap();
        clear_hosted_scrollback_delete_fences_for_host_under(&dir_a, &hid_a);
        assert_eq!(inflight_fence_tombstone_count(), 1);
        let g = unix_bridge::PATH_LIFECYCLE_GATE.0.lock().unwrap();
        assert!(g.3.contains(&(p_a.clone(), hid_a.clone())));
        assert!(!g.3.contains(&(p_a.clone(), hid_b)));
    }
    assert_eq!(inflight_fence_tombstone_count(), 0);
}
