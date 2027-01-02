#[cfg(unix)]
mod unix_tests {
    use super::super::{handle_host_event, on_agy_query_with};
    use crate::pty_host_client::conn::{write_manifest_atomic, ClientRegLock, DEFAULT_RPC_TIMEOUT};
    use crate::pty_host_client::manager::PtyHostPaths;
    use crate::pty_host_client::transport::{ensure_dir_0700, recv_frame_with_fd, send_frame};
    use crate::pty_host_client::{HostPtyMaster, PtyHostArtifact};
    use crate::pty_tauri::hosted::unix_rt::{
        make_hosted_writer, note_credit_released_with_hook, HostedPaneState,
    };
    use crate::pty_tauri::hosted::HostedRuntime;
    use crate::pty_tauri::hosted_scrollback::{
        lookup_hosted_scrollback, register_hosted_scrollback,
    };
    use crate::pty_tauri::hosted_ui::{HostedUiDispatcher, HostedUiEmitFn, HostedUiEvent};
    use kaya_core::agents::instance::InstanceIdentity;
    use kaya_core::pty::agy_status::{AgyDisplay, AgyOscFilter, AgyTurnStatus};
    use kaya_core::pty::parser_credit::{AckRange, CreditBudgets, ParserCreditLedger};
    use kaya_core::pty::{FgDetectFd, TerminalHistoryEntry};
    use kaya_pty_host::server::{HostServer, HostServerConfig};
    use kaya_pty_protocol::{
        socket_path_for, token_file_path, AgyWireQuery, AgyWireStatus, AgyWireTurnStatus,
        ControlRequest, ControlResponse, FrameKind, HostEvent, HostId, HostRecord, HostRole,
        HostSessionId, PaneId, RegistryManifest, ScrollbackOffset, PTY_HOST_PROTOCOL_VERSION,
    };
    use parking_lot::Mutex as PlMutex;
    use std::collections::VecDeque;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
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

    fn spawn_mock_host(
        paths: &PtyHostPaths,
        host_id: &HostId,
        sha: &str,
        detach_calls: Arc<AtomicUsize>,
        credit_calls: Arc<AtomicUsize>,
    ) -> std::thread::JoinHandle<()> {
        ensure_dir_0700(&paths.control_dir).unwrap();
        ensure_dir_0700(&paths.runtime_dir).unwrap();
        ensure_dir_0700(&paths.terminal_dir).unwrap();
        let tok_path = token_file_path(&paths.control_dir, host_id);
        std::fs::write(&tok_path, "a".repeat(64)).unwrap();
        std::fs::set_permissions(&tok_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let sock_path = socket_path_for(&paths.runtime_dir, host_id).unwrap();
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
        let hid_srv = host_id.clone();
        let sha_srv = sha.to_owned();
        std::thread::spawn(move || {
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
                        sessions: vec![],
                    },
                    ControlRequest::DetachUi { .. } => {
                        detach_calls.fetch_add(1, SeqCst);
                        ControlResponse::Ok
                    }
                    ControlRequest::FlowCredit { .. } => {
                        credit_calls.fetch_add(1, SeqCst);
                        ControlResponse::Ok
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
        })
    }

    #[test]
    fn event_router_handles_output_pre_ui_agy_status_query_off_lock_and_session_exited() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = PtyHostPaths {
            control_dir: tmp.path().join("ctrl-ev"),
            runtime_dir: tmp.path().join("rt-ev"),
            terminal_dir: tmp.path().join("term-ev"),
        };
        let sha = "c".repeat(64);
        let host_id = HostId::parse("h-ev").unwrap();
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
                sha256: sha,
                version: "1.2.0".into(),
            }),
            "4.0.0".into(),
        );
        let core = Arc::clone(rt.core.as_ref().unwrap());
        let weak_core = Arc::downgrade(&core);
        core.manager.connect_existing_and_ensure_primary().unwrap();
        let conn = core.manager.primary_conn().unwrap();
        let pane_id = PaneId::parse("pane-ev-live").unwrap();
        let (ack, master_fd) = conn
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
        let (hs, shell_pid) = match ack {
            ControlResponse::CreateSessionAck {
                host_session_id,
                shell_pid,
                ..
            } => (host_session_id, shell_pid),
            other => panic!("unexpected ack: {other:?}"),
        };
        let fg_fd = master_fd.map(|fd| FgDetectFd::from_owned_with_shell_pid(fd, shell_pid));
        assert!(fg_fd.as_ref().is_some_and(FgDetectFd::is_real_pty_fd));
        core.manager
            .register_pane(pane_id.clone(), host_id.clone(), hs.clone());

        let alive = Arc::new(AtomicBool::new(true));
        let history = Arc::new(std::sync::Mutex::new(TerminalHistoryEntry::new(
            Arc::clone(&alive),
        )));
        let agy = Arc::new(PlMutex::new(AgyDisplay::default()));
        let log_path = paths.terminal_dir.join("pane-ev-live.log");
        register_hosted_scrollback(
            log_path.clone(),
            "owner-ev".into(),
            pane_id.clone(),
            host_id.clone(),
            hs.clone(),
            Arc::clone(&core.manager),
        );
        let ledger = Arc::new(ParserCreditLedger::production());
        let agy_events: Arc<Mutex<Vec<HostedUiEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let ui_ev_cb = Arc::clone(&agy_events);
        let ui_emit: HostedUiEmitFn = Arc::new(move |ev| {
            // Background pty-host-ui-disp worker thread never acquires core.inner; keep it separate
            // from the synchronous try_lock check below so main-thread locks cannot race async emits.
            ui_ev_cb.lock().unwrap().push(ev);
            Ok(())
        });
        let core_for_emit = Arc::clone(&core);
        let agy_ev_cb = Arc::clone(&agy_events);
        let agy_emit: HostedUiEmitFn = Arc::new(move |ev| {
            // Deterministically prove synchronous agy_query emit_fn is NEVER invoked while holding core.inner!
            assert!(
                core_for_emit.inner.try_lock().is_some(),
                "emit_fn must execute off core.inner lock"
            );
            agy_ev_cb.lock().unwrap().push(ev);
            Ok(())
        });
        let init_ui = HostedUiDispatcher::spawn(
            "gui-ev-agy".into(),
            0,
            Arc::clone(&ledger),
            Arc::clone(&ui_emit),
        )
        .unwrap();
        let init_tok = Arc::new(PlMutex::new(true));
        {
            let mut g = core.inner.lock();
            g.session_to_pane
                .insert((host_id.clone(), hs.clone()), pane_id.clone());
            g.gui_to_pane.insert(
                "gui-ev-agy".into(),
                (
                    pane_id.clone(),
                    host_id.clone(),
                    hs.clone(),
                    Arc::clone(&init_tok),
                ),
            );
            g.boot_agents.insert("pane-ev-live".into(), "claude".into());
            g.panes.insert(
                pane_id.clone(),
                HostedPaneState {
                    pane_id: pane_id.clone(),
                    host_id: host_id.clone(),
                    host_session_id: hs.clone(),
                    log_path: log_path.clone(),
                    owner_id: "owner-ev".into(),
                    domain: kaya_core::pty::PaneWriteDomain::new(),
                    writer: Arc::new(PlMutex::new(Box::new(std::io::sink()))),
                    shell_pid,
                    alive: Arc::clone(&alive),
                    master: HostPtyMaster::new(80, 24),
                    agy_display: Arc::clone(&agy),
                    history_entry: Arc::clone(&history),
                    history_seq: Arc::new(PlMutex::new(0)),
                    fg_fd,
                    scrollback_enabled: Arc::new(AtomicBool::new(true)),
                    ui_rpc_lock: Arc::new(PlMutex::new(())),
                    ui_gen: 1,
                    attaching_ui: true,
                    pre_ui_buf: VecDeque::new(),
                    pre_ui_buf_bytes: 0,
                    pre_ui_overflowed: false,
                    ui: Some(init_ui),
                    ui_emit_fn: Some(agy_emit),
                    ui_credit_active: Some(init_tok),
                },
            );
        }

        // 1. OutputChunk during attaching_ui buffers into pre_ui_buf (deferring history
        //    ingestion until attach finishes so host_seq ordering is preserved), while
        //    normal chunks (attaching_ui == false) feed TerminalHistoryEntry off-lock.
        handle_host_event(
            &weak_core,
            host_id.clone(),
            HostEvent::OutputChunk {
                host_session_id: hs.clone(),
                host_seq: 10,
                data: b"PRE_UI_BUFFERED\r\n".to_vec(),
                offset: ScrollbackOffset::default(),
            },
        );
        assert!(
            !history
                .lock()
                .unwrap()
                .tail(4096)
                .0
                .contains("PRE_UI_BUFFERED"),
            "attaching_ui must defer history ingestion to preserve host_seq ordering"
        );
        {
            let mut g = core.inner.lock();
            let p = g.panes.get_mut(&pane_id).unwrap();
            assert_eq!(p.pre_ui_buf.len(), 1);
            assert_eq!(p.pre_ui_buf[0].0, 10);
            p.attaching_ui = false;
            p.pre_ui_buf.clear();
            p.pre_ui_buf_bytes = 0;
        }
        handle_host_event(
            &weak_core,
            host_id.clone(),
            HostEvent::OutputChunk {
                host_session_id: hs.clone(),
                host_seq: 11,
                data: b"LIVE_HISTORY_FED\r\n".to_vec(),
                offset: ScrollbackOffset::default(),
            },
        );
        assert!(history
            .lock()
            .unwrap()
            .tail(4096)
            .0
            .contains("LIVE_HISTORY_FED"));

        // 2. [B2] AgyStatus updates AgyDisplay off-lock and reconciles to Working!
        let owner = InstanceIdentity {
            pid: std::process::id() as i32,
            started_at: 12345,
        };
        handle_host_event(
            &weak_core,
            host_id.clone(),
            HostEvent::AgyStatus {
                host_session_id: hs.clone(),
                status: AgyWireStatus {
                    owner_pid: owner.pid,
                    owner_started_at: owner.started_at,
                    status: Some(AgyWireTurnStatus::Working),
                    host_seq: 10,
                    age_ms: 5,
                },
            },
        );
        let reconciled = agy
            .lock()
            .reconcile(Some(owner))
            .expect("AgyStatus must record and reconcile on AgyDisplay");
        assert_eq!(reconciled.owner, Some(owner));
        assert_eq!(reconciled.state, Some(AgyTurnStatus::Working));

        // 3. [B2] AgyQuery runs register_fn AND emit_fn off core.inner lock, emits exact
        //    AgyQueryIdentity, and leaves a claimable pending query on AgyDisplay!
        let core_for_reg = Arc::clone(&core);
        let reg_called = Arc::new(AtomicBool::new(false));
        let reg_flag = Arc::clone(&reg_called);
        on_agy_query_with(
            &core,
            &host_id,
            &hs,
            AgyWireQuery {
                query_id: "q-1".into(),
                candidate_pid: owner.pid,
                candidate_started_at: owner.started_at,
                candidate_exe: None,
                host_seq: 11,
                age_ms: 1,
            },
            move |agy_slot, q, fg| {
                assert!(
                    core_for_reg.inner.try_lock().is_some(),
                    "register_hosted_query must execute off core.inner lock"
                );
                assert!(
                    fg.is_real_pty_fd(),
                    "AgyQuery must receive real PTY FgDetectFd"
                );
                reg_flag.store(true, SeqCst);
                let mut filter = AgyOscFilter::default();
                let candidate_owner = InstanceIdentity {
                    pid: q.candidate_pid,
                    started_at: q.candidate_started_at,
                };
                let _ = filter.strip(b"\x1b]7501;?\x07", || Some(candidate_owner));
                let origin = filter
                    .take_query()
                    .expect("strip must capture query origin");
                agy_slot.lock().register_query(origin)
            },
        );
        assert!(reg_called.load(SeqCst));
        let emitted_q = agy_events
            .lock()
            .unwrap()
            .iter()
            .find(|e| e.kind == "agy_query")
            .cloned()
            .expect("AgyQuery must emit agy_query HostedUiEvent");
        assert_eq!(emitted_q.session_id, "gui-ev-agy");
        let q_id = emitted_q
            .agy_query
            .expect("agy_query event must carry AgyQueryIdentity");
        assert_eq!(q_id.generation, owner.generation());
        assert!(
            agy.lock().claim_query(&q_id).is_some(),
            "emitted AgyQueryIdentity must match claimable pending query on AgyDisplay"
        );

        // 4. [B4] Stale SessionExited for same pane_id with wrong host_id OR wrong host_session_id
        //    must NOT disturb the live replacement pane!
        let stale_hs = HostSessionId::parse("hs-stale-old").unwrap();
        let stale_host = HostId::parse("h-stale-old").unwrap();
        handle_host_event(
            &weak_core,
            host_id.clone(),
            HostEvent::SessionExited {
                host_session_id: stale_hs,
                pane_id: pane_id.clone(),
                exit_code: Some(0),
            },
        );
        handle_host_event(
            &weak_core,
            stale_host,
            HostEvent::SessionExited {
                host_session_id: hs.clone(),
                pane_id: pane_id.clone(),
                exit_code: Some(0),
            },
        );
        assert!(
            alive.load(SeqCst),
            "stale SessionExited must not kill live pane"
        );
        assert!(core.inner.lock().panes.contains_key(&pane_id));
        assert_eq!(
            core.inner
                .lock()
                .boot_agents
                .get("pane-ev-live")
                .map(String::as_str),
            Some("claude")
        );
        assert!(lookup_hosted_scrollback(&log_path, Some("owner-ev")).is_some());
        assert!(core.inner.lock().gui_to_pane.contains_key("gui-ev-agy"));
        assert!(!agy_events.lock().unwrap().iter().any(|e| e.kind == "eof"));

        // 5. Real shell exit emits matching SessionExited via live HostConn -> marks alive=false,
        //    retires scrollback, records exited_sessions, removes boot_agents, drains EOF.
        let writer = make_hosted_writer(
            &core.manager,
            host_id.clone(),
            hs.clone(),
            Arc::clone(&alive),
        );
        writer.lock().write_all(b"exit 0\n").unwrap();
        assert!(wait_until(Duration::from_secs(3), || {
            !alive.load(SeqCst) && agy_events.lock().unwrap().iter().any(|e| e.kind == "eof")
        }));
        assert!(lookup_hosted_scrollback(&log_path, Some("owner-ev")).is_none());
        assert!(core
            .inner
            .lock()
            .exited_sessions
            .contains(&(host_id.clone(), hs.clone())));
        assert!(!core.inner.lock().boot_agents.contains_key("pane-ev-live"));
        assert!(!rt.note_credit_released("gui-ev-agy", 1, 16));

        let mgr_shutdown = Arc::clone(&core.manager);
        drop(core);
        drop(rt);
        mgr_shutdown.connect_existing_and_ensure_primary().unwrap();
        let _ = mgr_shutdown.shutdown_all(1500);
        assert!(wait_until(Duration::from_secs(3), || host.is_finished()));
        host.join();
    }

    #[test]
    fn overflow_detach_deterministically_sends_once_for_current_gen_and_skips_superseded_gen() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = PtyHostPaths {
            control_dir: tmp.path().join("ctrl-gen"),
            runtime_dir: tmp.path().join("rt-gen"),
            terminal_dir: tmp.path().join("term-gen"),
        };
        let host_id = HostId::parse("h-gen").unwrap();
        let sha = "5".repeat(64);
        let detach_calls = Arc::new(AtomicUsize::new(0));
        let credit_calls = Arc::new(AtomicUsize::new(0));
        let srv = spawn_mock_host(
            &paths,
            &host_id,
            &sha,
            Arc::clone(&detach_calls),
            Arc::clone(&credit_calls),
        );

        let rt = HostedRuntime::new_enabled(
            paths.clone(),
            Some(PtyHostArtifact {
                source_path: PathBuf::from("/unused"),
                sha256: sha,
                version: "1.2.0".into(),
            }),
            "4.0.0".into(),
        );
        let core = Arc::clone(rt.core.as_ref().unwrap());
        let weak_core = Arc::downgrade(&core);
        core.manager.connect_existing_and_ensure_primary().unwrap();

        let pane_id = PaneId::parse("pane-gen").unwrap();
        let hs = HostSessionId::parse("hs-gen").unwrap();
        let rpc_lock = Arc::new(PlMutex::new(()));
        let alive = Arc::new(AtomicBool::new(true));
        let make_tiny_ui = |sid: &str| {
            let tiny_ledger = Arc::new(ParserCreditLedger::new(CreditBudgets {
                per_session_bytes: 16,
                per_session_frames: 1,
                global_bytes: 16,
                global_frames: 1,
            }));
            HostedUiDispatcher::spawn_with_bound(
                sid.into(),
                0,
                1,
                tiny_ledger,
                Arc::new(|_| Ok(())),
            )
            .unwrap()
        };
        let tok1 = Arc::new(PlMutex::new(true));
        {
            let mut g = core.inner.lock();
            g.session_to_pane
                .insert((host_id.clone(), hs.clone()), pane_id.clone());
            g.gui_to_pane.insert(
                "gui-gen-1".into(),
                (
                    pane_id.clone(),
                    host_id.clone(),
                    hs.clone(),
                    Arc::clone(&tok1),
                ),
            );
            g.panes.insert(
                pane_id.clone(),
                HostedPaneState {
                    pane_id: pane_id.clone(),
                    host_id: host_id.clone(),
                    host_session_id: hs.clone(),
                    log_path: paths.terminal_dir.join("pane-gen.log"),
                    owner_id: "owner-gen".into(),
                    domain: kaya_core::pty::PaneWriteDomain::new(),
                    writer: Arc::new(PlMutex::new(Box::new(std::io::sink()))),
                    shell_pid: None,
                    alive: Arc::clone(&alive),
                    master: HostPtyMaster::new(80, 24),
                    agy_display: Arc::new(PlMutex::new(AgyDisplay::default())),
                    history_entry: Arc::new(std::sync::Mutex::new(TerminalHistoryEntry::new(
                        alive,
                    ))),
                    history_seq: Arc::new(PlMutex::new(0)),
                    fg_fd: None,
                    scrollback_enabled: Arc::new(AtomicBool::new(true)),
                    ui_rpc_lock: Arc::clone(&rpc_lock),
                    ui_gen: 1,
                    attaching_ui: false,
                    pre_ui_buf: VecDeque::new(),
                    pre_ui_buf_bytes: 0,
                    pre_ui_overflowed: false,
                    ui: Some(make_tiny_ui("gui-gen-1")),
                    ui_emit_fn: None,
                    ui_credit_active: Some(tok1),
                },
            );
        }

        // Case A: unchanged ui_gen -> 0 RPCs while ui_rpc_lock held, then EXACTLY 1 DetachUi RPC!
        let rpc_guard = rpc_lock.lock();
        for seq in 1..=80u64 {
            handle_host_event(
                &weak_core,
                host_id.clone(),
                HostEvent::OutputChunk {
                    host_session_id: hs.clone(),
                    host_seq: seq,
                    data: vec![b'Z'; 32],
                    offset: ScrollbackOffset::default(),
                },
            );
            if core.inner.lock().panes.get(&pane_id).unwrap().ui.is_none() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(core.inner.lock().panes.get(&pane_id).unwrap().ui.is_none());
        assert_eq!(detach_calls.load(SeqCst), 0);
        assert_eq!(core.overflow_detach_done.load(SeqCst), 0);
        drop(rpc_guard);
        assert!(wait_until(Duration::from_secs(3), || {
            core.overflow_detach_done.load(SeqCst) == 1
        }));
        assert_eq!(
            detach_calls.load(SeqCst),
            1,
            "unchanged generation must dispatch exactly one DetachUi RPC"
        );

        // Case B: superseded ui_gen -> worker finishes (done == 2) and sends 0 additional RPCs!
        let tok2 = Arc::new(PlMutex::new(true));
        {
            let mut g = core.inner.lock();
            g.gui_to_pane.insert(
                "gui-gen-2".into(),
                (
                    pane_id.clone(),
                    host_id.clone(),
                    hs.clone(),
                    Arc::clone(&tok2),
                ),
            );
            let p = g.panes.get_mut(&pane_id).unwrap();
            p.ui = Some(make_tiny_ui("gui-gen-2"));
            p.ui_credit_active = Some(tok2);
        }
        let rpc_guard = rpc_lock.lock();
        for seq in 81..=160u64 {
            handle_host_event(
                &weak_core,
                host_id.clone(),
                HostEvent::OutputChunk {
                    host_session_id: hs.clone(),
                    host_seq: seq,
                    data: vec![b'Y'; 32],
                    offset: ScrollbackOffset::default(),
                },
            );
            if core.inner.lock().panes.get(&pane_id).unwrap().ui.is_none() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(core.inner.lock().panes.get(&pane_id).unwrap().ui.is_none());
        assert_eq!(core.overflow_detach_done.load(SeqCst), 1);
        core.inner.lock().panes.get_mut(&pane_id).unwrap().ui_gen += 1;
        drop(rpc_guard);
        assert!(wait_until(Duration::from_secs(3), || {
            core.overflow_detach_done.load(SeqCst) == 2
        }));
        assert_eq!(
            detach_calls.load(SeqCst),
            1,
            "superseded generation must NOT send a stale DetachUi RPC"
        );

        drop(core);
        drop(rt);
        let _ = srv.join();
    }

    #[test]
    fn late_ack_paused_before_token_lock_cannot_resurrect_cancelled_credits() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = PtyHostPaths {
            control_dir: tmp.path().join("ctrl-b1"),
            runtime_dir: tmp.path().join("rt-b1"),
            terminal_dir: tmp.path().join("term-b1"),
        };
        let host_id = HostId::parse("h-b1").unwrap();
        let sha = "6".repeat(64);
        let detach_calls = Arc::new(AtomicUsize::new(0));
        let credit_calls = Arc::new(AtomicUsize::new(0));
        let srv = spawn_mock_host(
            &paths,
            &host_id,
            &sha,
            Arc::clone(&detach_calls),
            Arc::clone(&credit_calls),
        );

        let rt = HostedRuntime::new_enabled(
            paths.clone(),
            Some(PtyHostArtifact {
                source_path: PathBuf::from("/unused"),
                sha256: sha,
                version: "1.2.0".into(),
            }),
            "4.0.0".into(),
        );
        let core = Arc::clone(rt.core.as_ref().unwrap());
        let weak_core = Arc::downgrade(&core);
        core.manager.connect_existing_and_ensure_primary().unwrap();

        let pane_id = PaneId::parse("pane-b1").unwrap();
        let hs = HostSessionId::parse("hs-b1").unwrap();
        let alive = Arc::new(AtomicBool::new(true));
        let tok = Arc::new(PlMutex::new(true));
        let ui = HostedUiDispatcher::spawn(
            "gui-b1".into(),
            0,
            Arc::new(ParserCreditLedger::production()),
            Arc::new(|_| Ok(())),
        )
        .unwrap();
        {
            let mut g = core.inner.lock();
            g.session_to_pane
                .insert((host_id.clone(), hs.clone()), pane_id.clone());
            g.gui_to_pane.insert(
                "gui-b1".into(),
                (
                    pane_id.clone(),
                    host_id.clone(),
                    hs.clone(),
                    Arc::clone(&tok),
                ),
            );
            g.panes.insert(
                pane_id.clone(),
                HostedPaneState {
                    pane_id: pane_id.clone(),
                    host_id: host_id.clone(),
                    host_session_id: hs.clone(),
                    log_path: paths.terminal_dir.join("pane-b1.log"),
                    owner_id: "owner-b1".into(),
                    domain: kaya_core::pty::PaneWriteDomain::new(),
                    writer: Arc::new(PlMutex::new(Box::new(std::io::sink()))),
                    shell_pid: None,
                    alive: Arc::clone(&alive),
                    master: HostPtyMaster::new(80, 24),
                    agy_display: Arc::new(PlMutex::new(AgyDisplay::default())),
                    history_entry: Arc::new(std::sync::Mutex::new(TerminalHistoryEntry::new(
                        alive,
                    ))),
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
                    ui_credit_active: Some(tok),
                },
            );
        }

        // Pause ACK thread AFTER resolving gui_to_pane and BEFORE locking token.
        let gate = Arc::new((Mutex::new((false, false)), Condvar::new()));
        struct Release(Arc<(Mutex<(bool, bool)>, Condvar)>);
        impl Drop for Release {
            fn drop(&mut self) {
                let mut st = self.0 .0.lock().unwrap_or_else(|e| e.into_inner());
                st.1 = true;
                self.0 .1.notify_all();
            }
        }
        let g_ack = Arc::clone(&gate);
        let c_ack = Arc::clone(&core);
        let ack_thread = std::thread::spawn(move || {
            note_credit_released_with_hook(&c_ack, "gui-b1", 4, 256, || {
                let mut st = g_ack.0.lock().unwrap_or_else(|e| e.into_inner());
                st.0 = true;
                g_ack.1.notify_all();
                let dl = Instant::now() + Duration::from_secs(5);
                while !st.1 {
                    let rem = dl.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        break;
                    }
                    st = g_ack
                        .1
                        .wait_timeout(st, rem)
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
                assert!(!rem.is_zero(), "ACK thread never paused at barrier");
                st = gate.1.wait_timeout(st, rem).unwrap().0;
            }
        }

        // Retire session via SessionExited (removes gui_to_pane, flips token=false, cancels credits).
        handle_host_event(
            &weak_core,
            host_id,
            HostEvent::SessionExited {
                host_session_id: hs,
                pane_id,
                exit_code: Some(0),
            },
        );

        // Release late ACK thread -> must return false and send ZERO FlowCredit RPCs!
        {
            let mut st = gate.0.lock().unwrap();
            st.1 = true;
            gate.1.notify_all();
        }
        assert!(
            !ack_thread.join().unwrap(),
            "late ACK must fail after attachment token was retired"
        );
        core.credit_sender.shutdown();
        assert_eq!(
            credit_calls.load(SeqCst),
            0,
            "late ACK must NOT resurrect cancelled FlowCredit RPCs"
        );

        drop(core);
        drop(rt);
        let _ = srv.join();
    }

    #[test]
    fn session_exited_parks_credit_blocked_tail_in_draining_until_ack_or_shutdown() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = PtyHostPaths {
            control_dir: tmp.path().join("ctrl-dr"),
            runtime_dir: tmp.path().join("rt-dr"),
            terminal_dir: tmp.path().join("term-dr"),
        };
        let rt = HostedRuntime::new_enabled(paths.clone(), None, "4.0.0".into());
        let core = Arc::clone(rt.core.as_ref().unwrap());
        let weak_core = Arc::downgrade(&core);
        let host_id = HostId::parse("h-dr").unwrap();

        let make_blocked_pane = |pane_name: &str, hs_name: &str, gui_sid: &str| {
            let ledger = Arc::new(ParserCreditLedger::new(CreditBudgets {
                per_session_bytes: 32,
                per_session_frames: 1,
                global_bytes: 64,
                global_frames: 2,
            }));
            let events: Arc<Mutex<Vec<HostedUiEvent>>> = Arc::new(Mutex::new(Vec::new()));
            let ev_cb = Arc::clone(&events);
            let ui = HostedUiDispatcher::spawn(
                gui_sid.into(),
                0,
                Arc::clone(&ledger),
                Arc::new(move |ev| {
                    ev_cb.lock().unwrap().push(ev);
                    Ok(())
                }),
            )
            .unwrap();
            let _ = ledger.reset(gui_sid, "c1");
            let pane_id = PaneId::parse(pane_name).unwrap();
            let hs = HostSessionId::parse(hs_name).unwrap();
            let alive = Arc::new(AtomicBool::new(true));
            let tok = Arc::new(PlMutex::new(true));
            // Push frame 1 (emits, consumes the sole frame budget) and frame 2 (blocks in reserve).
            assert!(ui.push_output(1, b"FRAME_ONE".to_vec()));
            assert!(wait_until(Duration::from_secs(3), || {
                events.lock().unwrap().iter().any(|e| e.kind == "stdout")
            }));
            assert!(ui.push_output(2, b"FRAME_TWO".to_vec()));
            assert!(
                ledger.wait_for_reserve_waits(1, Duration::from_secs(3)),
                "frame 2 must deterministically block inside ParserCreditLedger::reserve"
            );
            {
                let mut g = core.inner.lock();
                g.session_to_pane
                    .insert((host_id.clone(), hs.clone()), pane_id.clone());
                g.gui_to_pane.insert(
                    gui_sid.into(),
                    (
                        pane_id.clone(),
                        host_id.clone(),
                        hs.clone(),
                        Arc::clone(&tok),
                    ),
                );
                g.panes.insert(
                    pane_id.clone(),
                    HostedPaneState {
                        pane_id: pane_id.clone(),
                        host_id: host_id.clone(),
                        host_session_id: hs.clone(),
                        log_path: paths.terminal_dir.join(format!("{pane_name}.log")),
                        owner_id: format!("owner-{pane_name}"),
                        domain: kaya_core::pty::PaneWriteDomain::new(),
                        writer: Arc::new(PlMutex::new(Box::new(std::io::sink()))),
                        shell_pid: None,
                        alive: Arc::clone(&alive),
                        master: HostPtyMaster::new(80, 24),
                        agy_display: Arc::new(PlMutex::new(AgyDisplay::default())),
                        history_entry: Arc::new(std::sync::Mutex::new(TerminalHistoryEntry::new(
                            alive,
                        ))),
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
                        ui_credit_active: Some(tok),
                    },
                );
            }
            (pane_id, hs, ledger, events)
        };

        // Path 1: credit-blocked tail stays in `draining` after SessionExited until ACK releases credit.
        let (p1, hs1, ledger1, ev1) = make_blocked_pane("pane-dr-ack", "hs-dr-ack", "gui-dr-ack");
        handle_host_event(
            &weak_core,
            host_id.clone(),
            HostEvent::SessionExited {
                host_session_id: hs1,
                pane_id: p1,
                exit_code: Some(0),
            },
        );
        {
            let g = core.inner.lock();
            let h = g
                .draining
                .get("gui-dr-ack")
                .expect("blocked EOF dispatcher must stay parked in draining");
            assert!(!h.is_finished());
        }
        assert!(
            !ev1.lock().unwrap().iter().any(|e| e.kind == "eof"),
            "eof must wait until blocked tail frame is acknowledged"
        );
        // Acknowledge frame 1 -> frame 2 flushes -> eof emits -> drain finishes!
        let first = ev1.lock().unwrap()[0].clone();
        let seq1: u64 = first.seq.unwrap().parse().unwrap();
        let raw1: u64 = first.raw_bytes.unwrap().parse().unwrap();
        let receipt = ledger1
            .ack(
                "gui-dr-ack",
                "c1",
                &[AckRange {
                    start_seq: seq1,
                    end_seq: seq1,
                    raw_bytes: raw1,
                }],
            )
            .unwrap();
        assert_eq!(receipt.released_frames, 1);
        assert!(wait_until(Duration::from_secs(3), || {
            ev1.lock()
                .unwrap()
                .iter()
                .filter(|e| e.kind == "stdout")
                .count()
                == 2
                && ev1.lock().unwrap().iter().any(|e| e.kind == "eof")
        }));
        assert!(wait_until(Duration::from_secs(3), || {
            core.inner
                .lock()
                .draining
                .get("gui-dr-ack")
                .is_some_and(|h| h.is_finished())
        }));

        // Path 2: unacknowledged credit-blocked tail stays in draining and is cancelled cleanly on drop!
        let (p2, hs2, ledger2, ev2) =
            make_blocked_pane("pane-dr-cancel", "hs-dr-cancel", "gui-dr-cancel");
        handle_host_event(
            &weak_core,
            host_id,
            HostEvent::SessionExited {
                host_session_id: hs2,
                pane_id: p2,
                exit_code: Some(0),
            },
        );
        {
            let g = core.inner.lock();
            // Finished gui-dr-ack was pruned when second SessionExited arrived; gui-dr-cancel is parked!
            assert!(!g.draining.contains_key("gui-dr-ack"));
            let h2 = g
                .draining
                .get("gui-dr-cancel")
                .expect("second blocked dispatcher must be parked in draining");
            assert!(!h2.is_finished());
        }
        assert!(!ev2.lock().unwrap().iter().any(|e| e.kind == "eof"));
        assert_eq!(ledger2.snapshot().global_frames, 1);
        assert!(ledger2.snapshot().sessions.contains_key("gui-dr-cancel"));
        let weak_ev2 = Arc::downgrade(&ev2);
        drop(ev2);
        assert_eq!(
            weak_ev2.strong_count(),
            1,
            "blocked dispatcher thread must still be alive holding emit_fn closure"
        );

        // Dropping runtime cancels gui-dr-cancel, reclaims ledger credit, and terminates worker!
        drop(core);
        drop(rt);
        assert!(
            wait_until(Duration::from_secs(3), || weak_ev2.strong_count() == 0),
            "blocked dispatcher worker must unblock and terminate after teardown cancellation"
        );
        let snap2 = ledger2.snapshot();
        assert_eq!(snap2.global_frames, 0);
        assert_eq!(snap2.global_bytes, 0);
        assert!(!snap2.sessions.contains_key("gui-dr-cancel"));
    }

    #[test]
    fn b4_stopping_and_cleared_hosts_suppress_exited_tombstones_while_still_cleaning_pane() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = PtyHostPaths {
            control_dir: tmp.path().join("ctrl-b4ev"),
            runtime_dir: tmp.path().join("rt-b4ev"),
            terminal_dir: tmp.path().join("term-b4ev"),
        };
        let rt = HostedRuntime::new_enabled(paths.clone(), None, "4.0.0".into());
        let core = Arc::clone(rt.core.as_ref().unwrap());
        let weak_core = Arc::downgrade(&core);
        let hid_stop = HostId::parse("h-b4-stop").unwrap();
        let hid_clr = HostId::parse("h-b4-clr").unwrap();

        let seed_attaching = |hid: &HostId, pname: &str, hsname: &str| {
            let pid = PaneId::parse(pname).unwrap();
            let hs = HostSessionId::parse(hsname).unwrap();
            let alive = Arc::new(AtomicBool::new(true));
            let mut g = core.inner.lock();
            g.session_to_pane
                .insert((hid.clone(), hs.clone()), pid.clone());
            let mut pre = VecDeque::new();
            pre.push_back((1u64, b"pre-ui-tail".to_vec()));
            g.panes.insert(
                pid.clone(),
                HostedPaneState {
                    pane_id: pid.clone(),
                    host_id: hid.clone(),
                    host_session_id: hs.clone(),
                    log_path: paths.terminal_dir.join(format!("{pname}.log")),
                    owner_id: format!("owner-{pname}"),
                    domain: kaya_core::pty::PaneWriteDomain::new(),
                    writer: Arc::new(PlMutex::new(Box::new(std::io::sink()))),
                    shell_pid: None,
                    alive: Arc::clone(&alive),
                    master: HostPtyMaster::new(80, 24),
                    agy_display: Arc::new(PlMutex::new(AgyDisplay::default())),
                    history_entry: Arc::new(std::sync::Mutex::new(TerminalHistoryEntry::new(
                        Arc::clone(&alive),
                    ))),
                    history_seq: Arc::new(PlMutex::new(0)),
                    fg_fd: None,
                    scrollback_enabled: Arc::new(AtomicBool::new(true)),
                    ui_rpc_lock: Arc::new(PlMutex::new(())),
                    ui_gen: 1,
                    attaching_ui: true,
                    pre_ui_buf: pre,
                    pre_ui_buf_bytes: 11,
                    pre_ui_overflowed: false,
                    ui: None,
                    ui_emit_fn: None,
                    ui_credit_active: None,
                },
            );
            (pid, hs, alive)
        };

        // Case 1: shutdown_all_active == true suppresses on_output_chunk and exited_sessions/exited_pre_ui
        // while SessionExited still removes the pane and marks alive = false.
        let (p1, hs1, alive1) = seed_attaching(&hid_stop, "pane-b4-stop", "hs-b4-stop");
        core.inner.lock().shutdown_all_active = true;
        handle_host_event(
            &weak_core,
            hid_stop.clone(),
            HostEvent::OutputChunk {
                host_session_id: hs1.clone(),
                host_seq: 2,
                data: b"ignored".to_vec(),
                offset: ScrollbackOffset::default(),
            },
        );
        assert_eq!(
            core.inner.lock().panes.get(&p1).unwrap().pre_ui_buf.len(),
            1
        );
        handle_host_event(
            &weak_core,
            hid_stop.clone(),
            HostEvent::SessionExited {
                host_session_id: hs1.clone(),
                pane_id: p1.clone(),
                exit_code: Some(0),
            },
        );
        assert!(!alive1.load(SeqCst));
        assert!(!core.inner.lock().panes.contains_key(&p1));
        assert!(core.inner.lock().exited_sessions.is_empty());
        assert!(core.inner.lock().exited_pre_ui.is_empty());
        core.inner.lock().shutdown_all_active = false;

        // Case 2: cleared_hosts suppresses on_output_chunk and exited_sessions/exited_pre_ui!
        let (p2, hs2, alive2) = seed_attaching(&hid_clr, "pane-b4-clr", "hs-b4-clr");
        core.inner.lock().record_cleared_host(hid_clr.clone());
        handle_host_event(
            &weak_core,
            hid_clr.clone(),
            HostEvent::OutputChunk {
                host_session_id: hs2.clone(),
                host_seq: 2,
                data: b"ignored".to_vec(),
                offset: ScrollbackOffset::default(),
            },
        );
        assert_eq!(
            core.inner.lock().panes.get(&p2).unwrap().pre_ui_buf.len(),
            1
        );
        handle_host_event(
            &weak_core,
            hid_clr,
            HostEvent::SessionExited {
                host_session_id: hs2,
                pane_id: p2.clone(),
                exit_code: Some(0),
            },
        );
        assert!(!alive2.load(SeqCst));
        assert!(!core.inner.lock().panes.contains_key(&p2));
        assert!(core.inner.lock().exited_sessions.is_empty());
        assert!(core.inner.lock().exited_pre_ui.is_empty());
        drop((core, rt));
    }

    #[test]
    fn suspended_ui_handles_session_exited_eof_explicit_detach_and_close_cleanly() {
        use crate::pty_tauri::hosted::{
            HostedCloseMode, HostedCreateOutcome, HostedCreateParams, HostedPaneGuiState,
        };
        use crate::pty_tauri::hosted_snapshot::LiveAttachSnapshotStore;

        let tmp = tempfile::tempdir().unwrap();
        let paths = PtyHostPaths {
            control_dir: tmp.path().join("ctrl-supl"),
            runtime_dir: tmp.path().join("rt-supl"),
            terminal_dir: tmp.path().join("term-supl"),
        };
        let sha = "8".repeat(64);
        let host_id = HostId::parse("h-supl").unwrap();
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
            "1.2.0".into(),
        );
        let core = Arc::clone(rt.core.as_ref().unwrap());
        let weak_core = Arc::downgrade(&core);
        let ledger = Arc::new(ParserCreditLedger::new(CreditBudgets {
            per_session_bytes: 64 * 1024,
            per_session_frames: 1,
            global_bytes: 512 * 1024,
            global_frames: 16,
        }));
        let snaps = LiveAttachSnapshotStore::new();
        let events: Arc<Mutex<Vec<HostedUiEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let core_chk = Arc::clone(&core);
        let ev_cb = Arc::clone(&events);
        let emit: HostedUiEmitFn = Arc::new(move |ev| {
            if ev.kind == "eof" {
                // If on_session_exited held non-reentrant parking_lot::Mutex core.inner on this thread,
                // locking here would deadlock; blocking lock avoids racing background pty-host-ev chunks.
                drop(core_chk.inner.lock());
            }
            ev_cb.lock().unwrap().push(ev);
            Ok(())
        });

        let create_and_suspend = |name: &str| {
            let out = match rt.try_create_or_attach_hosted(
                HostedCreateParams {
                    pane_id: name.into(),
                    shell: "/bin/sh".into(),
                    args: vec![],
                    cwd: None,
                    env: vec![],
                    zdotdir_path: None,
                    cols: 80,
                    rows: 24,
                    scrollback_enabled: false,
                },
                Arc::clone(&ledger),
                Arc::clone(&emit),
                &snaps,
            ) {
                HostedCreateOutcome::Attached(o) => o,
                _ => panic!("create {name} failed"),
            };
            let sid = out.gui_session_id;
            let pid = PaneId::parse(name).unwrap();
            let hs = core
                .inner
                .lock()
                .panes
                .get(&pid)
                .unwrap()
                .host_session_id
                .clone();
            for seq in 100..400u64 {
                handle_host_event(
                    &weak_core,
                    host_id.clone(),
                    HostEvent::OutputChunk {
                        host_session_id: hs.clone(),
                        host_seq: seq,
                        data: vec![b'X'; 32 * 1024],
                        offset: ScrollbackOffset::default(),
                    },
                );
                if core.inner.lock().suspended_ui.contains_key(&pid) {
                    break;
                }
                if seq < 103 {
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
            assert!(core.inner.lock().suspended_ui.contains_key(&pid));
            assert_eq!(
                rt.pane_gui_state(name),
                HostedPaneGuiState::LiveGui(sid.clone()),
                "suspended pane must continue reporting LiveGui(gui_sid)"
            );
            let snap = ledger.snapshot();
            let sess = snap
                .sessions
                .get(&sid)
                .expect("suspended pane must preserve ledger session registration");
            assert_eq!(sess.outstanding_frames, 0);
            assert_eq!(sess.outstanding_bytes, 0);
            assert!(
                !events
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|e| e.session_id == sid && e.kind == "eof"),
                "overflow suspension must emit zero bogus eof"
            );
            (pid, hs, sid, out.fresh_entry.unwrap())
        };

        let (pa, hsa, sida, fa) = create_and_suspend("pane-susp-a");
        let (pb, hsb, sidb, fb) = create_and_suspend("pane-susp-b");
        let (pc, _hsc, sidc, fc) = create_and_suspend("pane-susp-c");
        let (pd, _hsd, sidd, fd) = create_and_suspend("pane-susp-d");
        assert_eq!(core.suspended_count.load(SeqCst), 4);

        // A: Real SessionExited while suspended -> emits eof off-lock and closes ledger session!
        handle_host_event(
            &weak_core,
            host_id.clone(),
            HostEvent::SessionExited {
                host_session_id: hsa,
                pane_id: pa.clone(),
                exit_code: Some(0),
            },
        );
        assert_eq!(core.suspended_count.load(SeqCst), 3);
        assert!(!core.inner.lock().suspended_ui.contains_key(&pa));
        assert!(!ledger.snapshot().sessions.contains_key(&sida));
        assert!(events
            .lock()
            .unwrap()
            .iter()
            .any(|e| e.session_id == sida && e.kind == "eof"));

        // B: Explicit detach_ui_by_gui_session_id while suspended -> LiveBackend, zero eof, ledger closed!
        assert_eq!(
            rt.detach_ui_by_gui_session_id(&sidb, &snaps).as_deref(),
            Some("pane-susp-b")
        );
        assert_eq!(core.suspended_count.load(SeqCst), 2);
        assert!(!core.inner.lock().suspended_ui.contains_key(&pb));
        assert!(!ledger.snapshot().sessions.contains_key(&sidb));
        assert_eq!(
            rt.pane_gui_state("pane-susp-b"),
            HostedPaneGuiState::LiveBackend
        );
        assert!(!events
            .lock()
            .unwrap()
            .iter()
            .any(|e| e.session_id == sidb && e.kind == "eof"));

        // [B1] Unactivated staged UI overflowing in finish_ui_install's unlocked sync_history
        // window MUST NOT leave a phantom SuspendedUiState or leak suspended_count/ledger!
        {
            use crate::pty_tauri::hosted_reattach::{
                finish_ui_install, reset_pre_ui, UiInstallArgs,
            };
            let (rpc_lock, handles, gen_b) = {
                let mut g = core.inner.lock();
                let p = g.panes.get_mut(&pb).unwrap();
                let _ = reset_pre_ui(p, true);
                (
                    Arc::clone(&p.ui_rpc_lock),
                    (
                        p.master.clone(),
                        Arc::clone(&p.history_entry),
                        Arc::clone(&p.history_seq),
                        Arc::clone(&p.agy_display),
                    ),
                    p.ui_gen,
                )
            };
            let hist_arc = Arc::clone(&handles.1);
            let hist_barrier = hist_arc.lock().unwrap();
            let staged_ui = HostedUiDispatcher::spawn_staged_with_bound(
                "gui-staged-phantom".into(),
                500,
                1,
                Arc::clone(&ledger),
                Arc::clone(&emit),
            )
            .unwrap();
            assert!(staged_ui.push_initial_bytes(b"FILL_SOLE_SLOT".to_vec()));
            let conn = core.manager.conn_for_host(&host_id).unwrap();
            let (c_inst, pb_inst, hid_inst, hsb_inst, em_inst) = (
                Arc::clone(&core),
                pb.clone(),
                host_id.clone(),
                hsb.clone(),
                Arc::clone(&emit),
            );
            let snaps_inst = LiveAttachSnapshotStore::new();
            let inst_jh = std::thread::spawn(move || {
                let _g = rpc_lock.lock();
                finish_ui_install(
                    &c_inst,
                    &snaps_inst,
                    UiInstallArgs {
                        pane_id: pb_inst,
                        host_id: hid_inst,
                        host_session_id: hsb_inst,
                        expected_gen: gen_b,
                        snapshot_seq: 500,
                        size: (80, 24),
                        reattached: true,
                        snap_bytes: b"SNAP".to_vec(),
                        vt_snap: b"SNAP".to_vec(),
                        agy_status: None,
                        handles,
                        fresh_entry: None,
                        previous_gui_session_id: None,
                        ui: staged_ui,
                        emit_fn: em_inst,
                        conn,
                    },
                )
            });
            assert!(wait_until(Duration::from_secs(3), || {
                let g = core.inner.lock();
                let p = g.panes.get(&pb).unwrap();
                !p.attaching_ui && p.ui.is_some()
            }));
            let (wk_ovf, hid_ovf, hsb_ovf) = (weak_core.clone(), host_id.clone(), hsb.clone());
            let ovf_jh = std::thread::spawn(move || {
                handle_host_event(
                    &wk_ovf,
                    hid_ovf,
                    HostEvent::OutputChunk {
                        host_session_id: hsb_ovf,
                        host_seq: 501,
                        data: b"OVERFLOW_STAGED\r\n".to_vec(),
                        offset: ScrollbackOffset::default(),
                    },
                );
            });
            assert!(wait_until(Duration::from_secs(3), || {
                core.inner.lock().panes.get(&pb).unwrap().ui.is_none()
            }));
            drop(hist_barrier);
            ovf_jh.join().unwrap();
            let inst_err = inst_jh
                .join()
                .unwrap()
                .err()
                .expect("staged overflow must fail");
            assert_eq!(inst_err, "pty_host_attach_superseded");
            assert!(!core.inner.lock().suspended_ui.contains_key(&pb));
            assert_eq!(core.suspended_count.load(SeqCst), 2);
            assert!(!ledger
                .snapshot()
                .sessions
                .contains_key("gui-staged-phantom"));
            assert_eq!(
                rt.pane_gui_state("pane-susp-b"),
                HostedPaneGuiState::LiveBackend
            );
        }

        // C: BackendOnly / GuiOrUnattached MUST refuse to kill a suspended LiveGui pane,
        //    while close_hosted_with_mode(GuiOnly) cleanly reaps it and closes ledger!
        assert!(!rt.close_hosted_with_mode(
            "pane-susp-c",
            HostedCloseMode::BackendOnly(None),
            &snaps
        ));
        assert!(!rt.close_hosted_with_mode(
            "pane-susp-c",
            HostedCloseMode::GuiOrUnattached,
            &snaps
        ));
        assert_eq!(
            rt.pane_gui_state("pane-susp-c"),
            HostedPaneGuiState::LiveGui(sidc.clone())
        );
        assert!(rt.close_hosted_with_mode(&sidc, HostedCloseMode::GuiOnly, &snaps));
        assert_eq!(core.suspended_count.load(SeqCst), 1);
        assert!(!core.inner.lock().suspended_ui.contains_key(&pc));
        assert!(!ledger.snapshot().sessions.contains_key(&sidc));
        assert_eq!(rt.pane_gui_state("pane-susp-c"), HostedPaneGuiState::Gone);

        // D: Manual try_reattach_existing on suspended pane reports previous_gui_session_id
        //    and closes old ledger entry!
        {
            use crate::pty_tauri::hosted_reattach::{try_reattach_existing, ReattachAttempt};
            let att = match try_reattach_existing(
                &core,
                &pd,
                (80, 24),
                None,
                Arc::clone(&ledger),
                Arc::clone(&emit),
                &snaps,
            ) {
                ReattachAttempt::Attached(a) => a,
                _ => panic!("reattach suspended pane-susp-d failed"),
            };
            assert_eq!(att.previous_gui_session_id.as_deref(), Some(sidd.as_str()));
            assert_ne!(att.gui_session_id, sidd);
            assert_eq!(core.suspended_count.load(SeqCst), 0);
            assert!(!core.inner.lock().suspended_ui.contains_key(&pd));
            assert!(!ledger.snapshot().sessions.contains_key(&sidd));
            assert_eq!(
                rt.pane_gui_state("pane-susp-d"),
                HostedPaneGuiState::LiveGui(att.gui_session_id)
            );
        }

        let mgr_shutdown = Arc::clone(&core.manager);
        drop((fa, fb, fc, fd, core, rt));
        mgr_shutdown.connect_existing_and_ensure_primary().unwrap();
        let _ = mgr_shutdown.shutdown_all(1500);
        host.join();
    }

    #[test]
    fn ui_overflow_suspends_preserving_ledger_seq_and_auto_heals_across_all_triggers() {
        use crate::pty_tauri::hosted::{
            HostedCreateOutcome, HostedCreateParams, HostedPaneGuiState,
        };
        use crate::pty_tauri::hosted_snapshot::LiveAttachSnapshotStore;
        use base64::Engine as _;

        let tmp = tempfile::tempdir().unwrap();
        let paths = PtyHostPaths {
            control_dir: tmp.path().join("ctrl-ovfh"),
            runtime_dir: tmp.path().join("rt-ovfh"),
            terminal_dir: tmp.path().join("term-ovfh"),
        };
        let sha = "7".repeat(64);
        let host_id = HostId::parse("h-ovfh").unwrap();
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
            "1.2.0".into(),
        );
        let core = Arc::clone(rt.core.as_ref().unwrap());
        let weak_core = Arc::downgrade(&core);
        let ledger = Arc::new(ParserCreditLedger::new(CreditBudgets {
            per_session_bytes: 64 * 1024,
            per_session_frames: 2,
            global_bytes: 256 * 1024,
            global_frames: 8,
        }));
        let snaps = LiveAttachSnapshotStore::new();
        let events: Arc<Mutex<Vec<HostedUiEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let ev_cb = Arc::clone(&events);
        let emit: HostedUiEmitFn = Arc::new(move |ev| {
            ev_cb.lock().unwrap().push(ev);
            Ok(())
        });

        let out = match rt.try_create_or_attach_hosted(
            HostedCreateParams {
                pane_id: "pane-ovf-heal".into(),
                shell: "/bin/sh".into(),
                args: vec![],
                cwd: None,
                env: vec![],
                zdotdir_path: None,
                cols: 80,
                rows: 24,
                scrollback_enabled: false,
            },
            Arc::clone(&ledger),
            emit,
            &snaps,
        ) {
            HostedCreateOutcome::Attached(o) => o,
            _ => panic!("create failed"),
        };
        let gui_sid = out.gui_session_id.clone();
        let fresh = out.fresh_entry.unwrap();
        let pane_id = PaneId::parse("pane-ovf-heal").unwrap();
        let hs = core
            .inner
            .lock()
            .panes
            .get(&pane_id)
            .unwrap()
            .host_session_id
            .clone();
        let _ = ledger.reset(&gui_sid, "c-live");

        let mut next_synth_seq = 100u64;
        let force_overflow = |next_seq: &mut u64, expected_det_count: usize| {
            let s0 = *next_seq;
            *next_seq += 1;
            handle_host_event(
                &weak_core,
                host_id.clone(),
                HostEvent::OutputChunk {
                    host_session_id: hs.clone(),
                    host_seq: s0,
                    data: b"SEED_FRAME\r\n".to_vec(),
                    offset: ScrollbackOffset::default(),
                },
            );
            assert!(wait_until(Duration::from_secs(3), || {
                events.lock().unwrap().iter().any(|e| e.seq.is_some())
            }));
            for i in 0..320u64 {
                let s = *next_seq;
                *next_seq += 1;
                handle_host_event(
                    &weak_core,
                    host_id.clone(),
                    HostEvent::OutputChunk {
                        host_session_id: hs.clone(),
                        host_seq: s,
                        data: vec![b'A'; 32 * 1024],
                        offset: ScrollbackOffset::default(),
                    },
                );
                if core.inner.lock().suspended_ui.contains_key(&pane_id) {
                    break;
                }
                if i < 4 {
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
            assert!(core.inner.lock().panes.get(&pane_id).unwrap().ui.is_none());
            assert!(core.inner.lock().suspended_ui.contains_key(&pane_id));
            assert!(wait_until(Duration::from_secs(3), || {
                core.overflow_detach_done.load(SeqCst) >= expected_det_count
            }));
        };

        // 1. Trigger ①: Passive notify_gui_consumer_ready honors 250ms cooldown (dual-state:
        //    <250ms holds off, >=250ms heals on SAME gui_sid with monotonic seq & valid ack!).
        force_overflow(&mut next_synth_seq, 1);
        let max_seq_before: u64 = events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| e.seq.as_deref()?.parse::<u64>().ok())
            .max()
            .unwrap_or(0);
        assert!(max_seq_before >= 1);
        assert_eq!(
            rt.pane_gui_state("pane-ovf-heal"),
            HostedPaneGuiState::LiveGui(gui_sid.clone())
        );
        let snap = ledger.snapshot();
        assert_eq!(snap.global_frames, 0);
        assert!(
            snap.sessions.contains_key(&gui_sid),
            "overflow suspension must preserve ledger session seq and consumer"
        );
        assert!(!events.lock().unwrap().iter().any(|e| e.kind == "eof"));

        // [B2] Trailing-edge debounce: call notify_gui_consumer_ready ONCE within the 250ms
        // cooldown window -> must hold off at 40ms (anti-thrash) AND automatically heal after
        // the cooldown expires WITHOUT requiring a 2nd notify_gui_consumer_ready call!
        events.lock().unwrap().clear();
        rt.notify_gui_consumer_ready(&gui_sid);
        std::thread::sleep(Duration::from_millis(40));
        assert!(
            core.inner.lock().suspended_ui.contains_key(&pane_id),
            "passive notify_gui_consumer_ready within 250ms cooldown must hold off thrashing"
        );
        assert!(
            wait_until(Duration::from_secs(3), || {
                let g = core.inner.lock();
                !g.suspended_ui.contains_key(&pane_id)
                    && g.panes.get(&pane_id).unwrap().ui.is_some()
            }),
            "single notify_gui_consumer_ready during cooldown must trailing-edge heal after 250ms"
        );
        assert!(wait_until(Duration::from_secs(3), || {
            events
                .lock()
                .unwrap()
                .iter()
                .any(|e| e.session_id == gui_sid && e.kind == "stdout")
        }));
        let post_heal_frames: Vec<(u64, u64)> = events
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e.session_id == gui_sid && e.kind == "stdout")
            .map(|e| {
                (
                    e.seq.as_ref().unwrap().parse::<u64>().unwrap(),
                    e.raw_bytes.as_ref().unwrap().parse::<u64>().unwrap(),
                )
            })
            .collect();
        assert!(
            post_heal_frames[0].0 > max_seq_before,
            "resumed dispatcher must preserve strictly monotonic seq on same gui_sid"
        );
        for (s, rb) in post_heal_frames {
            let rec = ledger
                .ack(
                    &gui_sid,
                    "c-live",
                    &[AckRange {
                        start_seq: s,
                        end_seq: s,
                        raw_bytes: rb,
                    }],
                )
                .expect("original consumer c-live must remain valid after suspension heal");
            assert_eq!(rec.released_frames, 1);
        }

        // 2. Trigger ②: Active WriteInput auto-heals immediately (<250ms) and delivers echo!
        force_overflow(&mut next_synth_seq, 2);
        events.lock().unwrap().clear();
        fresh
            .writer
            .lock()
            .write_all(b"echo HEALED_BY_WRITE_77\n")
            .unwrap();
        assert!(
            wait_until(Duration::from_secs(3), || {
                let pending: Vec<(u64, u64)> = events
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|e| e.session_id == gui_sid && e.kind == "stdout")
                    .filter_map(|e| {
                        Some((
                            e.seq.as_ref()?.parse().ok()?,
                            e.raw_bytes.as_ref()?.parse().ok()?,
                        ))
                    })
                    .collect();
                for (s, rb) in pending {
                    let _ = ledger.ack(
                        &gui_sid,
                        "c-live",
                        &[AckRange {
                            start_seq: s,
                            end_seq: s,
                            raw_bytes: rb,
                        }],
                    );
                }
                let decoded: String = events
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|e| e.session_id == gui_sid && e.kind == "stdout")
                    .filter_map(|e| {
                        base64::engine::general_purpose::STANDARD
                            .decode(&e.data)
                            .ok()
                    })
                    .map(|b| String::from_utf8_lossy(&b).into_owned())
                    .collect();
                decoded.contains("HEALED_BY_WRITE_77")
            }),
            "WriteInput after UI overflow must auto-reattach UI and deliver echo on same gui_sid"
        );

        // 3. Trigger ③: resize_hosted_pane auto-heals suspended UI before resizing!
        force_overflow(&mut next_synth_seq, 3);
        assert_eq!(rt.resize_hosted_pane(&gui_sid, 110, 35), Ok(true));
        assert!(
            !core.inner.lock().suspended_ui.contains_key(&pane_id)
                && core.inner.lock().panes.get(&pane_id).unwrap().ui.is_some()
        );
        let _ = ledger.reset(&gui_sid, "c-live");

        // 4. Trigger ④ & ⑤: Disconnected UDS + suspended UI healed by heal_on_window_focus!
        force_overflow(&mut next_synth_seq, 4);
        core.manager.conn_for_host(&host_id).unwrap().close_client();
        rt.heal_on_window_focus();
        assert!(
            wait_until(Duration::from_secs(3), || {
                let conn_up = core.manager.conn_for_host(&host_id).is_some();
                let g = core.inner.lock();
                conn_up
                    && !g.suspended_ui.contains_key(&pane_id)
                    && g.panes.get(&pane_id).unwrap().ui.is_some()
            }),
            "heal_on_window_focus must reconnect disconnected host and heal suspended UI"
        );
        let _ = ledger.reset(&gui_sid, "c-live");

        // 5. Re-overflow rollback during heal_suspended_pane (pre_ui_overflowed == true):
        //    must keep SuspendedUiState, refresh suspended_at, and NOT call close_session
        //    so subsequent heal preserves monotonic seq and consumer "c-live"!
        force_overflow(&mut next_synth_seq, 5);
        let hseq_arc = Arc::clone(&core.inner.lock().panes.get(&pane_id).unwrap().history_seq);
        let hseq_barrier = hseq_arc.lock();
        let (c_heal, pid_heal) = (Arc::clone(&core), pane_id.clone());
        let heal_jh = std::thread::spawn(move || {
            crate::pty_tauri::hosted::unix_rt::heal_suspended_pane(&c_heal, &pid_heal, false);
        });
        assert!(wait_until(Duration::from_secs(3), || {
            core.inner.lock().panes.get(&pane_id).unwrap().attaching_ui
        }));
        core.inner
            .lock()
            .panes
            .get_mut(&pane_id)
            .unwrap()
            .push_pre_ui(999_999, vec![b'O'; 512 * 1024 + 32]);
        drop(hseq_barrier);
        heal_jh.join().unwrap();
        assert!(
            core.inner.lock().suspended_ui.contains_key(&pane_id)
                && core.inner.lock().panes.get(&pane_id).unwrap().ui.is_none(),
            "heal encountering pre_ui_overflowed must roll back into suspended_ui"
        );
        assert!(
            ledger.snapshot().sessions.contains_key(&gui_sid),
            "re-overflow rollback must preserve ledger session without close_session"
        );
        events.lock().unwrap().clear();
        crate::pty_tauri::hosted::unix_rt::heal_suspended_pane(&core, &pane_id, false);
        assert!(
            !core.inner.lock().suspended_ui.contains_key(&pane_id)
                && core.inner.lock().panes.get(&pane_id).unwrap().ui.is_some()
        );
        assert!(wait_until(Duration::from_secs(3), || {
            events
                .lock()
                .unwrap()
                .iter()
                .any(|e| e.session_id == gui_sid && e.kind == "stdout")
        }));
        let (s_final, rb_final) = {
            let evs = events.lock().unwrap();
            let f = evs
                .iter()
                .find(|e| e.session_id == gui_sid && e.kind == "stdout")
                .unwrap();
            (
                f.seq.as_ref().unwrap().parse::<u64>().unwrap(),
                f.raw_bytes.as_ref().unwrap().parse::<u64>().unwrap(),
            )
        };
        assert!(s_final > max_seq_before);
        assert_eq!(
            ledger
                .ack(
                    &gui_sid,
                    "c-live",
                    &[AckRange {
                        start_seq: s_final,
                        end_seq: s_final,
                        raw_bytes: rb_final,
                    }],
                )
                .expect("consumer c-live must remain intact after re-overflow rollback")
                .released_frames,
            1
        );

        let mgr_shutdown = Arc::clone(&core.manager);
        drop((fresh, core, rt));
        mgr_shutdown.connect_existing_and_ensure_primary().unwrap();
        let _ = mgr_shutdown.shutdown_all(1500);
        host.join();
    }

    #[test]
    fn heal_on_window_focus_does_not_deadlock_when_dead_conn_event_worker_contends_for_inner_lock()
    {
        use crate::pty_tauri::hosted::{HostedCreateOutcome, HostedCreateParams};
        use crate::pty_tauri::hosted_snapshot::LiveAttachSnapshotStore;

        let tmp = tempfile::tempdir().unwrap();
        let paths = PtyHostPaths {
            control_dir: tmp.path().join("ctrl-focdl"),
            runtime_dir: tmp.path().join("rt-focdl"),
            terminal_dir: tmp.path().join("term-focdl"),
        };
        ensure_dir_0700(&paths.control_dir).unwrap();
        ensure_dir_0700(&paths.runtime_dir).unwrap();
        ensure_dir_0700(&paths.terminal_dir).unwrap();
        let sha = "4".repeat(64);
        let hid = HostId::parse("h-focdl").unwrap();
        let tok = token_file_path(&paths.control_dir, &hid);
        std::fs::write(&tok, "c".repeat(64)).unwrap();
        std::fs::set_permissions(&tok, std::fs::Permissions::from_mode(0o600)).unwrap();
        let sock = socket_path_for(&paths.runtime_dir, &hid).unwrap();
        let lis = UnixListener::bind(&sock).unwrap();
        lis.set_nonblocking(true).unwrap();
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
                        binary_sha256: sha.clone(),
                        pid,
                        started_at,
                        socket_path: sock.to_string_lossy().into_owned(),
                        token_file: tok.to_string_lossy().into_owned(),
                        role: HostRole::Primary,
                    }],
                },
            )
            .unwrap();
        }

        let (drop_tx, drop_rx) = std::sync::mpsc::channel::<()>();
        let stop_srv = Arc::new(AtomicBool::new(false));
        let (st_s, hid_s, sha_s) = (Arc::clone(&stop_srv), hid.clone(), sha.clone());
        let srv = std::thread::spawn(move || {
            let mut conn_idx = 0usize;
            let mut active_hs: Option<HostSessionId> = None;
            let dl = Instant::now() + Duration::from_secs(15);
            while !st_s.load(SeqCst) && Instant::now() < dl {
                let Ok((stream, _)) = lis.accept() else {
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                };
                conn_idx += 1;
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_millis(20)));
                while !st_s.load(SeqCst) {
                    if conn_idx == 1 && drop_rx.try_recv().is_ok() {
                        let ev = HostEvent::OutputChunk {
                            host_session_id: active_hs.clone().unwrap(),
                            host_seq: 1,
                            data: b"INFLIGHT_BEFORE_EOF\r\n".to_vec(),
                            offset: ScrollbackOffset::default(),
                        };
                        let _ = send_frame(
                            &stream,
                            FrameKind::HostEvent,
                            &serde_json::to_vec(&ev).unwrap(),
                        );
                        let _ = stream.shutdown(std::net::Shutdown::Both);
                        break;
                    }
                    let frame = match recv_frame_with_fd(&stream) {
                        Ok(Some(f)) => f,
                        Err(kaya_pty_protocol::HostErrorCode::Timeout) => continue,
                        _ => break,
                    };
                    let Ok(req) = serde_json::from_slice::<ControlRequest>(&frame.payload) else {
                        break;
                    };
                    match req {
                        ControlRequest::Hello { .. } => {
                            let sessions = active_hs
                                .iter()
                                .map(|hs| kaya_pty_protocol::SessionSummary {
                                    pane_id: PaneId::parse("pane-focdl").unwrap(),
                                    host_session_id: hs.clone(),
                                    shell_pid: Some(8888),
                                    alive: true,
                                    cols: 80,
                                    rows: 24,
                                    has_alt_screen: false,
                                })
                                .collect();
                            let r = ControlResponse::HelloAck {
                                protocol_version: PTY_HOST_PROTOCOL_VERSION,
                                host_id: hid_s.clone(),
                                binary_version: "1.2.0".into(),
                                binary_sha256: sha_s.clone(),
                                role: HostRole::Primary,
                                sessions,
                            };
                            if send_frame(
                                &stream,
                                FrameKind::ControlResp,
                                &serde_json::to_vec(&r).unwrap(),
                            )
                            .is_err()
                            {
                                break;
                            }
                        }
                        ControlRequest::CreateSession {
                            host_session_id, ..
                        } => {
                            let hs = host_session_id.unwrap();
                            active_hs = Some(hs.clone());
                            let r = ControlResponse::CreateSessionAck {
                                host_session_id: hs,
                                shell_pid: Some(8888),
                                offset: ScrollbackOffset::default(),
                            };
                            let _ = send_frame(
                                &stream,
                                FrameKind::ControlResp,
                                &serde_json::to_vec(&r).unwrap(),
                            );
                        }
                        ControlRequest::AttachUi {
                            host_session_id, ..
                        } => {
                            let r = ControlResponse::AttachUiAck {
                                host_session_id,
                                snapshot_seq: (conn_idx as u64) * 10,
                                primary_scrollback_tail: vec![],
                                vt_state_snapshot: format!("FOC_SNAP_{conn_idx}").into_bytes(),
                                agy_status: None,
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
                        _ => {
                            let _ = send_frame(
                                &stream,
                                FrameKind::ControlResp,
                                &serde_json::to_vec(&ControlResponse::Ok).unwrap(),
                            );
                        }
                    }
                }
            }
        });

        // Pause pty-host-cli-ev inside on_event UNTIL heal_on_window_focus() returns on main thread,
        // and THEN acquire core.inner.lock() via handle_host_event. If heal_on_window_focus() pruned
        // the dead Arc<HostConn> (triggering HostConn::drop -> join_workers) or held core.inner across
        // conn_for_host, heal_on_window_focus() would deadlock right here!
        let barrier = Arc::new((Mutex::new((false, false)), Condvar::new()));
        let b_ev = Arc::clone(&barrier);
        let rt = HostedRuntime::new_with_event_router(
            paths,
            Some(PtyHostArtifact {
                source_path: PathBuf::from("/unused"),
                sha256: sha,
                version: "1.2.0".into(),
            }),
            "1.2.0".into(),
            move |weak| {
                Arc::new(move |h, ev| {
                    if matches!(ev, HostEvent::OutputChunk { host_seq: 1, .. }) {
                        let mut st = b_ev.0.lock().unwrap();
                        st.0 = true;
                        b_ev.1.notify_all();
                        let dl = Instant::now() + Duration::from_secs(5);
                        while !st.1 {
                            let rem = dl.saturating_duration_since(Instant::now());
                            if rem.is_zero() {
                                break;
                            }
                            st = b_ev.1.wait_timeout(st, rem).unwrap().0;
                        }
                    }
                    handle_host_event(&weak, h, ev);
                })
            },
        );
        let core = Arc::clone(rt.core.as_ref().unwrap());
        let ledger = Arc::new(ParserCreditLedger::production());
        let snaps = LiveAttachSnapshotStore::new();
        let events: Arc<Mutex<Vec<HostedUiEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let ev_cb = Arc::clone(&events);
        let out = match rt.try_create_or_attach_hosted(
            HostedCreateParams {
                pane_id: "pane-focdl".into(),
                shell: "/bin/sh".into(),
                args: vec![],
                cwd: None,
                env: vec![],
                zdotdir_path: None,
                cols: 80,
                rows: 24,
                scrollback_enabled: false,
            },
            ledger,
            Arc::new(move |ev| {
                ev_cb.lock().unwrap().push(ev);
                Ok(())
            }),
            &snaps,
        ) {
            HostedCreateOutcome::Attached(o) => o,
            _ => panic!("create failed"),
        };
        let fresh = out.fresh_entry.unwrap();

        // Trigger server event + immediate UDS shutdown; wait until event worker enters callback
        // AND reader observes EOF (!has_live_conn) while PtyHostManager holds sole Arc<HostConn>.
        let _ = drop_tx.send(());
        assert!(wait_until(Duration::from_secs(3), || {
            barrier.0.lock().unwrap().0 && !core.manager.has_live_conn(&hid)
        }));

        // Main UI thread calls heal_on_window_focus() -> MUST return immediately without deadlocking!
        rt.heal_on_window_focus();
        {
            let mut st = barrier.0.lock().unwrap();
            st.1 = true;
            barrier.1.notify_all();
        }
        assert!(
            wait_until(Duration::from_secs(5), || {
                core.manager.has_live_conn(&hid) && core.reconnect_dial_count.load(SeqCst) >= 1
            }),
            "heal_on_window_focus must reconnect live host cleanly after dead conn worker drains"
        );

        drop((fresh, core, rt));
        stop_srv.store(true, SeqCst);
        let _ = srv.join();
    }
}
