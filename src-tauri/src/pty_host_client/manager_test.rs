use super::conn::DEFAULT_RPC_TIMEOUT;
use super::manager::*;
use super::PtyHostArtifact;
use kaya_pty_host::server::{HostServer, HostServerConfig};
use kaya_pty_protocol::{ControlRequest, ControlResponse, HostEvent, HostId, HostRole, PaneId};
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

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
fn manager_discovers_reuses_primary_and_coexists_with_upgraded_draining_host_and_shuts_down_all() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = PtyHostPaths {
        control_dir: tmp.path().join("ctrl"),
        runtime_dir: tmp.path().join("rt"),
        terminal_dir: tmp.path().join("term"),
    };

    // 1. Start old-SHA host (simulating pre-upgrade host) with 1 surviving pane
    let old_sha = "1".repeat(64);
    let old_host = HostServer::start(HostServerConfig {
        host_id: HostId::parse("h-old").unwrap(),
        binary_version: "1.1.0".into(),
        binary_sha256: old_sha.clone(),
        control_dir: paths.control_dir.clone(),
        runtime_dir: paths.runtime_dir.clone(),
        terminal_dir: paths.terminal_dir.clone(),
        idle_grace: Duration::from_secs(30),
        initial_role: HostRole::Primary,
    })
    .unwrap();

    // Connect manager1 with matching old_sha -> reuses h-old as primary and creates pane-old
    let events1 = Arc::new(parking_lot::Mutex::new(Vec::<(HostId, HostEvent)>::new()));
    let ev1_cb = Arc::clone(&events1);
    let mgr1 = PtyHostManager::new(
        paths.clone(),
        Some(PtyHostArtifact {
            source_path: PathBuf::from("/nonexistent-never-spawned"),
            sha256: old_sha,
            version: "1.1.0".into(),
        }),
        "4.0.0".into(),
        Arc::new(move |hid, ev| ev1_cb.lock().push((hid, ev))),
    );
    let discovered1 = mgr1.connect_existing_and_ensure_primary().unwrap();
    assert!(discovered1.is_empty());
    let snap1 = mgr1.status_snapshot();
    assert!(snap1.available);
    assert_eq!(snap1.host_version.as_deref(), Some("1.1.0"));
    assert_eq!(snap1.active_host_count, 1);

    let pane_old = PaneId::parse("pane-old").unwrap();
    let primary1 = mgr1.primary_conn().unwrap();
    let (ack, fd) = primary1
        .rpc(
            &ControlRequest::CreateSession {
                pane_id: pane_old.clone(),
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
    let old_hs_id = match ack {
        ControlResponse::CreateSessionAck {
            host_session_id, ..
        } => host_session_id,
        other => panic!("unexpected ack: {other:?}"),
    };
    mgr1.register_pane(pane_old.clone(), primary1.host_id.clone(), old_hs_id);
    assert_eq!(mgr1.status_snapshot().live_pane_ids, vec!["pane-old"]);
    // Detach Kaya GUI 1 cleanly (h-old and pane-old stay alive!)
    mgr1.detach_all_clients();
    assert!(!mgr1.status_snapshot().available);

    // 2. Simulate upgraded Kaya GUI: start new-SHA host as Primary alongside h-old
    let new_sha = "2".repeat(64);
    let new_host = HostServer::start(HostServerConfig {
        host_id: HostId::parse("h-new").unwrap(),
        binary_version: "1.2.0".into(),
        binary_sha256: new_sha.clone(),
        control_dir: paths.control_dir.clone(),
        runtime_dir: paths.runtime_dir.clone(),
        terminal_dir: paths.terminal_dir.clone(),
        idle_grace: Duration::from_secs(30),
        initial_role: HostRole::Primary,
    })
    .unwrap();

    let events2 = Arc::new(parking_lot::Mutex::new(Vec::<(HostId, HostEvent)>::new()));
    let ev2_cb = Arc::clone(&events2);
    let mgr2 = PtyHostManager::new(
        paths.clone(),
        Some(PtyHostArtifact {
            source_path: PathBuf::from("/nonexistent-never-spawned"),
            sha256: new_sha,
            version: "1.2.0".into(),
        }),
        "4.0.0".into(),
        Arc::new(move |hid, ev| ev2_cb.lock().push((hid, ev))),
    );
    let discovered2 = mgr2.connect_existing_and_ensure_primary().unwrap();
    assert_eq!(discovered2.len(), 1);
    assert_eq!(discovered2[0].pane_id, pane_old);

    // Both hosts coexist: primary is h-new (1.2.0), draining is h-old (holding pane-old)
    let snap2 = mgr2.status_snapshot();
    assert!(snap2.available);
    assert_eq!(snap2.host_version.as_deref(), Some("1.2.0"));
    assert_eq!(snap2.active_host_count, 2);
    assert_eq!(snap2.live_pane_ids, vec!["pane-old"]);
    assert_eq!(mgr2.primary_conn().unwrap().host_id.as_str(), "h-new");
    assert_eq!(
        mgr2.conn_for_pane(&pane_old).unwrap().0.host_id.as_str(),
        "h-old"
    );

    // Verify h-old was marked Draining in registry.json
    assert_eq!(
        kaya_pty_host::registry::read_host_role(&paths.control_dir, &old_host.host_id),
        Some(HostRole::Draining)
    );

    // Create pane-new on primary (h-new) and verify routing to both hosts works simultaneously
    let pane_new = PaneId::parse("pane-new").unwrap();
    let primary2 = mgr2.primary_conn().unwrap();
    let (new_ack, _) = primary2
        .rpc(
            &ControlRequest::CreateSession {
                pane_id: pane_new.clone(),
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
    let new_hs_id = match new_ack {
        ControlResponse::CreateSessionAck {
            host_session_id, ..
        } => host_session_id,
        other => panic!("unexpected new ack: {other:?}"),
    };
    mgr2.register_pane(pane_new.clone(), primary2.host_id.clone(), new_hs_id);

    // rpc_pane routes pane-old to h-old and pane-new to h-new
    let (r_old, _) = mgr2
        .rpc_pane(
            &pane_old,
            |id| ControlRequest::Resize {
                host_session_id: id,
                cols: 90,
                rows: 30,
            },
            DEFAULT_RPC_TIMEOUT,
        )
        .unwrap();
    assert_eq!(r_old, ControlResponse::Ok);
    let (r_new, _) = mgr2
        .rpc_pane(
            &pane_new,
            |id| ControlRequest::Resize {
                host_session_id: id,
                cols: 100,
                rows: 35,
            },
            DEFAULT_RPC_TIMEOUT,
        )
        .unwrap();
    assert_eq!(r_new, ControlResponse::Ok);

    // Closing pane-old causes draining h-old to auto-exit immediately while h-new stays alive!
    let (c_old, _) = mgr2
        .rpc_pane(
            &pane_old,
            |id| ControlRequest::CloseSession {
                host_session_id: id,
            },
            DEFAULT_RPC_TIMEOUT,
        )
        .unwrap();
    assert_eq!(c_old, ControlResponse::Ok);
    mgr2.unregister_pane(&pane_old);
    assert!(wait_until(Duration::from_secs(3), || old_host.is_finished()));
    old_host.join();

    // ShutdownAll terminates remaining primary host h-new and reports closed_sessions == 1
    let closed = mgr2.shutdown_all(1500);
    assert_eq!(closed, 1);
    assert!(wait_until(Duration::from_secs(3), || new_host.is_finished()));
    new_host.join();
    assert_eq!(mgr2.status_snapshot().active_host_count, 0);
}

#[test]
fn manager_spawns_verified_real_binary_when_present_or_fails_closed_on_hash_mismatch() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = PtyHostPaths {
        control_dir: tmp.path().join("ctrl-spawn"),
        runtime_dir: tmp.path().join("rt-spawn"),
        terminal_dir: tmp.path().join("term-spawn"),
    };

    // 1. Tampered/mismatched SHA-256 refuses to spawn and records diagnostic error
    let fake_bin = tmp.path().join("fake-host");
    std::fs::write(&fake_bin, b"not-valid").unwrap();
    let bad_mgr = PtyHostManager::new(
        paths.clone(),
        Some(PtyHostArtifact {
            source_path: fake_bin,
            sha256: "f".repeat(64),
            version: "1.2.0".into(),
        }),
        "4.0.0".into(),
        Arc::new(|_, _| {}),
    );
    assert!(bad_mgr.connect_existing_and_ensure_primary().is_err());
    assert!(!bad_mgr.status_snapshot().available);
    assert!(bad_mgr.status_snapshot().last_error.is_some());

    // 2. If real staged debug binary exists from L4a build, verify real spawn + RPC + ShutdownAll
    let staged = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("resources/pty-host/kaya-pty-host");
    if staged.is_file() {
        let bytes = std::fs::read(&staged).unwrap();
        let sha = format!("{:x}", Sha256::digest(&bytes));
        let real_mgr = PtyHostManager::new(
            paths,
            Some(PtyHostArtifact {
                source_path: staged,
                sha256: sha,
                version: "1.2.0".into(),
            }),
            "4.0.0".into(),
            Arc::new(|_, _| {}),
        );
        let live = real_mgr.connect_existing_and_ensure_primary().unwrap();
        assert!(live.is_empty());
        assert!(real_mgr.status_snapshot().available);
        assert_eq!(real_mgr.shutdown_all(1500), 0);
    }

    // 3. [B4] PtyHostPaths::for_home produces identical control_dir & runtime_dir for UNCREATED home
    let uncreated_home = tmp.path().join("home-uncreated-sub").join("nested");
    assert!(!uncreated_home.exists());
    let p_before = PtyHostPaths::for_home(&uncreated_home, std::env::temp_dir().as_path());
    std::fs::create_dir_all(&p_before.control_dir).unwrap();
    let p_after = PtyHostPaths::for_home(&uncreated_home, std::env::temp_dir().as_path());
    assert_eq!(p_before.control_dir, p_after.control_dir);
    assert_eq!(p_before.runtime_dir, p_after.runtime_dir);
}

#[test]
fn manager_artifact_none_rejects_unverified_primary_and_elects_healthy_second_primary_and_retains_summaries_and_prunes_exited(
) {
    use super::conn::{load_live_manifest, write_manifest_atomic, ClientRegLock};
    use kaya_pty_protocol::{HostErrorCode, HostRecord, PTY_HOST_PROTOCOL_VERSION};

    let tmp = tempfile::tempdir().unwrap();
    let paths = PtyHostPaths {
        control_dir: tmp.path().join("ctrl-b"),
        runtime_dir: tmp.path().join("rt-b"),
        terminal_dir: tmp.path().join("term-b"),
    };
    let sha = "3".repeat(64);
    let healthy = HostServer::start(HostServerConfig {
        host_id: HostId::parse("h-healthy").unwrap(),
        binary_version: "1.2.0".into(),
        binary_sha256: sha.clone(),
        control_dir: paths.control_dir.clone(),
        runtime_dir: paths.runtime_dir.clone(),
        terminal_dir: paths.terminal_dir.clone(),
        idle_grace: Duration::from_secs(30),
        initial_role: HostRole::Primary,
    })
    .unwrap();

    // [B1] artifact: None must fail closed BEFORE connecting or mutating registry.json
    let no_art = PtyHostManager::new(paths.clone(), None, "4.0.0".into(), Arc::new(|_, _| {}));
    assert_eq!(
        no_art.connect_existing_and_ensure_primary().err(),
        Some(HostErrorCode::NotFound)
    );
    let snap_none = no_art.status_snapshot();
    assert!(!snap_none.available);
    assert_eq!(snap_none.active_host_count, 0);
    assert!(snap_none.live_pane_ids.is_empty());
    assert_eq!(
        snap_none.last_error.as_deref(),
        Some("pty_host_artifact_missing")
    );
    assert_eq!(
        kaya_pty_host::registry::read_host_role(&paths.control_dir, &healthy.host_id),
        Some(HostRole::Primary),
        "artifact: None must not demote healthy Primary in registry.json"
    );

    // Prepend an unconnectable live-PID Primary at index 0 (h-healthy stays Primary untouched)
    {
        let _lock = ClientRegLock::acquire(&paths.control_dir).unwrap();
        let mut m = load_live_manifest(&paths.control_dir).unwrap();
        let self_pid = std::process::id();
        let self_start = kaya_pty_host::vt_state::process_started_at(self_pid as i32).max(1);
        m.hosts.insert(
            0,
            HostRecord {
                host_id: HostId::parse("h-broken").unwrap(),
                protocol_version: PTY_HOST_PROTOCOL_VERSION,
                binary_version: "1.2.0".into(),
                binary_sha256: sha.clone(),
                pid: self_pid,
                started_at: self_start,
                socket_path: "/tmp/tampered-missing.s".into(),
                token_file: "/tmp/tampered-missing.key".into(),
                role: HostRole::Primary,
            },
        );
        write_manifest_atomic(&paths.control_dir, &m).unwrap();
    }

    // [B2a] Connect-before-demote: h-healthy (index 1) is elected Primary, h-broken (index 0) demoted Draining
    let seen_exits = Arc::new(parking_lot::Mutex::new(Vec::<PaneId>::new()));
    let seen_cb = Arc::clone(&seen_exits);
    let mgr = PtyHostManager::new(
        paths.clone(),
        Some(PtyHostArtifact {
            source_path: PathBuf::from("/never-spawned"),
            sha256: sha.clone(),
            version: "1.2.0".into(),
        }),
        "4.0.0".into(),
        Arc::new(move |_, ev| {
            if let HostEvent::SessionExited { pane_id, .. } = ev {
                seen_cb.lock().push(pane_id);
            }
        }),
    );
    mgr.connect_existing_and_ensure_primary().unwrap();
    assert_eq!(mgr.primary_conn().unwrap().host_id.as_str(), "h-healthy");
    assert_eq!(
        kaya_pty_host::registry::read_host_role(
            &paths.control_dir,
            &HostId::parse("h-broken").unwrap()
        ),
        Some(HostRole::Draining)
    );

    // [B3a] Synchronized exit BEFORE register_pane must NOT insert stale pane into live_pane_ids
    let race_pane = PaneId::parse("pane-exit-before-reg").unwrap();
    let gate_pre = tmp.path().join("gate-pre");
    let p_conn = mgr.primary_conn().unwrap();
    let (r_ack, _) = p_conn
        .rpc(
            &ControlRequest::CreateSession {
                pane_id: race_pane.clone(),
                host_session_id: None,
                shell: "/bin/sh".into(),
                args: vec![
                    "-c".into(),
                    format!(
                        "while [ ! -f '{}' ]; do sleep 0.02; done; exit 0",
                        gate_pre.display()
                    ),
                ],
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
    let race_hs = match r_ack {
        ControlResponse::CreateSessionAck {
            host_session_id, ..
        } => host_session_id,
        other => panic!("unexpected ack: {other:?}"),
    };
    std::fs::write(&gate_pre, b"go").unwrap();
    assert!(wait_until(Duration::from_secs(3), || {
        seen_exits.lock().contains(&race_pane)
    }));
    // Caller registers AFTER SessionExited already arrived -> tombstone blocks stale insertion
    mgr.register_pane(race_pane.clone(), p_conn.host_id.clone(), race_hs);
    assert!(!mgr
        .status_snapshot()
        .live_pane_ids
        .contains(&"pane-exit-before-reg".to_owned()));

    // [B3b] Synchronized exit AFTER register_pane proves positive presence first, then removal
    let fast_pane = PaneId::parse("pane-fast-exit").unwrap();
    let gate_post = tmp.path().join("gate-post");
    let (ack, _) = p_conn
        .rpc(
            &ControlRequest::CreateSession {
                pane_id: fast_pane.clone(),
                host_session_id: None,
                shell: "/bin/sh".into(),
                args: vec![
                    "-c".into(),
                    format!(
                        "while [ ! -f '{}' ]; do sleep 0.02; done; exit 0",
                        gate_post.display()
                    ),
                ],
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
    let fast_hs = match ack {
        ControlResponse::CreateSessionAck {
            host_session_id, ..
        } => host_session_id,
        other => panic!("unexpected ack: {other:?}"),
    };
    mgr.register_pane(fast_pane.clone(), p_conn.host_id.clone(), fast_hs);
    assert!(mgr
        .status_snapshot()
        .live_pane_ids
        .contains(&"pane-fast-exit".to_owned()));
    std::fs::write(&gate_post, b"go").unwrap();
    assert!(wait_until(Duration::from_secs(3), || {
        !mgr.status_snapshot()
            .live_pane_ids
            .contains(&"pane-fast-exit".to_owned())
    }));

    // [B2b] Failed spawn_primary with surviving draining pane buffers summary and returns it on retry
    let drain_pane = PaneId::parse("pane-keep-summary").unwrap();
    let (d_ack, _) = p_conn
        .rpc(
            &ControlRequest::CreateSession {
                pane_id: drain_pane.clone(),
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
    assert!(matches!(d_ack, ControlResponse::CreateSessionAck { .. }));
    mgr.detach_all_clients();

    // [B1b] Even when a live host holds surviving sessions, artifact: None fails closed with 0 hosts/panes
    let no_art_live = PtyHostManager::new(paths.clone(), None, "4.0.0".into(), Arc::new(|_, _| {}));
    assert_eq!(
        no_art_live.connect_existing_and_ensure_primary().err(),
        Some(HostErrorCode::NotFound)
    );
    assert_eq!(no_art_live.status_snapshot().active_host_count, 0);
    assert!(no_art_live.status_snapshot().live_pane_ids.is_empty());
    assert_eq!(
        kaya_pty_host::registry::read_host_role(&paths.control_dir, &healthy.host_id),
        Some(HostRole::Primary)
    );

    let next_sha = "4".repeat(64);
    let retry_mgr = PtyHostManager::new(
        paths.clone(),
        Some(PtyHostArtifact {
            source_path: tmp.path().join("missing-new-binary"),
            sha256: next_sha.clone(),
            version: "1.3.0".into(),
        }),
        "4.0.0".into(),
        Arc::new(|_, _| {}),
    );
    // First attempt connects h-healthy as draining, then fails spawn_primary -> buffers summary
    assert!(retry_mgr.connect_existing_and_ensure_primary().is_err());
    assert_eq!(
        retry_mgr.status_snapshot().live_pane_ids,
        vec!["pane-keep-summary"]
    );

    // Now a valid matching-SHA primary appears -> retry succeeds and returns buffered summary once
    let next_primary = HostServer::start(HostServerConfig {
        host_id: HostId::parse("h-next-p").unwrap(),
        binary_version: "1.3.0".into(),
        binary_sha256: next_sha,
        control_dir: paths.control_dir.clone(),
        runtime_dir: paths.runtime_dir.clone(),
        terminal_dir: paths.terminal_dir.clone(),
        idle_grace: Duration::from_secs(30),
        initial_role: HostRole::Primary,
    })
    .unwrap();
    let retried = retry_mgr.connect_existing_and_ensure_primary().unwrap();
    assert_eq!(retried.len(), 1);
    assert_eq!(retried[0].pane_id, drain_pane);
    assert!(retry_mgr
        .connect_existing_and_ensure_primary()
        .unwrap()
        .is_empty());

    assert_eq!(retry_mgr.shutdown_all(1500), 1);
    assert!(wait_until(Duration::from_secs(3), || healthy.is_finished()
        && next_primary.is_finished()));
    healthy.join();
    next_primary.join();
}

#[test]
fn manager_pruning_dead_conn_with_pending_exit_does_not_deadlock_and_pre_merge_exit_is_tombstoned()
{
    use super::conn::{load_live_manifest, write_manifest_atomic, ClientRegLock};
    use std::os::unix::fs::PermissionsExt;
    use std::sync::{Condvar, Mutex as StdMutex};

    let tmp = tempfile::tempdir().unwrap();
    let paths = PtyHostPaths {
        control_dir: tmp.path().join("ctrl-dl"),
        runtime_dir: tmp.path().join("rt-dl"),
        terminal_dir: tmp.path().join("term-dl"),
    };
    let sha = "5".repeat(64);
    let host = HostServer::start(HostServerConfig {
        host_id: HostId::parse("h-dl").unwrap(),
        binary_version: "1.2.0".into(),
        binary_sha256: sha.clone(),
        control_dir: paths.control_dir.clone(),
        runtime_dir: paths.runtime_dir.clone(),
        terminal_dir: paths.terminal_dir.clone(),
        idle_grace: Duration::from_millis(80),
        initial_role: HostRole::Primary,
    })
    .unwrap();

    // 1. Pre-merge exit tombstone: create a gated session on h-dl, detach, then reconnect with a
    //    new-SHA artifact script that triggers the gate and waits for exit BEFORE failing spawn.
    let pre_merge_pane = PaneId::parse("pane-pre-merge-exit").unwrap();
    let pre_gate = tmp.path().join("gate-pre-merge");
    {
        let setup_mgr = PtyHostManager::new(
            paths.clone(),
            Some(PtyHostArtifact {
                source_path: PathBuf::from("/never-spawned"),
                sha256: sha.clone(),
                version: "1.2.0".into(),
            }),
            "4.0.0".into(),
            Arc::new(|_, _| {}),
        );
        setup_mgr.connect_existing_and_ensure_primary().unwrap();
        let conn = setup_mgr.primary_conn().unwrap();
        let (ack, _) = conn
            .rpc(
                &ControlRequest::CreateSession {
                    pane_id: pre_merge_pane.clone(),
                    host_session_id: None,
                    shell: "/bin/sh".into(),
                    args: vec![
                        "-c".into(),
                        format!(
                            "while [ ! -f '{}' ]; do sleep 0.02; done; exit 0",
                            pre_gate.display()
                        ),
                    ],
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
        assert!(matches!(ack, ControlResponse::CreateSessionAck { .. }));
        // Also keep a second session alive so h-dl stays alive as draining during pre-merge exit
        let keep_pane = PaneId::parse("pane-keep-alive").unwrap();
        let (k_ack, _) = conn
            .rpc(
                &ControlRequest::CreateSession {
                    pane_id: keep_pane,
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
        assert!(matches!(k_ack, ControlResponse::CreateSessionAck { .. }));
        setup_mgr.detach_all_clients();
    }

    let trigger_bin = tmp.path().join("trigger-pre-merge-exit.sh");
    let exit_ack_file = tmp.path().join("exit-observed");
    std::fs::write(
        &trigger_bin,
        format!(
            "#!/bin/sh\ntouch '{}'\ni=0\nwhile [ ! -f '{}' ] && [ $i -lt 150 ]; do sleep 0.02; i=$((i+1)); done\nexit 1\n",
            pre_gate.display(),
            exit_ack_file.display(),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&trigger_bin, std::fs::Permissions::from_mode(0o700)).unwrap();
    let trigger_sha = format!("{:x}", Sha256::digest(std::fs::read(&trigger_bin).unwrap()));
    let ack_path_cb = exit_ack_file.clone();
    let pre_merge_mgr = PtyHostManager::new(
        paths.clone(),
        Some(PtyHostArtifact {
            source_path: trigger_bin,
            sha256: trigger_sha,
            version: "1.3.0".into(),
        }),
        "4.0.0".into(),
        Arc::new(move |_, ev| {
            if let HostEvent::SessionExited { pane_id, .. } = ev {
                if pane_id.as_str() == "pane-pre-merge-exit" {
                    let _ = std::fs::write(&ack_path_cb, b"seen");
                }
            }
        }),
    );
    // Connect connects h-dl (discovering both panes), then spawn_primary triggers pre-merge exit
    // and waits until SessionExited has been recorded BEFORE spawn_primary fails and merge() runs.
    assert!(pre_merge_mgr.connect_existing_and_ensure_primary().is_err());
    assert!(
        exit_ack_file.exists(),
        "SessionExited must fire before merge()"
    );
    let snap = pre_merge_mgr.status_snapshot();
    assert_eq!(snap.live_pane_ids, vec!["pane-keep-alive"]);
    assert_eq!(pre_merge_mgr.shutdown_all(1500), 1);
    assert!(wait_until(Duration::from_secs(3), || host.is_finished()));
    host.join();

    // 2. Deadlock regression: prune_dead dropping last Arc<HostConn> while pty-host-cli-ev is
    //    blocked on OutputChunk with a queued SessionExited behind it must NOT deadlock on inner.
    let paths2 = PtyHostPaths {
        control_dir: tmp.path().join("ctrl-dl2"),
        runtime_dir: tmp.path().join("rt-dl2"),
        terminal_dir: tmp.path().join("term-dl2"),
    };
    let host2 = HostServer::start(HostServerConfig {
        host_id: HostId::parse("h-dl2").unwrap(),
        binary_version: "1.2.0".into(),
        binary_sha256: sha.clone(),
        control_dir: paths2.control_dir.clone(),
        runtime_dir: paths2.runtime_dir.clone(),
        terminal_dir: paths2.terminal_dir.clone(),
        idle_grace: Duration::from_millis(50),
        initial_role: HostRole::Primary,
    })
    .unwrap();

    let ev_gate = Arc::new((StdMutex::new((false, false)), Condvar::new()));
    let ev_gate_cb = Arc::clone(&ev_gate);
    let dl_exit_seen = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let dl_exit_cb = Arc::clone(&dl_exit_seen);
    let mgr2 = Arc::new(PtyHostManager::new(
        paths2.clone(),
        Some(PtyHostArtifact {
            source_path: PathBuf::from("/never-spawned"),
            sha256: sha,
            version: "1.2.0".into(),
        }),
        "4.0.0".into(),
        Arc::new(move |_, ev| {
            if matches!(ev, HostEvent::SessionExited { .. }) {
                dl_exit_cb.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            if matches!(ev, HostEvent::OutputChunk { .. }) {
                let (lock, cv) = &*ev_gate_cb;
                let mut st = lock.lock().unwrap();
                if !st.0 {
                    st.0 = true;
                    cv.notify_all();
                    while !st.1 {
                        st = cv.wait(st).unwrap();
                    }
                }
            }
        }),
    ));
    mgr2.connect_existing_and_ensure_primary().unwrap();
    let dl_pane = PaneId::parse("pane-dl").unwrap();
    let g_out = tmp.path().join("g-out");
    let g_exit = tmp.path().join("g-exit");
    let weak_conn = {
        let conn = mgr2.primary_conn().unwrap();
        let (ack, _) = conn
            .rpc(
                &ControlRequest::CreateSession {
                    pane_id: dl_pane.clone(),
                    host_session_id: None,
                    shell: "/bin/sh".into(),
                    args: vec![
                        "-c".into(),
                        format!(
                            "while [ ! -f '{}' ]; do sleep 0.02; done; printf 'PING\\n'; while [ ! -f '{}' ]; do sleep 0.02; done; exit 0",
                            g_out.display(),
                            g_exit.display()
                        ),
                    ],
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
        let hs = match ack {
            ControlResponse::CreateSessionAck {
                host_session_id, ..
            } => host_session_id,
            other => panic!("unexpected ack: {other:?}"),
        };
        let (u_ack, _) = conn
            .rpc(
                &ControlRequest::AttachUi {
                    host_session_id: hs.clone(),
                    cols: 80,
                    rows: 24,
                },
                DEFAULT_RPC_TIMEOUT,
            )
            .unwrap();
        assert!(matches!(u_ack, ControlResponse::AttachUiAck { .. }));
        mgr2.register_pane(dl_pane, conn.host_id.clone(), hs);
        Arc::downgrade(&conn)
    };
    // Mark h-dl2 Draining so once pane-dl exits, h-dl2 sends SessionExited and closes socket immediately
    {
        let _lock = ClientRegLock::acquire(&paths2.control_dir).unwrap();
        let mut m = load_live_manifest(&paths2.control_dir).unwrap();
        for h in &mut m.hosts {
            h.role = HostRole::Draining;
        }
        write_manifest_atomic(&paths2.control_dir, &m).unwrap();
    }
    // 1) Trigger OutputChunk -> pty-host-cli-ev blocks inside on_event on ev_gate
    std::fs::write(&g_out, b"1").unwrap();
    {
        let (lock, cv) = &*ev_gate;
        let mut st = lock.lock().unwrap();
        let dl = Instant::now() + Duration::from_secs(3);
        while !st.0 && Instant::now() < dl {
            st = cv.wait_timeout(st, Duration::from_millis(50)).unwrap().0;
        }
        assert!(st.0, "on_event must be blocked on OutputChunk");
    }
    // 2) Trigger shell exit -> host2 queues SessionExited behind blocked OutputChunk and closes socket
    std::fs::write(&g_exit, b"1").unwrap();
    assert!(wait_until(Duration::from_secs(3), || host2.is_finished()));
    assert!(wait_until(Duration::from_secs(3), || {
        weak_conn.upgrade().is_some_and(|c| !c.is_alive())
    }));
    // 3) Spawn pruning caller (drops final Arc<HostConn> -> joins pty-host-cli-ev)
    let mgr2_t = Arc::clone(&mgr2);
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let pruner = std::thread::spawn(move || {
        let s = mgr2_t.status_snapshot();
        let _ = done_tx.send(s);
    });
    // Wait until pruner has entered HostConn::drop (strong_count hits 0 before Drop::drop runs)
    assert!(
        wait_until(Duration::from_secs(3), || weak_conn.strong_count() == 0),
        "pruner must enter HostConn::drop while event worker is blocked"
    );
    // 4) Unblock on_event -> queued SessionExited acquires inner.lock() cleanly without deadlock!
    {
        let (lock, cv) = &*ev_gate;
        let mut st = lock.lock().unwrap();
        st.1 = true;
        cv.notify_all();
    }
    let final_snap = done_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("prune_dead must not deadlock when dropping HostConn with pending SessionExited");
    pruner.join().unwrap();
    host2.join();
    assert!(
        dl_exit_seen.load(std::sync::atomic::Ordering::SeqCst),
        "queued SessionExited must be delivered through inner.lock() before join completes"
    );
    assert!(!final_snap.available);
    assert_eq!(final_snap.active_host_count, 0);
}

#[cfg(unix)]
#[test]
fn unregister_session_preserves_other_host_pending_and_strict_manifest_rejects_corrupt_json() {
    use crate::pty_host_client::conn::{load_live_manifest, write_manifest_atomic, ClientRegLock};
    use kaya_pty_protocol::{HostErrorCode, HostSessionId};
    let tmp = tempfile::tempdir().unwrap();
    let paths = PtyHostPaths::for_home(tmp.path(), tmp.path());
    let sha_old = "1".repeat(64);
    let sha_new = "2".repeat(64);
    let hid_drn = HostId::parse("h-b3-drn").unwrap();
    let hid_pri = HostId::parse("h-b3-pri").unwrap();

    // Start h_drn as Primary first so it stays alive until its session is seeded, then demote to Draining.
    let h_drn = HostServer::start(HostServerConfig {
        host_id: hid_drn.clone(),
        binary_version: "1.1.0".into(),
        binary_sha256: sha_old.clone(),
        control_dir: paths.control_dir.clone(),
        runtime_dir: paths.runtime_dir.clone(),
        terminal_dir: paths.terminal_dir.clone(),
        idle_grace: Duration::from_secs(60),
        initial_role: HostRole::Primary,
    })
    .unwrap();
    let h_pri = HostServer::start(HostServerConfig {
        host_id: hid_pri.clone(),
        binary_version: "1.2.0".into(),
        binary_sha256: sha_new.clone(),
        control_dir: paths.control_dir.clone(),
        runtime_dir: paths.runtime_dir.clone(),
        terminal_dir: paths.terminal_dir.clone(),
        idle_grace: Duration::from_secs(60),
        initial_role: HostRole::Primary,
    })
    .unwrap();

    // Seed BOTH hosts with the EXACT SAME client-selected host_session_id on distinct panes!
    let shared_hs = HostSessionId::parse("hs-shared-across-hosts").unwrap();
    let pane_drn = PaneId::parse("pane-b3-drn").unwrap();
    let pane_pri = PaneId::parse("pane-b3-pri").unwrap();
    let seed_mgr = PtyHostManager::new(paths.clone(), None, "1.2.0".into(), Arc::new(|_, _| {}));
    for (hid, pane) in [(&hid_drn, &pane_drn), (&hid_pri, &pane_pri)] {
        let c = seed_mgr.dial_manifest_host(hid).unwrap().unwrap();
        let (resp, fd) = c
            .rpc(
                &ControlRequest::CreateSession {
                    pane_id: pane.clone(),
                    host_session_id: Some(shared_hs.clone()),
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
        c.close_client();
    }
    {
        let _lk = ClientRegLock::acquire(&paths.control_dir).unwrap();
        let mut m = load_live_manifest(&paths.control_dir).unwrap();
        for h in &mut m.hosts {
            if h.host_id == hid_drn {
                h.role = HostRole::Draining;
            }
        }
        write_manifest_atomic(&paths.control_dir, &m).unwrap();
    }

    // [B3] Connect manager -> restore_pending -> unregister ONLY (hid_pri, shared_hs) ->
    // draining host's pending summary (pane_drn, shared_hs) MUST survive!
    let art = PtyHostArtifact {
        source_path: std::path::PathBuf::from("/nonexistent/kaya-pty-host"),
        sha256: sha_new,
        version: "1.2.0".into(),
    };
    let mgr = PtyHostManager::new(
        paths.clone(),
        Some(art),
        "1.2.0".into(),
        Arc::new(|_, _| {}),
    );
    let first = mgr.connect_existing_and_ensure_primary_tagged().unwrap();
    assert_eq!(first.len(), 2);
    mgr.restore_pending(first);
    mgr.unregister_session_if_match(&hid_pri, &shared_hs);
    assert!(mgr.conn_for_pane(&pane_pri).is_none());
    assert!(mgr.conn_for_pane(&pane_drn).is_some());
    let remaining = mgr.connect_existing_and_ensure_primary_tagged().unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].0, hid_drn);
    assert_eq!(remaining[0].1.pane_id, pane_drn);
    assert_eq!(remaining[0].1.host_session_id, shared_hs);

    // [B3 host-attribution]: stale (hid_drn, pane_drn, shared_hs) taken before hid_pri takes over
    // (pane_drn, shared_hs) MUST NOT be restored and attributed to hid_pri!
    mgr.register_pane(pane_drn.clone(), hid_pri.clone(), shared_hs.clone());
    mgr.restore_pending(remaining);
    assert!(
        mgr.connect_existing_and_ensure_primary_tagged()
            .unwrap()
            .is_empty(),
        "stale summary from hid_drn must NOT be misattributed to hid_pri"
    );

    // [B5] Corrupt registry.json -> dial_manifest_host MUST return Err(InvalidFrame), NOT Ok(None)!
    let reg_path = kaya_pty_protocol::registry_path(&paths.control_dir);
    let saved = std::fs::read(&reg_path).unwrap();
    std::fs::write(&reg_path, b"{not-valid-json").unwrap();
    assert_eq!(
        mgr.dial_manifest_host(&hid_pri).err(),
        Some(HostErrorCode::InvalidFrame),
        "corrupt manifest must fail strictly instead of looking like host death"
    );
    // Restore valid manifest -> live host dials cleanly, absent host returns Ok(None).
    std::fs::write(&reg_path, &saved).unwrap();
    let probe = mgr.dial_manifest_host(&hid_pri).unwrap().unwrap();
    probe.close_client();
    assert!(mgr
        .dial_manifest_host(&HostId::parse("h-absent-host").unwrap())
        .unwrap()
        .is_none());

    let _ = mgr.shutdown_all(1500);
    h_pri.request_shutdown();
    h_drn.request_shutdown();
    h_pri.join();
    h_drn.join();
}

#[test]
fn shutdown_all_hosts_deduplicates_unclosed_excludes_mid_rpc_exits_and_drains_manager_exited() {
    use crate::pty_host_client::conn::{write_manifest_atomic, ClientRegLock};
    use crate::pty_host_client::transport::{ensure_dir_0700, recv_frame_with_fd, send_frame};
    use kaya_pty_protocol::{
        socket_path_for, token_file_path, FrameKind, HostErrorCode, HostRecord, HostSessionId,
        SessionSummary, PTY_HOST_PROTOCOL_VERSION,
    };
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;

    let tmp = tempfile::tempdir().unwrap();
    let paths = PtyHostPaths {
        control_dir: tmp.path().join("ctrl-sdh"),
        runtime_dir: tmp.path().join("rt-sdh"),
        terminal_dir: tmp.path().join("term-sdh"),
    };
    ensure_dir_0700(&paths.control_dir).unwrap();
    ensure_dir_0700(&paths.runtime_dir).unwrap();
    ensure_dir_0700(&paths.terminal_dir).unwrap();

    // Healthy real primary host with 1 live session
    let sha_ok = "c".repeat(64);
    let hid_ok = HostId::parse("h-sdh-ok").unwrap();
    let h_ok = HostServer::start(HostServerConfig {
        host_id: hid_ok.clone(),
        binary_version: "1.2.0".into(),
        binary_sha256: sha_ok.clone(),
        control_dir: paths.control_dir.clone(),
        runtime_dir: paths.runtime_dir.clone(),
        terminal_dir: paths.terminal_dir.clone(),
        idle_grace: Duration::from_secs(60),
        initial_role: HostRole::Primary,
    })
    .unwrap();
    let seed = PtyHostManager::new(
        paths.clone(),
        Some(PtyHostArtifact {
            source_path: PathBuf::from("/unused"),
            sha256: sha_ok.clone(),
            version: "1.2.0".into(),
        }),
        "4.0.0".into(),
        Arc::new(|_, _| {}),
    );
    let _ = seed.connect_existing_and_ensure_primary().unwrap();
    let _ = seed
        .primary_conn()
        .unwrap()
        .rpc(
            &ControlRequest::CreateSession {
                pane_id: PaneId::parse("pane-sdh-ok").unwrap(),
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
    seed.detach_all_clients();

    // Failing Draining mock host with 2 alive initial_sessions: hs_exited emits SessionExited during
    // ShutdownAll before returning Internal error; hs_stuck stays alive across initial_sessions,
    // routed (g.panes), AND pending (restore_pending)!
    let hid_fail = HostId::parse("h-sdh-fail").unwrap();
    let sha_fail = "d".repeat(64);
    let tok = token_file_path(&paths.control_dir, &hid_fail);
    std::fs::write(&tok, "b".repeat(64)).unwrap();
    std::fs::set_permissions(&tok, std::fs::Permissions::from_mode(0o600)).unwrap();
    let sock = socket_path_for(&paths.runtime_dir, &hid_fail).unwrap();
    let lis = UnixListener::bind(&sock).unwrap();
    let pid = std::process::id();
    let started_at = kaya_pty_host::vt_state::process_started_at(pid as i32).max(1);
    {
        let _lk = ClientRegLock::acquire(&paths.control_dir).unwrap();
        let mut m =
            crate::pty_host_client::conn::load_live_manifest_strict(&paths.control_dir).unwrap();
        m.hosts.push(HostRecord {
            host_id: hid_fail.clone(),
            protocol_version: PTY_HOST_PROTOCOL_VERSION,
            binary_version: "1.1.0".into(),
            binary_sha256: sha_fail.clone(),
            pid,
            started_at,
            socket_path: sock.to_string_lossy().into_owned(),
            token_file: tok.to_string_lossy().into_owned(),
            role: HostRole::Draining,
        });
        write_manifest_atomic(&paths.control_dir, &m).unwrap();
    }
    let hs_exited = HostSessionId::parse("hs-sdh-exited").unwrap();
    let hs_stuck = HostSessionId::parse("hs-sdh-stuck").unwrap();
    let pane_exited = PaneId::parse("pane-sdh-exited").unwrap();
    let pane_stuck = PaneId::parse("pane-sdh-stuck").unwrap();
    let (ev_tx, ev_rx) = std::sync::mpsc::channel::<()>();
    let (pruned_tx, pruned_rx) = std::sync::mpsc::channel::<()>();
    let (hf_s, sf_s, hse_s, hss_s, pe_s, ps_s) = (
        hid_fail.clone(),
        sha_fail,
        hs_exited.clone(),
        hs_stuck.clone(),
        pane_exited.clone(),
        pane_stuck.clone(),
    );
    let srv = std::thread::spawn(move || {
        let Ok((stream, _)) = lis.accept() else {
            return;
        };
        while let Ok(Some(f)) = recv_frame_with_fd(&stream) {
            let Ok(req) = serde_json::from_slice::<ControlRequest>(&f.payload) else {
                break;
            };
            match req {
                ControlRequest::Hello { .. } => {
                    let r = ControlResponse::HelloAck {
                        protocol_version: PTY_HOST_PROTOCOL_VERSION,
                        host_id: hf_s.clone(),
                        binary_version: "1.1.0".into(),
                        binary_sha256: sf_s.clone(),
                        role: HostRole::Draining,
                        sessions: vec![
                            SessionSummary {
                                host_session_id: hse_s.clone(),
                                pane_id: pe_s.clone(),
                                shell_pid: None,
                                alive: true,
                                cols: 80,
                                rows: 24,
                                has_alt_screen: false,
                            },
                            SessionSummary {
                                host_session_id: hss_s.clone(),
                                pane_id: ps_s.clone(),
                                shell_pid: None,
                                alive: true,
                                cols: 80,
                                rows: 24,
                                has_alt_screen: false,
                            },
                        ],
                    };
                    let _ = send_frame(
                        &stream,
                        FrameKind::ControlResp,
                        &serde_json::to_vec(&r).unwrap(),
                    );
                }
                ControlRequest::ShutdownAll { .. } => {
                    // Stream SessionExited for hs_exited, then wait for a concurrent
                    // status_snapshot() -> with_pruned -> prune_dead() call BEFORE failing!
                    let ev = HostEvent::SessionExited {
                        host_session_id: hse_s.clone(),
                        pane_id: pe_s.clone(),
                        exit_code: Some(0),
                    };
                    let _ = send_frame(
                        &stream,
                        FrameKind::HostEvent,
                        &serde_json::to_vec(&ev).unwrap(),
                    );
                    let _ = pruned_rx.recv_timeout(Duration::from_secs(5));
                    let r = ControlResponse::Error {
                        code: HostErrorCode::Internal,
                        message: "hs-stuck hung".into(),
                    };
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

    let hse_cb = hs_exited.clone();
    let mgr = Arc::new(PtyHostManager::new(
        paths,
        Some(PtyHostArtifact {
            source_path: PathBuf::from("/unused"),
            sha256: sha_ok,
            version: "1.2.0".into(),
        }),
        "4.0.0".into(),
        Arc::new(move |_, ev| {
            if let HostEvent::SessionExited {
                host_session_id, ..
            } = ev
            {
                if host_session_id == hse_cb {
                    let _ = ev_tx.send(());
                }
            }
        }),
    ));
    let disc = mgr.connect_existing_and_ensure_primary_tagged().unwrap();
    // Put discovered items back into pending so hs_stuck exists in initial_sessions, panes, AND pending!
    mgr.restore_pending(disc);
    let mgr_poll = Arc::clone(&mgr);
    let poller = std::thread::spawn(move || {
        ev_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let _ = mgr_poll.status_snapshot();
        let _ = pruned_tx.send(());
    });
    let (closed_n, closed_hosts, unclosed) = mgr.shutdown_all_hosts(1500);
    poller.join().unwrap();
    assert_eq!(closed_n, 1);
    assert_eq!(closed_hosts, vec![hid_ok]);
    assert_eq!(
        unclosed,
        vec![(hid_fail, hs_stuck, Some(pane_stuck))],
        "unclosed must deduplicate across initial_sessions/panes/pending and exclude mid-ShutdownAll SessionExited"
    );
    assert_eq!(
        mgr.exited_len(),
        0,
        "ManagerInner::exited must be drained empty after shutdown_all_hosts"
    );
    assert!(wait_until(Duration::from_secs(3), || h_ok.is_finished()));
    h_ok.join();
    let _ = srv.join();
}
