use super::super::hosted_snapshot::PtyHostMode;
use super::*;

#[test]
fn disabled_hosted_runtime_reports_in_process_and_noops() {
    let rt = HostedRuntime::disabled();
    assert!(!rt.is_enabled());
    let dto = rt.status_dto();
    assert_eq!(dto.mode, PtyHostMode::InProcess);
    assert_eq!(dto.host_count, 0);
    assert_eq!(dto.live_sessions, 0);
    assert!(dto.live_pane_ids.is_empty());
    assert!(dto.live_pane_agents.is_empty());
    assert!(dto.degraded_reason.is_none());
    assert!(rt.live_pane_ids().is_empty());
    assert!(!rt.note_credit_released("any-gui-sid", 1, 64));

    let ledger = Arc::new(kaya_core::pty::parser_credit::ParserCreditLedger::default());
    let snaps = super::super::hosted_snapshot::LiveAttachSnapshotStore::new();
    let emit: super::super::hosted_ui::HostedUiEmitFn = Arc::new(|_| Ok(()));
    let mk = |pane_id: &str| HostedCreateParams {
        pane_id: pane_id.to_owned(),
        shell: "/bin/sh".into(),
        args: Vec::new(),
        cwd: None,
        env: Vec::new(),
        zdotdir_path: None,
        cols: 80,
        rows: 24,
        scrollback_enabled: false,
    };
    for bad in ["", "../escape", "bad space", "pane/slash"] {
        match rt.try_create_or_attach_hosted(
            mk(bad),
            Arc::clone(&ledger),
            Arc::clone(&emit),
            &snaps,
        ) {
            HostedCreateOutcome::Error(e) => {
                assert!(e.starts_with("invalid_pane_id:"), "bad={bad:?}, err={e}");
            }
            _ => panic!("expected invalid_pane_id error for {bad:?}"),
        }
    }
    assert!(matches!(
        rt.try_create_or_attach_hosted(mk("pane-valid-1"), ledger, emit, &snaps),
        HostedCreateOutcome::FallbackInProcess
    ));
    assert!(rt.detach_ui_by_gui_session_id("any-gui", &snaps).is_none());
    assert!(!rt.close_hosted_session("any-gui", &snaps));
    assert_eq!(rt.resize_hosted_pane("any-gui", 80, 24).unwrap(), false);
    rt.set_scrollback_persistence_all(false);
    rt.detach_all_clients();
    assert_eq!(rt.shutdown_all(&snaps, 1000), 0);
    let (retry_dto, retry_attached) =
        rt.retry_connect(&kaya_core::agents::catalog::Catalog::default());
    assert_eq!(retry_dto.mode, PtyHostMode::InProcess);
    assert!(retry_attached.is_empty());
    assert!(rt.backend_entry_for_pane("pane-valid-1").is_none());
    assert_eq!(rt.pane_gui_state("pane-valid-1"), HostedPaneGuiState::Gone);
}

#[test]
fn resolve_non_unix_input_pid_preserves_in_process_fail_fast_and_hosted_pid() {
    use crate::pty_tauri::{resolve_non_unix_input_pid, PtyEntry, PtySession};
    use parking_lot::Mutex as PlMutex;
    use std::sync::atomic::AtomicBool;

    let mk_entry = |hosted_pane_id: Option<String>, hosted_shell_pid: Option<u32>| {
        let pair = portable_pty::native_pty_system()
            .openpty(portable_pty::PtySize::default())
            .unwrap();
        let writer = pair.master.take_writer().unwrap();
        PtyEntry {
            launch: None,
            session: PtySession {
                id: "s-non-unix".into(),
                master: pair.master,
                writer: Arc::new(PlMutex::new(writer)),
                alive: Arc::new(AtomicBool::new(true)),
            },
            agy_display: Arc::new(PlMutex::new(
                kaya_core::pty::agy_status::AgyDisplay::default(),
            )),
            tab_id: Some("tab-1".into()),
            scrollback_enabled: Arc::new(AtomicBool::new(true)),
            child: PlMutex::new(None),
            zdotdir: PlMutex::new(None),
            domain: kaya_core::pty::PaneWriteDomain::new(),
            hosted_shell_pid,
            hosted_pane_id,
            #[cfg(unix)]
            hosted_fg_fd: None,
        }
    };

    // In-process entry with missing child must fail fast with None (never Some(None)).
    let local = mk_entry(None, None);
    assert_eq!(resolve_non_unix_input_pid(&local), None);
    // In-process entry with contended child lock must also fail fast with None.
    let _child_guard = local.child.lock();
    assert_eq!(resolve_non_unix_input_pid(&local), None);
    drop(_child_guard);

    // Hosted entry uses hosted_shell_pid directly and never touches entry.child.
    let hosted_with_pid = mk_entry(Some("pane-h1".into()), Some(4242));
    let _locked_child = hosted_with_pid.child.lock();
    assert_eq!(
        resolve_non_unix_input_pid(&hosted_with_pid),
        Some(Some(4242))
    );
    drop(_locked_child);

    let hosted_no_pid = mk_entry(Some("pane-h2".into()), None);
    let _locked_child2 = hosted_no_pid.child.lock();
    assert_eq!(resolve_non_unix_input_pid(&hosted_no_pid), Some(None));
    drop(_locked_child2);
}

#[cfg(unix)]
mod unix_tests {
    use super::unix_rt::{make_hosted_writer, HostedPaneState, PRE_UI_BUF_MAX_BYTES};
    use super::*;
    use crate::pty_host_client::conn::DEFAULT_RPC_TIMEOUT;
    use crate::pty_host_client::manager::PtyHostPaths;
    use crate::pty_host_client::{HostPtyMaster, PtyHostArtifact};
    use crate::pty_tauri::hosted_scrollback::{
        lookup_hosted_scrollback, register_hosted_scrollback,
    };
    use crate::pty_tauri::hosted_ui::{HostedUiDispatcher, HostedUiEvent};
    use kaya_core::pty::agy_status::AgyDisplay;
    use kaya_core::pty::parser_credit::ParserCreditLedger;
    use kaya_core::pty::TerminalHistoryEntry;
    use kaya_pty_host::server::{HostServer, HostServerConfig};
    use kaya_pty_protocol::{
        ControlRequest, ControlResponse, HostId, HostRole, HostSessionId, PaneId,
    };
    use parking_lot::Mutex as PlMutex;
    use std::collections::VecDeque;
    use std::io::Write;
    use std::path::PathBuf;
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, Mutex};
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
    fn pre_ui_buf_enforces_512kib_cap_and_marks_overflow() {
        let alive = Arc::new(AtomicBool::new(true));
        let mut p = HostedPaneState {
            pane_id: PaneId::parse("pane-buf").unwrap(),
            host_id: HostId::parse("h-buf").unwrap(),
            host_session_id: HostSessionId::parse("hs-buf").unwrap(),
            log_path: PathBuf::from("/tmp/none.log"),
            owner_id: "owner-1".into(),
            domain: kaya_core::pty::PaneWriteDomain::new(),
            writer: Arc::new(PlMutex::new(Box::new(std::io::sink()))),
            shell_pid: None,
            alive: Arc::clone(&alive),
            master: HostPtyMaster::new(80, 24),
            agy_display: Arc::new(PlMutex::new(AgyDisplay::default())),
            history_entry: Arc::new(std::sync::Mutex::new(TerminalHistoryEntry::new(alive))),
            history_seq: Arc::new(PlMutex::new(0)),
            fg_fd: None,
            scrollback_enabled: Arc::new(AtomicBool::new(true)),
            ui_rpc_lock: Arc::new(PlMutex::new(())),
            ui_gen: 0,
            attaching_ui: true,
            pre_ui_buf: VecDeque::new(),
            pre_ui_buf_bytes: 0,
            pre_ui_overflowed: false,
            ui: None,
            ui_emit_fn: None,
            ui_credit_active: None,
        };
        p.push_pre_ui(1, vec![b'a'; 300 * 1024]);
        assert!(!p.pre_ui_overflowed);
        assert_eq!(p.pre_ui_buf_bytes, 300 * 1024);
        p.push_pre_ui(2, vec![b'b'; 300 * 1024]);
        assert!(p.pre_ui_overflowed);
        assert_eq!(p.pre_ui_buf_bytes, 300 * 1024);
        assert_eq!(p.pre_ui_buf.len(), 1);
        assert_eq!(p.pre_ui_buf[0].0, 2);

        // Single oversized chunk keeps only tail PRE_UI_BUF_MAX_BYTES.
        let mut big = vec![b'x'; PRE_UI_BUF_MAX_BYTES];
        big.extend_from_slice(b"TAIL_MARKER");
        p.push_pre_ui(3, big);
        assert_eq!(p.pre_ui_buf_bytes, PRE_UI_BUF_MAX_BYTES);
        assert!(p.pre_ui_buf[0].1.ends_with(b"TAIL_MARKER"));
    }

    #[test]
    fn runtime_core_writer_chunking_status_credit_and_drop_cleanup_have_zero_arc_cycles() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = PtyHostPaths {
            control_dir: tmp.path().join("ctrl-c1"),
            runtime_dir: tmp.path().join("rt-c1"),
            terminal_dir: tmp.path().join("term-c1"),
        };
        let sha = "f".repeat(64);
        let host_id = HostId::parse("h-c1").unwrap();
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

        let rt = HostedRuntime::new_enabled(
            paths.clone(),
            Some(PtyHostArtifact {
                source_path: PathBuf::from("/never-spawned"),
                sha256: sha.clone(),
                version: "1.2.0".into(),
            }),
            "4.0.0".into(),
        );
        assert!(rt.is_enabled());
        let core = Arc::clone(rt.core.as_ref().unwrap());
        let weak_core = Arc::downgrade(&core);

        core.manager.connect_existing_and_ensure_primary().unwrap();
        let conn = core.manager.primary_conn().unwrap();
        let pane_id = PaneId::parse("pane-c1-live").unwrap();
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
        core.manager
            .register_pane(pane_id.clone(), host_id.clone(), hs.clone());

        let alive = Arc::new(AtomicBool::new(true));
        let history = Arc::new(std::sync::Mutex::new(TerminalHistoryEntry::new(
            Arc::clone(&alive),
        )));
        let log_path = paths.terminal_dir.join("pane-c1-live.log");
        register_hosted_scrollback(
            log_path.clone(),
            "owner-c1".into(),
            pane_id.clone(),
            host_id.clone(),
            hs.clone(),
            Arc::clone(&core.manager),
        );

        let ledger = Arc::new(ParserCreditLedger::production());
        let events: Arc<Mutex<Vec<HostedUiEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let ev_cb = Arc::clone(&events);
        let ui = HostedUiDispatcher::spawn(
            "gui-c1".into(),
            0,
            Arc::clone(&ledger),
            Arc::new(move |ev| {
                ev_cb.lock().unwrap().push(ev);
                Ok(())
            }),
        )
        .unwrap();
        // Also park a finished drain handle to verify prune_finished_draining().
        let done_ui = HostedUiDispatcher::spawn(
            "gui-done".into(),
            0,
            Arc::clone(&ledger),
            Arc::new(|_| Ok(())),
        )
        .unwrap();
        let drain_done = done_ui.finish_eof();
        assert!(wait_until(Duration::from_secs(3), || drain_done.is_finished()));

        let master = HostPtyMaster::new(80, 24);
        let master_clone = master.clone();
        master.update_cached_size(120, 40);
        assert_eq!(master_clone.get_size().unwrap().cols, 120);
        assert_eq!(master_clone.get_size().unwrap().rows, 40);

        {
            let mut g = core.inner.lock();
            g.session_to_pane
                .insert((host_id.clone(), hs.clone()), pane_id.clone());
            let credit_tok = Arc::new(PlMutex::new(true));
            g.gui_to_pane.insert(
                "gui-c1".into(),
                (
                    pane_id.clone(),
                    host_id.clone(),
                    hs.clone(),
                    Arc::clone(&credit_tok),
                ),
            );
            g.boot_agents.insert("pane-c1-live".into(), "claude".into());
            g.boot_agents
                .insert("pane-stale-dead".into(), "codex".into());
            g.draining.insert("gui-done".into(), drain_done);
            g.panes.insert(
                pane_id.clone(),
                HostedPaneState {
                    pane_id: pane_id.clone(),
                    host_id: host_id.clone(),
                    host_session_id: hs.clone(),
                    log_path: log_path.clone(),
                    owner_id: "owner-c1".into(),
                    domain: kaya_core::pty::PaneWriteDomain::new(),
                    writer: Arc::new(PlMutex::new(Box::new(std::io::sink()))),
                    shell_pid: None,
                    alive: Arc::clone(&alive),
                    master,
                    agy_display: Arc::new(PlMutex::new(AgyDisplay::default())),
                    history_entry: history,
                    history_seq: Arc::new(PlMutex::new(0)),
                    fg_fd: None,
                    scrollback_enabled: Arc::new(AtomicBool::new(true)),
                    ui_rpc_lock: Arc::new(PlMutex::new(())),
                    ui_gen: 1,
                    attaching_ui: false,
                    pre_ui_buf: VecDeque::new(),
                    pre_ui_buf_bytes: 0,
                    pre_ui_overflowed: false,
                    ui: Some(ui),
                    ui_emit_fn: None,
                    ui_credit_active: Some(credit_tok),
                },
            );
            assert_eq!(g.prune_finished_draining().len(), 1);
            assert!(g.draining.is_empty());
        }

        // Status DTO filters boot_agents to live panes only.
        let dto = rt.status_dto();
        assert_eq!(dto.mode, PtyHostMode::Hosted);
        assert_eq!(dto.live_pane_ids, vec!["pane-c1-live".to_owned()]);
        assert_eq!(dto.live_pane_agents.len(), 1);
        assert_eq!(
            dto.live_pane_agents.get("pane-c1-live").map(String::as_str),
            Some("claude")
        );
        assert!(rt.note_credit_released("gui-c1", 2, 128));
        assert!(!rt.note_credit_released("gui-unknown", 1, 16));

        // HostPtyWriter handles >16 KiB multi-chunk payload across real UDS without echoed false positives.
        let writer = make_hosted_writer(
            &core.manager,
            host_id.clone(),
            hs.clone(),
            Arc::clone(&alive),
        );
        {
            let mut w = writer.lock();
            w.write_all(
                b"stty raw -echo; printf '%s%s\\n' 'RAW_' 'READY'; n=$(dd bs=1 count=18000 2>/dev/null | wc -c | tr -d ' '); stty sane; printf '%s%s=%s\\n' 'GOT_' 'BYTES' \"$n\"\n",
            )
            .unwrap();
        }
        assert!(wait_until(Duration::from_secs(3), || {
            std::fs::read_to_string(&log_path)
                .map(|s| s.contains("RAW_READY"))
                .unwrap_or(false)
        }));
        assert!(
            !std::fs::read_to_string(&log_path)
                .unwrap_or_default()
                .contains("GOT_BYTES=18000"),
            "completion marker must NOT appear before payload is sent"
        );
        let payload = vec![b'A'; 18_000];
        let first_n = writer.lock().write(&payload).unwrap();
        assert_eq!(
            first_n,
            crate::pty_host_client::HOST_WRITE_CHUNK_BYTES,
            "single write() must commit exactly one 16 KiB chunk"
        );
        std::thread::sleep(Duration::from_millis(80));
        assert!(
            !std::fs::read_to_string(&log_path)
                .unwrap_or_default()
                .contains("GOT_BYTES=18000"),
            "completion marker must NOT appear after only 16,384 of 18,000 bytes"
        );
        writer.lock().write_all(&payload[first_n..]).unwrap();
        assert!(wait_until(Duration::from_secs(3), || {
            std::fs::read_to_string(&log_path)
                .map(|s| s.contains("GOT_BYTES=18000"))
                .unwrap_or(false)
        }));

        // Dropping HostedRuntimeCore retires scrollback, detaches UI without EOF, and leaves zero Arc cycles.
        let mgr_shutdown = Arc::clone(&core.manager);
        drop(core);
        drop(rt);
        assert_eq!(
            weak_core.strong_count(),
            0,
            "HostedRuntimeCore must drop cleanly with zero Arc cycles"
        );
        assert!(
            lookup_hosted_scrollback(&log_path, Some("owner-c1")).is_none(),
            "HostedRuntimeCore::drop must retire scrollback registrations"
        );
        assert!(
            !events.lock().unwrap().iter().any(|e| e.kind == "eof"),
            "HostedRuntimeCore::drop must detach UI silently without synthetic EOF"
        );

        // Dropping HostedRuntimeCore detached all clients; reconnect to cleanly shut down the host.
        mgr_shutdown.connect_existing_and_ensure_primary().unwrap();
        let _ = mgr_shutdown.shutdown_all(1500);
        assert!(wait_until(Duration::from_secs(3), || host.is_finished()));
        host.join();
    }

    #[test]
    fn degraded_runtime_reports_degraded_reason_when_artifact_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = PtyHostPaths {
            control_dir: tmp.path().join("ctrl-deg"),
            runtime_dir: tmp.path().join("rt-deg"),
            terminal_dir: tmp.path().join("term-deg"),
        };
        let rt = HostedRuntime::new_enabled(paths, None, "4.0.0".into());
        let _ = rt
            .core
            .as_ref()
            .unwrap()
            .manager
            .connect_existing_and_ensure_primary();
        let dto = rt.status_dto();
        assert_eq!(dto.mode, PtyHostMode::Degraded);
        assert!(dto.degraded_reason.is_some());
    }

    #[test]
    fn hosted_writer_reports_first_chunk_committed_before_second_rpc_fails() {
        use crate::pty_host_client::conn::{write_manifest_atomic, ClientRegLock};
        use crate::pty_host_client::transport::{ensure_dir_0700, recv_frame_with_fd, send_frame};
        use crate::pty_host_client::HOST_WRITE_CHUNK_BYTES;
        use kaya_pty_protocol::{
            socket_path_for, token_file_path, FrameKind, HostErrorCode, HostRecord,
            RegistryManifest, PTY_HOST_PROTOCOL_VERSION,
        };
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixListener;

        let tmp = tempfile::tempdir().unwrap();
        let paths = PtyHostPaths {
            control_dir: tmp.path().join("ctrl-w2"),
            runtime_dir: tmp.path().join("rt-w2"),
            terminal_dir: tmp.path().join("term-w2"),
        };
        ensure_dir_0700(&paths.control_dir).unwrap();
        ensure_dir_0700(&paths.runtime_dir).unwrap();
        ensure_dir_0700(&paths.terminal_dir).unwrap();

        let host_id = HostId::parse("h-w2").unwrap();
        let sha = "7".repeat(64);
        let tok_path = token_file_path(&paths.control_dir, &host_id);
        std::fs::write(&tok_path, "b".repeat(64)).unwrap();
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
        let received_lens = Arc::new(Mutex::new(Vec::<usize>::new()));
        let lens_srv = Arc::clone(&received_lens);
        let hid_srv = host_id.clone();
        let sha_srv = sha.clone();
        let srv = std::thread::spawn(move || {
            let Ok((stream, _)) = listener.accept() else {
                return;
            };
            let mut write_calls = 0usize;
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
                        sessions: vec![],
                    },
                    ControlRequest::WriteInput { data, .. } => {
                        write_calls += 1;
                        lens_srv.lock().unwrap().push(data.len());
                        if write_calls == 1 {
                            ControlResponse::Ok
                        } else {
                            ControlResponse::Error {
                                code: HostErrorCode::SessionClosed,
                                message: "second chunk rejected".into(),
                            }
                        }
                    }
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
        let core = Arc::clone(rt.core.as_ref().unwrap());
        core.manager.connect_existing_and_ensure_primary().unwrap();
        let hs = HostSessionId::parse("hs-w2").unwrap();
        let alive = Arc::new(AtomicBool::new(true));
        let writer = make_hosted_writer(&core.manager, host_id, hs, alive);

        let payload = vec![b'X'; HOST_WRITE_CHUNK_BYTES + 1234];
        let n1 = writer.lock().write(&payload).unwrap();
        assert_eq!(n1, HOST_WRITE_CHUNK_BYTES);
        let err = writer.lock().write(&payload[n1..]).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::BrokenPipe);
        assert_eq!(
            *received_lens.lock().unwrap(),
            vec![HOST_WRITE_CHUNK_BYTES, 1234]
        );

        drop(core);
        drop(rt);
        let _ = srv.join();
    }

    #[test]
    fn final_core_drop_on_event_thread_during_credit_dead_conn_prune_does_not_deadlock() {
        use crate::pty_host_client::conn::{write_manifest_atomic, ClientRegLock};
        use crate::pty_host_client::transport::{ensure_dir_0700, recv_frame_with_fd, send_frame};
        use kaya_pty_protocol::{
            socket_path_for, token_file_path, FrameKind, HostEvent, HostRecord, RegistryManifest,
            ScrollbackOffset, PTY_HOST_PROTOCOL_VERSION,
        };
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixListener;
        use std::sync::Condvar;

        let tmp = tempfile::tempdir().unwrap();
        let paths = PtyHostPaths {
            control_dir: tmp.path().join("ctrl-dl"),
            runtime_dir: tmp.path().join("rt-dl"),
            terminal_dir: tmp.path().join("term-dl"),
        };
        ensure_dir_0700(&paths.control_dir).unwrap();
        ensure_dir_0700(&paths.runtime_dir).unwrap();
        ensure_dir_0700(&paths.terminal_dir).unwrap();

        let host_id = HostId::parse("h-dl").unwrap();
        let sha = "8".repeat(64);
        let tok_path = token_file_path(&paths.control_dir, &host_id);
        std::fs::write(&tok_path, "e".repeat(64)).unwrap();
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
        let hs = HostSessionId::parse("hs-dl").unwrap();
        let (trigger_tx, trigger_rx) = std::sync::mpsc::channel::<()>();
        let hid_srv = host_id.clone();
        let sha_srv = sha.clone();
        let hs_srv = hs.clone();
        let srv = std::thread::spawn(move || {
            let Ok((stream, _)) = listener.accept() else {
                return;
            };
            let Some(frame) = recv_frame_with_fd(&stream).ok().flatten() else {
                return;
            };
            assert_eq!(frame.kind, FrameKind::ControlReq);
            let ack = ControlResponse::HelloAck {
                protocol_version: PTY_HOST_PROTOCOL_VERSION,
                host_id: hid_srv,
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
            // Wait until connect_existing_and_ensure_primary + primary_conn succeed, then emit
            // one event so pty-host-cli-ev upgrades Weak<HostedRuntimeCore> and blocks on gate,
            // and drop the stream so HostConn transitions to alive=false and becomes prunable.
            let _ = trigger_rx.recv_timeout(Duration::from_secs(5));
            let ev = HostEvent::OutputChunk {
                host_session_id: hs_srv,
                host_seq: 1,
                data: b"x".to_vec(),
                offset: ScrollbackOffset::default(),
            };
            let _ = send_frame(
                &stream,
                FrameKind::HostEvent,
                &serde_json::to_vec(&ev).unwrap(),
            );
        });

        let ev_gate = Arc::new((Mutex::new((false, false)), Condvar::new()));
        struct Release(Arc<(Mutex<(bool, bool)>, Condvar)>);
        impl Drop for Release {
            fn drop(&mut self) {
                let mut st = self.0 .0.lock().unwrap_or_else(|e| e.into_inner());
                st.1 = true;
                self.0 .1.notify_all();
            }
        }
        let gate_cb = Arc::clone(&ev_gate);
        let mut rt = HostedRuntime::new_with_event_router(
            paths,
            Some(PtyHostArtifact {
                source_path: PathBuf::from("/unused"),
                sha256: sha,
                version: "1.2.0".into(),
            }),
            "4.0.0".into(),
            move |weak| {
                Arc::new(move |_hid, _ev| {
                    let _held_core = weak.upgrade();
                    let mut st = gate_cb.0.lock().unwrap_or_else(|e| e.into_inner());
                    st.0 = true;
                    gate_cb.1.notify_all();
                    let dl = Instant::now() + Duration::from_secs(5);
                    while !st.1 {
                        let rem = dl.saturating_duration_since(Instant::now());
                        if rem.is_zero() {
                            break;
                        }
                        st = gate_cb
                            .1
                            .wait_timeout(st, rem)
                            .unwrap_or_else(|e| e.into_inner())
                            .0;
                    }
                    // _held_core drops HERE on pty-host-cli-ev as the SOLE remaining Arc!
                })
            },
        );
        // Extract Arc<HostedRuntimeCore> directly to exercise the exact worst-case path where
        // pty-host-cli-ev drops the final Arc while credit_worker is blocked in ev_worker.join().
        let core = rt.core.take().unwrap();
        let _release = Release(Arc::clone(&ev_gate));
        let weak_core = Arc::downgrade(&core);
        let weak_credit = Arc::downgrade(&core.credit_sender);
        let weak_mgr = Arc::downgrade(&core.manager);

        core.manager.connect_existing_and_ensure_primary().unwrap();
        let conn = core.manager.primary_conn().unwrap();
        let weak_conn = Arc::downgrade(&conn);
        let _ = trigger_tx.send(());
        {
            let mut st = ev_gate.0.lock().unwrap();
            let dl = Instant::now() + Duration::from_secs(3);
            while !st.0 {
                let rem = dl.saturating_duration_since(Instant::now());
                assert!(!rem.is_zero(), "event callback never entered");
                st = ev_gate.1.wait_timeout(st, rem).unwrap().0;
            }
        }
        assert!(wait_until(Duration::from_secs(3), || !conn.is_alive()));
        drop(conn);
        // Wake credit_worker to prune the dead HostConn; weak_conn strong_count == 0 proves
        // credit_worker has entered HostConn::drop -> ev_worker.join() while ev_worker is gated!
        assert!(core.credit_sender.enqueue(host_id, hs, 1, 16));
        assert!(
            wait_until(Duration::from_secs(3), || weak_conn.strong_count() == 0),
            "credit_worker must prune dead HostConn and enter HostConn::drop"
        );

        // Main thread drops its Arc<HostedRuntimeCore>: ev_worker now holds the SOLE remaining Arc!
        drop(core);
        assert_eq!(weak_core.strong_count(), 1);

        // Release ev_worker -> final Arc drops on ev_worker without deadlocking credit_worker!
        {
            let mut st = ev_gate.0.lock().unwrap();
            st.1 = true;
            ev_gate.1.notify_all();
        }
        assert!(
            wait_until(Duration::from_secs(3), || {
                weak_core.strong_count() == 0
                    && weak_credit.strong_count() == 0
                    && weak_mgr.strong_count() == 0
            }),
            "core, credit_sender, and manager must all finish tearing down without deadlock"
        );
        let _ = srv.join();
    }

    #[test]
    fn backend_entry_for_pane_and_pane_gui_state_transitions() {
        let dir = tempfile::tempdir().unwrap();
        let paths = PtyHostPaths {
            control_dir: dir.path().join("ctrl"),
            runtime_dir: dir.path().join("rt"),
            terminal_dir: dir.path().join("term"),
        };
        let sha = "a".repeat(64);
        let host_id = HostId::parse("h-d1-state").unwrap();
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

        let rt = HostedRuntime::new_enabled(
            paths.clone(),
            Some(PtyHostArtifact {
                source_path: PathBuf::from("/never-spawned"),
                sha256: sha.clone(),
                version: "1.2.0".into(),
            }),
            "4.0.0".into(),
        );
        assert_eq!(rt.pane_gui_state("pane-d1-1"), HostedPaneGuiState::Gone);
        assert!(rt.backend_entry_for_pane("pane-d1-1").is_none());

        // Simulate an earlier Kaya client that created pane-d1-1 and disconnected.
        {
            let rt0 = HostedRuntime::new_enabled(
                paths.clone(),
                Some(PtyHostArtifact {
                    source_path: PathBuf::from("/never-spawned"),
                    sha256: sha.clone(),
                    version: "1.2.0".into(),
                }),
                "4.0.0".into(),
            );
            let core0 = Arc::clone(rt0.core.as_ref().unwrap());
            core0.manager.connect_existing_and_ensure_primary().unwrap();
            let conn = core0.manager.primary_conn().unwrap();
            let pane_id = PaneId::parse("pane-d1-1").unwrap();
            let _ = conn
                .rpc(
                    &ControlRequest::CreateSession {
                        pane_id,
                        host_session_id: None,
                        shell: "/bin/sh".into(),
                        args: vec![],
                        cwd: None,
                        env: vec![],
                        zdotdir_path: None,
                        cols: 90,
                        rows: 30,
                        scrollback_enabled: true,
                    },
                    DEFAULT_RPC_TIMEOUT,
                )
                .unwrap();
        }

        let catalog = kaya_core::agents::catalog::load_catalog_from(None);
        let attached = rt.backend_attach_surviving_sessions(&catalog);
        assert_eq!(attached.len(), 1);
        let att = &attached[0];
        assert_eq!(
            rt.pane_gui_state("pane-d1-1"),
            HostedPaneGuiState::LiveBackend
        );

        let rebuilt = rt.backend_entry_for_pane("pane-d1-1").unwrap();
        assert!(Arc::ptr_eq(&rebuilt.domain, &att.domain));
        assert!(Arc::ptr_eq(&rebuilt.writer, &att.writer));
        assert!(Arc::ptr_eq(&rebuilt.history_entry, &att.history_entry));
        assert!(rebuilt.fg_fd.is_some());
        assert_eq!(rebuilt.cols, 90);
        assert_eq!(rebuilt.rows, 30);

        let ledger = Arc::new(ParserCreditLedger::production());
        let snaps = crate::pty_tauri::hosted_snapshot::LiveAttachSnapshotStore::new();
        let params = HostedCreateParams {
            pane_id: "pane-d1-1".into(),
            shell: "/bin/sh".into(),
            args: vec![],
            cwd: None,
            env: vec![],
            zdotdir_path: None,
            cols: 90,
            rows: 30,
            scrollback_enabled: true,
        };
        let gui_sid = match rt.try_create_or_attach_hosted(
            params,
            Arc::clone(&ledger),
            Arc::new(|_| Ok(())),
            &snaps,
        ) {
            HostedCreateOutcome::Attached(o) => {
                assert!(o.reattached);
                o.gui_session_id
            }
            _ => panic!("expected reattached outcome"),
        };
        assert_eq!(
            rt.pane_gui_state("pane-d1-1"),
            HostedPaneGuiState::LiveGui(gui_sid.clone())
        );

        assert_eq!(
            rt.detach_ui_by_gui_session_id(&gui_sid, &snaps).as_deref(),
            Some("pane-d1-1")
        );
        assert_eq!(
            rt.pane_gui_state("pane-d1-1"),
            HostedPaneGuiState::LiveBackend
        );

        drop(rebuilt);
        drop(attached);
        assert!(rt.close_hosted_session("pane-d1-1", &snaps));
        assert_eq!(rt.pane_gui_state("pane-d1-1"), HostedPaneGuiState::Gone);
        assert!(rt.backend_entry_for_pane("pane-d1-1").is_none());

        drop(rt);
        host.request_shutdown();
    }

    #[test]
    fn backend_entry_and_pane_gui_state_fail_closed_when_host_disconnects() {
        let dir = tempfile::tempdir().unwrap();
        let paths = PtyHostPaths {
            control_dir: dir.path().join("ctrl"),
            runtime_dir: dir.path().join("rt"),
            terminal_dir: dir.path().join("term"),
        };
        let sha = "c".repeat(64);
        let host_id = HostId::parse("h-d1-crash").unwrap();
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

        let rt = HostedRuntime::new_enabled(
            paths,
            Some(PtyHostArtifact {
                source_path: PathBuf::from("/never-spawned"),
                sha256: sha,
                version: "1.2.0".into(),
            }),
            "4.0.0".into(),
        );
        let ledger = Arc::new(ParserCreditLedger::production());
        let snaps = crate::pty_tauri::hosted_snapshot::LiveAttachSnapshotStore::new();
        let params = HostedCreateParams {
            pane_id: "pane-d1-crash".into(),
            shell: "/bin/sh".into(),
            args: vec![],
            cwd: None,
            env: vec![],
            zdotdir_path: None,
            cols: 80,
            rows: 24,
            scrollback_enabled: true,
        };
        let gui_sid = match rt.try_create_or_attach_hosted(
            params,
            Arc::clone(&ledger),
            Arc::new(|_| Ok(())),
            &snaps,
        ) {
            HostedCreateOutcome::Attached(o) => o.gui_session_id,
            _ => panic!("expected fresh hosted create"),
        };
        assert_eq!(
            rt.pane_gui_state("pane-d1-crash"),
            HostedPaneGuiState::LiveGui(gui_sid)
        );
        assert!(rt.backend_entry_for_pane("pane-d1-crash").is_some());

        // Simulate abrupt host exit without CloseSession (HostConn flips alive=false while
        // HostedPaneState remains in core.inner.panes with p.alive=true).
        host.request_shutdown();
        assert!(
            wait_until(Duration::from_secs(5), || {
                rt.pane_gui_state("pane-d1-crash") == HostedPaneGuiState::Gone
            }),
            "pane_gui_state must fail closed to Gone once HostConn disconnects"
        );
        assert!(rt.backend_entry_for_pane("pane-d1-crash").is_none());
        assert!(rt.live_pane_ids().is_empty());
    }

    #[test]
    fn pty_state_hosted_plumbing_writer_input_scrollback_and_credit() {
        use crate::pty_tauri::{
            input_fd, input_receipt, make_writer_entry, set_scrollback_persistence,
            shell_output_ack, shell_output_reset, PtyEntry, PtySession, PtyState,
            ShellOutputAckArgs, ShellOutputAckRangeWire, ShellOutputResetArgs,
        };
        use std::sync::atomic::Ordering::SeqCst;
        use tauri::Manager;

        let dir = tempfile::tempdir().unwrap();
        let paths = PtyHostPaths {
            control_dir: dir.path().join("ctrl"),
            runtime_dir: dir.path().join("rt"),
            terminal_dir: dir.path().join("term"),
        };
        let sha = "b".repeat(64);
        let host_id = HostId::parse("h-d1-pty").unwrap();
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

        let rt = HostedRuntime::new_enabled(
            paths.clone(),
            Some(PtyHostArtifact {
                source_path: PathBuf::from("/never-spawned"),
                sha256: sha.clone(),
                version: "1.2.0".into(),
            }),
            "4.0.0".into(),
        );
        let state = PtyState::new(
            Default::default(),
            Default::default(),
            Default::default(),
            Default::default(),
        );
        state.install_hosted_runtime(rt);
        assert!(state.hosted_live_pane_ids().is_empty());

        let hosted = state.hosted();
        let events: Arc<Mutex<Vec<HostedUiEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let ev_cb = Arc::clone(&events);
        let params = HostedCreateParams {
            pane_id: "pane-d1-pty".into(),
            shell: "/bin/sh".into(),
            args: vec![],
            cwd: None,
            env: vec![],
            zdotdir_path: None,
            cols: 80,
            rows: 24,
            scrollback_enabled: true,
        };
        let out = match hosted.try_create_or_attach_hosted(
            params,
            Arc::clone(&state.parser_ledger),
            Arc::new(move |ev| {
                ev_cb.lock().unwrap().push(ev);
                Ok(())
            }),
            &state.live_snapshots,
        ) {
            HostedCreateOutcome::Attached(o) => o,
            _ => panic!("expected fresh hosted create"),
        };
        let fresh = out.fresh_entry.expect("fresh entry");
        let gui_sid = out.gui_session_id.clone();
        let hosted_sb_flag = Arc::clone(&fresh.scrollback_enabled);
        assert_eq!(state.hosted_live_pane_ids(), vec!["pane-d1-pty".to_owned()]);

        let entry = PtyEntry {
            launch: None,
            session: PtySession {
                id: gui_sid.clone(),
                master: fresh.master,
                writer: fresh.writer,
                alive: fresh.alive,
            },
            agy_display: fresh.agy_display,
            tab_id: Some("pane-d1-pty".into()),
            scrollback_enabled: Arc::clone(&fresh.scrollback_enabled),
            child: PlMutex::new(None),
            zdotdir: PlMutex::new(None),
            domain: fresh.domain,
            hosted_shell_pid: fresh.shell_pid,
            hosted_pane_id: Some("pane-d1-pty".into()),
            hosted_fg_fd: fresh.fg_fd,
        };
        let we = make_writer_entry(&entry).expect("hosted make_writer_entry");
        assert!(Arc::ptr_eq(&we.domain, &entry.domain));
        assert!(input_fd(&entry).is_some());
        state.terminal_writers.insert("pane-d1-pty".into(), we);
        state.sessions.lock().push(entry);

        // Add an in-process dummy entry to verify set_scrollback_persistence toggles BOTH paths.
        let local_sb = Arc::new(AtomicBool::new(true));
        let dummy_pair = portable_pty::native_pty_system()
            .openpty(portable_pty::PtySize::default())
            .unwrap();
        let dummy_writer = dummy_pair.master.take_writer().unwrap();
        state.sessions.lock().push(PtyEntry {
            launch: None,
            session: PtySession {
                id: "local-dummy".into(),
                master: dummy_pair.master,
                writer: Arc::new(PlMutex::new(dummy_writer)),
                alive: Arc::new(AtomicBool::new(true)),
            },
            agy_display: Arc::new(PlMutex::new(AgyDisplay::default())),
            tab_id: Some("local-tab".into()),
            scrollback_enabled: Arc::clone(&local_sb),
            child: PlMutex::new(None),
            zdotdir: PlMutex::new(None),
            domain: kaya_core::pty::PaneWriteDomain::new(),
            hosted_shell_pid: None,
            hosted_pane_id: None,
            hosted_fg_fd: None,
        });

        let receipt = input_receipt(&state, &gui_sid).expect("hosted input_receipt");
        assert_eq!(receipt.shell_pid, fresh.shell_pid);

        let app = tauri::test::mock_app();
        app.manage(state);
        let st = app.state::<PtyState>();

        let decoded_all = |start: usize| {
            use base64::Engine as _;
            let mut buf = Vec::new();
            for e in &events.lock().unwrap()[start..] {
                if e.kind == "stdout" {
                    if let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(&e.data) {
                        buf.extend_from_slice(&raw);
                    }
                }
            }
            String::from_utf8_lossy(&buf).into_owned()
        };

        // set_scrollback_persistence disables both local & hosted flags (and syncs host).
        set_scrollback_persistence(st.clone(), false).unwrap();
        assert!(!local_sb.load(SeqCst));
        assert!(!hosted_sb_flag.load(SeqCst));
        let log_path = paths.terminal_dir.join("pane-d1-pty.log");
        let len_disabled = std::fs::metadata(&log_path).map(|m| m.len()).unwrap_or(0);
        {
            let w = st.terminal_writers.handles("pane-d1-pty").unwrap().0;
            w.lock().write_all(b"echo NO_LOG_D1_12345\n").unwrap();
        }
        assert!(wait_until(Duration::from_secs(3), || {
            decoded_all(0).contains("NO_LOG_D1_12345")
        }));
        let len_after_disabled = std::fs::metadata(&log_path).map(|m| m.len()).unwrap_or(0);
        assert_eq!(len_disabled, len_after_disabled);

        // Re-enable scrollback persistence and verify writes resume logging.
        set_scrollback_persistence(st.clone(), true).unwrap();
        assert!(local_sb.load(SeqCst));
        assert!(hosted_sb_flag.load(SeqCst));
        {
            let w = st.terminal_writers.handles("pane-d1-pty").unwrap().0;
            w.lock().write_all(b"echo YES_LOG_D1_67890\n").unwrap();
        }
        assert!(wait_until(Duration::from_secs(3), || {
            std::fs::read_to_string(&log_path)
                .map(|s| s.contains("YES_LOG_D1_67890"))
                .unwrap_or(false)
        }));

        // shell_output_reset claims consumer & releases accumulated credit; then shell_output_ack
        // releases credit for a newly emitted frame — assert exact non-vacuous credit forwarding.
        let (f0, b0) = st.hosted().test_credit_enqueued_totals();
        let reset_res = shell_output_reset(
            st.clone(),
            ShellOutputResetArgs {
                session_id: gui_sid.clone(),
                consumer_id: "c1".into(),
            },
        )
        .unwrap();
        assert!(reset_res.reset_watermark.is_some());
        let (f1, b1) = st.hosted().test_credit_enqueued_totals();
        assert!(
            f1 > f0 && b1 > b0,
            "shell_output_reset must forward non-zero released credit to HostedRuntime"
        );
        // Repeat reset with 0 outstanding frames must forward nothing (0 delta).
        let _ = shell_output_reset(
            st.clone(),
            ShellOutputResetArgs {
                session_id: gui_sid.clone(),
                consumer_id: "c1".into(),
            },
        )
        .unwrap();
        assert_eq!(
            st.hosted().test_credit_enqueued_totals(),
            (f1, b1),
            "repeat reset with zero released credit must not enqueue FlowCredit"
        );

        let seen_before = events.lock().unwrap().len();
        {
            let w = st.terminal_writers.handles("pane-d1-pty").unwrap().0;
            w.lock().write_all(b"echo ACK_D1_55555\n").unwrap();
        }
        assert!(wait_until(Duration::from_secs(3), || {
            decoded_all(seen_before).contains("ACK_D1_55555")
        }));
        let (seq_str, raw_str) = events.lock().unwrap()[seen_before..]
            .iter()
            .find_map(|e| {
                (e.kind == "stdout")
                    .then(|| Some((e.seq.clone()?, e.raw_bytes.clone()?)))
                    .flatten()
            })
            .expect("post-reset stdout frame with seq + raw_bytes");
        let expected_raw_bytes: u64 = raw_str.parse().unwrap();
        let (f2, b2) = st.hosted().test_credit_enqueued_totals();
        shell_output_ack(
            st.clone(),
            ShellOutputAckArgs {
                session_id: gui_sid.clone(),
                consumer_id: "c1".into(),
                ranges: vec![ShellOutputAckRangeWire {
                    start_seq: seq_str.clone(),
                    end_seq: seq_str.clone(),
                    raw_bytes: raw_str.clone(),
                }],
            },
        )
        .unwrap();
        assert_eq!(
            st.hosted().test_credit_enqueued_totals(),
            (f2 + 1, b2 + expected_raw_bytes),
            "shell_output_ack must forward exact (1, raw_bytes) credit to HostedRuntime"
        );
        // Duplicate ack of the same range releases 0 credit and must enqueue nothing.
        shell_output_ack(
            st.clone(),
            ShellOutputAckArgs {
                session_id: gui_sid.clone(),
                consumer_id: "c1".into(),
                ranges: vec![ShellOutputAckRangeWire {
                    start_seq: seq_str.clone(),
                    end_seq: seq_str,
                    raw_bytes: raw_str,
                }],
            },
        )
        .unwrap();
        assert_eq!(
            st.hosted().test_credit_enqueued_totals(),
            (f2 + 1, b2 + expected_raw_bytes),
            "duplicate ack with zero released credit must not enqueue FlowCredit"
        );

        // Drop client FDs before detach; verify host process survives client disconnect.
        st.sessions.lock().clear();
        st.terminal_writers.remove("pane-d1-pty");
        st.detach_hosted_clients();
        assert!(st.hosted_live_pane_ids().is_empty());

        let rt2 = HostedRuntime::new_enabled(
            paths,
            Some(PtyHostArtifact {
                source_path: PathBuf::from("/never-spawned"),
                sha256: sha,
                version: "1.2.0".into(),
            }),
            "4.0.0".into(),
        );
        let catalog = kaya_core::agents::catalog::load_catalog_from(None);
        let survived = rt2.backend_attach_surviving_sessions(&catalog);
        assert_eq!(survived.len(), 1);
        assert_eq!(survived[0].pane_id, "pane-d1-pty");
        drop(survived);
        drop(rt2);
        host.request_shutdown();
    }
}
