#[cfg(unix)]
mod unix_tests {
    use super::super::{
        drain_pre_ui_into_ui, finish_ui_install, owner_key, push_initial_snapshot_chunks,
        reset_pre_ui, try_reattach_existing, try_reattach_existing_with_hooks, ReattachAttempt,
        UiInstallArgs,
    };
    use crate::pty_host_client::conn::{
        write_manifest_atomic, ClientRegLock, HostConn, DEFAULT_RPC_TIMEOUT,
    };
    use crate::pty_host_client::manager::{PtyHostManager, PtyHostPaths};
    use crate::pty_host_client::transport::{ensure_dir_0700, recv_frame_with_fd, send_frame};
    use crate::pty_host_client::{HostPtyMaster, PtyHostArtifact};
    use crate::pty_tauri::hosted::unix_rt::{HostedPaneState, HostedRuntimeCore};
    use crate::pty_tauri::hosted::HostedRuntime;
    use crate::pty_tauri::hosted_events::handle_host_event;
    use crate::pty_tauri::hosted_snapshot::LiveAttachSnapshotStore;
    use crate::pty_tauri::hosted_ui::{HostedUiDispatcher, HostedUiEmitFn, HostedUiEvent};
    use base64::Engine as _;
    use kaya_core::pty::agy_status::AgyDisplay;
    use kaya_core::pty::parser_credit::{CreditBudgets, ParserCreditLedger};
    use kaya_core::pty::TerminalHistoryEntry;
    use kaya_pty_host::server::{HostServer, HostServerConfig};
    use kaya_pty_protocol::{
        socket_path_for, token_file_path, ControlRequest, ControlResponse, FrameKind,
        HostErrorCode, HostEvent, HostId, HostRecord, HostRole, HostSessionId, PaneId,
        RegistryManifest, ScrollbackOffset, SessionSummary, PTY_HOST_PROTOCOL_VERSION,
    };
    use parking_lot::Mutex as PlMutex;
    use std::collections::VecDeque;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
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

    fn collector() -> (Arc<Mutex<Vec<HostedUiEvent>>>, HostedUiEmitFn) {
        let events = Arc::new(Mutex::new(Vec::<HostedUiEvent>::new()));
        let ev_c = Arc::clone(&events);
        let emit: HostedUiEmitFn = Arc::new(move |e| {
            ev_c.lock().unwrap().push(e);
            Ok(())
        });
        (events, emit)
    }

    fn stdout_chunks(events: &Arc<Mutex<Vec<HostedUiEvent>>>, sid: &str) -> Vec<String> {
        events
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e.session_id == sid && e.kind == "stdout")
            .filter_map(|e| {
                base64::engine::general_purpose::STANDARD
                    .decode(&e.data)
                    .ok()
            })
            .map(|b| String::from_utf8_lossy(&b).into_owned())
            .collect()
    }

    fn drain_snap(store: &LiveAttachSnapshotStore, snap_id: &str) -> String {
        let mut out = Vec::new();
        let mut off = 0;
        loop {
            let c = store.read_chunk(snap_id, off).unwrap();
            out.extend_from_slice(
                &base64::engine::general_purpose::STANDARD
                    .decode(&c.data)
                    .unwrap(),
            );
            if c.done {
                break;
            }
            off = c.next_offset;
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    fn spawn_mock_host(
        tmp: &tempfile::TempDir,
        tag: &str,
        host_id: &HostId,
        sha: &str,
        close_trigger: Option<std::sync::mpsc::Receiver<()>>,
        detach_count: Arc<AtomicUsize>,
    ) -> (PtyHostPaths, std::thread::JoinHandle<()>) {
        let paths = PtyHostPaths {
            control_dir: tmp.path().join(format!("ctrl-{tag}")),
            runtime_dir: tmp.path().join(format!("rt-{tag}")),
            terminal_dir: tmp.path().join(format!("term-{tag}")),
        };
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
        let (hid_s, sha_s) = (host_id.clone(), sha.to_owned());
        let handle = std::thread::spawn(move || {
            let Ok((stream, _)) = listener.accept() else {
                return;
            };
            while let Ok(Some(frame)) = recv_frame_with_fd(&stream) {
                let Ok(req) = serde_json::from_slice::<ControlRequest>(&frame.payload) else {
                    break;
                };
                match req {
                    ControlRequest::Hello { .. } => {
                        let resp = ControlResponse::HelloAck {
                            protocol_version: PTY_HOST_PROTOCOL_VERSION,
                            host_id: hid_s.clone(),
                            binary_version: "1.2.0".into(),
                            binary_sha256: sha_s.clone(),
                            role: HostRole::Primary,
                            sessions: vec![],
                        };
                        let _ = send_frame(
                            &stream,
                            FrameKind::ControlResp,
                            &serde_json::to_vec(&resp).unwrap(),
                        );
                        if let Some(ref rx) = close_trigger {
                            let _ = rx.recv_timeout(Duration::from_secs(5));
                            break;
                        }
                    }
                    ControlRequest::DetachUi { .. } => {
                        detach_count.fetch_add(1, SeqCst);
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
                    _ => {
                        let _ = send_frame(
                            &stream,
                            FrameKind::ControlResp,
                            &serde_json::to_vec(&ControlResponse::Ok).unwrap(),
                        );
                    }
                }
            }
        });
        (paths, handle)
    }

    fn insert_attaching_pane(
        core: &Arc<HostedRuntimeCore>,
        paths: &PtyHostPaths,
        pane_id: &PaneId,
        host_id: &HostId,
        hs: &HostSessionId,
        expected_gen: u64,
    ) -> (
        HostPtyMaster,
        Arc<std::sync::Mutex<TerminalHistoryEntry>>,
        Arc<PlMutex<u64>>,
        Arc<PlMutex<AgyDisplay>>,
    ) {
        let alive = Arc::new(AtomicBool::new(true));
        let master = HostPtyMaster::new(80, 24);
        let hist = Arc::new(std::sync::Mutex::new(TerminalHistoryEntry::new(
            Arc::clone(&alive),
        )));
        let hist_seq = Arc::new(PlMutex::new(0u64));
        let agy = Arc::new(PlMutex::new(AgyDisplay::default()));
        let mut g = core.inner.lock();
        g.session_to_pane
            .insert((host_id.clone(), hs.clone()), pane_id.clone());
        g.panes.insert(
            pane_id.clone(),
            HostedPaneState {
                pane_id: pane_id.clone(),
                host_id: host_id.clone(),
                host_session_id: hs.clone(),
                log_path: paths.terminal_dir.join(format!("{}.log", pane_id.as_str())),
                owner_id: format!("own-{}", hs.as_str()),
                domain: kaya_core::pty::PaneWriteDomain::new(),
                writer: Arc::new(PlMutex::new(Box::new(std::io::sink()))),
                shell_pid: Some(1234),
                alive,
                master: master.clone(),
                agy_display: Arc::clone(&agy),
                history_entry: Arc::clone(&hist),
                history_seq: Arc::clone(&hist_seq),
                fg_fd: None,
                scrollback_enabled: Arc::new(AtomicBool::new(true)),
                ui_rpc_lock: Arc::new(PlMutex::new(())),
                ui_gen: expected_gen,
                attaching_ui: true,
                pre_ui_buf: VecDeque::new(),
                pre_ui_buf_bytes: 0,
                pre_ui_overflowed: false,
                ui: None,
                ui_emit_fn: None,
                ui_credit_active: None,
            },
        );
        (master, hist, hist_seq, agy)
    }

    fn make_args(
        pane_id: &PaneId,
        host_id: &HostId,
        hs: &HostSessionId,
        expected_gen: u64,
        snapshot_seq: u64,
        snap_bytes: Vec<u8>,
        vt_snap: Vec<u8>,
        handles: (
            HostPtyMaster,
            Arc<std::sync::Mutex<TerminalHistoryEntry>>,
            Arc<PlMutex<u64>>,
            Arc<PlMutex<AgyDisplay>>,
        ),
        ui: HostedUiDispatcher,
        emit_fn: HostedUiEmitFn,
        conn: Arc<HostConn>,
    ) -> UiInstallArgs {
        UiInstallArgs {
            pane_id: pane_id.clone(),
            host_id: host_id.clone(),
            host_session_id: hs.clone(),
            expected_gen,
            snapshot_seq,
            size: (100, 30),
            reattached: true,
            snap_bytes,
            vt_snap,
            agy_status: None,
            handles,
            fresh_entry: None,
            previous_gui_session_id: None,
            ui,
            emit_fn,
            conn,
        }
    }

    #[test]
    fn b1_exited_during_attach_delivers_post_snapshot_stdout_once_before_eof_and_guards_overflow() {
        let tmp = tempfile::tempdir().unwrap();
        let sha = "1".repeat(64);
        let host_id = HostId::parse("h-b1").unwrap();
        let detach_cnt = Arc::new(AtomicUsize::new(0));
        let (paths, srv) =
            spawn_mock_host(&tmp, "b1", &host_id, &sha, None, Arc::clone(&detach_cnt));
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
        let weak = Arc::downgrade(&core);
        core.manager.connect_existing_and_ensure_primary().unwrap();
        let conn = core.manager.primary_conn().unwrap();
        let snaps = LiveAttachSnapshotStore::new();
        let ledger = Arc::new(ParserCreditLedger::default());

        // Case 1: post-snapshot chunk (seq=11) + duplicate (seq=10) followed by SessionExited.
        let pane = PaneId::parse("pane-b1-ok").unwrap();
        let hs = HostSessionId::parse("hs-b1-ok").unwrap();
        let handles = insert_attaching_pane(&core, &paths, &pane, &host_id, &hs, 1);
        handle_host_event(
            &weak,
            host_id.clone(),
            HostEvent::OutputChunk {
                host_session_id: hs.clone(),
                host_seq: 10,
                data: b"DUP_AT_SNAP_10".to_vec(),
                offset: ScrollbackOffset::default(),
            },
        );
        handle_host_event(
            &weak,
            host_id.clone(),
            HostEvent::OutputChunk {
                host_session_id: hs.clone(),
                host_seq: 11,
                data: b"FINAL_OUTPUT_11\r\n".to_vec(),
                offset: ScrollbackOffset::default(),
            },
        );
        handle_host_event(
            &weak,
            host_id.clone(),
            HostEvent::SessionExited {
                host_session_id: hs.clone(),
                pane_id: pane.clone(),
                exit_code: Some(0),
            },
        );

        let (evs, emit) = collector();
        let ui = HostedUiDispatcher::spawn_with_bound(
            "gui-b1-ok".into(),
            10,
            16,
            Arc::clone(&ledger),
            Arc::clone(&emit),
        )
        .unwrap();
        let hist = Arc::clone(&handles.1);
        let out = finish_ui_install(
            &core,
            &snaps,
            make_args(
                &pane,
                &host_id,
                &hs,
                1,
                10,
                b"SNAP_B1".to_vec(),
                b"\x1b[H\x1b[2JSNAP_B1".to_vec(),
                handles,
                ui,
                emit,
                Arc::clone(&conn),
            ),
        )
        .expect("ExitedDuringAttach must succeed and drain tail before EOF");
        assert!(!core
            .inner
            .lock()
            .gui_to_pane
            .contains_key(&out.gui_session_id));
        assert_eq!(
            drain_snap(&snaps, out.live_snapshot_id.as_deref().unwrap()),
            "SNAP_B1"
        );
        assert!(wait_until(Duration::from_secs(3), || {
            evs.lock()
                .unwrap()
                .iter()
                .any(|e| e.session_id == "gui-b1-ok" && e.kind == "eof")
        }));
        let all = evs.lock().unwrap();
        let eof_pos = all
            .iter()
            .position(|e| e.session_id == "gui-b1-ok" && e.kind == "eof")
            .unwrap();
        let stdout_before_eof: Vec<String> = all[..eof_pos]
            .iter()
            .filter(|e| e.session_id == "gui-b1-ok" && e.kind == "stdout")
            .map(|e| {
                String::from_utf8_lossy(
                    &base64::engine::general_purpose::STANDARD
                        .decode(&e.data)
                        .unwrap(),
                )
                .into_owned()
            })
            .collect();
        let joined = stdout_before_eof.concat();
        assert_eq!(
            joined.matches("FINAL_OUTPUT_11").count(),
            1,
            "buffered post-snapshot output must be delivered exactly once before EOF: {joined:?}"
        );
        assert!(!joined.contains("DUP_AT_SNAP_10"));
        assert!(hist
            .lock()
            .unwrap()
            .tail(4096)
            .0
            .contains("FINAL_OUTPUT_11"));

        // Case 2: overflowed pre_ui_buf before SessionExited returns DrainOverflow & no eof.
        let pane2 = PaneId::parse("pane-b1-ovf").unwrap();
        let hs2 = HostSessionId::parse("hs-b1-ovf").unwrap();
        let handles2 = insert_attaching_pane(&core, &paths, &pane2, &host_id, &hs2, 1);
        core.inner
            .lock()
            .panes
            .get_mut(&pane2)
            .unwrap()
            .pre_ui_overflowed = true;
        handle_host_event(
            &weak,
            host_id.clone(),
            HostEvent::SessionExited {
                host_session_id: hs2.clone(),
                pane_id: pane2.clone(),
                exit_code: Some(1),
            },
        );
        let (evs2, emit2) = collector();
        let ui2 = HostedUiDispatcher::spawn_with_bound(
            "gui-b1-ovf".into(),
            10,
            8,
            Arc::clone(&ledger),
            Arc::clone(&emit2),
        )
        .unwrap();
        let err = finish_ui_install(
            &core,
            &snaps,
            make_args(
                &pane2,
                &host_id,
                &hs2,
                1,
                10,
                b"SNAP_OVF".to_vec(),
                b"SNAP_OVF".to_vec(),
                handles2,
                ui2,
                emit2,
                conn,
            ),
        )
        .err()
        .unwrap();
        assert_eq!(err, "pty_host_ui_drain_overflow");
        assert_eq!(snaps.len(), 0);
        std::thread::sleep(Duration::from_millis(40));
        assert!(!evs2.lock().unwrap().iter().any(|e| e.kind == "eof"));

        drop((core, rt));
        let _ = srv.join();
    }

    #[test]
    fn b2_and_b6_ordered_history_sync_both_transitions_and_empty_vt_recovery() {
        let tmp = tempfile::tempdir().unwrap();
        let sha = "2".repeat(64);
        let host_id = HostId::parse("h-b2").unwrap();
        let (paths, srv) = spawn_mock_host(
            &tmp,
            "b2",
            &host_id,
            &sha,
            None,
            Arc::new(AtomicUsize::new(0)),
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
        let weak = Arc::downgrade(&core);
        core.manager.connect_existing_and_ensure_primary().unwrap();
        let conn = core.manager.primary_conn().unwrap();
        let snaps = LiveAttachSnapshotStore::new();
        let ledger = Arc::new(ParserCreditLedger::default());

        // [B2] Direction 1: Primary snapshot @ seq 10, post-snapshot alt-screen entry @ seq 11
        // arrives BEFORE finish_ui_install -> history MUST remain in alt-screen, TUI never in tail().
        let p1 = PaneId::parse("pane-b2-enter").unwrap();
        let hs1 = HostSessionId::parse("hs-b2-enter").unwrap();
        let h1 = insert_attaching_pane(&core, &paths, &p1, &host_id, &hs1, 1);
        let hist1 = Arc::clone(&h1.1);
        handle_host_event(
            &weak,
            host_id.clone(),
            HostEvent::OutputChunk {
                host_session_id: hs1.clone(),
                host_seq: 11,
                data: b"\x1b[?1049h\x1b[2J\x1b[1;1HPOST_ALT_11\r\n".to_vec(),
                offset: ScrollbackOffset::default(),
            },
        );
        assert!(
            !hist1.lock().unwrap().in_alt_screen(),
            "during attaching_ui, seq 11 must be deferred until snapshot_seq 10 syncs"
        );
        let (_, emit1) = collector();
        let ui1 = HostedUiDispatcher::spawn(
            "gui-b2-1".into(),
            10,
            Arc::clone(&ledger),
            Arc::clone(&emit1),
        )
        .unwrap();
        finish_ui_install(
            &core,
            &snaps,
            make_args(
                &p1,
                &host_id,
                &hs1,
                1,
                10,
                b"PRIM_10".to_vec(),
                b"\x1b[H\x1b[2JPRIM_10".to_vec(),
                h1,
                ui1,
                emit1,
                Arc::clone(&conn),
            ),
        )
        .unwrap();
        // Subsequent TUI output @ seq 12 and stale seq 9 must both obey host_seq ordering.
        handle_host_event(
            &weak,
            host_id.clone(),
            HostEvent::OutputChunk {
                host_session_id: hs1.clone(),
                host_seq: 12,
                data: b"TUI_LINE_12\r\n".to_vec(),
                offset: ScrollbackOffset::default(),
            },
        );
        handle_host_event(
            &weak,
            host_id.clone(),
            HostEvent::OutputChunk {
                host_session_id: hs1,
                host_seq: 9,
                data: b"\x1b[?1049lSTALE_9\r\n".to_vec(),
                offset: ScrollbackOffset::default(),
            },
        );
        {
            let h = hist1.lock().unwrap();
            assert!(
                h.in_alt_screen(),
                "post-snapshot seq 11 alt-screen must survive seq 10 primary snap"
            );
            let txt = h.screen_snapshot().unwrap().text;
            assert!(txt.contains("POST_ALT_11") && txt.contains("TUI_LINE_12"));
            let tail = h.tail(4096).0;
            assert!(
                !tail.contains("POST_ALT_11")
                    && !tail.contains("TUI_LINE_12")
                    && !tail.contains("STALE_9")
            );
        }

        // [B2] Direction 2: Alt-screen snapshot @ seq 10, post-snapshot alt-screen exit @ seq 11
        // arrives BEFORE finish_ui_install -> history MUST end in primary screen with seq 11 in tail().
        let p2 = PaneId::parse("pane-b2-leave").unwrap();
        let hs2 = HostSessionId::parse("hs-b2-leave").unwrap();
        let h2 = insert_attaching_pane(&core, &paths, &p2, &host_id, &hs2, 1);
        let hist2 = Arc::clone(&h2.1);
        handle_host_event(
            &weak,
            host_id.clone(),
            HostEvent::OutputChunk {
                host_session_id: hs2.clone(),
                host_seq: 11,
                data: b"\x1b[?1049l\r\nBACK_TO_PRIM_11\r\n".to_vec(),
                offset: ScrollbackOffset::default(),
            },
        );
        let (_, emit2) = collector();
        let ui2 = HostedUiDispatcher::spawn(
            "gui-b2-2".into(),
            10,
            Arc::clone(&ledger),
            Arc::clone(&emit2),
        )
        .unwrap();
        finish_ui_install(
            &core,
            &snaps,
            make_args(
                &p2,
                &host_id,
                &hs2,
                1,
                10,
                b"\x1b[?1049hALT_10".to_vec(),
                b"\x1b[?1049h\x1b[2J\x1b[1;1HALT_10".to_vec(),
                h2,
                ui2,
                emit2,
                Arc::clone(&conn),
            ),
        )
        .unwrap();
        {
            let h = hist2.lock().unwrap();
            assert!(
                !h.in_alt_screen(),
                "post-snapshot seq 11 alt-screen exit must win over seq 10 alt snap"
            );
            assert!(h.screen_snapshot().is_none());
            let tail = h.tail(4096).0;
            assert!(tail.contains("BACK_TO_PRIM_11") && !tail.contains("ALT_10"));
        }

        // [B6] Empty VT recovery snapshot exits stale alt-screen so subsequent primary output enters tail().
        let p3 = PaneId::parse("pane-b6-empty").unwrap();
        let hs3 = HostSessionId::parse("hs-b6-empty").unwrap();
        let h3 = insert_attaching_pane(&core, &paths, &p3, &host_id, &hs3, 1);
        let hist3 = Arc::clone(&h3.1);
        let _ = hist3.lock().unwrap().feed(b"\x1b[?1049hSTALE_TUI");
        assert!(hist3.lock().unwrap().in_alt_screen());
        let (_, emit3) = collector();
        let ui3 =
            HostedUiDispatcher::spawn("gui-b6".into(), 10, Arc::clone(&ledger), Arc::clone(&emit3))
                .unwrap();
        finish_ui_install(
            &core,
            &snaps,
            make_args(
                &p3,
                &host_id,
                &hs3,
                1,
                10,
                Vec::new(),
                Vec::new(),
                h3,
                ui3,
                emit3,
                conn,
            ),
        )
        .unwrap();
        assert!(
            !hist3.lock().unwrap().in_alt_screen(),
            "empty VT recovery snap must clear stale alt-screen"
        );
        handle_host_event(
            &weak,
            host_id,
            HostEvent::OutputChunk {
                host_session_id: hs3,
                host_seq: 11,
                data: b"AFTER_EMPTY_RECOVERY\r\n".to_vec(),
                offset: ScrollbackOffset::default(),
            },
        );
        assert!(hist3
            .lock()
            .unwrap()
            .tail(4096)
            .0
            .contains("AFTER_EMPTY_RECOVERY"));

        drop((core, rt));
        let _ = srv.join();
    }

    #[test]
    fn b3_b4_ownership_snapshots_disconnected_commit_overflow_capacity_and_chunks() {
        let tmp = tempfile::tempdir().unwrap();
        let sha = "3".repeat(64);
        let hid_live = HostId::parse("h-b3live").unwrap();
        let detach_cnt = Arc::new(AtomicUsize::new(0));
        let (paths_live, srv_live) =
            spawn_mock_host(&tmp, "b3l", &hid_live, &sha, None, Arc::clone(&detach_cnt));
        let rt_live = HostedRuntime::new_enabled(
            paths_live.clone(),
            Some(PtyHostArtifact {
                source_path: PathBuf::from("/unused"),
                sha256: sha.clone(),
                version: "1.2.0".into(),
            }),
            "4.0.0".into(),
        );
        let core = Arc::clone(rt_live.core.as_ref().unwrap());
        let weak = Arc::downgrade(&core);
        core.manager.connect_existing_and_ensure_primary().unwrap();
        let conn_live = core.manager.primary_conn().unwrap();
        let snaps = LiveAttachSnapshotStore::new();
        let ledger = Arc::new(ParserCreditLedger::default());

        // [B3] Gen 1 suspended while Gen 1 exits and Gen 2 replaces pane_id & publishes S2.
        let pane = PaneId::parse("pane-b3-gen").unwrap();
        let hs1 = HostSessionId::parse("hs-b3-gen1").unwrap();
        let hs2 = HostSessionId::parse("hs-b3-gen2").unwrap();
        let h_gen1 = insert_attaching_pane(&core, &paths_live, &pane, &hid_live, &hs1, 1);
        handle_host_event(
            &weak,
            hid_live.clone(),
            HostEvent::SessionExited {
                host_session_id: hs1.clone(),
                pane_id: pane.clone(),
                exit_code: Some(0),
            },
        );
        let h_gen2 = insert_attaching_pane(&core, &paths_live, &pane, &hid_live, &hs2, 1);
        let (_, emit2) = collector();
        let ui2 = HostedUiDispatcher::spawn(
            "gui-gen2".into(),
            5,
            Arc::clone(&ledger),
            Arc::clone(&emit2),
        )
        .unwrap();
        let out2 = finish_ui_install(
            &core,
            &snaps,
            make_args(
                &pane,
                &hid_live,
                &hs2,
                1,
                5,
                b"GEN2_SNAP_VALID".to_vec(),
                b"GEN2_SNAP_VALID".to_vec(),
                h_gen2,
                ui2,
                emit2,
                Arc::clone(&conn_live),
            ),
        )
        .unwrap();
        let s2_id = out2.live_snapshot_id.unwrap();

        // Stale Gen 1 resumes into finish_ui_install -> Superseded, and S2 stays readable!
        let (ev1, emit1) = collector();
        let ui1 = HostedUiDispatcher::spawn(
            "gui-gen1".into(),
            5,
            Arc::clone(&ledger),
            Arc::clone(&emit1),
        )
        .unwrap();
        let err = finish_ui_install(
            &core,
            &snaps,
            make_args(
                &pane,
                &hid_live,
                &hs1,
                1,
                5,
                b"GEN1_STALE_SNAP".to_vec(),
                b"GEN1_STALE_SNAP".to_vec(),
                h_gen1,
                ui1,
                emit1,
                Arc::clone(&conn_live),
            ),
        )
        .err()
        .unwrap();
        assert_eq!(err, "pty_host_attach_superseded");
        // Owner-scoped cleanup for Gen 1 also must NOT touch Gen 2's S2!
        snaps.discard_for_owner(pane.as_str(), &owner_key(&hid_live, &hs1));
        assert_eq!(drain_snap(&snaps, &s2_id), "GEN2_SNAP_VALID");
        assert!(!ev1.lock().unwrap().iter().any(|e| e.kind == "eof"));

        // Double-exit [B3]: Gen 2 publishes S2_b then exits; stale Gen 1 finishes into ExitedDuringAttach
        // with replace_others=false -> S2_b MUST STILL remain readable!
        let s2_b = snaps
            .insert_owned(
                pane.as_str().into(),
                owner_key(&hid_live, &hs2),
                b"GEN2_EXITED_SNAP".to_vec(),
                true,
            )
            .unwrap()
            .unwrap();
        handle_host_event(
            &weak,
            hid_live.clone(),
            HostEvent::SessionExited {
                host_session_id: hs2,
                pane_id: pane.clone(),
                exit_code: Some(0),
            },
        );
        let h_gen1b = (
            HostPtyMaster::new(80, 24),
            Arc::new(std::sync::Mutex::new(TerminalHistoryEntry::new(Arc::new(
                AtomicBool::new(false),
            )))),
            Arc::new(PlMutex::new(0)),
            Arc::new(PlMutex::new(AgyDisplay::default())),
        );
        let (_, emit1b) = collector();
        let ui1b = HostedUiDispatcher::spawn(
            "gui-gen1b".into(),
            5,
            Arc::clone(&ledger),
            Arc::clone(&emit1b),
        )
        .unwrap();
        let out1b = finish_ui_install(
            &core,
            &snaps,
            make_args(
                &pane,
                &hid_live,
                &hs1,
                1,
                5,
                b"GEN1_EXITED_SNAP".to_vec(),
                b"GEN1_EXITED_SNAP".to_vec(),
                h_gen1b,
                ui1b,
                emit1b,
                Arc::clone(&conn_live),
            ),
        )
        .unwrap();
        assert_eq!(drain_snap(&snaps, &s2_b), "GEN2_EXITED_SNAP");
        assert_eq!(
            drain_snap(&snaps, out1b.live_snapshot_id.as_deref().unwrap()),
            "GEN1_EXITED_SNAP"
        );

        // Snapshot capacity failure & bounded channel saturation both roll back + send DetachUi!
        let tiny_snaps =
            LiveAttachSnapshotStore::with_limits(1, 1024, Duration::from_secs(60), 256);
        tiny_snaps.insert("other".into(), b"FULL".to_vec()).unwrap();
        let p_cap = PaneId::parse("pane-cap").unwrap();
        let hs_cap = HostSessionId::parse("hs-cap").unwrap();
        let h_cap = insert_attaching_pane(&core, &paths_live, &p_cap, &hid_live, &hs_cap, 1);
        let (_, emit_cap) = collector();
        let ui_cap = HostedUiDispatcher::spawn(
            "gui-cap".into(),
            1,
            Arc::clone(&ledger),
            Arc::clone(&emit_cap),
        )
        .unwrap();
        let before_det = detach_cnt.load(SeqCst);
        let cap_err = finish_ui_install(
            &core,
            &tiny_snaps,
            make_args(
                &p_cap,
                &hid_live,
                &hs_cap,
                1,
                1,
                b"SNAP".to_vec(),
                b"SNAP".to_vec(),
                h_cap,
                ui_cap,
                emit_cap,
                Arc::clone(&conn_live),
            ),
        )
        .err()
        .unwrap();
        assert_eq!(cap_err, "live_snapshot_capacity_reached");
        assert_eq!(detach_cnt.load(SeqCst), before_det + 1);
        assert!(!core.inner.lock().panes.get(&p_cap).unwrap().attaching_ui);

        // Channel saturation overflow (ui_bound = 1 + tight ledger).
        let tight = Arc::new(ParserCreditLedger::new(CreditBudgets {
            per_session_bytes: 1,
            per_session_frames: 1,
            global_bytes: 1,
            global_frames: 1,
        }));
        let p_sat = PaneId::parse("pane-sat").unwrap();
        let hs_sat = HostSessionId::parse("hs-sat").unwrap();
        let h_sat = insert_attaching_pane(&core, &paths_live, &p_sat, &hid_live, &hs_sat, 1);
        {
            let mut g = core.inner.lock();
            let p = g.panes.get_mut(&p_sat).unwrap();
            for i in 0..4u64 {
                p.push_pre_ui(10 + i, vec![b'Z'; 65 * 1024]);
            }
        }
        let (_, emit_sat) = collector();
        let ui_sat = HostedUiDispatcher::spawn_with_bound(
            "gui-sat".into(),
            5,
            1,
            tight,
            Arc::clone(&emit_sat),
        )
        .unwrap();
        let before_det = detach_cnt.load(SeqCst);
        let sat_err = finish_ui_install(
            &core,
            &snaps,
            make_args(
                &p_sat,
                &hid_live,
                &hs_sat,
                1,
                5,
                b"SNAP".to_vec(),
                b"SNAP".to_vec(),
                h_sat,
                ui_sat,
                emit_sat,
                conn_live,
            ),
        )
        .err()
        .unwrap();
        assert_eq!(sat_err, "pty_host_ui_drain_overflow");
        assert_eq!(detach_cnt.load(SeqCst), before_det + 1);

        // [B4] Disconnected transport at install commit point -> Err("pty_host_disconnected"),
        // no UI committed, no gui_to_pane entry, no snapshot published, NO tombstone!
        let hid_dead = HostId::parse("h-b4dead").unwrap();
        let (close_tx, close_rx) = std::sync::mpsc::channel();
        let (paths_dead, srv_dead) = spawn_mock_host(
            &tmp,
            "b4d",
            &hid_dead,
            &sha,
            Some(close_rx),
            Arc::new(AtomicUsize::new(0)),
        );
        let rt_dead = HostedRuntime::new_enabled(
            paths_dead.clone(),
            Some(PtyHostArtifact {
                source_path: PathBuf::from("/unused"),
                sha256: sha,
                version: "1.2.0".into(),
            }),
            "4.0.0".into(),
        );
        let core_dead = Arc::clone(rt_dead.core.as_ref().unwrap());
        core_dead
            .manager
            .connect_existing_and_ensure_primary()
            .unwrap();
        let conn_dead = core_dead.manager.primary_conn().unwrap();
        let _ = close_tx.send(());
        assert!(
            wait_until(Duration::from_secs(3), || !conn_dead.is_alive()),
            "mock server must close connection after trigger so !conn_dead.is_alive()"
        );
        let p_dead = PaneId::parse("pane-b4-dead").unwrap();
        let hs_dead = HostSessionId::parse("hs-b4-dead").unwrap();
        let h_dead =
            insert_attaching_pane(&core_dead, &paths_dead, &p_dead, &hid_dead, &hs_dead, 1);
        let (ev_d, emit_d) = collector();
        let ui_d = HostedUiDispatcher::spawn(
            "gui-b4-dead".into(),
            1,
            Arc::clone(&ledger),
            Arc::clone(&emit_d),
        )
        .unwrap();
        let err_d = finish_ui_install(
            &core_dead,
            &snaps,
            make_args(
                &p_dead,
                &hid_dead,
                &hs_dead,
                1,
                1,
                b"NEVER_PUBLISH".to_vec(),
                b"NEVER_PUBLISH".to_vec(),
                h_dead,
                ui_d,
                emit_d,
                conn_dead,
            ),
        )
        .err()
        .unwrap();
        assert_eq!(err_d, "pty_host_disconnected");
        assert_eq!(snaps.len(), 0);
        {
            let g = core_dead.inner.lock();
            let p = g.panes.get(&p_dead).unwrap();
            assert!(!p.attaching_ui && p.ui.is_none());
            assert!(g.gui_to_pane.is_empty());
            assert!(
                !g.exited_sessions.contains(&(hid_dead, hs_dead)),
                "disconnected transport must NOT tombstone surviving session"
            );
        }
        std::thread::sleep(Duration::from_millis(30));
        assert!(!ev_d.lock().unwrap().iter().any(|e| e.kind == "eof"));

        // Verify push_initial_snapshot_chunks (> 64 KiB) + drain_pre_ui_into_ui + reset_pre_ui.
        let (ev_c, emit_c) = collector();
        let disp =
            HostedUiDispatcher::spawn_with_bound("init-c".into(), 50, 16, ledger, emit_c).unwrap();
        assert!(push_initial_snapshot_chunks(&disp, &vec![b'X'; 70 * 1024]));
        let mut q = VecDeque::new();
        q.push_back((50, b"DROP_EQ".to_vec()));
        q.push_back((51, vec![b'Y'; 70 * 1024]));
        assert!(drain_pre_ui_into_ui(&q, 50, &disp));
        let dh = disp.finish_eof();
        assert!(wait_until(Duration::from_secs(3), || {
            stdout_chunks(&ev_c, "init-c").concat().contains("XXXX")
        }));
        assert!(!stdout_chunks(&ev_c, "init-c").concat().contains("DROP_EQ"));
        dh.cancel_and_join();
        let _ = reset_pre_ui(core.inner.lock().panes.get_mut(&p_cap).unwrap(), false);

        drop((core_dead, rt_dead, core, rt_live));
        let _ = (srv_live.join(), srv_dead.join());
    }

    #[test]
    fn b1_capacity_eviction_and_b2_rollback_history_baseline_in_both_directions() {
        let tmp = tempfile::tempdir().unwrap();
        let sha = "4".repeat(64);
        let host_id = HostId::parse("h-b12r").unwrap();
        let detach_cnt = Arc::new(AtomicUsize::new(0));
        let (paths, srv) =
            spawn_mock_host(&tmp, "b12r", &host_id, &sha, None, Arc::clone(&detach_cnt));
        let rt = HostedRuntime::new_enabled(
            paths.clone(),
            Some(PtyHostArtifact {
                source_path: PathBuf::from("/unused"),
                sha256: sha.clone(),
                version: "1.2.0".into(),
            }),
            "4.0.0".into(),
        );
        let core = Arc::clone(rt.core.as_ref().unwrap());
        let weak = Arc::downgrade(&core);
        core.manager.connect_existing_and_ensure_primary().unwrap();
        let conn = core.manager.primary_conn().unwrap();
        let snaps = LiveAttachSnapshotStore::new();
        let ledger = Arc::new(ParserCreditLedger::default());

        // [B1] Capacity boundary: 65 attaching sessions emit buffered output and exit.
        // The 65th sheds buffers on the first 64 while preserving lost=true markers so
        // earlier evicted sessions MUST return DrainOverflow instead of silently succeeding.
        let mut first_entry = None;
        let mut last_entry = None;
        for i in 0..65usize {
            let p = PaneId::parse(&format!("pane-cap-{i}")).unwrap();
            let hs = HostSessionId::parse(&format!("hs-cap-{i}")).unwrap();
            let handles = insert_attaching_pane(&core, &paths, &p, &host_id, &hs, 1);
            handle_host_event(
                &weak,
                host_id.clone(),
                HostEvent::OutputChunk {
                    host_session_id: hs.clone(),
                    host_seq: 11,
                    data: format!("EXIT_MSG_{i}\r\n").into_bytes(),
                    offset: ScrollbackOffset::default(),
                },
            );
            handle_host_event(
                &weak,
                host_id.clone(),
                HostEvent::SessionExited {
                    host_session_id: hs.clone(),
                    pane_id: p.clone(),
                    exit_code: Some(0),
                },
            );
            if i == 0 {
                first_entry = Some((p, hs, handles));
            } else if i == 64 {
                last_entry = Some((p, hs, handles));
            }
        }
        // Evicted session #0 must fail with pty_host_ui_drain_overflow (zero EOF, no silent loss).
        let (p0, hs0, h0) = first_entry.unwrap();
        let (ev0, emit0) = collector();
        let ui0 = HostedUiDispatcher::spawn(
            "gui-cap-0".into(),
            10,
            Arc::clone(&ledger),
            Arc::clone(&emit0),
        )
        .unwrap();
        let err0 = finish_ui_install(
            &core,
            &snaps,
            make_args(
                &p0,
                &host_id,
                &hs0,
                1,
                10,
                b"SNAP0".to_vec(),
                b"SNAP0".to_vec(),
                h0,
                ui0,
                emit0,
                Arc::clone(&conn),
            ),
        )
        .err()
        .unwrap();
        assert_eq!(err0, "pty_host_ui_drain_overflow");
        std::thread::sleep(Duration::from_millis(30));
        assert!(!ev0.lock().unwrap().iter().any(|e| e.kind == "eof"));

        // 65th session (#64) kept its full buffer and delivers EXIT_MSG_64 before EOF!
        let (p64, hs64, h64) = last_entry.unwrap();
        let (ev64, emit64) = collector();
        let ui64 = HostedUiDispatcher::spawn(
            "gui-cap-64".into(),
            10,
            Arc::clone(&ledger),
            Arc::clone(&emit64),
        )
        .unwrap();
        finish_ui_install(
            &core,
            &snaps,
            make_args(
                &p64,
                &host_id,
                &hs64,
                1,
                10,
                b"SNAP64".to_vec(),
                b"SNAP64".to_vec(),
                h64,
                ui64,
                emit64,
                Arc::clone(&conn),
            ),
        )
        .unwrap();
        assert!(wait_until(Duration::from_secs(3), || {
            ev64.lock()
                .unwrap()
                .iter()
                .any(|e| e.session_id == "gui-cap-64" && e.kind == "eof")
        }));
        assert!(stdout_chunks(&ev64, "gui-cap-64")
            .concat()
            .contains("EXIT_MSG_64"));
        snaps.clear_all();

        // [B2] Rollback Direction 1: Primary history -> alt-screen snap @ 10 + raw TUI body @ 11
        // -> live_snapshot_capacity_reached (code 6). Snapshot baseline MUST establish alt-screen
        // BEFORE replaying seq 11 so TUI bytes never contaminate primary tail()!
        let tiny_snaps =
            LiveAttachSnapshotStore::with_limits(1, 1024, Duration::from_secs(60), 256);
        tiny_snaps
            .insert("occupied".into(), b"FULL".to_vec())
            .unwrap();
        let p_rb1 = PaneId::parse("pane-rb-alt").unwrap();
        let hs_rb1 = HostSessionId::parse("hs-rb-alt").unwrap();
        let h_rb1 = insert_attaching_pane(&core, &paths, &p_rb1, &host_id, &hs_rb1, 1);
        let hist_rb1 = Arc::clone(&h_rb1.1);
        handle_host_event(
            &weak,
            host_id.clone(),
            HostEvent::OutputChunk {
                host_session_id: hs_rb1.clone(),
                host_seq: 11,
                data: b"RAW_TUI_BODY_11\r\n".to_vec(),
                offset: ScrollbackOffset::default(),
            },
        );
        let (_, emit_rb1) = collector();
        let ui_rb1 = HostedUiDispatcher::spawn(
            "gui-rb1".into(),
            10,
            Arc::clone(&ledger),
            Arc::clone(&emit_rb1),
        )
        .unwrap();
        let err_rb1 = finish_ui_install(
            &core,
            &tiny_snaps,
            make_args(
                &p_rb1,
                &host_id,
                &hs_rb1,
                1,
                10,
                b"\x1b[?1049hALT_SNAP_10".to_vec(),
                b"\x1b[?1049h\x1b[2J\x1b[1;1HALT_SNAP_10\r\n".to_vec(),
                h_rb1,
                ui_rb1,
                emit_rb1,
                Arc::clone(&conn),
            ),
        )
        .err()
        .unwrap();
        assert_eq!(err_rb1, "live_snapshot_capacity_reached");
        {
            let h = hist_rb1.lock().unwrap();
            assert!(
                h.in_alt_screen(),
                "rollback must establish alt-screen from snapshot_seq 10"
            );
            assert!(h
                .screen_snapshot()
                .unwrap()
                .text
                .contains("RAW_TUI_BODY_11"));
            assert!(
                !h.tail(4096).0.contains("RAW_TUI_BODY_11"),
                "rollback replay must NEVER contaminate primary tail() with TUI text"
            );
        }

        // [B2] Rollback Direction 2: Alt-screen history -> primary snap @ 10 + primary line @ 11
        // -> disconnected transport (code 5). Snapshot baseline MUST exit alt-screen BEFORE
        // replaying seq 11 so primary line enters tail() cleanly!
        let hid_d = HostId::parse("h-rbdead").unwrap();
        let (close_tx, close_rx) = std::sync::mpsc::channel();
        let (paths_d, srv_d) = spawn_mock_host(
            &tmp,
            "rbd",
            &hid_d,
            &sha,
            Some(close_rx),
            Arc::new(AtomicUsize::new(0)),
        );
        let rt_d = HostedRuntime::new_enabled(
            paths_d.clone(),
            Some(PtyHostArtifact {
                source_path: PathBuf::from("/unused"),
                sha256: sha,
                version: "1.2.0".into(),
            }),
            "4.0.0".into(),
        );
        let core_d = Arc::clone(rt_d.core.as_ref().unwrap());
        let weak_d = Arc::downgrade(&core_d);
        core_d
            .manager
            .connect_existing_and_ensure_primary()
            .unwrap();
        let conn_d = core_d.manager.primary_conn().unwrap();
        let _ = close_tx.send(());
        assert!(wait_until(Duration::from_secs(3), || !conn_d.is_alive()));
        let p_rb2 = PaneId::parse("pane-rb-prim").unwrap();
        let hs_rb2 = HostSessionId::parse("hs-rb-prim").unwrap();
        let h_rb2 = insert_attaching_pane(&core_d, &paths_d, &p_rb2, &hid_d, &hs_rb2, 1);
        let hist_rb2 = Arc::clone(&h_rb2.1);
        let _ = hist_rb2.lock().unwrap().feed(b"\x1b[?1049hOLD_TUI");
        assert!(hist_rb2.lock().unwrap().in_alt_screen());
        handle_host_event(
            &weak_d,
            hid_d.clone(),
            HostEvent::OutputChunk {
                host_session_id: hs_rb2.clone(),
                host_seq: 11,
                data: b"PRIM_AFTER_SNAP_11\r\n".to_vec(),
                offset: ScrollbackOffset::default(),
            },
        );
        let (_, emit_rb2) = collector();
        let ui_rb2 = HostedUiDispatcher::spawn(
            "gui-rb2".into(),
            10,
            Arc::clone(&ledger),
            Arc::clone(&emit_rb2),
        )
        .unwrap();
        let err_rb2 = finish_ui_install(
            &core_d,
            &snaps,
            make_args(
                &p_rb2,
                &hid_d,
                &hs_rb2,
                1,
                10,
                b"PRIM_SNAP_10".to_vec(),
                b"\x1b[H\x1b[2JPRIM_SNAP_10".to_vec(),
                h_rb2,
                ui_rb2,
                emit_rb2,
                conn_d,
            ),
        )
        .err()
        .unwrap();
        assert_eq!(err_rb2, "pty_host_disconnected");
        {
            let h = hist_rb2.lock().unwrap();
            assert!(
                !h.in_alt_screen(),
                "rollback must exit stale alt-screen from primary snap @ 10"
            );
            assert!(h.screen_snapshot().is_none());
            assert!(h.tail(4096).0.contains("PRIM_AFTER_SNAP_11"));
        }

        // [B2] Overflow rollback: incomplete pre_ui_buf (dropped head may have carried ?1049h)
        // must NOT replay truncated tail into primary tail(), and must advance hist_seq past it.
        let p_rb3 = PaneId::parse("pane-rb-ovf").unwrap();
        let hs_rb3 = HostSessionId::parse("hs-rb-ovf").unwrap();
        let h_rb3 = insert_attaching_pane(&core, &paths, &p_rb3, &host_id, &hs_rb3, 1);
        let hist_rb3 = Arc::clone(&h_rb3.1);
        let hseq_rb3 = Arc::clone(&h_rb3.2);
        {
            let mut g = core.inner.lock();
            let p = g.panes.get_mut(&p_rb3).unwrap();
            p.pre_ui_overflowed = true;
            p.push_pre_ui(12, b"TRUNCATED_TUI_TAIL_12\r\n".to_vec());
        }
        let (_, emit_rb3) = collector();
        let ui_rb3 =
            HostedUiDispatcher::spawn("gui-rb3".into(), 10, ledger, Arc::clone(&emit_rb3)).unwrap();
        let err_rb3 = finish_ui_install(
            &core,
            &snaps,
            make_args(
                &p_rb3,
                &host_id,
                &hs_rb3,
                1,
                10,
                b"PRIM_10".to_vec(),
                b"\x1b[H\x1b[2JPRIM_10".to_vec(),
                h_rb3,
                ui_rb3,
                emit_rb3,
                conn,
            ),
        )
        .err()
        .unwrap();
        assert_eq!(err_rb3, "pty_host_ui_drain_overflow");
        assert!(
            !hist_rb3
                .lock()
                .unwrap()
                .tail(4096)
                .0
                .contains("TRUNCATED_TUI_TAIL_12"),
            "incomplete overflow buffer tail must NOT be replayed into primary history"
        );
        assert_eq!(*hseq_rb3.lock(), 12);

        drop((core_d, rt_d, core, rt));
        let _ = (srv.join(), srv_d.join());
    }

    #[test]
    fn try_reattach_end_to_end_live_host_replace_alt_screen_and_ptr_eq_retry() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = PtyHostPaths {
            control_dir: tmp.path().join("ctrl-e2e"),
            runtime_dir: tmp.path().join("rt-e2e"),
            terminal_dir: tmp.path().join("term-e2e"),
        };
        let sha = "5".repeat(64);
        let host_id = HostId::parse("h-e2er").unwrap();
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

        let pane_id = PaneId::parse("pane-e2e-reatt").unwrap();
        let log_path = paths.terminal_dir.join("pane-e2e-reatt.log");
        {
            let boot_mgr = PtyHostManager::new(
                paths.clone(),
                Some(PtyHostArtifact {
                    source_path: PathBuf::from("/never-spawned"),
                    sha256: sha.clone(),
                    version: "1.2.0".into(),
                }),
                "4.0.0".into(),
                Arc::new(|_, _| {}),
            );
            boot_mgr.connect_existing_and_ensure_primary().unwrap();
            let conn = boot_mgr.primary_conn().unwrap();
            let hs = match conn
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
                .unwrap()
                .0
            {
                ControlResponse::CreateSessionAck {
                    host_session_id, ..
                } => host_session_id,
                other => panic!("unexpected ack: {other:?}"),
            };
            let _ = conn.rpc(
                &ControlRequest::WriteInput {
                    host_session_id: hs,
                    request_id: 1,
                    data: b"STATE_V=ALIVE_77; printf '%s%s\\n' 'E2E_' 'BOOT'\n".to_vec(),
                },
                DEFAULT_RPC_TIMEOUT,
            );
            assert!(wait_until(Duration::from_secs(3), || {
                std::fs::read_to_string(&log_path)
                    .map(|s| s.contains("E2E_BOOT"))
                    .unwrap_or(false)
            }));
            boot_mgr.detach_all_clients();
        }

        let rt = HostedRuntime::new_enabled(
            paths,
            Some(PtyHostArtifact {
                source_path: PathBuf::from("/never-spawned"),
                sha256: sha,
                version: "1.2.0".into(),
            }),
            "4.0.0".into(),
        );
        let cat = kaya_core::agents::catalog::load_catalog_from(None);
        let attached = rt.backend_attach_surviving_sessions(&cat);
        assert_eq!(attached.len(), 1);
        let be = &attached[0];
        let core = Arc::clone(rt.core.as_ref().unwrap());
        let snaps = LiveAttachSnapshotStore::new();
        let ledger = Arc::new(ParserCreditLedger::default());

        // Phase-2 Reattach #1 with resize 104x34 + pre_ui_buf dedup/FIFO verification.
        let (ev1, emit1) = collector();
        let c_hook = Arc::clone(&core);
        let p_hook = pane_id.clone();
        let out1 = match try_reattach_existing_with_hooks(
            &core,
            &pane_id,
            (104, 34),
            Arc::clone(&ledger),
            emit1,
            &snaps,
            64,
            &mut || {},
            &mut || {},
            false,
            move || {
                let mut g = c_hook.inner.lock();
                let p = g.panes.get_mut(&p_hook).unwrap();
                p.push_pre_ui(0, b"DROP_0".to_vec());
                p.push_pre_ui(999_991, b"PRE_1_".to_vec());
                p.push_pre_ui(999_992, b"PRE_2".to_vec());
            },
        ) {
            ReattachAttempt::Attached(o) => o,
            _ => panic!("expected Attached #1"),
        };
        assert!(out1.reattached && out1.previous_gui_session_id.is_none());
        assert!(drain_snap(&snaps, out1.live_snapshot_id.as_deref().unwrap()).contains("E2E_BOOT"));
        let sz = be.master.get_size().unwrap();
        assert_eq!((sz.cols, sz.rows), (104, 34));
        assert!(wait_until(Duration::from_secs(3), || {
            let s = stdout_chunks(&ev1, &out1.gui_session_id).concat();
            s.contains("PRE_1_PRE_2") && !s.contains("DROP_0")
        }));
        be.writer
            .lock()
            .write_all(b"printf '%s%s\\n' 'LIVE_' \"$STATE_V\"\n")
            .unwrap();
        assert!(wait_until(Duration::from_secs(3), || {
            stdout_chunks(&ev1, &out1.gui_session_id)
                .concat()
                .contains("LIVE_ALIVE_77")
        }));
        assert!(rt.note_credit_released(&out1.gui_session_id, 1, 64));

        // Enter alt-screen then Reattach #2 replaces UI #1 silently (zero eof, credit retired).
        be.writer
            .lock()
            .write_all(b"printf '\\033[?1049h\\033[2J\\033[1;1H%s%s\\r\\n' 'E2E_' 'ALT_ROW'\n")
            .unwrap();
        assert!(wait_until(Duration::from_secs(3), || {
            stdout_chunks(&ev1, &out1.gui_session_id)
                .concat()
                .contains("E2E_ALT_ROW")
        }));
        let (ev2, emit2) = collector();
        let out2 = match try_reattach_existing(
            &core,
            &pane_id,
            (96, 28),
            None,
            Arc::clone(&ledger),
            emit2,
            &snaps,
        ) {
            ReattachAttempt::Attached(o) => o,
            _ => panic!("expected Attached #2"),
        };
        assert_eq!(
            out2.previous_gui_session_id.as_deref(),
            Some(out1.gui_session_id.as_str())
        );
        assert!(!rt.note_credit_released(&out1.gui_session_id, 1, 32));
        std::thread::sleep(Duration::from_millis(40));
        assert!(!ev1.lock().unwrap().iter().any(|e| e.kind == "eof"));
        let s2 = drain_snap(&snaps, out2.live_snapshot_id.as_deref().unwrap());
        assert!(s2.contains("\x1b[?1049h") && s2.contains("E2E_ALT_ROW"));
        {
            let h = be.history_entry.lock().unwrap();
            assert!(h.in_alt_screen());
            assert!(h.screen_snapshot().unwrap().text.contains("E2E_ALT_ROW"));
            assert!(!h.tail(4096).0.contains("E2E_ALT_ROW"));
        }

        // Leave alt-screen & verify live streaming on UI #2 + Reattach #3 exits stale alt-screen.
        be.writer
            .lock()
            .write_all(b"printf '\\033[?1049l\\r\\n%s%s\\n' 'BACK_' 'PRIM'\n")
            .unwrap();
        assert!(wait_until(Duration::from_secs(3), || {
            stdout_chunks(&ev2, &out2.gui_session_id)
                .concat()
                .contains("BACK_PRIM")
        }));
        let _ = be.history_entry.lock().unwrap().feed(b"\x1b[?1049h");
        let (_, emit3) = collector();
        let out3 = match try_reattach_existing(
            &core,
            &pane_id,
            (96, 28),
            None,
            Arc::clone(&ledger),
            emit3,
            &snaps,
        ) {
            ReattachAttempt::Attached(o) => o,
            _ => panic!("expected Attached #3"),
        };
        if let Some(id3) = out3.live_snapshot_id.as_deref() {
            let _ = drain_snap(&snaps, id3);
        }
        assert!(!be.history_entry.lock().unwrap().in_alt_screen());

        let (_, em_final) = collector();
        assert!(matches!(
            try_reattach_existing(&core, &pane_id, (96, 28), None, ledger, em_final, &snaps),
            ReattachAttempt::Attached(_)
        ));

        let mgr_shutdown = Arc::clone(&core.manager);
        drop((attached, core, rt));
        mgr_shutdown.connect_existing_and_ensure_primary().unwrap();
        let _ = mgr_shutdown.shutdown_all(1500);
        assert!(wait_until(Duration::from_secs(3), || host.is_finished()));
        host.join();
    }

    #[test]
    fn try_reattach_b5_host_timeout_detaches_and_b3_superseded_error_preserves_gen2_snapshot() {
        let tmp = tempfile::tempdir().unwrap();
        let sha = "6".repeat(64);
        let host_id = HostId::parse("h-b5m").unwrap();
        let paths = PtyHostPaths {
            control_dir: tmp.path().join("ctrl-b5m"),
            runtime_dir: tmp.path().join("rt-b5m"),
            terminal_dir: tmp.path().join("term-b5m"),
        };
        ensure_dir_0700(&paths.control_dir).unwrap();
        ensure_dir_0700(&paths.runtime_dir).unwrap();
        ensure_dir_0700(&paths.terminal_dir).unwrap();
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

        let p_timeout = PaneId::parse("pane-b5-to").unwrap();
        let hs_timeout = HostSessionId::parse("hs-b5-to").unwrap();
        let p_closed = PaneId::parse("pane-b5-cl").unwrap();
        let hs_closed = HostSessionId::parse("hs-b5-cl").unwrap();
        let p_sup = PaneId::parse("pane-b3-sup").unwrap();
        let hs_sup1 = HostSessionId::parse("hs-b3-sup1").unwrap();
        let hs_sup2 = HostSessionId::parse("hs-b3-sup2").unwrap();
        let p_huge = PaneId::parse("pane-b5-huge").unwrap();
        let hs_huge = HostSessionId::parse("hs-b5-huge").unwrap();
        let p_eof = PaneId::parse("pane-b5-eof").unwrap();
        let hs_eof = HostSessionId::parse("hs-b5-eof").unwrap();

        let detach_count = Arc::new(AtomicUsize::new(0));
        let dc_s = Arc::clone(&detach_count);
        let (sup_entered_tx, sup_entered_rx) = std::sync::mpsc::channel::<()>();
        let (sup_release_tx, sup_release_rx) = std::sync::mpsc::channel::<()>();

        let all = vec![
            (p_timeout.clone(), hs_timeout.clone()),
            (p_closed.clone(), hs_closed.clone()),
            (p_sup.clone(), hs_sup1.clone()),
            (p_huge.clone(), hs_huge.clone()),
            (p_eof.clone(), hs_eof.clone()),
        ];
        let (hid_s, sha_s) = (host_id.clone(), sha.clone());
        let (hs_to_s, hs_cl_s, hs_sup1_s, hs_huge_s, hs_eof_s) = (
            hs_timeout.clone(),
            hs_closed.clone(),
            hs_sup1.clone(),
            hs_huge.clone(),
            hs_eof.clone(),
        );
        let srv = std::thread::spawn(move || {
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
                        host_id: hid_s.clone(),
                        binary_version: "1.2.0".into(),
                        binary_sha256: sha_s.clone(),
                        role: HostRole::Primary,
                        sessions: all
                            .iter()
                            .map(|(p, hs)| SessionSummary {
                                host_session_id: hs.clone(),
                                pane_id: p.clone(),
                                alive: true,
                                shell_pid: Some(555),
                                cols: 80,
                                rows: 24,
                                has_alt_screen: false,
                            })
                            .collect(),
                    },
                    ControlRequest::AttachBackend { pane_id } => {
                        let hs = all.iter().find(|(p, _)| p == &pane_id).unwrap().1.clone();
                        ControlResponse::AttachBackendAck {
                            host_session_id: hs,
                            shell_pid: Some(555),
                            cols: 80,
                            rows: 24,
                            screen_text_seed: "SEED".into(),
                            has_alt_screen: false,
                            offset: ScrollbackOffset::default(),
                            agy_status: None,
                        }
                    }
                    ControlRequest::AttachUi {
                        host_session_id, ..
                    } if host_session_id == hs_to_s => ControlResponse::Error {
                        code: HostErrorCode::Timeout,
                        message: "host attach timeout".into(),
                    },
                    ControlRequest::AttachUi {
                        host_session_id, ..
                    } if host_session_id == hs_cl_s => ControlResponse::Error {
                        code: HostErrorCode::SessionClosed,
                        message: "closed".into(),
                    },
                    ControlRequest::AttachUi {
                        host_session_id, ..
                    } if host_session_id == hs_sup1_s => {
                        let _ = sup_entered_tx.send(());
                        let _ = sup_release_rx.recv_timeout(Duration::from_secs(5));
                        ControlResponse::Error {
                            code: HostErrorCode::SessionClosed,
                            message: "gen1 gone".into(),
                        }
                    }
                    ControlRequest::AttachUi {
                        host_session_id, ..
                    } if host_session_id == hs_huge_s => ControlResponse::AttachUiAck {
                        host_session_id,
                        snapshot_seq: 10,
                        primary_scrollback_tail: vec![],
                        vt_state_snapshot: vec![b'A'; 64],
                        agy_status: None,
                    },
                    ControlRequest::AttachUi {
                        host_session_id, ..
                    } if host_session_id == hs_eof_s => break,
                    ControlRequest::DetachUi { .. } => {
                        dc_s.fetch_add(1, SeqCst);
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
        });

        let rt = HostedRuntime::new_enabled(
            paths.clone(),
            Some(PtyHostArtifact {
                source_path: PathBuf::from("/unused"),
                sha256: sha,
                version: "1.2.0".into(),
            }),
            "4.0.0".into(),
        );
        let cat = kaya_core::agents::catalog::load_catalog_from(None);
        let attached = rt.backend_attach_surviving_sessions(&cat);
        assert_eq!(attached.len(), 5);
        let core = Arc::clone(rt.core.as_ref().unwrap());
        let snaps = LiveAttachSnapshotStore::new();
        let ledger = Arc::new(ParserCreditLedger::default());

        // [B5] Live host-reported Resp::Error { code: Timeout } -> exact 1 DetachUi,
        // attaching_ui cleared, owner snapshot discarded, NO tombstone!
        snaps
            .insert_owned(
                p_timeout.as_str().into(),
                owner_key(&host_id, &hs_timeout),
                b"OLD_TO_SNAP".to_vec(),
                true,
            )
            .unwrap();
        let before_det = detach_count.load(SeqCst);
        let (_, em) = collector();
        assert!(matches!(
            try_reattach_existing(
                &core,
                &p_timeout,
                (80, 24),
                None,
                Arc::clone(&ledger),
                em,
                &snaps
            ),
            ReattachAttempt::Error(ref e) if e == "pty_host_attach_ui_failed:Timeout"
        ));
        assert_eq!(
            detach_count.load(SeqCst),
            before_det + 1,
            "[B5] host-reported Timeout on live conn MUST send exactly 1 DetachUi"
        );
        assert!(
            !core
                .inner
                .lock()
                .panes
                .get(&p_timeout)
                .unwrap()
                .attaching_ui
        );
        assert_eq!(snaps.len(), 0);
        assert!(!core
            .inner
            .lock()
            .exited_sessions
            .contains(&(host_id.clone(), hs_timeout)));

        // Authoritative SessionClosed (unreplaced) -> FallthroughFresh + prunes + tombstones.
        snaps
            .insert_owned(
                p_closed.as_str().into(),
                owner_key(&host_id, &hs_closed),
                b"OLD_CL_SNAP".to_vec(),
                true,
            )
            .unwrap();
        let (_, em) = collector();
        assert!(matches!(
            try_reattach_existing(
                &core,
                &p_closed,
                (80, 24),
                None,
                Arc::clone(&ledger),
                em,
                &snaps
            ),
            ReattachAttempt::FallthroughFresh
        ));
        assert_eq!(snaps.len(), 0);
        assert!(!core.inner.lock().panes.contains_key(&p_closed));
        assert!(core.manager.conn_for_pane(&p_closed).is_none());
        assert!(core
            .inner
            .lock()
            .exited_sessions
            .contains(&(host_id.clone(), hs_closed)));

        // [B3] Gen 1 suspended inside AttachUi RPC; Gen 1 replaced by Gen 2 which publishes S2;
        // Gen 1 then gets SessionClosed -> returns Error("pty_host_attach_superseded") and S2 survives!
        let (c_s, p_s, l_s) = (Arc::clone(&core), p_sup.clone(), Arc::clone(&ledger));
        let snaps_arc = Arc::new(LiveAttachSnapshotStore::new());
        let snaps_t = Arc::clone(&snaps_arc);
        let t_sup = std::thread::spawn(move || {
            let (_, em) = collector();
            try_reattach_existing(&c_s, &p_s, (80, 24), None, l_s, em, &snaps_t)
        });
        assert!(sup_entered_rx.recv_timeout(Duration::from_secs(3)).is_ok());
        // Replace p_sup with Gen 2 & publish Gen 2's snapshot S2 while Gen 1 is suspended in RPC.
        let _ = insert_attaching_pane(&core, &paths, &p_sup, &host_id, &hs_sup2, 1);
        let s2_id = snaps_arc
            .insert_owned(
                p_sup.as_str().into(),
                owner_key(&host_id, &hs_sup2),
                b"GEN2_MUST_SURVIVE".to_vec(),
                true,
            )
            .unwrap()
            .unwrap();
        let _ = sup_release_tx.send(());
        let sup_res = t_sup.join().unwrap();
        assert!(matches!(
            sup_res,
            ReattachAttempt::Error(ref e) if e == "pty_host_attach_superseded"
        ));
        assert_eq!(
            drain_snap(&snaps_arc, &s2_id),
            "GEN2_MUST_SURVIVE",
            "stale Gen 1 failure must NEVER erase Gen 2's published snapshot"
        );
        assert_eq!(
            core.inner.lock().panes.get(&p_sup).unwrap().host_session_id,
            hs_sup2
        );

        // live_snapshot_too_large rolls back cleanly + sends DetachUi.
        let small_bytes_snaps =
            LiveAttachSnapshotStore::with_limits(32, 16, Duration::from_secs(60), 16);
        let before_det = detach_count.load(SeqCst);
        let (_, em) = collector();
        assert!(matches!(
            try_reattach_existing(
                &core,
                &p_huge,
                (80, 24),
                None,
                Arc::clone(&ledger),
                em,
                &small_bytes_snaps,
            ),
            ReattachAttempt::Error(ref e) if e == "live_snapshot_too_large"
        ));
        assert_eq!(detach_count.load(SeqCst), before_det + 1);
        assert!(!core.inner.lock().panes.get(&p_huge).unwrap().attaching_ui);

        // Transport EOF during AttachUi -> Error, attaching_ui reset, NO tombstone!
        let (_, em) = collector();
        assert!(matches!(
            try_reattach_existing(&core, &p_eof, (80, 24), None, ledger, em, &snaps),
            ReattachAttempt::Error(_)
        ));
        assert!(!core.inner.lock().panes.get(&p_eof).unwrap().attaching_ui);
        assert!(!core
            .inner
            .lock()
            .exited_sessions
            .contains(&(host_id, hs_eof)));

        drop((attached, core, rt));
        let _ = srv.join();
    }
    #[test]
    fn try_reattach_b1_shutdown_race_and_b3_post_ack_rollback_history_and_overflow() {
        let tmp = tempfile::tempdir().unwrap();
        let sha = "7".repeat(64);
        let host_id = HostId::parse("h-b13r").unwrap();
        let paths = PtyHostPaths {
            control_dir: tmp.path().join("ctrl-b13r"),
            runtime_dir: tmp.path().join("rt-b13r"),
            terminal_dir: tmp.path().join("term-b13r"),
        };
        ensure_dir_0700(&paths.control_dir).unwrap();
        ensure_dir_0700(&paths.runtime_dir).unwrap();
        ensure_dir_0700(&paths.terminal_dir).unwrap();
        let tok_path = token_file_path(&paths.control_dir, &host_id);
        std::fs::write(&tok_path, "c".repeat(64)).unwrap();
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

        let p_rb_alt = PaneId::parse("pane-b3-alt").unwrap();
        let hs_rb_alt = HostSessionId::parse("hs-b3-alt").unwrap();
        let p_rb_ovf = PaneId::parse("pane-b3-ovf").unwrap();
        let hs_rb_ovf = HostSessionId::parse("hs-b3-ovf").unwrap();
        let p_retry = PaneId::parse("pane-b2-retry").unwrap();
        let hs_retry = HostSessionId::parse("hs-b2-retry").unwrap();
        let p_shut = PaneId::parse("pane-b1-shut").unwrap();
        let hs_shut = HostSessionId::parse("hs-b1-shut").unwrap();

        let detach_count = Arc::new(AtomicUsize::new(0));
        let dc_s = Arc::clone(&detach_count);
        let retry_rpc_received = Arc::new(AtomicUsize::new(0));
        let rrr_s = Arc::clone(&retry_rpc_received);
        let (shut_in_tx, shut_in_rx) = std::sync::mpsc::channel::<()>();
        let (shut_go_tx, shut_go_rx) = std::sync::mpsc::channel::<()>();

        let all = vec![
            (p_rb_alt.clone(), hs_rb_alt.clone()),
            (p_rb_ovf.clone(), hs_rb_ovf.clone()),
            (p_retry.clone(), hs_retry.clone()),
            (p_shut.clone(), hs_shut.clone()),
        ];
        let (hid_s, sha_s) = (host_id.clone(), sha.clone());
        let (hs_alt_s, hs_ovf_s, hs_retry_s, hs_shut_s) = (
            hs_rb_alt.clone(),
            hs_rb_ovf.clone(),
            hs_retry.clone(),
            hs_shut.clone(),
        );
        let srv = std::thread::spawn(move || {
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
                        host_id: hid_s.clone(),
                        binary_version: "1.2.0".into(),
                        binary_sha256: sha_s.clone(),
                        role: HostRole::Primary,
                        sessions: all
                            .iter()
                            .map(|(p, hs)| SessionSummary {
                                host_session_id: hs.clone(),
                                pane_id: p.clone(),
                                alive: true,
                                shell_pid: Some(777),
                                cols: 80,
                                rows: 24,
                                has_alt_screen: false,
                            })
                            .collect(),
                    },
                    ControlRequest::AttachBackend { pane_id } => {
                        let hs = all.iter().find(|(p, _)| p == &pane_id).unwrap().1.clone();
                        ControlResponse::AttachBackendAck {
                            host_session_id: hs,
                            shell_pid: Some(777),
                            cols: 80,
                            rows: 24,
                            screen_text_seed: "INIT".into(),
                            has_alt_screen: false,
                            offset: ScrollbackOffset::default(),
                            agy_status: None,
                        }
                    }
                    ControlRequest::AttachUi {
                        host_session_id, ..
                    } if host_session_id == hs_alt_s => ControlResponse::AttachUiAck {
                        host_session_id,
                        snapshot_seq: 10,
                        primary_scrollback_tail: vec![],
                        vt_state_snapshot: b"\x1b[?1049h\x1b[2J\x1b[1;1HALT_SNAP_10\r\n".to_vec(),
                        agy_status: None,
                    },
                    ControlRequest::AttachUi {
                        host_session_id, ..
                    } if host_session_id == hs_ovf_s => ControlResponse::AttachUiAck {
                        host_session_id,
                        snapshot_seq: 10,
                        primary_scrollback_tail: vec![],
                        vt_state_snapshot: b"\x1b[H\x1b[2JPRIM_SNAP_10".to_vec(),
                        agy_status: None,
                    },
                    ControlRequest::AttachUi {
                        host_session_id, ..
                    } if host_session_id == hs_retry_s => {
                        rrr_s.fetch_add(1, SeqCst);
                        ControlResponse::AttachUiAck {
                            host_session_id,
                            snapshot_seq: 1,
                            primary_scrollback_tail: vec![],
                            vt_state_snapshot: b"\x1b[HRETRY_OK".to_vec(),
                            agy_status: None,
                        }
                    }
                    ControlRequest::AttachUi {
                        host_session_id, ..
                    } if host_session_id == hs_shut_s => {
                        let _ = shut_in_tx.send(());
                        let _ = shut_go_rx.recv_timeout(Duration::from_secs(5));
                        ControlResponse::Error {
                            code: HostErrorCode::SessionClosed,
                            message: "closed during shutdown".into(),
                        }
                    }
                    ControlRequest::DetachUi { .. } => {
                        dc_s.fetch_add(1, SeqCst);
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
        let cat = kaya_core::agents::catalog::load_catalog_from(None);
        let attached = rt.backend_attach_surviving_sessions(&cat);
        assert_eq!(attached.len(), 4);
        let core = Arc::clone(rt.core.as_ref().unwrap());
        let weak = Arc::downgrade(&core);
        let snaps = LiveAttachSnapshotStore::new();
        let ledger = Arc::new(ParserCreditLedger::default());

        // [B3a] Post-ACK spawn failure rolls back via `fail(Some(&conn), Some((10, &vt)), ...)`:
        // verifies snapshot-before-replay ordering, pre-snapshot seq 9 exclusion, zero TUI
        // contamination in primary tail(), hist_seq == 11, and exact 1 DetachUi!
        let (hist_alt, hseq_alt) = {
            let g = core.inner.lock();
            let p = g.panes.get(&p_rb_alt).unwrap();
            (Arc::clone(&p.history_entry), Arc::clone(&p.history_seq))
        };
        let before_det = detach_count.load(SeqCst);
        let (_, em_a) = collector();
        let (w_a, hid_a, hs_a) = (weak.clone(), host_id.clone(), hs_rb_alt.clone());
        let mut inject_alt_chunks = move || {
            handle_host_event(
                &w_a,
                hid_a.clone(),
                HostEvent::OutputChunk {
                    host_session_id: hs_a.clone(),
                    host_seq: 9,
                    data: b"PRE_SNAP_9\r\n".to_vec(),
                    offset: ScrollbackOffset::default(),
                },
            );
            handle_host_event(
                &w_a,
                hid_a.clone(),
                HostEvent::OutputChunk {
                    host_session_id: hs_a.clone(),
                    host_seq: 11,
                    data: b"RAW_TUI_BODY_11\r\n".to_vec(),
                    offset: ScrollbackOffset::default(),
                },
            );
        };
        assert!(matches!(
            try_reattach_existing_with_hooks(
                &core,
                &p_rb_alt,
                (80, 24),
                Arc::clone(&ledger),
                em_a,
                &snaps,
                16,
                &mut || {},
                &mut inject_alt_chunks,
                true,
                || {},
            ),
            ReattachAttempt::Error(ref e) if e == "hosted_ui_dispatcher_spawn_failed"
        ));
        assert_eq!(detach_count.load(SeqCst), before_det + 1);
        assert_eq!(*hseq_alt.lock(), 11);
        {
            let h = hist_alt.lock().unwrap();
            assert!(
                h.in_alt_screen(),
                "post-ACK rollback must establish alt-screen baseline before replay"
            );
            let snap_txt = h.screen_snapshot().unwrap().text;
            assert!(snap_txt.contains("RAW_TUI_BODY_11"));
            assert!(
                !snap_txt.contains("PRE_SNAP_9"),
                "pre-snapshot seq 9 must NOT replay into alt-screen snapshot: {snap_txt:?}"
            );
            let tail = h.tail(4096).0;
            assert!(!tail.contains("RAW_TUI_BODY_11") && !tail.contains("PRE_SNAP_9"));
        }

        // [B3b] Post-ACK spawn failure with pre_ui_overflowed == true suppresses incomplete
        // tail replay, advances hist_seq to 12, and sends exact 1 DetachUi!
        let (hist_ovf, hseq_ovf) = {
            let g = core.inner.lock();
            let p = g.panes.get(&p_rb_ovf).unwrap();
            (Arc::clone(&p.history_entry), Arc::clone(&p.history_seq))
        };
        let before_det = detach_count.load(SeqCst);
        let (_, em_o) = collector();
        let (c_o, p_o) = (Arc::clone(&core), p_rb_ovf.clone());
        let mut inject_ovf = move || {
            let mut g = c_o.inner.lock();
            let p = g.panes.get_mut(&p_o).unwrap();
            p.pre_ui_overflowed = true;
            p.push_pre_ui(12, b"TRUNC_TUI_TAIL_12\r\n".to_vec());
        };
        assert!(matches!(
            try_reattach_existing_with_hooks(
                &core,
                &p_rb_ovf,
                (80, 24),
                Arc::clone(&ledger),
                em_o,
                &snaps,
                16,
                &mut || {},
                &mut inject_ovf,
                true,
                || {},
            ),
            ReattachAttempt::Error(ref e) if e == "hosted_ui_dispatcher_spawn_failed"
        ));
        assert_eq!(detach_count.load(SeqCst), before_det + 1);
        assert_eq!(*hseq_ovf.lock(), 12);
        assert!(
            !hist_ovf
                .lock()
                .unwrap()
                .tail(4096)
                .0
                .contains("TRUNC_TUI_TAIL_12"),
            "post-ACK rollback must suppress replay when pre_ui_overflowed is true"
        );

        // [B2] Deterministic Arc::ptr_eq retry proof observing RPC initiation directly on
        // the mock server + pane.attaching_ui == false while replacement ui_rpc_lock is held!
        let old_lock = Arc::clone(&core.inner.lock().panes.get(&p_retry).unwrap().ui_rpc_lock);
        let new_lock = Arc::new(PlMutex::new(()));
        let held_old = old_lock.lock();
        let held_new = new_lock.lock();
        let (peek_tx, peek_rx) = std::sync::mpsc::channel::<()>();
        let (c_r, p_r, l_r) = (Arc::clone(&core), p_retry.clone(), Arc::clone(&ledger));
        let t_retry = std::thread::spawn(move || {
            let s_local = LiveAttachSnapshotStore::new();
            let (_, em) = collector();
            let mut on_peek = || {
                let _ = peek_tx.send(());
            };
            matches!(
                try_reattach_existing_with_hooks(
                    &c_r,
                    &p_r,
                    (80, 24),
                    l_r,
                    em,
                    &s_local,
                    16,
                    &mut on_peek,
                    &mut || {},
                    false,
                    || {},
                ),
                ReattachAttempt::Attached(_)
            )
        });
        assert!(
            peek_rx.recv_timeout(Duration::from_secs(3)).is_ok(),
            "worker must deterministically capture old_lock first"
        );
        core.inner
            .lock()
            .panes
            .get_mut(&p_retry)
            .unwrap()
            .ui_rpc_lock = Arc::clone(&new_lock);
        drop(held_old);
        assert!(
            peek_rx.recv_timeout(Duration::from_secs(3)).is_ok(),
            "Arc::ptr_eq mismatch must deterministically retry and peek new_lock"
        );
        std::thread::sleep(Duration::from_millis(40));
        assert_eq!(
            retry_rpc_received.load(SeqCst),
            0,
            "ZERO AttachUi RPCs may be initiated while replacement ui_rpc_lock is held"
        );
        assert!(
            !core.inner.lock().panes.get(&p_retry).unwrap().attaching_ui,
            "pane must not arm attaching_ui while replacement ui_rpc_lock is held"
        );
        drop(held_new);
        assert!(
            t_retry.join().unwrap(),
            "after releasing replacement ui_rpc_lock, worker must succeed"
        );
        assert_eq!(retry_rpc_received.load(SeqCst), 1);

        // [B1] Shutdown race: suspend AttachUi RPC, start teardown (shutting_down=true + panes
        // cleared), then release SessionClosed -> MUST return Error("pty_host_shutting_down")
        // (NOT FallthroughFresh) and MUST NOT reinsert a tombstone into exited_sessions!
        let (c_sh, p_sh, l_sh) = (Arc::clone(&core), p_shut.clone(), ledger);
        let t_shut = std::thread::spawn(move || {
            let s_local = LiveAttachSnapshotStore::new();
            let (_, em) = collector();
            try_reattach_existing(&c_sh, &p_sh, (80, 24), None, l_sh, em, &s_local)
        });
        assert!(shut_in_rx.recv_timeout(Duration::from_secs(3)).is_ok());
        {
            let mut g = core.inner.lock();
            g.shutting_down = true;
            g.panes.clear();
            g.exited_sessions.clear();
        }
        let _ = shut_go_tx.send(());
        let shut_res = t_shut.join().unwrap();
        assert!(
            matches!(shut_res, ReattachAttempt::Error(ref e) if e == "pty_host_shutting_down"),
            "shutdown during AttachUi SessionClosed must NOT return FallthroughFresh"
        );
        assert!(
            core.inner.lock().exited_sessions.is_empty(),
            "shutdown race must NOT reinsert tombstone into exited_sessions"
        );

        drop((attached, core, rt));
        let _ = srv.join();
    }

    #[test]
    fn finish_ui_install_rejects_dead_dispatcher_and_keeps_staged_output_sealed_on_rollback() {
        let tmp = tempfile::tempdir().unwrap();
        let sha = "f".repeat(64);
        let hid = HostId::parse("h-dead-ui").unwrap();
        let detaches = Arc::new(AtomicUsize::new(0));
        let (paths, srv) = spawn_mock_host(&tmp, "deadui", &hid, &sha, None, Arc::clone(&detaches));
        let art = PtyHostArtifact {
            source_path: PathBuf::from("/nonexistent/kaya-pty-host"),
            sha256: sha,
            version: "1.2.0".into(),
        };
        let rt = HostedRuntime::new_enabled(paths.clone(), Some(art), "1.2.0".into());
        let core = Arc::clone(rt.core.as_ref().unwrap());
        core.manager.connect_existing_and_ensure_primary().unwrap();
        let conn = core.manager.primary_conn().unwrap();
        let ledger = Arc::new(ParserCreditLedger::new(CreditBudgets::PRODUCTION));
        let snaps = LiveAttachSnapshotStore::new();

        // Case 1: Unstaged dispatcher whose emit_fn fails BEFORE finish_ui_install (empty pre_ui).
        // Must NOT publish dead dispatcher even though pre_ui_buf is empty!
        let pid1 = PaneId::parse("pane-dead-disp").unwrap();
        let hs1 = HostSessionId::parse("hs-dead-disp").unwrap();
        let handles1 = insert_attaching_pane(&core, &paths, &pid1, &hid, &hs1, 1);
        let emit_fail: HostedUiEmitFn = Arc::new(|_| Err(()));
        let ui1 = HostedUiDispatcher::spawn_with_bound(
            "gui-dead-disp".into(),
            1,
            8,
            Arc::clone(&ledger),
            Arc::clone(&emit_fail),
        )
        .unwrap();
        assert!(ui1.push_initial_bytes(b"TRIGGER_EMIT_FAIL".to_vec()));
        assert!(
            wait_until(Duration::from_secs(2), || ui1.is_finished()),
            "dispatcher worker must exit after emit_fn Err"
        );
        let err1 = finish_ui_install(
            &core,
            &snaps,
            make_args(
                &pid1,
                &hid,
                &hs1,
                1,
                1,
                Vec::new(),
                Vec::new(),
                handles1,
                ui1,
                emit_fail,
                Arc::clone(&conn),
            ),
        )
        .err()
        .expect("dead dispatcher must fail finish_ui_install");
        assert_eq!(err1, "pty_host_ui_drain_overflow");
        assert!(
            core.inner.lock().panes.get(&pid1).unwrap().ui.is_none(),
            "dead dispatcher must NOT be installed on pane"
        );
        assert_eq!(detaches.load(SeqCst), 1);

        // Case 2: Staged dispatcher with initial bytes rolled back by overflow -> ZERO escaped stdout.
        let pid2 = PaneId::parse("pane-staged-ovf").unwrap();
        let hs2 = HostSessionId::parse("hs-staged-ovf").unwrap();
        let handles2 = insert_attaching_pane(&core, &paths, &pid2, &hid, &hs2, 2);
        core.inner
            .lock()
            .panes
            .get_mut(&pid2)
            .unwrap()
            .pre_ui_overflowed = true;
        let (ev2, emit2) = collector();
        let ui2 = HostedUiDispatcher::spawn_staged_with_bound(
            "gui-staged-ovf".into(),
            1,
            8,
            Arc::clone(&ledger),
            Arc::clone(&emit2),
        )
        .unwrap();
        assert!(ui2.push_initial_bytes(b"MUST_NOT_LEAK_ON_OVF".to_vec()));
        let mut args2 = make_args(
            &pid2,
            &hid,
            &hs2,
            2,
            1,
            b"MUST_NOT_LEAK_ON_OVF".to_vec(),
            Vec::new(),
            handles2,
            ui2,
            emit2,
            Arc::clone(&conn),
        );
        args2.reattached = false;
        let err2 = finish_ui_install(&core, &snaps, args2)
            .err()
            .expect("overflow must fail install");
        assert_eq!(err2, "pty_host_ui_drain_overflow");
        std::thread::sleep(Duration::from_millis(60));
        assert!(
            ev2.lock().unwrap().is_empty(),
            "rolled-back staged dispatcher must emit ZERO stdout: {:?}",
            ev2.lock().unwrap().len()
        );

        // Case 3 (P2): Fresh install (`reattached: false`) feeds initial snapshot ONCE under hseq
        // and replays buffered post-snapshot chunks in order with monotonic history_seq.
        let pid3 = PaneId::parse("pane-fresh-once").unwrap();
        let hs3 = HostSessionId::parse("hs-fresh-once").unwrap();
        let handles3 = insert_attaching_pane(&core, &paths, &pid3, &hid, &hs3, 3);
        core.inner
            .lock()
            .panes
            .get_mut(&pid3)
            .unwrap()
            .push_pre_ui(8, b"AFTER_FRESH\r\n".to_vec());
        let (ev3, emit3) = collector();
        let ui3 = HostedUiDispatcher::spawn_staged_with_bound(
            "gui-fresh-once".into(),
            7,
            8,
            Arc::clone(&ledger),
            Arc::clone(&emit3),
        )
        .unwrap();
        assert!(ui3.push_initial_bytes(b"FRESH_ONCE\r\n".to_vec()));
        let mut args3 = make_args(
            &pid3,
            &hid,
            &hs3,
            3,
            7,
            b"FRESH_ONCE\r\n".to_vec(),
            b"FRESH_ONCE\r\n".to_vec(),
            handles3.clone(),
            ui3,
            emit3,
            Arc::clone(&conn),
        );
        args3.reattached = false;
        let ok3 = finish_ui_install(&core, &snaps, args3).expect("fresh install must succeed");
        assert!(!ok3.reattached);
        assert!(ok3.live_snapshot_id.is_none());
        assert_eq!(*handles3.2.lock(), 8, "history_seq must advance to 8");
        let tail3 = handles3.1.lock().unwrap().tail(4096).0;
        assert_eq!(
            tail3.matches("FRESH_ONCE").count(),
            1,
            "fresh initial snapshot must be fed exactly once: {tail3:?}"
        );
        let p_first = tail3.find("FRESH_ONCE").expect("FRESH_ONCE missing");
        let p_after = tail3.find("AFTER_FRESH").expect("AFTER_FRESH missing");
        assert!(p_first < p_after, "order violated: {tail3:?}");
        assert!(wait_until(Duration::from_secs(2), || {
            let joined = stdout_chunks(&ev3, &ok3.gui_session_id).join("");
            match (joined.find("FRESH_ONCE"), joined.find("AFTER_FRESH")) {
                (Some(a), Some(b)) => a < b,
                _ => false,
            }
        }));

        // Case 4 ([B7]): Teardown completes while finish_ui_install is blocked in sync_history.
        // Must return Err("pty_host_shutting_down"), emit ZERO events, and discard snapshot!
        let pid4 = PaneId::parse("pane-b7-teardown").unwrap();
        let hs4 = HostSessionId::parse("hs-b7-teardown").unwrap();
        let handles4 = insert_attaching_pane(&core, &paths, &pid4, &hid, &hs4, 4);
        let (ev4, emit4) = collector();
        let ui4 = HostedUiDispatcher::spawn_staged_with_bound(
            "gui-b7-teardown".into(),
            1,
            8,
            Arc::clone(&ledger),
            Arc::clone(&emit4),
        )
        .unwrap();
        assert!(ui4.push_initial_bytes(b"MUST_NOT_ESCAPE_ON_B7".to_vec()));
        let snaps4 = Arc::new(LiveAttachSnapshotStore::new());
        // Lock TerminalHistoryEntry BEFORE spawning finish_ui_install so sync_history blocks cleanly!
        let hist_blocker = handles4.1.lock().unwrap();
        let (core_bg, snaps_bg, handles_bg, pid4_bg, hid_bg, hs4_bg, conn_bg) = (
            Arc::clone(&core),
            Arc::clone(&snaps4),
            handles4.clone(),
            pid4.clone(),
            hid.clone(),
            hs4.clone(),
            Arc::clone(&conn),
        );
        let worker = std::thread::spawn(move || {
            let args4 = make_args(
                &pid4_bg,
                &hid_bg,
                &hs4_bg,
                4,
                1,
                b"SNAP_B7_BODY".to_vec(),
                b"VT_B7".to_vec(),
                handles_bg,
                ui4,
                emit4,
                conn_bg,
            );
            finish_ui_install(&core_bg, &snaps_bg, args4)
        });
        // Synchronize: wait until finish_ui_install published p.ui & snap_id and blocked on hist_blocker.
        assert!(
            wait_until(Duration::from_secs(3), || {
                snaps4.len() == 1
                    && core
                        .inner
                        .lock()
                        .panes
                        .get(&pid4)
                        .is_some_and(|p| p.ui.is_some())
            }),
            "worker must pass commit and block in sync_history"
        );
        // Complete teardown while sync_history is blocked!
        core.teardown_blocking();
        drop(hist_blocker);
        let err4 = worker
            .join()
            .unwrap()
            .err()
            .expect("cancelled staged install must return Err");
        assert_eq!(err4, "pty_host_shutting_down");
        assert_eq!(
            snaps4.len(),
            0,
            "snapshot must be discarded on teardown cancel"
        );
        std::thread::sleep(Duration::from_millis(60));
        assert!(
            ev4.lock().unwrap().is_empty(),
            "teardown-cancelled staged dispatcher must emit ZERO events"
        );

        // Case 5 ([B7c] agy_query gated before activation + [B7a] abandoned gate cancelled on
        // pane-removed window + [B7b] code==1 superseded by replacement during sync_history):
        let (paths5, srv5) = spawn_mock_host(
            &tmp,
            "deadui5",
            &hid,
            &"f".repeat(64),
            None,
            Arc::new(AtomicUsize::new(0)),
        );
        let rt5 = HostedRuntime::new_enabled(
            paths5.clone(),
            Some(PtyHostArtifact {
                source_path: PathBuf::from("/nonexistent/kaya-pty-host"),
                sha256: "f".repeat(64),
                version: "1.2.0".into(),
            }),
            "1.2.0".into(),
        );
        let core5 = Arc::clone(rt5.core.as_ref().unwrap());
        core5.manager.connect_existing_and_ensure_primary().unwrap();
        let conn5 = core5.manager.primary_conn().unwrap();
        let snaps5 = Arc::new(LiveAttachSnapshotStore::new());
        // Subcase 5a + 5c: block in sync_history -> fire agy_query (MUST NOT emit while pending!)
        // -> simulate on_session_exited lock-1 removing pane (BEFORE draining insert!) -> release
        // sync_history -> finish_ui_install cancels gate, returns attach_superseded, worker exits
        // and releases ledger, and on_session_exited lock-2 sees drain.is_cancelled()!
        let pid5 = PaneId::parse("pane-b7-races").unwrap();
        let hs5 = HostSessionId::parse("hs-b7-races").unwrap();
        let handles5 = insert_attaching_pane(&core5, &paths5, &pid5, &hid, &hs5, 5);
        // Attach a dummy fd so on_agy_query_with reaches the is_active() check.
        let dummy_pipe = std::fs::File::open("/dev/null").unwrap();
        core5.inner.lock().panes.get_mut(&pid5).unwrap().fg_fd =
            Some(kaya_core::pty::FgDetectFd::from_owned_with_shell_pid(
                dummy_pipe.into(),
                Some(std::process::id()),
            ));
        let (ev5, emit5) = collector();
        let ui5 = HostedUiDispatcher::spawn_staged_with_bound(
            "gui-b7-races".into(),
            1,
            8,
            Arc::clone(&ledger),
            Arc::clone(&emit5),
        )
        .unwrap();
        assert!(ui5.push_initial_bytes(b"MUST_NOT_LEAK_5A".to_vec()));
        let hb5 = handles5.1.lock().unwrap();
        let (c5_bg, s5_bg, h5_bg, p5_bg, hid5_bg, hs5_bg, cn5_bg) = (
            Arc::clone(&core5),
            Arc::clone(&snaps5),
            handles5.clone(),
            pid5.clone(),
            hid.clone(),
            hs5.clone(),
            Arc::clone(&conn5),
        );
        let w5 = std::thread::spawn(move || {
            let a5 = make_args(
                &p5_bg,
                &hid5_bg,
                &hs5_bg,
                5,
                1,
                b"SNAP_5A".to_vec(),
                b"VT_5A".to_vec(),
                h5_bg,
                ui5,
                emit5,
                cn5_bg,
            );
            finish_ui_install(&c5_bg, &s5_bg, a5)
        });
        assert!(wait_until(Duration::from_secs(3), || {
            snaps5.len() == 1
                && core5
                    .inner
                    .lock()
                    .panes
                    .get(&pid5)
                    .is_some_and(|p| p.ui.is_some())
        }));
        // [B7c] agy_query while UI is still pending MUST NOT emit!
        crate::pty_tauri::hosted_events::on_agy_query_with(
            &core5,
            &hid,
            &hs5,
            kaya_pty_protocol::AgyWireQuery {
                query_id: "q-pending".into(),
                candidate_pid: 1,
                candidate_started_at: 1,
                candidate_exe: Some("sh".into()),
                host_seq: 2,
                age_ms: 0,
            },
            |_, _, _| {
                Some(kaya_core::pty::agy_status::AgyQueryIdentity {
                    query_id: "q-pending".into(),
                    generation: "1".into(),
                })
            },
        );
        assert!(
            ev5.lock().unwrap().is_empty(),
            "agy_query must NOT emit before staged UI is activated"
        );
        // [B7a] Remove pane (mid-on_session_exited before draining insert) while worker is paused!
        let removed_pane = core5.inner.lock().panes.remove(&pid5).unwrap();
        let taken_ui = removed_pane.ui.unwrap();
        drop(hb5);
        let err5 = w5.join().unwrap().err().expect("must fail as superseded");
        assert_eq!(err5, "pty_host_attach_superseded");
        assert_eq!(snaps5.len(), 0);
        // Abandoned gate MUST be cancelled -> drain is_cancelled() & worker finishes releasing ledger!
        let drain5 = taken_ui.finish_eof();
        assert!(drain5.is_cancelled());
        drain5.join_worker();
        assert!(
            !ledger.snapshot().sessions.contains_key("gui-b7-races"),
            "abandoned staged worker must release ledger registration"
        );
        assert!(ev5.lock().unwrap().is_empty());

        // [B7 code==0 superseded AFTER on_session_exited parked drain AND Gen-2 replaced pane]:
        let pid5b = PaneId::parse("pane-b7-code0-drn-rep").unwrap();
        let hs5b_old = HostSessionId::parse("hs-b7-code0-old").unwrap();
        let hs5b_new = HostSessionId::parse("hs-b7-code0-new").unwrap();
        let handles5b = insert_attaching_pane(&core5, &paths5, &pid5b, &hid, &hs5b_old, 7);
        let (ev5b, emit5b) = collector();
        let ui5b = HostedUiDispatcher::spawn_staged_with_bound(
            "gui-b7-code0-old".into(),
            1,
            8,
            Arc::clone(&ledger),
            Arc::clone(&emit5b),
        )
        .unwrap();
        assert!(ui5b.push_initial_bytes(b"MUST_NOT_LEAK_5B".to_vec()));
        let hb5b = handles5b.1.lock().unwrap();
        let (c5b_bg, s5b_bg, h5b_bg, p5b_bg, hid5b_bg, hs5b_bg, cn5b_bg) = (
            Arc::clone(&core5),
            Arc::clone(&snaps5),
            handles5b.clone(),
            pid5b.clone(),
            hid.clone(),
            hs5b_old.clone(),
            Arc::clone(&conn5),
        );
        let w5b = std::thread::spawn(move || {
            let a5b = make_args(
                &p5b_bg,
                &hid5b_bg,
                &hs5b_bg,
                7,
                1,
                b"OLD_SNAP_5B".to_vec(),
                b"VT_5B".to_vec(),
                h5b_bg,
                ui5b,
                emit5b,
                cn5b_bg,
            );
            finish_ui_install(&c5b_bg, &s5b_bg, a5b)
        });
        assert!(wait_until(Duration::from_secs(3), || {
            snaps5.len() == 1
                && core5
                    .inner
                    .lock()
                    .panes
                    .get(&pid5b)
                    .is_some_and(|p| p.ui.is_some())
        }));
        // Real on_session_exited completes BOTH lock phases and parks gui-b7-code0-old in draining!
        handle_host_event(
            &Arc::downgrade(&core5),
            hid.clone(),
            HostEvent::SessionExited {
                host_session_id: hs5b_old.clone(),
                pane_id: pid5b.clone(),
                exit_code: Some(0),
            },
        );
        assert!(
            core5.inner.lock().draining.contains_key("gui-b7-code0-old"),
            "on_session_exited must have parked Gen-1 drain before Gen-2 arrives"
        );
        // Gen-2 now replaces pid5b and publishes its own snapshot!
        let _ = insert_attaching_pane(&core5, &paths5, &pid5b, &hid, &hs5b_new, 1);
        let gen2_snap_5b = snaps5
            .insert_owned(
                pid5b.as_str().into(),
                owner_key(&hid, &hs5b_new),
                b"GEN2_SNAP_5B".to_vec(),
                true,
            )
            .unwrap()
            .unwrap();
        // Release Gen-1 from sync_history -> MUST fail attach_superseded, remove & cancel drain,
        // release ledger, preserve Gen-2 snapshot, and emit ZERO stdout/eof!
        drop(hb5b);
        let err5b = w5b
            .join()
            .unwrap()
            .err()
            .expect("Gen-1 superseded after drain parking must fail");
        assert_eq!(err5b, "pty_host_attach_superseded");
        assert!(
            !core5.inner.lock().draining.contains_key("gui-b7-code0-old"),
            "superseded drain must be removed from draining map"
        );
        assert!(
            wait_until(Duration::from_secs(2), || {
                !ledger.snapshot().sessions.contains_key("gui-b7-code0-old")
            }),
            "cancelled superseded drain must release ledger registration"
        );
        assert_eq!(drain_snap(&snaps5, &gen2_snap_5b), "GEN2_SNAP_5B");
        assert!(
            ev5b.lock().unwrap().is_empty(),
            "superseded Gen-1 must emit ZERO stdout/eof"
        );

        // [B7b] code == 1 (ExitedDuringAttach): replacement pane installed during sync_history ->
        // old install MUST return attach_superseded, discard old snap, preserve replacement snap,
        // and emit ZERO events!
        let pid6 = PaneId::parse("pane-b7b-code1").unwrap();
        let hs6_old = HostSessionId::parse("hs-b7b-old").unwrap();
        let hs6_new = HostSessionId::parse("hs-b7b-new").unwrap();
        core5
            .inner
            .lock()
            .exited_sessions
            .push_front((hid.clone(), hs6_old.clone()));
        let alive6 = Arc::new(AtomicBool::new(false));
        let handles6 = (
            HostPtyMaster::new(80, 24),
            Arc::new(std::sync::Mutex::new(TerminalHistoryEntry::new(alive6))),
            Arc::new(PlMutex::new(0u64)),
            Arc::new(PlMutex::new(AgyDisplay::default())),
        );
        let (ev6, emit6) = collector();
        let ui6 = HostedUiDispatcher::spawn_staged_with_bound(
            "gui-b7b-old".into(),
            1,
            8,
            Arc::clone(&ledger),
            Arc::clone(&emit6),
        )
        .unwrap();
        assert!(ui6.push_initial_bytes(b"OLD_CODE1_NO_LEAK".to_vec()));
        let hb6 = handles6.1.lock().unwrap();
        let (c6_bg, s6_bg, h6_bg, p6_bg, hid6_bg, hs6_bg, cn6_bg) = (
            Arc::clone(&core5),
            Arc::clone(&snaps5),
            handles6.clone(),
            pid6.clone(),
            hid.clone(),
            hs6_old.clone(),
            Arc::clone(&conn5),
        );
        let w6 = std::thread::spawn(move || {
            let a6 = make_args(
                &p6_bg,
                &hid6_bg,
                &hs6_bg,
                1,
                1,
                b"OLD_SNAP_6".to_vec(),
                b"VT_6".to_vec(),
                h6_bg,
                ui6,
                emit6,
                cn6_bg,
            );
            finish_ui_install(&c6_bg, &s6_bg, a6)
        });
        assert!(wait_until(Duration::from_secs(3), || snaps5.len() == 1));
        // Install replacement Gen-2 pane + Gen-2 snapshot while old code==1 is in sync_history!
        let _ = insert_attaching_pane(&core5, &paths, &pid6, &hid, &hs6_new, 1);
        let gen2_snap = snaps5
            .insert_owned(
                pid6.as_str().into(),
                owner_key(&hid, &hs6_new),
                b"GEN2_SNAP".to_vec(),
                false,
            )
            .unwrap()
            .unwrap();
        drop(hb6);
        let err6 = w6
            .join()
            .unwrap()
            .err()
            .expect("superseded code==1 must fail");
        assert_eq!(err6, "pty_host_attach_superseded");
        assert_eq!(
            snaps5.len(),
            1,
            "old snap discarded while Gen-2 snap preserved"
        );
        assert_eq!(drain_snap(&snaps5, &gen2_snap), "GEN2_SNAP");
        std::thread::sleep(Duration::from_millis(40));
        assert!(ev6.lock().unwrap().is_empty());

        drop((conn5, core5, rt5, core, rt));
        let _ = srv5.join();
        let _ = srv.join();
    }

    #[test]
    fn try_reattach_syncs_scrollback_persistence_on_real_host_and_fails_closed_on_rpc_error() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = PtyHostPaths {
            control_dir: tmp.path().join("ctrl-sb"),
            runtime_dir: tmp.path().join("rt-sb"),
            terminal_dir: tmp.path().join("term-sb"),
        };
        let sha = "e".repeat(64);
        let host_id = HostId::parse("h-sb-sync").unwrap();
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
        let art = PtyHostArtifact {
            source_path: PathBuf::from("/unused"),
            sha256: sha.clone(),
            version: "1.2.0".into(),
        };
        let pane_id = PaneId::parse("pane-sb-sync").unwrap();
        let log_path = paths.terminal_dir.join("pane-sb-sync.log");
        let seed_rt = HostedRuntime::new_enabled(paths.clone(), Some(art.clone()), "4.0.0".into());
        let seed_core = Arc::clone(seed_rt.core.as_ref().unwrap());
        seed_core
            .manager
            .connect_existing_and_ensure_primary()
            .unwrap();
        let seed_conn = seed_core.manager.primary_conn().unwrap();
        let (ack, fd) = seed_conn
            .rpc(
                &ControlRequest::CreateSession {
                    pane_id: pane_id.clone(),
                    host_session_id: None,
                    shell: "/bin/sh".into(),
                    args: vec![
                        "-c".into(),
                        "printf 'BEFORE_SB_OFF\\r\\n'; exec /bin/sh".into(),
                    ],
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
        drop(fd);
        assert!(matches!(ack, ControlResponse::CreateSessionAck { .. }));
        assert!(wait_until(Duration::from_secs(3), || {
            std::fs::read_to_string(&log_path)
                .map(|s| s.contains("BEFORE_SB_OFF"))
                .unwrap_or(false)
        }));
        drop((seed_conn, seed_core, seed_rt));

        // Reconnect via Phase-1 (defaults scrollback_enabled=true), then Phase-2 reattach with Some(false).
        let rt = HostedRuntime::new_enabled(paths, Some(art), "4.0.0".into());
        let core = Arc::clone(rt.core.as_ref().unwrap());
        let attached =
            rt.backend_attach_surviving_sessions(&kaya_core::agents::catalog::Catalog::default());
        assert_eq!(attached.len(), 1);
        assert!(attached[0].scrollback_enabled.load(SeqCst));
        let snaps = LiveAttachSnapshotStore::new();
        let ledger = Arc::new(ParserCreditLedger::production());
        let (ev, emit) = collector();
        let out = match try_reattach_existing(
            &core,
            &pane_id,
            (80, 24),
            Some(false),
            Arc::clone(&ledger),
            emit,
            &snaps,
        ) {
            ReattachAttempt::Attached(o) => o,
            _ => panic!("expected reattach with Some(false) to succeed"),
        };
        assert!(
            !attached[0].scrollback_enabled.load(SeqCst),
            "reattach Some(false) must flip shared scrollback_enabled atomic to false"
        );
        attached[0]
            .writer
            .lock()
            .write_all(b"printf 'SECRET_AFTER_OFF\\r\\n'\n")
            .unwrap();
        assert!(wait_until(Duration::from_secs(3), || {
            stdout_chunks(&ev, &out.gui_session_id)
                .concat()
                .contains("SECRET_AFTER_OFF")
        }));
        std::thread::sleep(Duration::from_millis(80));
        let disk = std::fs::read_to_string(&log_path).unwrap_or_default();
        assert!(disk.contains("BEFORE_SB_OFF"));
        assert!(
            !disk.contains("SECRET_AFTER_OFF"),
            "SetScrollbackPersistence(false) must stop writing post-reattach output to disk: {disk:?}"
        );
        // Reverse boolean branch: reattach with Some(true) flips back to true and resumes disk writes!
        let (ev_on, emit_on) = collector();
        let out_on = match try_reattach_existing(
            &core,
            &pane_id,
            (80, 24),
            Some(true),
            Arc::clone(&ledger),
            emit_on,
            &snaps,
        ) {
            ReattachAttempt::Attached(o) => o,
            _ => panic!("expected reattach with Some(true) to succeed"),
        };
        assert!(attached[0].scrollback_enabled.load(SeqCst));
        attached[0]
            .writer
            .lock()
            .write_all(b"printf 'PERSIST_AFTER_ON\\r\\n'\n")
            .unwrap();
        assert!(wait_until(Duration::from_secs(3), || {
            stdout_chunks(&ev_on, &out_on.gui_session_id)
                .concat()
                .contains("PERSIST_AFTER_ON")
        }));
        assert!(
            wait_until(Duration::from_secs(3), || {
                std::fs::read_to_string(&log_path)
                    .map(|s| s.contains("PERSIST_AFTER_ON"))
                    .unwrap_or(false)
            }),
            "re-enabling scrollback persistence on reattach must resume disk writes"
        );
        let mgr_shutdown = Arc::clone(&core.manager);
        drop((attached, core, rt));
        mgr_shutdown.connect_existing_and_ensure_primary().unwrap();
        let _ = mgr_shutdown.shutdown_all(1500);
        assert!(wait_until(Duration::from_secs(3), || host.is_finished()));
        host.join();

        // Mock server rejecting SetScrollbackPersistence -> fails closed without AttachUi!
        let m_hid = HostId::parse("h-sb-err").unwrap();
        let m_paths = PtyHostPaths {
            control_dir: tmp.path().join("ctrl-sberr"),
            runtime_dir: tmp.path().join("rt-sberr"),
            terminal_dir: tmp.path().join("term-sberr"),
        };
        ensure_dir_0700(&m_paths.control_dir).unwrap();
        ensure_dir_0700(&m_paths.runtime_dir).unwrap();
        ensure_dir_0700(&m_paths.terminal_dir).unwrap();
        let tok_path = token_file_path(&m_paths.control_dir, &m_hid);
        std::fs::write(&tok_path, "d".repeat(64)).unwrap();
        std::fs::set_permissions(&tok_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let sock_path = socket_path_for(&m_paths.runtime_dir, &m_hid).unwrap();
        let listener = UnixListener::bind(&sock_path).unwrap();
        let pid = std::process::id();
        let started_at = kaya_pty_host::vt_state::process_started_at(pid as i32).max(1);
        {
            let _lk = ClientRegLock::acquire(&m_paths.control_dir).unwrap();
            write_manifest_atomic(
                &m_paths.control_dir,
                &RegistryManifest {
                    schema_version: 1,
                    hosts: vec![HostRecord {
                        host_id: m_hid.clone(),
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
        let attach_calls = Arc::new(AtomicUsize::new(0));
        let detach_calls = Arc::new(AtomicUsize::new(0));
        let (attach_s, detach_s) = (Arc::clone(&attach_calls), Arc::clone(&detach_calls));
        let hs_gone = HostSessionId::parse("hs-sb-gone").unwrap();
        let hs_gone_s = hs_gone.clone();
        let (m_hid_s, sha_s) = (m_hid.clone(), sha.clone());
        let srv = std::thread::spawn(move || {
            let Ok((stream, _)) = listener.accept() else {
                return;
            };
            while let Ok(Some(f)) = recv_frame_with_fd(&stream) {
                let Ok(req) = serde_json::from_slice::<ControlRequest>(&f.payload) else {
                    break;
                };
                match req {
                    ControlRequest::Hello { .. } => {
                        let resp = ControlResponse::HelloAck {
                            protocol_version: PTY_HOST_PROTOCOL_VERSION,
                            host_id: m_hid_s.clone(),
                            binary_version: "1.2.0".into(),
                            binary_sha256: sha_s.clone(),
                            role: HostRole::Primary,
                            sessions: vec![],
                        };
                        let _ = send_frame(
                            &stream,
                            FrameKind::ControlResp,
                            &serde_json::to_vec(&resp).unwrap(),
                        );
                    }
                    ControlRequest::SetScrollbackPersistence {
                        host_session_id, ..
                    } => {
                        if host_session_id == hs_gone_s {
                            let resp = ControlResponse::Error {
                                code: HostErrorCode::NotFound,
                                message: "session gone on draining host".into(),
                            };
                            let _ = send_frame(
                                &stream,
                                FrameKind::ControlResp,
                                &serde_json::to_vec(&resp).unwrap(),
                            );
                            // Simulate Draining host shutting down immediately after last-session NotFound!
                            break;
                        }
                        let resp = ControlResponse::Error {
                            code: HostErrorCode::Internal,
                            message: "sb rejected".into(),
                        };
                        let _ = send_frame(
                            &stream,
                            FrameKind::ControlResp,
                            &serde_json::to_vec(&resp).unwrap(),
                        );
                    }
                    ControlRequest::AttachUi { .. } => {
                        attach_s.fetch_add(1, SeqCst);
                        let _ = send_frame(
                            &stream,
                            FrameKind::ControlResp,
                            &serde_json::to_vec(&ControlResponse::Ok).unwrap(),
                        );
                    }
                    ControlRequest::DetachUi { .. } => {
                        detach_s.fetch_add(1, SeqCst);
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
                    _ => {
                        let _ = send_frame(
                            &stream,
                            FrameKind::ControlResp,
                            &serde_json::to_vec(&ControlResponse::Ok).unwrap(),
                        );
                    }
                }
            }
        });
        let m_rt = HostedRuntime::new_enabled(
            m_paths.clone(),
            Some(PtyHostArtifact {
                source_path: PathBuf::from("/unused"),
                sha256: sha,
                version: "1.2.0".into(),
            }),
            "4.0.0".into(),
        );
        let m_core = Arc::clone(m_rt.core.as_ref().unwrap());
        m_core
            .manager
            .connect_existing_and_ensure_primary()
            .unwrap();
        let m_pane = PaneId::parse("pane-sb-err").unwrap();
        let m_hs = HostSessionId::parse("hs-sb-err").unwrap();
        let _m_att = insert_attaching_pane(&m_core, &m_paths, &m_pane, &m_hid, &m_hs, 0);
        m_core
            .inner
            .lock()
            .panes
            .get_mut(&m_pane)
            .unwrap()
            .attaching_ui = false;
        let (_, em) = collector();
        assert!(matches!(
            try_reattach_existing(
                &m_core,
                &m_pane,
                (80, 24),
                Some(false),
                Arc::clone(&ledger),
                em,
                &snaps
            ),
            ReattachAttempt::Error(ref e) if e == "pty_host_set_scrollback_failed:Internal"
        ));
        assert_eq!(attach_calls.load(SeqCst), 0);
        assert_eq!(detach_calls.load(SeqCst), 0);
        assert!(m_core
            .inner
            .lock()
            .panes
            .get(&m_pane)
            .unwrap()
            .scrollback_enabled
            .load(SeqCst));

        // prev_sid.is_some() rollback MUST send DetachUi (and still zero AttachUi)!
        let prev_ui = HostedUiDispatcher::spawn(
            "gui-prev-sb".into(),
            0,
            Arc::clone(&ledger),
            Arc::new(|_| Ok(())),
        )
        .unwrap();
        m_core.inner.lock().panes.get_mut(&m_pane).unwrap().ui = Some(prev_ui);
        let (_, em2) = collector();
        assert!(matches!(
            try_reattach_existing(
                &m_core,
                &m_pane,
                (80, 24),
                Some(false),
                Arc::clone(&ledger),
                em2,
                &snaps
            ),
            ReattachAttempt::Error(ref e) if e == "pty_host_set_scrollback_failed:Internal"
        ));
        assert_eq!(attach_calls.load(SeqCst), 0);
        assert_eq!(detach_calls.load(SeqCst), 1);

        // SetScrollbackPersistence returning NotFound (even when Draining host closes stream next)
        // MUST immediately return FallthroughFresh with ZERO AttachUi RPCs + clean pane + tombstone!
        let p_gone = PaneId::parse("pane-sb-gone").unwrap();
        let _g_att = insert_attaching_pane(&m_core, &m_paths, &p_gone, &m_hid, &hs_gone, 0);
        m_core
            .inner
            .lock()
            .panes
            .get_mut(&p_gone)
            .unwrap()
            .attaching_ui = false;
        let (_, em3) = collector();
        assert!(matches!(
            try_reattach_existing(&m_core, &p_gone, (80, 24), Some(false), ledger, em3, &snaps),
            ReattachAttempt::FallthroughFresh
        ));
        assert_eq!(attach_calls.load(SeqCst), 0);
        assert!(!m_core.inner.lock().panes.contains_key(&p_gone));
        assert!(m_core
            .inner
            .lock()
            .exited_sessions
            .contains(&(m_hid, hs_gone)));
        drop((m_core, m_rt));
        let _ = srv.join();
    }
}
