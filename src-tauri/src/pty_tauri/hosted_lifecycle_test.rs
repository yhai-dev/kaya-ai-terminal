#[cfg(unix)]
mod unix_tests {
    use crate::pty_host_client::conn::{write_manifest_atomic, ClientRegLock};
    use crate::pty_host_client::manager::PtyHostPaths;
    use crate::pty_host_client::transport::{ensure_dir_0700, recv_frame_with_fd, send_frame};
    use crate::pty_host_client::PtyHostArtifact;
    use crate::pty_tauri::hosted::{HostedCreateOutcome, HostedCreateParams, HostedRuntime};
    use crate::pty_tauri::hosted_attach::attach_one_surviving_with_hook;
    use crate::pty_tauri::hosted_create::{
        try_create_or_attach_hosted, HOOK_AFTER_CREATE, HOOK_BEFORE_FINISH,
    };
    use crate::pty_tauri::hosted_events::handle_host_event;
    use crate::pty_tauri::hosted_reconcile::has_pending_orphan_for_pane;
    use crate::pty_tauri::hosted_scrollback::{
        delete_hosted_scrollback_off_lock, delete_hosted_scrollback_with_hook,
        inflight_fence_tombstone_count, lookup_hosted_scrollback, register_hosted_scrollback,
        retire_hosted_scrollback, try_lock_hosted_scrollback_path, HostedDeleteOutcome,
    };
    use crate::pty_tauri::hosted_snapshot::{LiveAttachSnapshotStore, PtyHostMode};
    use crate::pty_tauri::hosted_ui::{HostedUiEmitFn, HostedUiEvent, HOSTED_UI_CHANNEL_BOUND};
    use base64::Engine as _;
    use kaya_core::agents::catalog::Catalog;
    use kaya_core::pty::parser_credit::{CreditBudgets, ParserCreditLedger};
    use kaya_pty_host::ipc::send_frame_with_fd;
    use kaya_pty_host::server::{HostServer, HostServerConfig, HostServerHandle};
    use kaya_pty_protocol::{
        socket_path_for, token_file_path, ControlRequest, ControlResponse, FrameKind,
        HostErrorCode, HostEvent, HostId, HostRecord, HostRole, HostSessionId, PaneId,
        RegistryManifest, ScrollbackOffset, PTY_HOST_PROTOCOL_VERSION,
    };
    use std::io::Write;
    use std::os::fd::{AsRawFd, OwnedFd};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
    use std::sync::{mpsc, Arc, Mutex};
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
        let evs = Arc::new(Mutex::new(Vec::new()));
        let c = Arc::clone(&evs);
        let emit: HostedUiEmitFn = Arc::new(move |e| {
            c.lock().unwrap().push(e);
            Ok(())
        });
        (evs, emit)
    }

    fn stdout_joined(evs: &Arc<Mutex<Vec<HostedUiEvent>>>, sid: &str) -> String {
        evs.lock()
            .unwrap()
            .iter()
            .filter(|e| e.session_id == sid && e.kind == "stdout")
            .filter_map(|e| {
                base64::engine::general_purpose::STANDARD
                    .decode(&e.data)
                    .ok()
            })
            .map(|b| String::from_utf8_lossy(&b).into_owned())
            .collect::<Vec<_>>()
            .join("")
    }

    fn sh_params(pane_id: &str, scrollback_enabled: bool) -> HostedCreateParams {
        HostedCreateParams {
            pane_id: pane_id.to_owned(),
            shell: "/bin/sh".into(),
            args: Vec::new(),
            cwd: None,
            env: Vec::new(),
            zdotdir_path: None,
            cols: 80,
            rows: 24,
            scrollback_enabled,
        }
    }

    fn start_real_server(
        tmp: &tempfile::TempDir,
        tag: &str,
    ) -> (PtyHostPaths, PtyHostArtifact, HostId, HostServerHandle) {
        let paths = PtyHostPaths {
            control_dir: tmp.path().join(format!("ctrl-{tag}")),
            runtime_dir: tmp.path().join(format!("rt-{tag}")),
            terminal_dir: tmp.path().join(format!("term-{tag}")),
        };
        let sha = "e".repeat(64);
        let hid = HostId::parse(&format!("h-{tag}")).unwrap();
        let server = HostServer::start(HostServerConfig {
            host_id: hid.clone(),
            binary_version: "1.2.0".into(),
            binary_sha256: sha.clone(),
            control_dir: paths.control_dir.clone(),
            runtime_dir: paths.runtime_dir.clone(),
            terminal_dir: paths.terminal_dir.clone(),
            idle_grace: Duration::from_secs(60),
            initial_role: HostRole::Primary,
        })
        .unwrap();
        let art = PtyHostArtifact {
            source_path: PathBuf::from("/nonexistent/kaya-pty-host"),
            sha256: sha,
            version: "1.2.0".into(),
        };
        (paths, art, hid, server)
    }

    fn pipe_writer_closed(read_fd: &OwnedFd) -> bool {
        // 同步在服务端发送 CloseSession 响应前轮询（调用方阻塞于 conn.rpc，不会提前释放 fd），
        // 容忍并行测试线程 fork()..execve() 瞬间继承 FD_CLOEXEC 的微秒级窗口。
        wait_until(Duration::from_millis(80), || {
            let mut b = [0u8; 1];
            unsafe { libc::read(read_fd.as_raw_fd(), b.as_mut_ptr().cast(), 1) == 0 }
        })
    }

    #[test]
    fn detach_ui_preserves_shell_zero_eof_and_stale_gui_never_clobbers_replacement() {
        let tmp = tempfile::tempdir().unwrap();
        let (paths, art, _hid, server) = start_real_server(&tmp, "det");
        let rt = HostedRuntime::new_enabled(paths, Some(art), "1.2.0".into());
        let ledger = Arc::new(ParserCreditLedger::default());
        let snaps = LiveAttachSnapshotStore::new();

        let (ev1, emit1) = collector();
        let out1 = match rt.try_create_or_attach_hosted(
            sh_params("pane-det-1", true),
            Arc::clone(&ledger),
            emit1,
            &snaps,
        ) {
            HostedCreateOutcome::Attached(o) => o,
            _ => panic!("create failed"),
        };
        let fresh = out1.fresh_entry.unwrap();
        {
            let mut w = fresh.writer.lock();
            w.write_all(b"export DET_VAR=ALIVE_OK; echo READY_1\n")
                .unwrap();
            w.flush().unwrap();
        }
        assert!(wait_until(Duration::from_secs(5), || {
            stdout_joined(&ev1, &out1.gui_session_id).contains("READY_1")
        }));

        // Detach UI #1 -> returns Some("pane-det-1"), zero EOF, credit retired, shell stays alive!
        assert_eq!(
            rt.detach_ui_by_gui_session_id(&out1.gui_session_id, &snaps)
                .as_deref(),
            Some("pane-det-1")
        );
        assert!(rt
            .detach_ui_by_gui_session_id("unknown-gui", &snaps)
            .is_none());
        assert!(!rt.note_credit_released(&out1.gui_session_id, 1, 32));
        std::thread::sleep(Duration::from_millis(50));
        assert!(!ev1.lock().unwrap().iter().any(|e| e.kind == "eof"));
        assert!(fresh.alive.load(SeqCst));

        // Reattach UI #2 on the same live shell!
        let (ev2, emit2) = collector();
        let out2 = match rt.try_create_or_attach_hosted(
            sh_params("pane-det-1", true),
            Arc::clone(&ledger),
            emit2,
            &snaps,
        ) {
            HostedCreateOutcome::Attached(o) => o,
            _ => panic!("reattach failed"),
        };
        assert!(out2.reattached);
        assert!(out2.live_snapshot_id.is_some());

        // Stale detach OR stale close on gui1 MUST return None/false and leave UI #2 + shell intact!
        assert!(rt
            .detach_ui_by_gui_session_id(&out1.gui_session_id, &snaps)
            .is_none());
        assert!(!rt.close_hosted_session(&out1.gui_session_id, &snaps));
        {
            let mut w = fresh.writer.lock();
            w.write_all(b"echo \"STILL=$DET_VAR\"\n").unwrap();
            w.flush().unwrap();
        }
        assert!(wait_until(Duration::from_secs(5), || {
            stdout_joined(&ev2, &out2.gui_session_id).contains("STILL=ALIVE_OK")
        }));

        drop(fresh);
        let _ = rt.core.as_ref().unwrap().manager.shutdown_all(1500);
        drop(rt);
        server.request_shutdown();
        server.join();
    }

    #[test]
    fn close_hosted_session_by_gui_and_pane_reaps_host_retires_scrollback_and_drops_fg_fd_first() {
        let tmp = tempfile::tempdir().unwrap();
        let (paths, art, hid, server) = start_real_server(&tmp, "cls");
        let rt = HostedRuntime::new_enabled(paths.clone(), Some(art.clone()), "1.2.0".into());
        let ledger = Arc::new(ParserCreditLedger::default());
        let snaps = LiveAttachSnapshotStore::new();

        // 1. Close by gui_session_id on real HostServer -> reaps shell, retires scrollback, 0 EOF.
        let (ev1, emit1) = collector();
        let out1 = match rt.try_create_or_attach_hosted(
            sh_params("pane-cls-1", true),
            Arc::clone(&ledger),
            emit1,
            &snaps,
        ) {
            HostedCreateOutcome::Attached(o) => o,
            _ => panic!("create 1 failed"),
        };
        let log1 = paths.terminal_dir.join("pane-cls-1.log");
        assert!(lookup_hosted_scrollback(&log1, None).is_some());
        let fresh1 = out1.fresh_entry.unwrap();
        let alive1 = Arc::clone(&fresh1.alive);
        drop(fresh1); // Caller drops PtyEntry (incl. hosted_fg_fd) before closing hosted session.
        assert!(rt.close_hosted_session(&out1.gui_session_id, &snaps));
        assert!(!alive1.load(SeqCst));
        assert!(lookup_hosted_scrollback(&log1, None).is_none());
        assert!(!rt.close_hosted_session("nonexistent", &snaps));
        std::thread::sleep(Duration::from_millis(40));
        assert!(!ev1.lock().unwrap().iter().any(|e| e.kind == "eof"));

        // 2. Detach UI then close by pane_id -> reaps second shell leaving 0 live sessions on host!
        let (_, emit2) = collector();
        let out2 = match rt.try_create_or_attach_hosted(
            sh_params("pane-cls-2", true),
            Arc::clone(&ledger),
            emit2,
            &snaps,
        ) {
            HostedCreateOutcome::Attached(o) => o,
            _ => panic!("create 2 failed"),
        };
        drop(out2.fresh_entry);
        assert_eq!(
            rt.detach_ui_by_gui_session_id(&out2.gui_session_id, &snaps)
                .as_deref(),
            Some("pane-cls-2")
        );
        assert!(rt.close_hosted_session("pane-cls-2", &snaps));
        let check_c = rt
            .core
            .as_ref()
            .unwrap()
            .manager
            .dial_manifest_host(&hid)
            .unwrap()
            .unwrap();
        assert!(check_c.initial_sessions.is_empty());
        check_c.close_client();
        drop(rt);
        server.request_shutdown();
        server.join();

        // 3. Mock host with CLOEXEC UnixStream::pair fg_fd + 1st CloseSession failing ->
        // verifies pane_state.fg_fd dropped BEFORE CloseSession, orphan retained on failure,
        // and 2nd close_hosted_session("pane-cls-retry") completes cleanup!
        let sha = "a".repeat(64);
        let m_hid = HostId::parse("h-cls-fg").unwrap();
        let m_paths = PtyHostPaths {
            control_dir: tmp.path().join("ctrl-clsfg"),
            runtime_dir: tmp.path().join("rt-clsfg"),
            terminal_dir: tmp.path().join("term-clsfg"),
        };
        ensure_dir_0700(&m_paths.control_dir).unwrap();
        ensure_dir_0700(&m_paths.runtime_dir).unwrap();
        ensure_dir_0700(&m_paths.terminal_dir).unwrap();
        let tok = token_file_path(&m_paths.control_dir, &m_hid);
        std::fs::write(&tok, "a".repeat(64)).unwrap();
        std::fs::set_permissions(&tok, std::fs::Permissions::from_mode(0o600)).unwrap();
        let sock = socket_path_for(&m_paths.runtime_dir, &m_hid).unwrap();
        let listener = UnixListener::bind(&sock).unwrap();
        listener.set_nonblocking(true).unwrap();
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
                        socket_path: sock.to_string_lossy().into_owned(),
                        token_file: tok.to_string_lossy().into_owned(),
                        role: HostRole::Primary,
                    }],
                },
            )
            .unwrap();
        }
        let fg_closed = Arc::new(AtomicBool::new(false));
        let close_calls = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let (fg_s, cc_s, stop_s, hid_s, sha_s) = (
            Arc::clone(&fg_closed),
            Arc::clone(&close_calls),
            Arc::clone(&stop),
            m_hid,
            sha.clone(),
        );
        let srv = std::thread::spawn(move || {
            let mut fg_r: Option<OwnedFd> = None;
            let dl = Instant::now() + Duration::from_secs(10);
            while !stop_s.load(SeqCst) && Instant::now() < dl {
                let Ok((stream, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                };
                let _ = stream.set_nonblocking(false);
                while let Ok(Some(f)) = recv_frame_with_fd(&stream) {
                    let Ok(req) = serde_json::from_slice::<ControlRequest>(&f.payload) else {
                        break;
                    };
                    match req {
                        ControlRequest::Hello { .. } => {
                            let r = ControlResponse::HelloAck {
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
                                &serde_json::to_vec(&r).unwrap(),
                            );
                        }
                        ControlRequest::CreateSession {
                            host_session_id, ..
                        } => {
                            let (r, w) = UnixStream::pair().unwrap();
                            r.set_nonblocking(true).unwrap();
                            fg_r = Some(OwnedFd::from(r));
                            let wfd = OwnedFd::from(w);
                            let resp = ControlResponse::CreateSessionAck {
                                host_session_id: host_session_id.unwrap(),
                                shell_pid: Some(4141),
                                offset: ScrollbackOffset::default(),
                            };
                            let _ = send_frame_with_fd(
                                &stream,
                                FrameKind::ControlResp,
                                &serde_json::to_vec(&resp).unwrap(),
                                Some(wfd.as_raw_fd()),
                            );
                            drop(wfd);
                        }
                        ControlRequest::AttachUi {
                            host_session_id, ..
                        } => {
                            let resp = ControlResponse::AttachUiAck {
                                host_session_id,
                                snapshot_seq: 0,
                                primary_scrollback_tail: vec![],
                                vt_state_snapshot: vec![],
                                agy_status: None,
                            };
                            let _ = send_frame(
                                &stream,
                                FrameKind::ControlResp,
                                &serde_json::to_vec(&resp).unwrap(),
                            );
                        }
                        ControlRequest::CloseSession { .. } => {
                            let n = cc_s.fetch_add(1, SeqCst) + 1;
                            if n == 1 {
                                fg_s.store(fg_r.as_ref().is_some_and(pipe_writer_closed), SeqCst);
                                let resp = ControlResponse::Error {
                                    code: HostErrorCode::Internal,
                                    message: "busy".into(),
                                };
                                let _ = send_frame(
                                    &stream,
                                    FrameKind::ControlResp,
                                    &serde_json::to_vec(&resp).unwrap(),
                                );
                            } else {
                                let _ = send_frame(
                                    &stream,
                                    FrameKind::ControlResp,
                                    &serde_json::to_vec(&ControlResponse::Ok).unwrap(),
                                );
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
        let m_rt = HostedRuntime::new_enabled(
            m_paths,
            Some(PtyHostArtifact {
                source_path: PathBuf::from("/unused"),
                sha256: sha,
                version: "1.2.0".into(),
            }),
            "1.2.0".into(),
        );
        let (_, emit_m) = collector();
        let out_m = match m_rt.try_create_or_attach_hosted(
            sh_params("pane-cls-retry", false),
            ledger,
            emit_m,
            &snaps,
        ) {
            HostedCreateOutcome::Attached(o) => o,
            _ => panic!("mock create failed"),
        };
        drop(out_m.fresh_entry);
        assert!(m_rt.close_hosted_session(&out_m.gui_session_id, &snaps));
        assert!(
            fg_closed.load(SeqCst),
            "fg_fd must drop before CloseSession"
        );
        let pane_retry = PaneId::parse("pane-cls-retry").unwrap();
        assert!(has_pending_orphan_for_pane(
            m_rt.core.as_ref().unwrap(),
            &pane_retry
        ));
        // Second close by pane_id reconciles the retained orphan!
        assert!(m_rt.close_hosted_session("pane-cls-retry", &snaps));
        assert!(!has_pending_orphan_for_pane(
            m_rt.core.as_ref().unwrap(),
            &pane_retry
        ));
        assert_eq!(close_calls.load(SeqCst), 2);
        drop(m_rt);
        stop.store(true, SeqCst);
        let _ = srv.join();
    }

    #[test]
    fn resize_hosted_pane_runs_off_core_inner_and_updates_master_and_history() {
        let tmp = tempfile::tempdir().unwrap();
        let sha = "c".repeat(64);
        let hid = HostId::parse("h-rsz").unwrap();
        let paths = PtyHostPaths {
            control_dir: tmp.path().join("ctrl-rsz"),
            runtime_dir: tmp.path().join("rt-rsz"),
            terminal_dir: tmp.path().join("term-rsz"),
        };
        ensure_dir_0700(&paths.control_dir).unwrap();
        ensure_dir_0700(&paths.runtime_dir).unwrap();
        ensure_dir_0700(&paths.terminal_dir).unwrap();
        let tok = token_file_path(&paths.control_dir, &hid);
        std::fs::write(&tok, "a".repeat(64)).unwrap();
        std::fs::set_permissions(&tok, std::fs::Permissions::from_mode(0o600)).unwrap();
        let sock = socket_path_for(&paths.runtime_dir, &hid).unwrap();
        let listener = UnixListener::bind(&sock).unwrap();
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
        let (rsz_in_tx, rsz_in_rx) = mpsc::channel::<(u16, u16)>();
        let (rsz_go_tx, rsz_go_rx) = mpsc::channel::<bool>();
        let (hid_s, sha_s) = (hid, sha.clone());
        let srv = std::thread::spawn(move || {
            let Ok((stream, _)) = listener.accept() else {
                return;
            };
            while let Ok(Some(f)) = recv_frame_with_fd(&stream) {
                let Ok(req) = serde_json::from_slice::<ControlRequest>(&f.payload) else {
                    break;
                };
                let resp = match req {
                    ControlRequest::Hello { .. } => ControlResponse::HelloAck {
                        protocol_version: PTY_HOST_PROTOCOL_VERSION,
                        host_id: hid_s.clone(),
                        binary_version: "1.2.0".into(),
                        binary_sha256: sha_s.clone(),
                        role: HostRole::Primary,
                        sessions: vec![],
                    },
                    ControlRequest::CreateSession {
                        host_session_id, ..
                    } => ControlResponse::CreateSessionAck {
                        host_session_id: host_session_id.unwrap(),
                        shell_pid: Some(4242),
                        offset: ScrollbackOffset::default(),
                    },
                    ControlRequest::AttachUi {
                        host_session_id, ..
                    } => ControlResponse::AttachUiAck {
                        host_session_id,
                        snapshot_seq: 0,
                        primary_scrollback_tail: vec![],
                        vt_state_snapshot: vec![],
                        agy_status: None,
                    },
                    ControlRequest::Resize { cols, rows, .. } => {
                        let _ = rsz_in_tx.send((cols, rows));
                        let ok = rsz_go_rx
                            .recv_timeout(Duration::from_secs(5))
                            .unwrap_or(false);
                        if ok {
                            ControlResponse::Ok
                        } else {
                            ControlResponse::Error {
                                code: HostErrorCode::Internal,
                                message: "resize err".into(),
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
            "1.2.0".into(),
        );
        let core = Arc::clone(rt.core.as_ref().unwrap());
        let ledger = Arc::new(ParserCreditLedger::default());
        let snaps = LiveAttachSnapshotStore::new();
        let (_, emit) = collector();
        let out = match rt.try_create_or_attach_hosted(
            sh_params("pane-rsz", false),
            Arc::clone(&ledger),
            emit,
            &snaps,
        ) {
            HostedCreateOutcome::Attached(o) => o,
            _ => panic!("create failed"),
        };
        let fresh = out.fresh_entry.unwrap();
        let _ = fresh.history_entry.lock().unwrap().feed(b"init");
        let sid = out.gui_session_id.clone();

        // Spawn resize in background; while paused in RPC, core.inner.try_lock() MUST succeed,
        // AND a second concurrent resize on the SAME gui_sid MUST wait on ui_rpc_lock (zero
        // second Resize RPC until the first finishes!) so master + history_entry match host order!
        let core_bg = Arc::clone(&core);
        let sid_bg = sid.clone();
        let bg = std::thread::spawn(move || {
            super::super::resize_hosted_pane(&core_bg, &sid_bg, 132, 41)
        });
        assert_eq!(
            rsz_in_rx.recv_timeout(Duration::from_secs(3)).unwrap(),
            (132, 41)
        );
        assert!(
            core.inner.try_lock().is_some(),
            "resize_hosted_pane MUST drop core.inner before Resize RPC"
        );
        let core_conc = Arc::clone(&core);
        let sid_conc = sid.clone();
        let bg_conc = std::thread::spawn(move || {
            super::super::resize_hosted_pane(&core_conc, &sid_conc, 144, 48)
        });
        assert!(
            rsz_in_rx.recv_timeout(Duration::from_millis(60)).is_err(),
            "second concurrent resize must serialize on ui_rpc_lock until first finishes"
        );
        let _ = rsz_go_tx.send(true);
        assert_eq!(bg.join().unwrap().unwrap(), true);
        assert_eq!(
            rsz_in_rx.recv_timeout(Duration::from_secs(3)).unwrap(),
            (144, 48)
        );
        let _ = rsz_go_tx.send(true);
        assert_eq!(bg_conc.join().unwrap().unwrap(), true);
        let sz = fresh.master.get_size().unwrap();
        assert_eq!((sz.cols, sz.rows), (144, 48));
        {
            let snap = fresh.history_entry.lock().unwrap().live_snapshot().unwrap();
            assert_eq!((snap.cols, snap.rows), (144, 48));
        }

        // Reattach UI #2 -> stale gui_sid #1 MUST return Ok(false) with ZERO Resize RPCs and leave
        // UI #2's size intact on master & history_entry!
        let (_, emit2) = collector();
        let out2 = match rt.try_create_or_attach_hosted(
            sh_params("pane-rsz", false),
            Arc::clone(&ledger),
            emit2,
            &snaps,
        ) {
            HostedCreateOutcome::Attached(o) => o,
            _ => panic!("reattach failed"),
        };
        assert!(out2.reattached);
        assert_eq!(rt.resize_hosted_pane(&sid, 99, 25).unwrap(), false);
        assert!(
            rsz_in_rx.try_recv().is_err(),
            "stale gui_sid must emit ZERO Resize RPCs"
        );
        assert_eq!(
            (
                fresh.master.get_size().unwrap().cols,
                fresh.master.get_size().unwrap().rows
            ),
            (80, 24)
        );
        let sid2 = out2.gui_session_id;

        // Unknown sid -> Ok(false); host error -> Err; dead pane -> Err!
        assert_eq!(rt.resize_hosted_pane("unknown", 80, 24).unwrap(), false);
        let core_bg2 = Arc::clone(&core);
        let sid_bg2 = sid2.clone();
        let bg2 = std::thread::spawn(move || {
            super::super::resize_hosted_pane(&core_bg2, &sid_bg2, 90, 30)
        });
        let _ = rsz_in_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        let _ = rsz_go_tx.send(false);
        assert_eq!(
            bg2.join().unwrap().unwrap_err(),
            "pty_host_resize_failed:Internal"
        );
        fresh.alive.store(false, SeqCst);
        assert_eq!(
            rt.resize_hosted_pane(&sid2, 80, 24).unwrap_err(),
            "session is not alive"
        );

        drop((fresh, core, rt));
        let _ = srv.join();
    }

    #[test]
    fn set_scrollback_persistence_all_toggles_both_directions_on_real_host() {
        let tmp = tempfile::tempdir().unwrap();
        let (paths, art, _hid, server) = start_real_server(&tmp, "all");
        let rt = HostedRuntime::new_enabled(paths.clone(), Some(art.clone()), "1.2.0".into());
        let ledger = Arc::new(ParserCreditLedger::default());
        let snaps = LiveAttachSnapshotStore::new();

        // 1. set_scrollback_persistence_all toggles false & true across 2 live panes on real HostServer.
        let (ev1, emit1) = collector();
        let (ev2, emit2) = collector();
        let o1 = match rt.try_create_or_attach_hosted(
            sh_params("pane-all-1", true),
            Arc::clone(&ledger),
            emit1,
            &snaps,
        ) {
            HostedCreateOutcome::Attached(o) => o,
            _ => panic!("create 1 failed"),
        };
        let o2 = match rt.try_create_or_attach_hosted(
            sh_params("pane-all-2", true),
            Arc::clone(&ledger),
            emit2,
            &snaps,
        ) {
            HostedCreateOutcome::Attached(o) => o,
            _ => panic!("create 2 failed"),
        };
        let (f1, f2) = (o1.fresh_entry.unwrap(), o2.fresh_entry.unwrap());
        rt.set_scrollback_persistence_all(false);
        assert!(!f1.scrollback_enabled.load(SeqCst));
        assert!(!f2.scrollback_enabled.load(SeqCst));
        f1.writer
            .lock()
            .write_all(b"printf 'OFF_MARKER_1\\r\\n'\n")
            .unwrap();
        f2.writer
            .lock()
            .write_all(b"printf 'OFF_MARKER_2\\r\\n'\n")
            .unwrap();
        assert!(wait_until(Duration::from_secs(5), || {
            stdout_joined(&ev1, &o1.gui_session_id).contains("OFF_MARKER_1")
                && stdout_joined(&ev2, &o2.gui_session_id).contains("OFF_MARKER_2")
        }));
        std::thread::sleep(Duration::from_millis(80));
        let log1 = paths.terminal_dir.join("pane-all-1.log");
        let log2 = paths.terminal_dir.join("pane-all-2.log");
        assert!(!std::fs::read_to_string(&log1)
            .unwrap_or_default()
            .contains("OFF_MARKER_1"));
        assert!(!std::fs::read_to_string(&log2)
            .unwrap_or_default()
            .contains("OFF_MARKER_2"));

        rt.set_scrollback_persistence_all(true);
        assert!(f1.scrollback_enabled.load(SeqCst));
        assert!(f2.scrollback_enabled.load(SeqCst));
        f1.writer
            .lock()
            .write_all(b"printf 'ON_MARKER_1\\r\\n'\n")
            .unwrap();
        assert!(wait_until(Duration::from_secs(5), || {
            std::fs::read_to_string(&log1)
                .unwrap_or_default()
                .contains("ON_MARKER_1")
        }));

        drop((f1, f2));
        let _ = rt.core.as_ref().unwrap().manager.shutdown_all(1500);
        drop(rt);
        assert!(wait_until(Duration::from_secs(5), || server.is_finished()));
        server.join();
    }

    #[test]
    fn r2_shutting_down_close_credit_blocked_drain_cancel_and_serialized_scrollback_toggle() {
        let tmp = tempfile::tempdir().unwrap();
        let sha = "7".repeat(64);
        let hid = HostId::parse("h-r2-lc").unwrap();
        let paths = PtyHostPaths {
            control_dir: tmp.path().join("ctrl-r2lc"),
            runtime_dir: tmp.path().join("rt-r2lc"),
            terminal_dir: tmp.path().join("term-r2lc"),
        };
        ensure_dir_0700(&paths.control_dir).unwrap();
        ensure_dir_0700(&paths.runtime_dir).unwrap();
        ensure_dir_0700(&paths.terminal_dir).unwrap();
        let tok = token_file_path(&paths.control_dir, &hid);
        std::fs::write(&tok, "a".repeat(64)).unwrap();
        std::fs::set_permissions(&tok, std::fs::Permissions::from_mode(0o600)).unwrap();
        let sock = socket_path_for(&paths.runtime_dir, &hid).unwrap();
        let listener = UnixListener::bind(&sock).unwrap();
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
        let close_calls = Arc::new(AtomicUsize::new(0));
        let sb_wire = Arc::new(Mutex::new(Vec::<bool>::new()));
        let (sb_in_tx, sb_in_rx) = mpsc::channel::<bool>();
        let (sb_go_tx, sb_go_rx) = mpsc::channel::<()>();
        let (cc_s, sb_w, hid_s, sha_s) = (
            Arc::clone(&close_calls),
            Arc::clone(&sb_wire),
            hid.clone(),
            sha.clone(),
        );
        let srv = std::thread::spawn(move || {
            let Ok((stream, _)) = listener.accept() else {
                return;
            };
            let mut sb_n = 0usize;
            while let Ok(Some(f)) = recv_frame_with_fd(&stream) {
                let Ok(req) = serde_json::from_slice::<ControlRequest>(&f.payload) else {
                    break;
                };
                let resp = match req {
                    ControlRequest::Hello { .. } => ControlResponse::HelloAck {
                        protocol_version: PTY_HOST_PROTOCOL_VERSION,
                        host_id: hid_s.clone(),
                        binary_version: "1.2.0".into(),
                        binary_sha256: sha_s.clone(),
                        role: HostRole::Primary,
                        sessions: vec![],
                    },
                    ControlRequest::CreateSession {
                        host_session_id, ..
                    } => ControlResponse::CreateSessionAck {
                        host_session_id: host_session_id.unwrap(),
                        shell_pid: Some(5050),
                        offset: ScrollbackOffset::default(),
                    },
                    ControlRequest::AttachUi {
                        host_session_id, ..
                    } => ControlResponse::AttachUiAck {
                        host_session_id,
                        snapshot_seq: 0,
                        primary_scrollback_tail: vec![],
                        vt_state_snapshot: vec![],
                        agy_status: None,
                    },
                    ControlRequest::SetScrollbackPersistence { enabled, .. } => {
                        sb_n += 1;
                        sb_w.lock().unwrap().push(enabled);
                        let _ = sb_in_tx.send(enabled);
                        if sb_n == 1 {
                            let _ = sb_go_rx.recv_timeout(Duration::from_secs(5));
                        }
                        ControlResponse::Ok
                    }
                    ControlRequest::CloseSession { .. } => {
                        cc_s.fetch_add(1, SeqCst);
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
            "1.2.0".into(),
        );
        let core = Arc::clone(rt.core.as_ref().unwrap());
        let snaps = LiveAttachSnapshotStore::new();

        // [B4] Concurrent set_scrollback_persistence_all(false) vs (true) serialized under ui_rpc_lock!
        let big_ledger = Arc::new(ParserCreditLedger::default());
        let out_sb = match rt.try_create_or_attach_hosted(
            sh_params("pane-sb-ser", true),
            Arc::clone(&big_ledger),
            collector().1,
            &snaps,
        ) {
            HostedCreateOutcome::Attached(o) => o,
            _ => panic!("create pane-sb-ser failed"),
        };
        let fresh_sb = out_sb.fresh_entry.unwrap();
        let core_t1 = Arc::clone(&core);
        let t_off = std::thread::spawn(move || {
            super::super::set_scrollback_persistence_all(&core_t1, false)
        });
        assert_eq!(
            sb_in_rx.recv_timeout(Duration::from_secs(3)).unwrap(),
            false
        );
        let core_t2 = Arc::clone(&core);
        let t_on = std::thread::spawn(move || {
            super::super::set_scrollback_persistence_all(&core_t2, true)
        });
        assert!(
            sb_in_rx.recv_timeout(Duration::from_millis(60)).is_err(),
            "second SetScrollbackPersistence must wait on per-pane ui_rpc_lock"
        );
        let _ = sb_go_tx.send(());
        t_off.join().unwrap();
        assert_eq!(sb_in_rx.recv_timeout(Duration::from_secs(3)).unwrap(), true);
        t_on.join().unwrap();
        assert_eq!(*sb_wire.lock().unwrap(), vec![false, true]);
        assert!(
            fresh_sb.scrollback_enabled.load(SeqCst),
            "local scrollback_enabled atomic must match last serialized wire state"
        );

        // [B3] Credit-exhausted dispatcher + SessionExited -> atomic draining handoff cancelled by
        // detach_ui_by_gui_session_id (zero EOF, ledger released, draining empty)!
        let tight_ledger = Arc::new(ParserCreditLedger::new(CreditBudgets {
            per_session_bytes: 32,
            per_session_frames: 1,
            global_bytes: 64,
            global_frames: 4,
        }));
        let (ev_cr, emit_cr) = collector();
        let out_cr = match rt.try_create_or_attach_hosted(
            sh_params("pane-cr-drain", false),
            Arc::clone(&tight_ledger),
            emit_cr,
            &snaps,
        ) {
            HostedCreateOutcome::Attached(o) => o,
            _ => panic!("create pane-cr-drain failed"),
        };
        let hs_cr =
            HostSessionId::parse(&out_cr.fresh_entry.as_ref().unwrap().host_session_id).unwrap();
        let weak = Arc::downgrade(&core);
        handle_host_event(
            &weak,
            hid.clone(),
            HostEvent::OutputChunk {
                host_session_id: hs_cr.clone(),
                host_seq: 1,
                data: b"12345678".to_vec(),
                offset: ScrollbackOffset::default(),
            },
        );
        // Wait for chunk 1 to emit & consume the sole frame budget BEFORE pushing chunk 2,
        // preventing worker coalescing of chunks 1+2 into a single frame!
        assert!(wait_until(Duration::from_secs(3), || {
            stdout_joined(&ev_cr, &out_cr.gui_session_id).contains("12345678")
        }));
        handle_host_event(
            &weak,
            hid.clone(),
            HostEvent::OutputChunk {
                host_session_id: hs_cr.clone(),
                host_seq: 2,
                data: b"ABCDEFGH".to_vec(),
                offset: ScrollbackOffset::default(),
            },
        );
        handle_host_event(
            &weak,
            hid.clone(),
            HostEvent::SessionExited {
                host_session_id: hs_cr,
                pane_id: PaneId::parse("pane-cr-drain").unwrap(),
                exit_code: Some(0),
            },
        );
        assert!(core
            .inner
            .lock()
            .draining
            .contains_key(&out_cr.gui_session_id));
        assert!(rt
            .detach_ui_by_gui_session_id(&out_cr.gui_session_id, &snaps)
            .is_none());
        assert!(core.inner.lock().draining.is_empty());
        assert!(!ev_cr.lock().unwrap().iter().any(|e| e.kind == "eof"));
        assert!(matches!(
            tight_ledger.reset(&out_cr.gui_session_id, "probe"),
            kaya_core::pty::parser_credit::ResetOutcome::UnknownSession
        ));

        // [B2] Pane disappearance before ui_rpc_lock (!by_gui) loops back to reconcile pending orphan!
        let out_dis = match rt.try_create_or_attach_hosted(
            sh_params("pane-disappear", false),
            Arc::clone(&big_ledger),
            collector().1,
            &snaps,
        ) {
            HostedCreateOutcome::Attached(o) => o,
            _ => panic!("create pane-disappear failed"),
        };
        let pid_dis = PaneId::parse("pane-disappear").unwrap();
        let hs_dis =
            HostSessionId::parse(&out_dis.fresh_entry.as_ref().unwrap().host_session_id).unwrap();
        let lk_dis = Arc::clone(&core.inner.lock().panes.get(&pid_dis).unwrap().ui_rpc_lock);
        let held_dis = lk_dis.lock();
        let core_dis = Arc::clone(&core);
        let t_dis = std::thread::spawn(move || {
            let s = LiveAttachSnapshotStore::new();
            super::super::close_hosted_session(&core_dis, "pane-disappear", &s)
        });
        std::thread::sleep(Duration::from_millis(30));
        // Transition pane out of panes into pending_orphan_closes/panes while close waits on lock!
        {
            let mut g = core.inner.lock();
            g.panes.remove(&pid_dis);
            g.session_to_pane.remove(&(hid.clone(), hs_dis.clone()));
            g.pending_orphan_closes
                .insert((hid.clone(), hs_dis.clone()));
            g.pending_orphan_panes
                .insert((hid.clone(), hs_dis), pid_dis.clone());
        }
        core.manager.unregister_pane_if_match(
            &pid_dis,
            &hid,
            &HostSessionId::parse(&out_dis.fresh_entry.as_ref().unwrap().host_session_id).unwrap(),
        );
        let cc_before_dis = close_calls.load(SeqCst);
        drop(held_dis);
        assert!(
            t_dis.join().unwrap(),
            "!by_gui disappearance must loop and reconcile orphan"
        );
        assert_eq!(close_calls.load(SeqCst), cc_before_dis + 1);
        assert!(!has_pending_orphan_for_pane(&core, &pid_dis));

        // [B2] shutting_down == true (drain_nonblocking before manager.detach_all_clients clears route)
        // MUST reject close_hosted_session by pane_id with ZERO CloseSession RPCs!
        let pid_sd = PaneId::parse("pane-sb-ser").unwrap();
        assert!(core.manager.conn_for_pane(&pid_sd).is_some());
        {
            let mut g = core.inner.lock();
            g.shutting_down = true;
            g.panes.clear();
        }
        let cc_before_sd = close_calls.load(SeqCst);
        assert!(!rt.close_hosted_session("pane-sb-ser", &snaps));
        assert_eq!(
            close_calls.load(SeqCst),
            cc_before_sd,
            "close_hosted_session during shutting_down must send ZERO CloseSession RPCs"
        );

        drop((fresh_sb, out_cr, out_dis, core, rt));
        let _ = srv.join();
    }

    #[test]
    fn shutdown_all_reuse_detach_all_retry_connect_partial_fail_and_profile_fence_isolation() {
        let tmp = tempfile::tempdir().unwrap();
        let (paths, art, _hid, server) = start_real_server(&tmp, "sdall");
        let rt = HostedRuntime::new_enabled(paths.clone(), Some(art.clone()), "1.2.0".into());
        let ledger = Arc::new(ParserCreditLedger::default());
        let snaps = LiveAttachSnapshotStore::new();

        // 1. Create 2 live panes on real HostServer -> shutdown_all closes both, stops daemon,
        // leaves shutting_down == false, and allows immediate reuse on a fresh HostServer!
        let o1 = match rt.try_create_or_attach_hosted(
            sh_params("pane-sd-1", true),
            Arc::clone(&ledger),
            collector().1,
            &snaps,
        ) {
            HostedCreateOutcome::Attached(o) => o,
            _ => panic!("create 1 failed"),
        };
        let o2 = match rt.try_create_or_attach_hosted(
            sh_params("pane-sd-2", true),
            Arc::clone(&ledger),
            collector().1,
            &snaps,
        ) {
            HostedCreateOutcome::Attached(o) => o,
            _ => panic!("create 2 failed"),
        };
        drop((o1, o2));
        assert_eq!(rt.shutdown_all(&snaps, 1500), 2);
        assert!(wait_until(Duration::from_secs(5), || server.is_finished()));
        server.join();
        assert!(!rt.core.as_ref().unwrap().inner.lock().shutting_down);
        // Repeated shutdown_all with zero running hosts spawns nothing and returns 0.
        assert_eq!(rt.shutdown_all(&snaps, 1000), 0);

        let server2 = HostServer::start(HostServerConfig {
            host_id: HostId::parse("h-sdall-2").unwrap(),
            binary_version: "1.2.0".into(),
            binary_sha256: art.sha256.clone(),
            control_dir: paths.control_dir.clone(),
            runtime_dir: paths.runtime_dir.clone(),
            terminal_dir: paths.terminal_dir.clone(),
            idle_grace: Duration::from_secs(60),
            initial_role: HostRole::Primary,
        })
        .unwrap();
        let o3 = match rt.try_create_or_attach_hosted(
            sh_params("pane-sd-1", false),
            Arc::clone(&ledger),
            collector().1,
            &snaps,
        ) {
            HostedCreateOutcome::Attached(o) => o,
            HostedCreateOutcome::FallbackInProcess => {
                panic!("unexpected fallback after shutdown_all")
            }
            HostedCreateOutcome::Error(e) => panic!("reuse after shutdown_all failed: {e}"),
        };
        assert!(!o3.reattached);
        drop(o3);
        // detach_all_clients preserves live host & pane-sd-1 and sets shutting_down == true!
        rt.detach_all_clients();
        assert!(rt.core.as_ref().unwrap().inner.lock().shutting_down);
        assert_eq!(rt.shutdown_all(&snaps, 1000), 0);
        let (sd_dto, sd_att) = rt.retry_connect(&Catalog::default());
        assert_eq!(sd_dto.mode, PtyHostMode::Degraded);
        assert!(sd_att.is_empty());
        drop(rt);

        // 2. retry_connect recovers Degraded -> Hosted and Phase-1 attaches surviving pane-sd-1!
        let rt_retry = HostedRuntime::new_enabled(paths.clone(), Some(art), "1.2.0".into());
        assert_eq!(rt_retry.status_dto().mode, PtyHostMode::Degraded);
        let (dto, attached) = rt_retry.retry_connect(&Catalog::default());
        assert_eq!(dto.mode, PtyHostMode::Hosted);
        assert_eq!(attached.len(), 1);
        assert_eq!(attached[0].pane_id, "pane-sd-1");
        drop(attached);
        assert_eq!(rt_retry.shutdown_all(&snaps, 1500), 1);
        drop(rt_retry);
        assert!(wait_until(Duration::from_secs(5), || server2.is_finished()));
        server2.join();

        // 3. Partial ShutdownAll failure retains delete fence AND orphan pane (fail-closed)
        // AND profile B's shutdown_all NEVER clears profile A's delete fence!
        let sha_f = "f".repeat(64);
        let hid_f = HostId::parse("h-sd-fail").unwrap();
        let p_f = PtyHostPaths {
            control_dir: tmp.path().join("ctrl-sdf"),
            runtime_dir: tmp.path().join("rt-sdf"),
            terminal_dir: tmp.path().join("term-sdf"),
        };
        ensure_dir_0700(&p_f.control_dir).unwrap();
        ensure_dir_0700(&p_f.runtime_dir).unwrap();
        ensure_dir_0700(&p_f.terminal_dir).unwrap();
        let tok_f = token_file_path(&p_f.control_dir, &hid_f);
        std::fs::write(&tok_f, "a".repeat(64)).unwrap();
        std::fs::set_permissions(&tok_f, std::fs::Permissions::from_mode(0o600)).unwrap();
        let sock_f = socket_path_for(&p_f.runtime_dir, &hid_f).unwrap();
        let lis_f = UnixListener::bind(&sock_f).unwrap();
        lis_f.set_nonblocking(true).unwrap();
        let pid = std::process::id();
        let started_at = kaya_pty_host::vt_state::process_started_at(pid as i32).max(1);
        {
            let _lk = ClientRegLock::acquire(&p_f.control_dir).unwrap();
            write_manifest_atomic(
                &p_f.control_dir,
                &RegistryManifest {
                    schema_version: 1,
                    hosts: vec![HostRecord {
                        host_id: hid_f.clone(),
                        protocol_version: PTY_HOST_PROTOCOL_VERSION,
                        binary_version: "1.2.0".into(),
                        binary_sha256: sha_f.clone(),
                        pid,
                        started_at,
                        socket_path: sock_f.to_string_lossy().into_owned(),
                        token_file: tok_f.to_string_lossy().into_owned(),
                        role: HostRole::Primary,
                    }],
                },
            )
            .unwrap();
        }
        let fail_sd = Arc::new(AtomicBool::new(true));
        let stop_f = Arc::new(AtomicBool::new(false));
        let (fsd, sf, hf, shf) = (
            Arc::clone(&fail_sd),
            Arc::clone(&stop_f),
            hid_f.clone(),
            sha_f.clone(),
        );
        let srv_f = std::thread::spawn(move || {
            let dl = Instant::now() + Duration::from_secs(10);
            while !sf.load(SeqCst) && Instant::now() < dl {
                let Ok((stream, _)) = lis_f.accept() else {
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                };
                let _ = stream.set_nonblocking(false);
                while let Ok(Some(f)) = recv_frame_with_fd(&stream) {
                    let Ok(req) = serde_json::from_slice::<ControlRequest>(&f.payload) else {
                        break;
                    };
                    match req {
                        ControlRequest::Hello { .. } => {
                            let r = ControlResponse::HelloAck {
                                protocol_version: PTY_HOST_PROTOCOL_VERSION,
                                host_id: hf.clone(),
                                binary_version: "1.2.0".into(),
                                binary_sha256: shf.clone(),
                                role: HostRole::Primary,
                                sessions: vec![],
                            };
                            let _ = send_frame(
                                &stream,
                                FrameKind::ControlResp,
                                &serde_json::to_vec(&r).unwrap(),
                            );
                        }
                        ControlRequest::CreateSession {
                            host_session_id, ..
                        } => {
                            let r = ControlResponse::CreateSessionAck {
                                host_session_id: host_session_id.unwrap(),
                                shell_pid: Some(4444),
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
                                snapshot_seq: 0,
                                primary_scrollback_tail: vec![],
                                vt_state_snapshot: vec![],
                                agy_status: None,
                            };
                            let _ = send_frame(
                                &stream,
                                FrameKind::ControlResp,
                                &serde_json::to_vec(&r).unwrap(),
                            );
                        }
                        ControlRequest::DeleteScrollback { .. } => break,
                        ControlRequest::ShutdownAll { .. } => {
                            let r = if fsd.load(SeqCst) {
                                ControlResponse::Error {
                                    code: HostErrorCode::Internal,
                                    message: "cannot stop yet".into(),
                                }
                            } else {
                                ControlResponse::ShutdownAck { closed_sessions: 1 }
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
        let rt_f = HostedRuntime::new_enabled(
            p_f.clone(),
            Some(PtyHostArtifact {
                source_path: PathBuf::from("/unused"),
                sha256: sha_f,
                version: "1.2.0".into(),
            }),
            "1.2.0".into(),
        );
        let core_f = Arc::clone(rt_f.core.as_ref().unwrap());
        let o_f = match rt_f.try_create_or_attach_hosted(
            sh_params("pane-stuck", false),
            Arc::clone(&ledger),
            collector().1,
            &snaps,
        ) {
            HostedCreateOutcome::Attached(o) => o,
            _ => panic!("create stuck failed"),
        };
        let log_f = p_f.terminal_dir.join("pane-stuck.log");
        let pane_stuck = PaneId::parse("pane-stuck").unwrap();
        let hs_stuck =
            HostSessionId::parse(&o_f.fresh_entry.as_ref().unwrap().host_session_id).unwrap();
        register_hosted_scrollback(
            log_f.clone(),
            "owner-fence".into(),
            pane_stuck.clone(),
            hid_f.clone(),
            hs_stuck,
            Arc::clone(&core_f.manager),
        );
        assert!(matches!(
            delete_hosted_scrollback_off_lock(&log_f),
            HostedDeleteOutcome::Failed(_)
        ));
        retire_hosted_scrollback(&log_f, "owner-fence");
        drop(o_f);
        // Unrelated profile B calling shutdown_all MUST NOT clear profile A's delete fence!
        let rt_other = HostedRuntime::new_enabled(
            PtyHostPaths {
                control_dir: tmp.path().join("ctrl-other"),
                runtime_dir: tmp.path().join("rt-other"),
                terminal_dir: tmp.path().join("term-other"),
            },
            None,
            "1.2.0".into(),
        );
        assert_eq!(rt_other.shutdown_all(&snaps, 500), 0);
        drop(rt_other);
        // Profile A shutdown_all fails -> returns 0, retains orphan pane AND delete fence!
        assert_eq!(rt_f.shutdown_all(&snaps, 1000), 0);
        assert!(has_pending_orphan_for_pane(&core_f, &pane_stuck));
        assert!(matches!(
            rt_f.try_create_or_attach_hosted(
                sh_params("pane-stuck", false),
                Arc::clone(&ledger),
                collector().1,
                &snaps
            ),
            HostedCreateOutcome::Error(ref e) if e == "hosted_scrollback_delete_fenced"
        ));
        // Allow ShutdownAll to succeed -> clears fence & orphan pane, allowing fresh create!
        fail_sd.store(false, SeqCst);
        assert_eq!(rt_f.shutdown_all(&snaps, 1000), 1);
        assert!(!has_pending_orphan_for_pane(&core_f, &pane_stuck));
        assert!(matches!(
            rt_f.try_create_or_attach_hosted(
                sh_params("pane-stuck", false),
                ledger,
                collector().1,
                &snaps
            ),
            HostedCreateOutcome::Attached(_)
        ));
        drop((core_f, rt_f));
        stop_f.store(true, SeqCst);
        let _ = srv_f.join();
    }

    #[test]
    fn r2_shutdown_all_concurrent_attach_create_delete_and_manifest_fence_edge_cases() {
        let tmp = tempfile::tempdir().unwrap();
        let ledger = Arc::new(ParserCreditLedger::default());
        let snaps = LiveAttachSnapshotStore::new();

        // [P1-1a] Phase-1 attach_one_surviving_with_hook paused before commit while shutdown_all
        // completes -> MUST reject commit (zero zombie pane / ACTIVE scrollback) and stay reusable!
        let (p1, art1, _hid1, srv1) = start_real_server(&tmp, "r2att");
        let rt_seed = HostedRuntime::new_enabled(p1.clone(), Some(art1.clone()), "1.2.0".into());
        let seed_out = match rt_seed.try_create_or_attach_hosted(
            sh_params("pane-r2-att", true),
            Arc::clone(&ledger),
            collector().1,
            &snaps,
        ) {
            HostedCreateOutcome::Attached(o) => o,
            _ => panic!("seed create failed"),
        };
        drop(seed_out);
        rt_seed.detach_all_clients();
        drop(rt_seed);

        let rt1 = HostedRuntime::new_enabled(p1.clone(), Some(art1.clone()), "1.2.0".into());
        let core1 = Arc::clone(rt1.core.as_ref().unwrap());
        let discovered = core1
            .manager
            .connect_existing_and_ensure_primary_tagged()
            .unwrap();
        assert_eq!(discovered.len(), 1);
        let summary = discovered[0].1.clone();
        let (att_in_tx, att_in_rx) = mpsc::channel::<()>();
        let (att_go_tx, att_go_rx) = mpsc::channel::<()>();
        let core1_bg = Arc::clone(&core1);
        let th_att = std::thread::spawn(move || {
            attach_one_surviving_with_hook(&core1_bg, summary, &Catalog::default(), || {
                let _ = att_in_tx.send(());
                let _ = att_go_rx.recv_timeout(Duration::from_secs(5));
            })
        });
        att_in_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(rt1.shutdown_all(&snaps, 1500), 1);
        assert!(wait_until(Duration::from_secs(5), || srv1.is_finished()));
        srv1.join();
        let _ = att_go_tx.send(());
        assert!(
            th_att.join().unwrap().is_none(),
            "stale Phase-1 attach must not commit across shutdown_all epoch"
        );
        assert!(core1.inner.lock().panes.is_empty());
        assert!(lookup_hosted_scrollback(&p1.terminal_dir.join("pane-r2-att.log"), None).is_none());
        // Reuse on brand-new host for the SAME pane_id succeeds cleanly!
        let srv1b = HostServer::start(HostServerConfig {
            host_id: HostId::parse("h-r2att-2").unwrap(),
            binary_version: "1.2.0".into(),
            binary_sha256: art1.sha256.clone(),
            control_dir: p1.control_dir.clone(),
            runtime_dir: p1.runtime_dir.clone(),
            terminal_dir: p1.terminal_dir.clone(),
            idle_grace: Duration::from_secs(60),
            initial_role: HostRole::Primary,
        })
        .unwrap();
        assert!(matches!(
            rt1.try_create_or_attach_hosted(
                sh_params("pane-r2-att", false),
                Arc::clone(&ledger),
                collector().1,
                &snaps
            ),
            HostedCreateOutcome::Attached(_)
        ));
        assert_eq!(rt1.shutdown_all(&snaps, 1500), 1);
        drop((core1, rt1));
        assert!(wait_until(Duration::from_secs(5), || srv1b.is_finished()));
        srv1b.join();

        // [P1-1b] Phase-2 try_create_or_attach_hosted paused at HOOK_AFTER_CREATE (post-admit_fresh,
        // before commit) while shutdown_all completes -> MUST reject commit, clear orphans, and stay reusable!
        let (p2, art2, _hid2, srv2) = start_real_server(&tmp, "r2cr");
        let rt2 = HostedRuntime::new_enabled(p2.clone(), Some(art2.clone()), "1.2.0".into());
        let core2 = Arc::clone(rt2.core.as_ref().unwrap());
        let (cr_in_tx, cr_in_rx) = mpsc::channel::<()>();
        let (cr_go_tx, cr_go_rx) = mpsc::channel::<()>();
        let core2_bg = Arc::clone(&core2);
        let led2 = Arc::clone(&ledger);
        let th_cr = std::thread::spawn(move || {
            let s = LiveAttachSnapshotStore::new();
            let mut hook = |pt: u8, _: &HostId, _: &HostSessionId| {
                if pt == HOOK_AFTER_CREATE {
                    let _ = cr_in_tx.send(());
                    let _ = cr_go_rx.recv_timeout(Duration::from_secs(5));
                }
            };
            try_create_or_attach_hosted(
                &core2_bg,
                PaneId::parse("pane-r2-cr").unwrap(),
                sh_params("pane-r2-cr", false),
                led2,
                collector().1,
                &s,
                Some((HOSTED_UI_CHANNEL_BOUND, &mut hook)),
            )
        });
        cr_in_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(rt2.shutdown_all(&snaps, 1500), 1);
        // [P1-A] Release hook, join th_cr, AND verify zero orphan + immediate reuse BEFORE srv2.join()!
        let _ = cr_go_tx.send(());
        assert!(matches!(
            th_cr.join().unwrap(),
            HostedCreateOutcome::Error(ref e) if e == "pty_host_shutting_down"
        ));
        assert!(core2.inner.lock().panes.is_empty());
        assert!(!has_pending_orphan_for_pane(
            &core2,
            &PaneId::parse("pane-r2-cr").unwrap()
        ));
        assert!(lookup_hosted_scrollback(&p2.terminal_dir.join("pane-r2-cr.log"), None).is_none());
        let srv2b = HostServer::start(HostServerConfig {
            host_id: HostId::parse("h-r2cr-2").unwrap(),
            binary_version: "1.2.0".into(),
            binary_sha256: art2.sha256.clone(),
            control_dir: p2.control_dir.clone(),
            runtime_dir: p2.runtime_dir.clone(),
            terminal_dir: p2.terminal_dir.clone(),
            idle_grace: Duration::from_secs(60),
            initial_role: HostRole::Primary,
        })
        .unwrap();
        assert!(matches!(
            rt2.try_create_or_attach_hosted(
                sh_params("pane-r2-cr", false),
                Arc::clone(&ledger),
                collector().1,
                &snaps
            ),
            HostedCreateOutcome::Attached(_)
        ));
        assert_eq!(rt2.shutdown_all(&snaps, 1500), 1);
        drop((core2, rt2));
        assert!(wait_until(Duration::from_secs(5), || srv2.is_finished()));
        srv2.join();
        assert!(wait_until(Duration::from_secs(5), || srv2b.is_finished()));
        srv2b.join();

        // [P1-A2] Post-commit HOOK_BEFORE_FINISH rollback across shutdown_all BEFORE srv.join()
        // MUST return pty_host_shutting_down, leave zero orphans, and allow immediate reuse!
        let (p2f, art2f, _hid2f, srv2f) = start_real_server(&tmp, "r2fin");
        let rt2f = HostedRuntime::new_enabled(p2f.clone(), Some(art2f.clone()), "1.2.0".into());
        let core2f = Arc::clone(rt2f.core.as_ref().unwrap());
        let (fin_in_tx, fin_in_rx) = mpsc::channel::<()>();
        let (fin_go_tx, fin_go_rx) = mpsc::channel::<()>();
        let core2f_bg = Arc::clone(&core2f);
        let led2f = Arc::clone(&ledger);
        let th_fin = std::thread::spawn(move || {
            let s = LiveAttachSnapshotStore::new();
            let mut hook = |pt: u8, _: &HostId, _: &HostSessionId| {
                if pt == HOOK_BEFORE_FINISH {
                    let _ = fin_in_tx.send(());
                    let _ = fin_go_rx.recv_timeout(Duration::from_secs(5));
                }
            };
            try_create_or_attach_hosted(
                &core2f_bg,
                PaneId::parse("pane-r2-fin").unwrap(),
                sh_params("pane-r2-fin", false),
                led2f,
                collector().1,
                &s,
                Some((HOSTED_UI_CHANNEL_BOUND, &mut hook)),
            )
        });
        fin_in_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(rt2f.shutdown_all(&snaps, 1500), 1);
        let _ = fin_go_tx.send(());
        assert!(matches!(
            th_fin.join().unwrap(),
            HostedCreateOutcome::Error(ref e) if e == "pty_host_shutting_down"
        ));
        assert!(core2f.inner.lock().panes.is_empty());
        assert!(!has_pending_orphan_for_pane(
            &core2f,
            &PaneId::parse("pane-r2-fin").unwrap()
        ));
        drop((core2f, rt2f));
        assert!(wait_until(Duration::from_secs(5), || srv2f.is_finished()));
        srv2f.join();

        // [P1-B] close_hosted_session(!by_gui) paused on ui_rpc_lock across shutdown_all + reuse
        // of the SAME pane_id MUST return false and NEVER close the new post-shutdown_all pane;
        // AND retry_connect invoked while shutdown_all is active returns Degraded with zero spawn!
        let (p_cls, art_cls, _hid_cls, srv_cls1) = start_real_server(&tmp, "r3cls");
        let rt_cls =
            HostedRuntime::new_enabled(p_cls.clone(), Some(art_cls.clone()), "1.2.0".into());
        let core_cls = Arc::clone(rt_cls.core.as_ref().unwrap());
        let pid_cls = PaneId::parse("pane-r3-cls").unwrap();
        let o_cls1 = match rt_cls.try_create_or_attach_hosted(
            sh_params("pane-r3-cls", false),
            Arc::clone(&ledger),
            collector().1,
            &snaps,
        ) {
            HostedCreateOutcome::Attached(o) => o,
            _ => panic!("create pane-r3-cls #1 failed"),
        };
        drop(o_cls1);
        let old_lk = Arc::clone(
            &core_cls
                .inner
                .lock()
                .panes
                .get(&pid_cls)
                .unwrap()
                .ui_rpc_lock,
        );
        let held_old = old_lk.lock();
        let core_cls_bg = Arc::clone(&core_cls);
        let th_cls = std::thread::spawn(move || {
            let s = LiveAttachSnapshotStore::new();
            super::super::close_hosted_session(&core_cls_bg, "pane-r3-cls", &s)
        });
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(rt_cls.shutdown_all(&snaps, 1500), 1);
        let srv_cls2 = HostServer::start(HostServerConfig {
            host_id: HostId::parse("h-r3cls-2").unwrap(),
            binary_version: "1.2.0".into(),
            binary_sha256: art_cls.sha256.clone(),
            control_dir: p_cls.control_dir.clone(),
            runtime_dir: p_cls.runtime_dir.clone(),
            terminal_dir: p_cls.terminal_dir.clone(),
            idle_grace: Duration::from_secs(60),
            initial_role: HostRole::Primary,
        })
        .unwrap();
        let o_cls2 = match rt_cls.try_create_or_attach_hosted(
            sh_params("pane-r3-cls", false),
            Arc::clone(&ledger),
            collector().1,
            &snaps,
        ) {
            HostedCreateOutcome::Attached(o) => o,
            _ => panic!("create pane-r3-cls #2 failed"),
        };
        let fresh_cls2 = o_cls2.fresh_entry.unwrap();
        drop(held_old);
        assert!(
            !th_cls.join().unwrap(),
            "stale pre-shutdown_all close_hosted_session(!by_gui) MUST abort on epoch mismatch"
        );
        assert!(
            fresh_cls2.alive.load(SeqCst) && core_cls.inner.lock().panes.contains_key(&pid_cls),
            "post-shutdown_all replacement pane MUST remain alive"
        );
        // retry_connect while shutdown_all_active == true returns Degraded + empty without spawning!
        core_cls.inner.lock().shutdown_all_active = true;
        let (_dto_act, att_act) = rt_cls.retry_connect(&Catalog::default());
        assert!(att_act.is_empty());
        core_cls.inner.lock().shutdown_all_active = false;
        drop(fresh_cls2);
        assert_eq!(rt_cls.shutdown_all(&snaps, 1500), 1);
        drop((core_cls, rt_cls));
        assert!(wait_until(Duration::from_secs(5), || srv_cls1.is_finished()));
        srv_cls1.join();
        assert!(wait_until(Duration::from_secs(5), || srv_cls2.is_finished()));
        srv_cls2.join();

        // [P1-2] Concurrent delete_hosted_scrollback paused holding HostedScrollbackPathGuard
        // while shutdown_all completes on H1 -> Err(SessionClosed) MUST NOT plant zombie delete fence!
        let (p3, art3, _hid3, srv3) = start_real_server(&tmp, "r2del");
        let rt3 = HostedRuntime::new_enabled(p3.clone(), Some(art3.clone()), "1.2.0".into());
        let o3 = match rt3.try_create_or_attach_hosted(
            sh_params("pane-r2-del", true),
            Arc::clone(&ledger),
            collector().1,
            &snaps,
        ) {
            HostedCreateOutcome::Attached(o) => o,
            _ => panic!("create r2-del failed"),
        };
        drop(o3);
        let log3 = p3.terminal_dir.join("pane-r2-del.log");
        let (del_in_tx, del_in_rx) = mpsc::channel::<()>();
        let (del_go_tx, del_go_rx) = mpsc::channel::<()>();
        let log3_bg = log3.clone();
        let th_del = std::thread::spawn(move || {
            delete_hosted_scrollback_with_hook(&log3_bg, &|| {
                let _ = del_in_tx.send(());
                let _ = del_go_rx.recv_timeout(Duration::from_secs(5));
            })
        });
        del_in_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(rt3.shutdown_all(&snaps, 1500), 1);
        assert!(wait_until(Duration::from_secs(5), || srv3.is_finished()));
        srv3.join();
        let _ = del_go_tx.send(());
        assert!(matches!(
            th_del.join().unwrap(),
            HostedDeleteOutcome::Failed(ref e) if e.starts_with("hosted_scrollback_delete_rpc:")
        ));
        assert_eq!(
            inflight_fence_tombstone_count(),
            0,
            "in-flight fence tombstones must be cleaned up on path guard drop"
        );
        // Zero zombie fence -> path gate immediately succeeds and fresh host create succeeds!
        drop(try_lock_hosted_scrollback_path(&log3).expect("must not be zombie-fenced"));
        let srv3b = HostServer::start(HostServerConfig {
            host_id: HostId::parse("h-r2del-2").unwrap(),
            binary_version: "1.2.0".into(),
            binary_sha256: art3.sha256.clone(),
            control_dir: p3.control_dir.clone(),
            runtime_dir: p3.runtime_dir.clone(),
            terminal_dir: p3.terminal_dir.clone(),
            idle_grace: Duration::from_secs(60),
            initial_role: HostRole::Primary,
        })
        .unwrap();
        assert!(matches!(
            rt3.try_create_or_attach_hosted(
                sh_params("pane-r2-del", true),
                Arc::clone(&ledger),
                collector().1,
                &snaps
            ),
            HostedCreateOutcome::Attached(_)
        ));
        assert_eq!(rt3.shutdown_all(&snaps, 1500), 1);
        drop(rt3);
        assert!(wait_until(Duration::from_secs(5), || srv3b.is_finished()));
        srv3b.join();

        // [P2-2] Dead/absent host fence cleared via Ok(None) AND corrupt registry.json retains fence!
        let p4 = PtyHostPaths {
            control_dir: tmp.path().join("ctrl-r2man"),
            runtime_dir: tmp.path().join("rt-r2man"),
            terminal_dir: tmp.path().join("term-r2man"),
        };
        ensure_dir_0700(&p4.control_dir).unwrap();
        ensure_dir_0700(&p4.runtime_dir).unwrap();
        ensure_dir_0700(&p4.terminal_dir).unwrap();
        let sha4 = "4".repeat(64);
        let hid4 = HostId::parse("h-r2man").unwrap();
        let tok4 = token_file_path(&p4.control_dir, &hid4);
        std::fs::write(&tok4, "a".repeat(64)).unwrap();
        std::fs::set_permissions(&tok4, std::fs::Permissions::from_mode(0o600)).unwrap();
        let sock4 = socket_path_for(&p4.runtime_dir, &hid4).unwrap();
        let lis4 = UnixListener::bind(&sock4).unwrap();
        let pid4 = std::process::id();
        let started4 = kaya_pty_host::vt_state::process_started_at(pid4 as i32).max(1);
        {
            let _lk = ClientRegLock::acquire(&p4.control_dir).unwrap();
            write_manifest_atomic(
                &p4.control_dir,
                &RegistryManifest {
                    schema_version: 1,
                    hosts: vec![HostRecord {
                        host_id: hid4.clone(),
                        protocol_version: PTY_HOST_PROTOCOL_VERSION,
                        binary_version: "1.2.0".into(),
                        binary_sha256: sha4.clone(),
                        pid: pid4,
                        started_at: started4,
                        socket_path: sock4.to_string_lossy().into_owned(),
                        token_file: tok4.to_string_lossy().into_owned(),
                        role: HostRole::Primary,
                    }],
                },
            )
            .unwrap();
        }
        let (h4s, s4s) = (hid4.clone(), sha4.clone());
        let srv4 = std::thread::spawn(move || {
            let Ok((stream, _)) = lis4.accept() else {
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
                            host_id: h4s.clone(),
                            binary_version: "1.2.0".into(),
                            binary_sha256: s4s.clone(),
                            role: HostRole::Primary,
                            sessions: vec![],
                        };
                        let _ = send_frame(
                            &stream,
                            FrameKind::ControlResp,
                            &serde_json::to_vec(&r).unwrap(),
                        );
                    }
                    ControlRequest::DeleteScrollback { .. } => break,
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
        let rt4 = HostedRuntime::new_enabled(
            p4.clone(),
            Some(PtyHostArtifact {
                source_path: PathBuf::from("/unused"),
                sha256: sha4,
                version: "1.2.0".into(),
            }),
            "1.2.0".into(),
        );
        let core4 = Arc::clone(rt4.core.as_ref().unwrap());
        let _ = core4
            .manager
            .connect_existing_and_ensure_primary_tagged()
            .unwrap();
        let log4 = p4.terminal_dir.join("pane-r2-man.log");
        register_hosted_scrollback(
            log4.clone(),
            "owner-man".into(),
            PaneId::parse("pane-r2-man").unwrap(),
            hid4.clone(),
            HostSessionId::parse("hs-r2-man").unwrap(),
            Arc::clone(&core4.manager),
        );
        assert!(matches!(
            delete_hosted_scrollback_off_lock(&log4),
            HostedDeleteOutcome::Failed(_)
        ));
        retire_hosted_scrollback(&log4, "owner-man");
        let _ = srv4.join();
        // Corrupt registry.json -> shutdown_all MUST fail closed and retain delete fence!
        std::fs::write(p4.control_dir.join("registry.json"), b"{corrupt").unwrap();
        assert_eq!(rt4.shutdown_all(&snaps, 500), 0);
        assert!(try_lock_hosted_scrollback_path(&log4).is_err());
        // Replace with empty valid manifest (hid4 absent -> dial_manifest_host Ok(None)) ->
        // shutdown_all clears the stale dead-host fence!
        {
            let _lk = ClientRegLock::acquire(&p4.control_dir).unwrap();
            write_manifest_atomic(
                &p4.control_dir,
                &RegistryManifest {
                    schema_version: 1,
                    hosts: vec![],
                },
            )
            .unwrap();
        }
        assert_eq!(rt4.shutdown_all(&snaps, 500), 0);
        drop(
            try_lock_hosted_scrollback_path(&log4)
                .expect("dead-host fence must clear via Ok(None)"),
        );
        drop((core4, rt4));
    }

    #[test]
    fn b1_close_unattached_toctou_aborts_on_epoch_and_serializes_on_ui_rpc_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let ledger = Arc::new(ParserCreditLedger::default());
        let snaps = LiveAttachSnapshotStore::new();

        // (a) Cross-shutdown_all epoch protection on Err(Some(pid)): close enters Err(Some(pid))
        // in E0 and pauses before conn_for_pane; shutdown_all completes (E0 -> E1) and fresh
        // pane-b1-ep commits in E1 -> resumed E0 close MUST return false & leave E1 pane alive!
        let (p_ep, art_ep, _hid_ep, srv_ep1) = start_real_server(&tmp, "b1ep");
        let rt_ep = HostedRuntime::new_enabled(p_ep.clone(), Some(art_ep.clone()), "1.2.0".into());
        let core_ep = Arc::clone(rt_ep.core.as_ref().unwrap());
        let pid_ep = PaneId::parse("pane-b1-ep").unwrap();
        let (in_tx, in_rx) = mpsc::channel::<()>();
        let (go_tx, go_rx) = mpsc::channel::<()>();
        let core_ep_bg = Arc::clone(&core_ep);
        let th_ep = std::thread::spawn(move || {
            let s = LiveAttachSnapshotStore::new();
            super::super::close_hosted_session_with_unattached_hook(
                &core_ep_bg,
                "pane-b1-ep",
                &s,
                || {
                    let _ = in_tx.send(());
                    let _ = go_rx.recv_timeout(Duration::from_secs(5));
                },
            )
        });
        in_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(rt_ep.shutdown_all(&snaps, 1500), 0);
        let hid_ep2 = HostId::parse("h-b1ep-2").unwrap();
        let srv_ep2 = HostServer::start(HostServerConfig {
            host_id: hid_ep2.clone(),
            binary_version: "1.2.0".into(),
            binary_sha256: art_ep.sha256.clone(),
            control_dir: p_ep.control_dir.clone(),
            runtime_dir: p_ep.runtime_dir.clone(),
            terminal_dir: p_ep.terminal_dir.clone(),
            idle_grace: Duration::from_secs(60),
            initial_role: HostRole::Primary,
        })
        .unwrap();
        let o_ep2 = match rt_ep.try_create_or_attach_hosted(
            sh_params("pane-b1-ep", false),
            Arc::clone(&ledger),
            collector().1,
            &snaps,
        ) {
            HostedCreateOutcome::Attached(o) => o,
            _ => panic!("create E1 pane-b1-ep failed"),
        };
        let fresh_ep2 = o_ep2.fresh_entry.unwrap();
        let _ = go_tx.send(());
        assert!(
            !th_ep.join().unwrap(),
            "stale E0 close on Err(Some(pid)) MUST return false across shutdown_all"
        );
        assert!(fresh_ep2.alive.load(SeqCst));
        assert!(core_ep.inner.lock().panes.contains_key(&pid_ep));
        assert!(core_ep.manager.conn_for_pane(&pid_ep).is_some());
        let probe = core_ep
            .manager
            .dial_manifest_host(&hid_ep2)
            .unwrap()
            .unwrap();
        assert_eq!(probe.initial_sessions.len(), 1);
        assert!(probe.initial_sessions[0].alive);
        probe.close_client();
        drop(fresh_ep2);
        assert_eq!(rt_ep.shutdown_all(&snaps, 1500), 1);
        drop((core_ep, rt_ep));
        srv_ep1.request_shutdown();
        srv_ep1.join();
        assert!(wait_until(Duration::from_secs(5), || srv_ep2.is_finished()));
        srv_ep2.join();

        // (b) Same-epoch ui_rpc_lock serialization: close enters Err(Some(pid)) while pane is absent;
        // pane-b1-ui then commits into g.panes AND we hold its ui_rpc_lock -> resumed close MUST
        // loop back and block on ui_rpc_lock (zero CloseSession until lock released), then close!
        let (p_ui, art_ui, hid_ui, srv_ui) = start_real_server(&tmp, "b1ui");
        let rt_ui = HostedRuntime::new_enabled(p_ui.clone(), Some(art_ui), "1.2.0".into());
        let core_ui = Arc::clone(rt_ui.core.as_ref().unwrap());
        let pid_ui = PaneId::parse("pane-b1-ui").unwrap();
        let (ui_in_tx, ui_in_rx) = mpsc::channel::<()>();
        let (ui_go_tx, ui_go_rx) = mpsc::channel::<()>();
        let core_ui_bg = Arc::clone(&core_ui);
        let th_ui = std::thread::spawn(move || {
            let s = LiveAttachSnapshotStore::new();
            let mut fired = false;
            super::super::close_hosted_session_with_unattached_hook(
                &core_ui_bg,
                "pane-b1-ui",
                &s,
                || {
                    if !fired {
                        fired = true;
                        let _ = ui_in_tx.send(());
                        let _ = ui_go_rx.recv_timeout(Duration::from_secs(5));
                    }
                },
            )
        });
        ui_in_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        let o_ui = match rt_ui.try_create_or_attach_hosted(
            sh_params("pane-b1-ui", false),
            ledger,
            collector().1,
            &snaps,
        ) {
            HostedCreateOutcome::Attached(o) => o,
            _ => panic!("create pane-b1-ui failed"),
        };
        let fresh_ui = o_ui.fresh_entry.unwrap();
        let lk_ui = Arc::clone(&core_ui.inner.lock().panes.get(&pid_ui).unwrap().ui_rpc_lock);
        let held_ui = lk_ui.lock();
        let _ = ui_go_tx.send(());
        // Give resumed close time to hit reap_unattached -> None -> loop -> block on lk_ui!
        std::thread::sleep(Duration::from_millis(60));
        assert!(
            fresh_ui.alive.load(SeqCst) && core_ui.inner.lock().panes.contains_key(&pid_ui),
            "close MUST serialize on ui_rpc_lock instead of reaping committed pane off-lock"
        );
        drop((fresh_ui, held_ui));
        assert!(
            th_ui.join().unwrap(),
            "after ui_rpc_lock releases, close MUST reap the committed pane"
        );
        assert!(!core_ui.inner.lock().panes.contains_key(&pid_ui));
        let check = core_ui
            .manager
            .dial_manifest_host(&hid_ui)
            .unwrap()
            .unwrap();
        assert!(check.initial_sessions.is_empty());
        check.close_client();
        assert_eq!(rt_ui.shutdown_all(&snaps, 1500), 0);
        drop((core_ui, rt_ui));
        assert!(wait_until(Duration::from_secs(5), || srv_ui.is_finished()));
        srv_ui.join();
    }

    #[test]
    fn unexpected_uds_disconnect_proactively_reconnects_and_resize_heals_off_rpc_lock() {
        use kaya_pty_protocol::SessionSummary;

        let tmp = tempfile::tempdir().unwrap();
        let sha = "9".repeat(64);
        let hid = HostId::parse("h-proact").unwrap();
        let paths = PtyHostPaths {
            control_dir: tmp.path().join("ctrl-proact"),
            runtime_dir: tmp.path().join("rt-proact"),
            terminal_dir: tmp.path().join("term-proact"),
        };
        ensure_dir_0700(&paths.control_dir).unwrap();
        ensure_dir_0700(&paths.runtime_dir).unwrap();
        ensure_dir_0700(&paths.terminal_dir).unwrap();
        let tok = token_file_path(&paths.control_dir, &hid);
        std::fs::write(&tok, "b".repeat(64)).unwrap();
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

        let (drop_conn_tx, drop_conn_rx) = mpsc::channel::<usize>();
        let stop_srv = Arc::new(AtomicBool::new(false));
        let resize_seen = Arc::new(Mutex::new(Vec::<(u16, u16)>::new()));
        let (st_s, rs_s, hid_s, sha_s) = (
            Arc::clone(&stop_srv),
            Arc::clone(&resize_seen),
            hid.clone(),
            sha.clone(),
        );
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
                let _ = stream.set_read_timeout(Some(Duration::from_millis(10)));
                while !st_s.load(SeqCst) {
                    if let Ok(target_idx) = drop_conn_rx.try_recv() {
                        if target_idx == conn_idx {
                            let _ = stream.shutdown(std::net::Shutdown::Both);
                            break;
                        }
                    }
                    let frame = match recv_frame_with_fd(&stream) {
                        Ok(Some(f)) => f,
                        Err(HostErrorCode::Timeout) => continue,
                        _ => break,
                    };
                    let Ok(req) = serde_json::from_slice::<ControlRequest>(&frame.payload) else {
                        break;
                    };
                    match req {
                        ControlRequest::Hello { .. } => {
                            let sessions = active_hs
                                .iter()
                                .map(|hs| SessionSummary {
                                    pane_id: PaneId::parse("pane-proact-1").unwrap(),
                                    host_session_id: hs.clone(),
                                    shell_pid: Some(7777),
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
                                shell_pid: Some(7777),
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
                            if conn_idx == 2 {
                                // [B1] Simulate mid-reconnect second UDS drop right on AttachUi!
                                let _ = stream.shutdown(std::net::Shutdown::Both);
                                break;
                            }
                            let seq = (conn_idx as u64) * 10;
                            let snap = format!("SNAP_CONN_{conn_idx}\r\n").into_bytes();
                            let r = ControlResponse::AttachUiAck {
                                host_session_id: host_session_id.clone(),
                                snapshot_seq: seq,
                                primary_scrollback_tail: vec![],
                                vt_state_snapshot: snap,
                                agy_status: None,
                            };
                            let _ = send_frame(
                                &stream,
                                FrameKind::ControlResp,
                                &serde_json::to_vec(&r).unwrap(),
                            );
                            if conn_idx >= 3 {
                                let ev = HostEvent::OutputChunk {
                                    host_session_id,
                                    host_seq: seq + 1,
                                    data: format!("LIVE_AFTER_RECONN_{conn_idx}\r\n").into_bytes(),
                                    offset: ScrollbackOffset::default(),
                                };
                                let _ = send_frame(
                                    &stream,
                                    FrameKind::HostEvent,
                                    &serde_json::to_vec(&ev).unwrap(),
                                );
                            }
                        }
                        ControlRequest::Resize { cols, rows, .. } => {
                            rs_s.lock().unwrap().push((cols, rows));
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
            }
        });

        let rt = HostedRuntime::new_enabled(
            paths,
            Some(PtyHostArtifact {
                source_path: PathBuf::from("/unused"),
                sha256: sha,
                version: "1.2.0".into(),
            }),
            "1.2.0".into(),
        );
        let core = Arc::clone(rt.core.as_ref().unwrap());
        let ledger = Arc::new(ParserCreditLedger::default());
        let snaps = LiveAttachSnapshotStore::new();
        let (evs, emit) = collector();
        let out = match rt.try_create_or_attach_hosted(
            sh_params("pane-proact-1", false),
            ledger,
            emit,
            &snaps,
        ) {
            HostedCreateOutcome::Attached(o) => o,
            _ => panic!("initial create failed"),
        };
        let gui_sid = out.gui_session_id;
        let fresh = out.fresh_entry.unwrap();

        // 1. [B1] Trigger unexpected server-side UDS disconnect on conn 1, AND have conn 2 drop
        //    mid-reconnect on AttachUi: proactive worker MUST NOT lose the 2nd disconnect or exit
        //    on a dead conn, automatically dialing conn 3 and reattaching UI without user input!
        let _ = drop_conn_tx.send(1);
        assert!(
            wait_until(Duration::from_secs(5), || {
                let s = stdout_joined(&evs, &gui_sid);
                s.contains("SNAP_CONN_3")
                    && s.contains("LIVE_AFTER_RECONN_3")
                    && !core.reconnecting_hosts.lock().contains_key(&hid)
            }),
            "proactive reconnect must survive mid-reconnect 2nd UDS drop and heal on conn 3"
        );
        assert_eq!(core.reconnect_dial_count.load(SeqCst), 2);
        assert_eq!(core.reconnect_attach_ui_count.load(SeqCst), 2);

        // 2. [B2] Transient attaching_ui == true across the first 25ms probe window (>25ms, <105ms)
        //    during an unexpected UDS drop on conn 3 MUST NOT cause pty-host-reconn to abort early!
        let pane_key = PaneId::parse("pane-proact-1").unwrap();
        core.inner
            .lock()
            .panes
            .get_mut(&pane_key)
            .unwrap()
            .attaching_ui = true;
        let _ = drop_conn_tx.send(3);
        assert!(
            wait_until(Duration::from_secs(2), || {
                core.manager.conn_for_host(&hid).is_none()
                    && core.reconnecting_hosts.lock().contains_key(&hid)
            }),
            "conn 3 must disconnect and arm pty-host-reconn while attaching_ui is true"
        );
        std::thread::sleep(Duration::from_millis(45));
        assert_eq!(
            core.reconnect_dial_count.load(SeqCst),
            2,
            "first 25ms tick must hold off dialing while attaching_ui is true without exiting"
        );
        core.inner
            .lock()
            .panes
            .get_mut(&pane_key)
            .unwrap()
            .attaching_ui = false;
        assert!(
            wait_until(Duration::from_secs(5), || {
                let s = stdout_joined(&evs, &gui_sid);
                s.contains("SNAP_CONN_4")
                    && s.contains("LIVE_AFTER_RECONN_4")
                    && !core.reconnecting_hosts.lock().contains_key(&hid)
            }),
            "transient attaching_ui during first backoff tick must wait and complete reconnect on conn 4"
        );
        assert_eq!(core.reconnect_dial_count.load(SeqCst), 3);
        assert_eq!(core.reconnect_attach_ui_count.load(SeqCst), 3);

        // 3. Intentional close_client() (explicit_close == true) MUST NOT trigger proactive reconnect,
        //    AND resize_hosted_pane MUST drop ui_rpc_lock before reconnecting so it succeeds without deadlock!
        core.manager.conn_for_host(&hid).unwrap().close_client();
        std::thread::sleep(Duration::from_millis(120));
        assert_eq!(
            core.reconnect_dial_count.load(SeqCst),
            3,
            "explicit close_client() must not trigger background reconnect"
        );
        assert_eq!(rt.resize_hosted_pane(&gui_sid, 132, 43), Ok(true));
        assert_eq!(*resize_seen.lock().unwrap(), vec![(132, 43)]);
        let sz = fresh.master.get_size().unwrap();
        assert_eq!((sz.cols, sz.rows), (132, 43));
        assert_eq!(core.reconnect_dial_count.load(SeqCst), 4);
        assert_eq!(core.reconnect_attach_ui_count.load(SeqCst), 4);

        // 4. Cleared host MUST fail closed on resize_hosted_pane with Err("pty_host_disconnected").
        core.manager.conn_for_host(&hid).unwrap().close_client();
        core.inner.lock().cleared_hosts.push_front(hid.clone());
        assert_eq!(
            rt.resize_hosted_pane(&gui_sid, 100, 30),
            Err("pty_host_disconnected".into())
        );

        drop((fresh, core, rt));
        stop_srv.store(true, SeqCst);
        let _ = srv.join();
    }
}
