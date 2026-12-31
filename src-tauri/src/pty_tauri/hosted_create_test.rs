#[cfg(unix)]
mod unix_tests {
    use super::super::{
        try_create_or_attach_hosted, HOOK_AFTER_CREATE, HOOK_BEFORE_ATTACH, HOOK_BEFORE_FINISH,
    };
    use crate::pty_host_client::conn::{write_manifest_atomic, ClientRegLock, DEFAULT_RPC_TIMEOUT};
    use crate::pty_host_client::manager::PtyHostPaths;
    use crate::pty_host_client::transport::{ensure_dir_0700, recv_frame_with_fd, send_frame};
    use crate::pty_host_client::PtyHostArtifact;
    use crate::pty_tauri::hosted::{HostedCreateOutcome, HostedCreateParams, HostedRuntime};
    use crate::pty_tauri::hosted_events::handle_host_event;
    use crate::pty_tauri::hosted_reconcile::{
        has_pending_orphan_for_pane, reconcile_pending_orphans,
    };
    use crate::pty_tauri::hosted_scrollback::{
        clear_hosted_scrollback_delete_fence, delete_hosted_scrollback_off_lock,
        lookup_hosted_scrollback, path_gate_waiters, register_hosted_scrollback,
        retire_hosted_scrollback, try_lock_hosted_scrollback_path, HostedDeleteOutcome,
    };
    use crate::pty_tauri::hosted_snapshot::LiveAttachSnapshotStore;
    use crate::pty_tauri::hosted_ui::{HostedUiEmitFn, HostedUiEvent, HOSTED_UI_CHANNEL_BOUND};
    use base64::Engine as _;
    use kaya_core::agents::catalog::Catalog;
    use kaya_core::pty::parser_credit::ParserCreditLedger;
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
        let events = Arc::new(Mutex::new(Vec::<HostedUiEvent>::new()));
        let ev_c = Arc::clone(&events);
        let emit: HostedUiEmitFn = Arc::new(move |e| {
            ev_c.lock().unwrap().push(e);
            Ok(())
        });
        (events, emit)
    }

    fn stdout_joined(events: &Arc<Mutex<Vec<HostedUiEvent>>>, sid: &str) -> String {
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
            .collect::<Vec<_>>()
            .join("")
    }

    fn total_stdout_events(events: &Arc<Mutex<Vec<HostedUiEvent>>>) -> usize {
        events
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e.kind == "stdout")
            .count()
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

    fn sh_params(pane_id: &str, args: Vec<String>) -> HostedCreateParams {
        HostedCreateParams {
            pane_id: pane_id.to_owned(),
            shell: "/bin/sh".into(),
            args,
            cwd: None,
            env: Vec::new(),
            zdotdir_path: None,
            cols: 80,
            rows: 24,
            scrollback_enabled: true,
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
        let cfg = HostServerConfig {
            host_id: hid.clone(),
            binary_version: "1.2.0".into(),
            binary_sha256: sha.clone(),
            control_dir: paths.control_dir.clone(),
            runtime_dir: paths.runtime_dir.clone(),
            terminal_dir: paths.terminal_dir.clone(),
            idle_grace: Duration::from_secs(60),
            initial_role: HostRole::Primary,
        };
        let server = HostServer::start(cfg).unwrap();
        let art = PtyHostArtifact {
            source_path: PathBuf::from("/nonexistent/kaya-pty-host"),
            sha256: sha,
            version: "1.2.0".into(),
        };
        (paths, art, hid, server)
    }

    #[derive(Clone, Default)]
    struct MockCounts {
        create: Arc<AtomicUsize>,
        attach_ui: Arc<AtomicUsize>,
        detach_ui: Arc<AtomicUsize>,
        close: Arc<AtomicUsize>,
        closed_ids: Arc<Mutex<Vec<HostSessionId>>>,
        fg_closed_before_close: Arc<AtomicBool>,
    }

    #[derive(Clone)]
    enum MockAttachUiAction {
        Ok { snap_seq: u64, vt: Vec<u8> },
        Err(HostErrorCode),
        DropSocket,
    }

    fn make_pipe() -> (OwnedFd, OwnedFd) {
        let (r, w) = UnixStream::pair().unwrap();
        r.set_nonblocking(true).unwrap();
        (OwnedFd::from(r), OwnedFd::from(w))
    }

    fn pipe_writer_closed(read_fd: &OwnedFd) -> bool {
        // 服务端在回包前轮询（客户端同步阻塞于 CloseSession RPC，不会并发丢弃 fg_fd），
        // 容忍并行测试线程 fork()..execve() 间瞬间继承 FD_CLOEXEC 的窗口。
        wait_until(Duration::from_millis(80), || {
            let mut b = [0u8; 1];
            unsafe { libc::read(read_fd.as_raw_fd(), b.as_mut_ptr().cast(), 1) == 0 }
        })
    }

    struct MockHostHandle {
        stop: Arc<AtomicBool>,
        th: Option<std::thread::JoinHandle<()>>,
    }
    impl MockHostHandle {
        fn join(mut self) {
            self.stop.store(true, SeqCst);
            if let Some(t) = self.th.take() {
                let _ = t.join();
            }
        }
    }
    impl Drop for MockHostHandle {
        fn drop(&mut self) {
            self.stop.store(true, SeqCst);
            if let Some(t) = self.th.take() {
                let _ = t.join();
            }
        }
    }

    fn spawn_mock_host(
        tmp: &tempfile::TempDir,
        tag: &str,
        host_id: &HostId,
        sha: &str,
        attach_action: MockAttachUiAction,
        fail_delete_scrollback: bool,
        send_pipe_fg_fd: bool,
        fail_first_close_n: usize,
    ) -> (PtyHostPaths, MockCounts, MockHostHandle) {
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
        listener.set_nonblocking(true).unwrap();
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
        let counts = MockCounts::default();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_s = Arc::clone(&stop);
        let (counts_s, hid_s, sha_s) = (counts.clone(), host_id.clone(), sha.to_owned());
        let handle = std::thread::spawn(move || {
            let mut next_hs = 1u64;
            let mut close_attempts = 0usize;
            let mut fg_pipe_read: Option<OwnedFd> = None;
            let mut attach_used = false;
            let deadline = Instant::now() + Duration::from_secs(10);
            while !stop_s.load(SeqCst) && Instant::now() < deadline {
                let stream = match listener.accept() {
                    Ok((s, _)) => s,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                    Err(_) => break,
                };
                let _ = stream.set_nonblocking(false);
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
                        }
                        ControlRequest::CreateSession {
                            host_session_id, ..
                        } => {
                            counts_s.create.fetch_add(1, SeqCst);
                            let hs = host_session_id.unwrap_or_else(|| {
                                let id =
                                    HostSessionId::parse(&format!("hs-mock-{next_hs}")).unwrap();
                                next_hs += 1;
                                id
                            });
                            let resp = ControlResponse::CreateSessionAck {
                                host_session_id: hs,
                                shell_pid: Some(4242),
                                offset: ScrollbackOffset::default(),
                            };
                            if send_pipe_fg_fd {
                                let (r, w) = make_pipe();
                                fg_pipe_read = Some(r);
                                let _ = send_frame_with_fd(
                                    &stream,
                                    FrameKind::ControlResp,
                                    &serde_json::to_vec(&resp).unwrap(),
                                    Some(w.as_raw_fd()),
                                );
                                drop(w);
                            } else {
                                let _ = send_frame(
                                    &stream,
                                    FrameKind::ControlResp,
                                    &serde_json::to_vec(&resp).unwrap(),
                                );
                            }
                        }
                        ControlRequest::AttachUi {
                            host_session_id, ..
                        } => {
                            counts_s.attach_ui.fetch_add(1, SeqCst);
                            let act = if !attach_used {
                                if matches!(attach_action, MockAttachUiAction::DropSocket) {
                                    attach_used = true;
                                }
                                attach_action.clone()
                            } else {
                                MockAttachUiAction::Ok {
                                    snap_seq: 0,
                                    vt: Vec::new(),
                                }
                            };
                            match act {
                                MockAttachUiAction::Ok { snap_seq, vt } => {
                                    let resp = ControlResponse::AttachUiAck {
                                        host_session_id,
                                        snapshot_seq: snap_seq,
                                        primary_scrollback_tail: Vec::new(),
                                        vt_state_snapshot: vt,
                                        agy_status: None,
                                    };
                                    let _ = send_frame(
                                        &stream,
                                        FrameKind::ControlResp,
                                        &serde_json::to_vec(&resp).unwrap(),
                                    );
                                }
                                MockAttachUiAction::Err(code) => {
                                    let resp = ControlResponse::Error {
                                        code,
                                        message: "mock attach error".into(),
                                    };
                                    let _ = send_frame(
                                        &stream,
                                        FrameKind::ControlResp,
                                        &serde_json::to_vec(&resp).unwrap(),
                                    );
                                }
                                MockAttachUiAction::DropSocket => {
                                    break;
                                }
                            }
                        }
                        ControlRequest::DetachUi { .. } => {
                            counts_s.detach_ui.fetch_add(1, SeqCst);
                            let _ = send_frame(
                                &stream,
                                FrameKind::ControlResp,
                                &serde_json::to_vec(&ControlResponse::Ok).unwrap(),
                            );
                        }
                        ControlRequest::CloseSession { host_session_id } => {
                            counts_s.close.fetch_add(1, SeqCst);
                            if let Some(ref r) = fg_pipe_read {
                                counts_s
                                    .fg_closed_before_close
                                    .store(pipe_writer_closed(r), SeqCst);
                            }
                            close_attempts += 1;
                            if close_attempts <= fail_first_close_n {
                                let resp = ControlResponse::Error {
                                    code: HostErrorCode::Internal,
                                    message: "injected close failure".into(),
                                };
                                let _ = send_frame(
                                    &stream,
                                    FrameKind::ControlResp,
                                    &serde_json::to_vec(&resp).unwrap(),
                                );
                            } else {
                                counts_s.closed_ids.lock().unwrap().push(host_session_id);
                                let _ = send_frame(
                                    &stream,
                                    FrameKind::ControlResp,
                                    &serde_json::to_vec(&ControlResponse::Ok).unwrap(),
                                );
                            }
                        }
                        ControlRequest::DeleteScrollback { .. } => {
                            if fail_delete_scrollback {
                                break;
                            }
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
        (
            paths,
            counts,
            MockHostHandle {
                stop,
                th: Some(handle),
            },
        )
    }

    #[test]
    fn fresh_create_persists_state_across_detach_phase1_and_phase2_reattach() {
        let tmp = tempfile::tempdir().unwrap();
        let (paths, art, _hid, server) = start_real_server(&tmp, "e2e");
        let ledger = Arc::new(ParserCreditLedger::default());
        let snaps = LiveAttachSnapshotStore::new();
        let pane_id = PaneId::parse("pane-create-e2e").unwrap();
        let log_path = paths.terminal_dir.join("pane-create-e2e.log");

        let rt1 = HostedRuntime::new_enabled(paths.clone(), Some(art.clone()), "1.2.0".into());
        let (ev1, emit1) = collector();
        let out1 = match rt1.try_create_or_attach_hosted(
            sh_params("pane-create-e2e", Vec::new()),
            Arc::clone(&ledger),
            emit1,
            &snaps,
        ) {
            HostedCreateOutcome::Attached(o) => o,
            HostedCreateOutcome::FallbackInProcess => panic!("unexpected fallback"),
            HostedCreateOutcome::Error(e) => panic!("fresh create failed: {e}"),
        };
        assert!(!out1.reattached);
        assert!(out1.live_snapshot_id.is_none());
        assert!(out1.previous_gui_session_id.is_none());
        let fresh = out1.fresh_entry.expect("fresh_entry required");
        assert!(fresh.fg_fd.is_some());
        assert!(fresh.alive.load(SeqCst));
        assert!(lookup_hosted_scrollback(&log_path, None).is_some());
        assert!(rt1
            .core
            .as_ref()
            .unwrap()
            .manager
            .conn_for_pane(&pane_id)
            .is_some());

        {
            let mut w = fresh.writer.lock();
            w.write_all(b"export KAYA_SURVIVE=L5C3E_OK; echo READY_L5C3E\n")
                .unwrap();
            w.flush().unwrap();
        }
        assert!(wait_until(Duration::from_secs(5), || {
            stdout_joined(&ev1, &out1.gui_session_id).contains("READY_L5C3E")
        }));
        assert!(wait_until(Duration::from_secs(3), || {
            let h = fresh.history_entry.lock().unwrap();
            h.live_snapshot()
                .map(|s| s.text.contains("READY_L5C3E"))
                .unwrap_or(false)
                && h.tail(4096).0.contains("READY_L5C3E")
        }));
        drop(fresh);
        drop(rt1);
        assert!(lookup_hosted_scrollback(&log_path, None).is_none());

        let rt2 = HostedRuntime::new_enabled(paths, Some(art), "1.2.0".into());
        let attached = rt2.backend_attach_surviving_sessions(&Catalog::default());
        assert_eq!(attached.len(), 1);
        assert_eq!(attached[0].pane_id, "pane-create-e2e");
        assert!(attached[0].fg_fd.is_some());

        let (ev2, emit2) = collector();
        let out2 = match rt2.try_create_or_attach_hosted(
            sh_params("pane-create-e2e", Vec::new()),
            Arc::clone(&ledger),
            emit2,
            &snaps,
        ) {
            HostedCreateOutcome::Attached(o) => o,
            HostedCreateOutcome::FallbackInProcess => panic!("unexpected fallback on reattach"),
            HostedCreateOutcome::Error(e) => panic!("reattach failed: {e}"),
        };
        assert!(out2.reattached);
        assert!(out2.fresh_entry.is_none());
        let snap = drain_snap(&snaps, &out2.live_snapshot_id.unwrap());
        assert!(snap.contains("READY_L5C3E"), "snap={snap:?}");

        {
            let mut w = attached[0].writer.lock();
            w.write_all(b"echo \"ENV=$KAYA_SURVIVE\"\n").unwrap();
            w.flush().unwrap();
        }
        assert!(wait_until(Duration::from_secs(5), || {
            stdout_joined(&ev2, &out2.gui_session_id).contains("ENV=L5C3E_OK")
        }));

        drop(attached);
        let _ = rt2.core.as_ref().unwrap().manager.shutdown_all(1500);
        drop(rt2);
        server.request_shutdown();
        server.join();
    }

    #[test]
    fn fresh_create_exact_once_early_prompt_and_post_snapshot_pre_ui_ordering() {
        let tmp = tempfile::tempdir().unwrap();
        let (paths, art, _hid, server) = start_real_server(&tmp, "order");
        let rt = HostedRuntime::new_enabled(paths, Some(art), "1.2.0".into());
        let core = Arc::clone(rt.core.as_ref().unwrap());
        let ledger = Arc::new(ParserCreditLedger::default());
        let snaps = LiveAttachSnapshotStore::new();
        let (events, emit) = collector();
        let pane_id = PaneId::parse("pane-early-order").unwrap();

        let core_h = Arc::clone(&core);
        let pid_h = pane_id.clone();
        let mut hook = move |pt: u8, _hid: &HostId, hs: &HostSessionId| {
            let conn = core_h.manager.primary_conn().unwrap();
            if pt == HOOK_BEFORE_ATTACH {
                assert!(wait_until(Duration::from_secs(5), || {
                    match conn.rpc(
                        &ControlRequest::AttachBackend {
                            pane_id: pid_h.clone(),
                        },
                        DEFAULT_RPC_TIMEOUT,
                    ) {
                        Ok((
                            ControlResponse::AttachBackendAck {
                                screen_text_seed, ..
                            },
                            fd,
                        )) => {
                            drop(fd);
                            screen_text_seed.contains("EARLY_PROMPT_L5C3E")
                        }
                        _ => false,
                    }
                }));
            } else if pt == HOOK_BEFORE_FINISH {
                // Emit post-snapshot output while attaching_ui == true so it lands in pre_ui_buf.
                let _ = conn.rpc(
                    &ControlRequest::WriteInput {
                        host_session_id: hs.clone(),
                        request_id: 99,
                        data: b"printf 'PRE_UI_L5C3E\\r\\n'\n".to_vec(),
                    },
                    DEFAULT_RPC_TIMEOUT,
                );
                assert!(
                    wait_until(Duration::from_secs(5), || {
                        core_h.inner.lock().panes.get(&pid_h).is_some_and(|p| {
                            p.pre_ui_buf
                                .iter()
                                .any(|(_, d)| d.windows(12).any(|w| w == b"PRE_UI_L5C3E"))
                        })
                    }),
                    "post-snapshot output never landed in pre_ui_buf"
                );
            }
        };
        let params = sh_params(
            "pane-early-order",
            vec![
                "-c".into(),
                "stty -echo; printf 'EARLY_PROMPT_L5C3E\\r\\n'; exec /bin/sh".into(),
            ],
        );
        let out = match try_create_or_attach_hosted(
            &core,
            pane_id.clone(),
            params,
            Arc::clone(&ledger),
            emit,
            &snaps,
            Some((HOSTED_UI_CHANNEL_BOUND, &mut hook)),
        ) {
            HostedCreateOutcome::Attached(o) => o,
            HostedCreateOutcome::FallbackInProcess => panic!("unexpected fallback"),
            HostedCreateOutcome::Error(e) => panic!("early order create failed: {e}"),
        };
        assert!(!out.reattached);
        let fresh = out.fresh_entry.expect("fresh entry");

        assert!(wait_until(Duration::from_secs(5), || {
            let s = stdout_joined(&events, &out.gui_session_id);
            s.contains("EARLY_PROMPT_L5C3E") && s.contains("PRE_UI_L5C3E")
        }));
        let out_str = stdout_joined(&events, &out.gui_session_id);
        assert_eq!(
            out_str.matches("EARLY_PROMPT_L5C3E").count(),
            1,
            "early prompt must appear exact-once: {out_str:?}"
        );
        let pos_early = out_str.find("EARLY_PROMPT_L5C3E").unwrap();
        let pos_pre = out_str.find("PRE_UI_L5C3E").unwrap();
        assert!(
            pos_early < pos_pre,
            "early prompt must precede pre_ui_buf: {out_str:?}"
        );
        {
            let h = fresh.history_entry.lock().unwrap();
            let live = h.live_snapshot().map(|s| s.text).unwrap_or_default();
            let tail = h.tail(8192).0;
            assert!(live.contains("EARLY_PROMPT_L5C3E") && live.contains("PRE_UI_L5C3E"));
            assert_eq!(tail.matches("EARLY_PROMPT_L5C3E").count(), 1);
            assert!(tail.contains("PRE_UI_L5C3E"));
        }
        {
            let seq = *core
                .inner
                .lock()
                .panes
                .get(&pane_id)
                .unwrap()
                .history_seq
                .lock();
            assert!(
                seq > 0,
                "history_seq watermark must advance past snapshot_seq"
            );
        }
        {
            let mut w = fresh.writer.lock();
            w.write_all(b"printf 'LIVE_AFTER_L5C3E\\r\\n'\n").unwrap();
            w.flush().unwrap();
        }
        assert!(wait_until(Duration::from_secs(5), || {
            let s = stdout_joined(&events, &out.gui_session_id);
            s.find("PRE_UI_L5C3E")
                .zip(s.find("LIVE_AFTER_L5C3E"))
                .is_some_and(|(a, b)| a < b)
        }));

        drop(fresh);
        let _ = core.manager.shutdown_all(1500);
        drop(rt);
        server.request_shutdown();
        server.join();
    }

    #[test]
    fn scrollback_path_gate_fails_closed_when_primary_unavailable_and_serializes_deterministically()
    {
        let tmp = tempfile::tempdir().unwrap();
        let sha = "a".repeat(64);
        let art = PtyHostArtifact {
            source_path: PathBuf::from("/nonexistent/kaya-pty-host"),
            sha256: sha.clone(),
            version: "1.2.0".into(),
        };

        let hid_fence = HostId::parse("h-mock-fence").unwrap();
        let (paths_f, _counts_f, th_f) = spawn_mock_host(
            &tmp,
            "fence",
            &hid_fence,
            &sha,
            MockAttachUiAction::Ok {
                snap_seq: 0,
                vt: Vec::new(),
            },
            true,
            false,
            0,
        );
        let rt_f = HostedRuntime::new_enabled(paths_f.clone(), Some(art.clone()), "1.2.0".into());
        let core_f = Arc::clone(rt_f.core.as_ref().unwrap());
        core_f
            .manager
            .connect_existing_and_ensure_primary()
            .unwrap();
        let pane_f = PaneId::parse("pane-fenced").unwrap();
        let log_f = paths_f.terminal_dir.join("pane-fenced.log");
        register_hosted_scrollback(
            log_f.clone(),
            "owner-old".into(),
            pane_f.clone(),
            hid_fence.clone(),
            HostSessionId::parse("hs-old-fence").unwrap(),
            Arc::clone(&core_f.manager),
        );
        assert!(matches!(
            delete_hosted_scrollback_off_lock(&log_f),
            HostedDeleteOutcome::Failed(_)
        ));
        retire_hosted_scrollback(&log_f, "owner-old");
        drop(rt_f);
        let _ = th_f.join();

        // [B1] Primary unavailable (artifact: None) on a fenced path MUST Error, NEVER FallbackInProcess!
        let unavail_paths = PtyHostPaths {
            control_dir: tmp.path().join("ctrl-unavail"),
            runtime_dir: tmp.path().join("rt-unavail"),
            terminal_dir: paths_f.terminal_dir.clone(),
        };
        let rt_unavail = HostedRuntime::new_enabled(unavail_paths, None, "1.2.0".into());
        let ledger = Arc::new(ParserCreditLedger::default());
        let snaps = LiveAttachSnapshotStore::new();
        let (_, emit) = collector();
        match rt_unavail.try_create_or_attach_hosted(
            sh_params("pane-fenced", Vec::new()),
            Arc::clone(&ledger),
            Arc::clone(&emit),
            &snaps,
        ) {
            HostedCreateOutcome::Error(e) => assert_eq!(e, "hosted_scrollback_delete_fenced"),
            HostedCreateOutcome::FallbackInProcess => {
                panic!("fenced path must NEVER fall back in-process when primary unavailable")
            }
            HostedCreateOutcome::Attached(_) => panic!("unexpected attach on fenced path"),
        }
        drop(rt_unavail);

        // Healthy primary on fenced path -> Error + CreateSession == 0.
        let hid_ok = HostId::parse("h-mock-ok").unwrap();
        let (mut paths_ok, counts_ok, th_ok) = spawn_mock_host(
            &tmp,
            "fenceok",
            &hid_ok,
            &sha,
            MockAttachUiAction::Ok {
                snap_seq: 0,
                vt: Vec::new(),
            },
            false,
            false,
            0,
        );
        paths_ok.terminal_dir = paths_f.terminal_dir.clone();
        let rt_ok = HostedRuntime::new_enabled(paths_ok, Some(art), "1.2.0".into());
        let core_ok = Arc::clone(rt_ok.core.as_ref().unwrap());
        core_ok
            .manager
            .connect_existing_and_ensure_primary()
            .unwrap();
        match try_create_or_attach_hosted(
            &core_ok,
            pane_f.clone(),
            sh_params("pane-fenced", Vec::new()),
            Arc::clone(&ledger),
            Arc::clone(&emit),
            &snaps,
            None,
        ) {
            HostedCreateOutcome::Error(e) => assert_eq!(e, "hosted_scrollback_delete_fenced"),
            _ => panic!("expected fenced fail-closed error"),
        }
        assert_eq!(counts_ok.create.load(SeqCst), 0);
        clear_hosted_scrollback_delete_fence(&log_f, &hid_fence);

        // Deterministic waiter sync (zero blind sleep!) proving CreateSession blocks on path gate.
        let guard = try_lock_hosted_scrollback_path(&log_f).unwrap();
        let base_waiters = path_gate_waiters();
        let (tx, rx) = mpsc::channel();
        let (core_bg, ledger_bg, emit_bg, pane_bg) = (
            Arc::clone(&core_ok),
            Arc::clone(&ledger),
            Arc::clone(&emit),
            pane_f,
        );
        let bg = std::thread::spawn(move || {
            let snaps_bg = LiveAttachSnapshotStore::new();
            let outcome = try_create_or_attach_hosted(
                &core_bg,
                pane_bg,
                sh_params("pane-fenced", Vec::new()),
                ledger_bg,
                emit_bg,
                &snaps_bg,
                None,
            );
            let _ = tx.send(matches!(outcome, HostedCreateOutcome::Attached(_)));
        });
        assert!(
            wait_until(Duration::from_secs(3), || path_gate_waiters()
                > base_waiters),
            "background create never reached PATH_LIFECYCLE_GATE"
        );
        assert_eq!(counts_ok.create.load(SeqCst), 0);
        drop(guard);
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), true);
        assert_eq!(counts_ok.create.load(SeqCst), 1);
        let _ = bg.join();
        drop(rt_ok);
        let _ = th_ok.join();
    }

    #[test]
    fn surviving_draining_or_pending_pane_never_falls_back_or_duplicates() {
        let tmp = tempfile::tempdir().unwrap();
        let (paths, art_match, hid_drain, server) = start_real_server(&tmp, "drainkeep");
        let ledger = Arc::new(ParserCreditLedger::default());
        let snaps = LiveAttachSnapshotStore::new();

        // Seed surviving pane on server, then demote server to Draining in manifest.
        let seed_rt =
            HostedRuntime::new_enabled(paths.clone(), Some(art_match.clone()), "1.2.0".into());
        let seed_conn = seed_rt
            .core
            .as_ref()
            .unwrap()
            .manager
            .dial_manifest_host(&hid_drain)
            .unwrap()
            .unwrap();
        let (ack, fd) = seed_conn
            .rpc(
                &ControlRequest::CreateSession {
                    pane_id: PaneId::parse("pane-drain-keep").unwrap(),
                    host_session_id: Some(HostSessionId::parse("hs-drain-keep").unwrap()),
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
        assert!(matches!(ack, ControlResponse::CreateSessionAck { .. }));
        seed_conn.close_client();
        drop(seed_rt);

        {
            let _lk = ClientRegLock::acquire(&paths.control_dir).unwrap();
            let mut m = crate::pty_host_client::conn::load_live_manifest_strict(&paths.control_dir)
                .unwrap();
            m.hosts[0].role = HostRole::Draining;
            write_manifest_atomic(&paths.control_dir, &m).unwrap();
        }

        // [B2] Artifact SHA differs and binary does not exist -> spawn_primary FAILS (Unavailable),
        // yet surviving draining pane MUST error pending_backend_attach (NEVER FallbackInProcess)
        // AND remain attachable via Phase-1 backend_attach_surviving_sessions!
        let bad_art = PtyHostArtifact {
            source_path: PathBuf::from("/nonexistent/new-kaya-pty-host"),
            sha256: "f".repeat(64),
            version: "1.3.0".into(),
        };
        let rt = HostedRuntime::new_enabled(paths.clone(), Some(bad_art), "1.3.0".into());
        let (_, emit) = collector();
        match rt.try_create_or_attach_hosted(
            sh_params("pane-drain-keep", Vec::new()),
            Arc::clone(&ledger),
            Arc::clone(&emit),
            &snaps,
        ) {
            HostedCreateOutcome::Error(e) => {
                assert_eq!(e, "pty_host_pane_pending_backend_attach");
            }
            HostedCreateOutcome::FallbackInProcess => {
                panic!("surviving draining pane must NEVER fall back in-process")
            }
            HostedCreateOutcome::Attached(_) => panic!("unexpected attach before Phase-1"),
        }
        // Unrelated new pane DOES degrade cleanly to FallbackInProcess when primary is unavailable.
        assert!(matches!(
            rt.try_create_or_attach_hosted(
                sh_params("pane-brand-new", Vec::new()),
                Arc::clone(&ledger),
                Arc::clone(&emit),
                &snaps,
            ),
            HostedCreateOutcome::FallbackInProcess
        ));

        // Now flip role back to Primary with matching artifact: surviving pane pending Phase-1
        // MUST STILL return pending_backend_attach (never duplicate CreateSession), then Phase-1 attaches it!
        drop(rt);
        {
            let _lk = ClientRegLock::acquire(&paths.control_dir).unwrap();
            let mut m = crate::pty_host_client::conn::load_live_manifest_strict(&paths.control_dir)
                .unwrap();
            m.hosts[0].role = HostRole::Primary;
            write_manifest_atomic(&paths.control_dir, &m).unwrap();
        }
        let rt2 = HostedRuntime::new_enabled(paths, Some(art_match), "1.2.0".into());
        match rt2.try_create_or_attach_hosted(
            sh_params("pane-drain-keep", Vec::new()),
            Arc::clone(&ledger),
            emit,
            &snaps,
        ) {
            HostedCreateOutcome::Error(e) => {
                assert_eq!(e, "pty_host_pane_pending_backend_attach");
            }
            _ => panic!("expected pending_backend_attach when surviving pane awaits Phase-1"),
        }
        let attached = rt2.backend_attach_surviving_sessions(&Catalog::default());
        assert_eq!(attached.len(), 1);
        assert_eq!(attached[0].pane_id, "pane-drain-keep");

        drop(attached);
        let _ = rt2.core.as_ref().unwrap().manager.shutdown_all(1500);
        drop(rt2);
        server.request_shutdown();
        server.join();
    }

    #[test]
    fn lost_create_ack_fg_fd_release_before_close_and_interrupted_attach_preserve_replacement() {
        let tmp = tempfile::tempdir().unwrap();
        let ledger = Arc::new(ParserCreditLedger::default());
        let snaps = LiveAttachSnapshotStore::new();

        // Subcase A: Real HostServer behind a 2-conn UDS proxy: conn #1 forwards CreateSession
        // to real HostServer and drops client socket WITHOUT forwarding CreateSessionAck; conn #2
        // forwards fallback dial_manifest_host CloseSession -> real HostServer has 0 live sessions!
        let (paths_r, art_r, hid_r, server) = start_real_server(&tmp, "lostack");
        let real_sock = socket_path_for(&paths_r.runtime_dir, &hid_r).unwrap();
        let proxy_dir2 = tmp.path().join("rt-proxy2");
        ensure_dir_0700(&proxy_dir2).unwrap();
        let proxy_sock2 = socket_path_for(&proxy_dir2, &hid_r).unwrap();
        let proxy_listener2 = UnixListener::bind(&proxy_sock2).unwrap();
        {
            let _lk = ClientRegLock::acquire(&paths_r.control_dir).unwrap();
            let mut m =
                crate::pty_host_client::conn::load_live_manifest_strict(&paths_r.control_dir)
                    .unwrap();
            m.hosts[0].socket_path = proxy_sock2.to_string_lossy().into_owned();
            write_manifest_atomic(&paths_r.control_dir, &m).unwrap();
        }
        let real_sock_bg2 = real_sock.clone();
        let dropped_ack = Arc::new(AtomicBool::new(false));
        let dropped_ack_s = Arc::clone(&dropped_ack);
        let proxy_th2 = std::thread::spawn(move || {
            for idx in 0..2 {
                let Ok((cli, _)) = proxy_listener2.accept() else {
                    break;
                };
                let upstream = UnixStream::connect(&real_sock_bg2).unwrap();
                while let Ok(Some(f)) = recv_frame_with_fd(&cli) {
                    let is_create = matches!(
                        serde_json::from_slice::<ControlRequest>(&f.payload),
                        Ok(ControlRequest::CreateSession { .. })
                    );
                    send_frame(&upstream, f.kind, &f.payload).unwrap();
                    let resp = recv_frame_with_fd(&upstream).unwrap().unwrap();
                    if idx == 0 && is_create {
                        dropped_ack_s.store(true, SeqCst);
                        drop(resp);
                        break;
                    }
                    if send_frame_with_fd(
                        &cli,
                        resp.kind,
                        &resp.payload,
                        resp.fd.as_ref().map(AsRawFd::as_raw_fd),
                    )
                    .is_err()
                    {
                        break;
                    }
                }
            }
        });
        let mut paths_cli2 = paths_r.clone();
        paths_cli2.runtime_dir = proxy_dir2;
        let rt_r2 = HostedRuntime::new_enabled(paths_cli2, Some(art_r.clone()), "1.2.0".into());
        let (_, emit_r) = collector();
        match rt_r2.try_create_or_attach_hosted(
            sh_params("pane-lost-ack", Vec::new()),
            Arc::clone(&ledger),
            emit_r,
            &snaps,
        ) {
            HostedCreateOutcome::Error(e) => {
                assert!(e.starts_with("pty_host_create_failed:"), "err={e}");
            }
            _ => panic!("expected create failure on dropped ack"),
        }
        assert!(dropped_ack.load(SeqCst));
        let _ = proxy_th2.join();
        assert!(rt_r2
            .core
            .as_ref()
            .unwrap()
            .inner
            .lock()
            .pending_orphan_closes
            .is_empty());
        // Restore real_sock in manifest and confirm real HostServer has ZERO leaked sessions!
        {
            let _lk = ClientRegLock::acquire(&paths_r.control_dir).unwrap();
            let mut m =
                crate::pty_host_client::conn::load_live_manifest_strict(&paths_r.control_dir)
                    .unwrap();
            m.hosts[0].socket_path = real_sock.to_string_lossy().into_owned();
            write_manifest_atomic(&paths_r.control_dir, &m).unwrap();
        }
        let check_rt = HostedRuntime::new_enabled(paths_r, Some(art_r), "1.2.0".into());
        let c = check_rt
            .core
            .as_ref()
            .unwrap()
            .manager
            .dial_manifest_host(&hid_r)
            .unwrap()
            .unwrap();
        assert!(
            c.initial_sessions.is_empty(),
            "lost CreateSessionAck must reap orphan on real HostServer: {:?}",
            c.initial_sessions
        );
        c.close_client();
        drop((rt_r2, check_rt));
        server.request_shutdown();
        server.join();

        // Subcase B: Observable fg_fd pipe EOF BEFORE CloseSession on AttachUi Internal error!
        let sha = "c".repeat(64);
        let art = PtyHostArtifact {
            source_path: PathBuf::from("/nonexistent/kaya-pty-host"),
            sha256: sha.clone(),
            version: "1.2.0".into(),
        };
        let hid_b = HostId::parse("h-mock-fg").unwrap();
        let (paths_b, counts_b, th_b) = spawn_mock_host(
            &tmp,
            "fgclose",
            &hid_b,
            &sha,
            MockAttachUiAction::Err(HostErrorCode::Internal),
            false,
            true,
            0,
        );
        let rt_b = HostedRuntime::new_enabled(paths_b.clone(), Some(art.clone()), "1.2.0".into());
        let (_, emit_b) = collector();
        match rt_b.try_create_or_attach_hosted(
            sh_params("pane-fg-close", Vec::new()),
            Arc::clone(&ledger),
            emit_b,
            &snaps,
        ) {
            HostedCreateOutcome::Error(e) => {
                assert!(e.starts_with("pty_host_attach_ui_failed:"), "err={e}");
            }
            _ => panic!("expected attach_ui_failed"),
        }
        assert_eq!(counts_b.close.load(SeqCst), 1);
        assert!(
            counts_b.fg_closed_before_close.load(SeqCst),
            "BOTH client fg_fd copies MUST be dropped before CloseSession RPC reaches server"
        );
        assert!(rt_b.core.as_ref().unwrap().inner.lock().panes.is_empty());
        assert!(
            lookup_hosted_scrollback(&paths_b.terminal_dir.join("pane-fg-close.log"), None)
                .is_none()
        );
        drop(rt_b);
        let _ = th_b.join();

        // Subcase C: Interrupted AttachUi (DropSocket) + failed first CloseSession retains orphan,
        // allows replacement generation hs2 on same pane_id, and later reconcile closes ONLY hs1!
        let hid_c = HostId::parse("h-mock-int").unwrap();
        let (paths_c, counts_c, th_c) = spawn_mock_host(
            &tmp,
            "intattach",
            &hid_c,
            &sha,
            MockAttachUiAction::DropSocket,
            false,
            false,
            1,
        );
        let rt_c = HostedRuntime::new_enabled(paths_c, Some(art), "1.2.0".into());
        let core_c = Arc::clone(rt_c.core.as_ref().unwrap());
        let (_, emit_c) = collector();
        match rt_c.try_create_or_attach_hosted(
            sh_params("pane-replace", Vec::new()),
            Arc::clone(&ledger),
            Arc::clone(&emit_c),
            &snaps,
        ) {
            HostedCreateOutcome::Error(e) => {
                assert!(e.starts_with("pty_host_attach_ui_failed:"), "err={e}");
            }
            _ => panic!("expected attach_ui failure on dropped socket"),
        }
        let orphan_hs1 = {
            let g = core_c.inner.lock();
            assert_eq!(g.pending_orphan_closes.len(), 1);
            assert!(g.panes.is_empty());
            g.pending_orphan_closes.iter().next().unwrap().1.clone()
        };
        // Second create reconciles hs1 (2nd close succeeds!) and installs replacement hs2 intact!
        let out2 = match rt_c.try_create_or_attach_hosted(
            sh_params("pane-replace", Vec::new()),
            Arc::clone(&ledger),
            emit_c,
            &snaps,
        ) {
            HostedCreateOutcome::Attached(o) => o,
            HostedCreateOutcome::FallbackInProcess => panic!("unexpected fallback"),
            HostedCreateOutcome::Error(e) => panic!("replacement create failed: {e}"),
        };
        let hs2_str = out2.fresh_entry.as_ref().unwrap().host_session_id.clone();
        assert_ne!(hs2_str, orphan_hs1.as_str());
        reconcile_pending_orphans(&core_c);
        assert!(core_c.inner.lock().pending_orphan_closes.is_empty());
        assert_eq!(
            *counts_c.closed_ids.lock().unwrap(),
            vec![orphan_hs1],
            "reconcile must close ONLY orphan hs1 and leave replacement hs2 intact"
        );
        assert!(core_c
            .inner
            .lock()
            .panes
            .contains_key(&PaneId::parse("pane-replace").unwrap()));
        drop((out2, rt_c));
        let _ = th_c.join();
    }

    #[test]
    fn staged_ui_emits_zero_stdout_on_error_overflow_shutdown_and_handles_fast_exit() {
        let tmp = tempfile::tempdir().unwrap();
        let sha = "d".repeat(64);
        let art = PtyHostArtifact {
            source_path: PathBuf::from("/nonexistent/kaya-pty-host"),
            sha256: sha.clone(),
            version: "1.2.0".into(),
        };
        let ledger = Arc::new(ParserCreditLedger::default());
        let snaps = LiveAttachSnapshotStore::new();

        // Subcase A: Oversized vt_state_snapshot -> compose error, CloseSession == 1, 0 stdout.
        let hid_a = HostId::parse("h-mock-big").unwrap();
        let (paths_a, counts_a, th_a) = spawn_mock_host(
            &tmp,
            "bigsnap",
            &hid_a,
            &sha,
            MockAttachUiAction::Ok {
                snap_seq: 1,
                vt: vec![b'Z'; 32],
            },
            false,
            false,
            0,
        );
        let small_snaps = LiveAttachSnapshotStore::with_limits(32, 16, Duration::from_secs(60), 16);
        let rt_a = HostedRuntime::new_enabled(paths_a, Some(art.clone()), "1.2.0".into());
        let (ev_a, emit_a) = collector();
        match rt_a.try_create_or_attach_hosted(
            sh_params("pane-bigsnap", Vec::new()),
            Arc::clone(&ledger),
            emit_a,
            &small_snaps,
        ) {
            HostedCreateOutcome::Error(e) => assert_eq!(e, "live_snapshot_too_large"),
            _ => panic!("expected live_snapshot_too_large"),
        }
        assert_eq!(counts_a.close.load(SeqCst), 1);
        assert_eq!(total_stdout_events(&ev_a), 0);
        drop(rt_a);
        let _ = th_a.join();

        // Subcase B: Staged UI overflow (ui_bound = 1, init_bytes > 64 KiB) -> 0 stdout escaped!
        let hid_b = HostId::parse("h-mock-ovf").unwrap();
        let (paths_b, counts_b, th_b) = spawn_mock_host(
            &tmp,
            "uiovf",
            &hid_b,
            &sha,
            MockAttachUiAction::Ok {
                snap_seq: 5,
                vt: vec![b'A'; 128 * 1024],
            },
            false,
            false,
            0,
        );
        let rt_b = HostedRuntime::new_enabled(paths_b, Some(art.clone()), "1.2.0".into());
        let core_b = Arc::clone(rt_b.core.as_ref().unwrap());
        let (ev_b, emit_b) = collector();
        let mut noop = |_: u8, _: &HostId, _: &HostSessionId| {};
        match try_create_or_attach_hosted(
            &core_b,
            PaneId::parse("pane-uiovf").unwrap(),
            sh_params("pane-uiovf", Vec::new()),
            Arc::clone(&ledger),
            emit_b,
            &snaps,
            Some((1, &mut noop)),
        ) {
            HostedCreateOutcome::Error(e) => assert_eq!(e, "pty_host_ui_drain_overflow"),
            _ => panic!("expected pty_host_ui_drain_overflow"),
        }
        assert_eq!(counts_b.close.load(SeqCst), 1);
        assert_eq!(
            total_stdout_events(&ev_b),
            0,
            "staged UI must emit ZERO stdout on overflow rollback"
        );
        drop(rt_b);
        let _ = th_b.join();

        // Subcase C: shutting_down flipped at HOOK_BEFORE_FINISH after push_initial_snapshot_chunks ->
        // ZERO stdout escaped!
        let hid_c = HostId::parse("h-mock-sd").unwrap();
        let (paths_c, counts_c, th_c) = spawn_mock_host(
            &tmp,
            "sdstage",
            &hid_c,
            &sha,
            MockAttachUiAction::Ok {
                snap_seq: 3,
                vt: b"SECRET_SHOULD_NOT_ESCAPE".to_vec(),
            },
            false,
            false,
            0,
        );
        let rt_c = HostedRuntime::new_enabled(paths_c, Some(art.clone()), "1.2.0".into());
        let core_c = Arc::clone(rt_c.core.as_ref().unwrap());
        let core_ch = Arc::clone(&core_c);
        let (ev_c, emit_c) = collector();
        let mut hook_c = move |pt: u8, _: &HostId, _: &HostSessionId| {
            if pt == HOOK_BEFORE_FINISH {
                core_ch.inner.lock().shutting_down = true;
            }
        };
        match try_create_or_attach_hosted(
            &core_c,
            PaneId::parse("pane-sd").unwrap(),
            sh_params("pane-sd", Vec::new()),
            Arc::clone(&ledger),
            emit_c,
            &snaps,
            Some((HOSTED_UI_CHANNEL_BOUND, &mut hook_c)),
        ) {
            HostedCreateOutcome::Error(e) => assert_eq!(e, "pty_host_shutting_down"),
            _ => panic!("expected shutting_down"),
        }
        assert_eq!(counts_c.close.load(SeqCst), 1);
        assert_eq!(
            total_stdout_events(&ev_c),
            0,
            "staged UI must emit ZERO stdout when shutting_down before activation"
        );
        drop(rt_c);
        let _ = th_c.join();

        // Subcase D: SessionExited at HOOK_AFTER_CREATE -> CloseSession == 0, clean rollback.
        let hid_d = HostId::parse("h-mock-ex1").unwrap();
        let (paths_d, counts_d, th_d) = spawn_mock_host(
            &tmp,
            "ex1",
            &hid_d,
            &sha,
            MockAttachUiAction::Ok {
                snap_seq: 0,
                vt: Vec::new(),
            },
            false,
            false,
            0,
        );
        let rt_d = HostedRuntime::new_enabled(paths_d.clone(), Some(art.clone()), "1.2.0".into());
        let core_d = Arc::clone(rt_d.core.as_ref().unwrap());
        let weak_d = Arc::downgrade(&core_d);
        let mut hook_d = move |pt: u8, hid: &HostId, hs: &HostSessionId| {
            if pt == HOOK_AFTER_CREATE {
                handle_host_event(
                    &weak_d,
                    hid.clone(),
                    HostEvent::SessionExited {
                        host_session_id: hs.clone(),
                        pane_id: PaneId::parse("pane-ex1").unwrap(),
                        exit_code: Some(0),
                    },
                );
            }
        };
        let (_, emit_d) = collector();
        match try_create_or_attach_hosted(
            &core_d,
            PaneId::parse("pane-ex1").unwrap(),
            sh_params("pane-ex1", Vec::new()),
            Arc::clone(&ledger),
            emit_d,
            &snaps,
            Some((HOSTED_UI_CHANNEL_BOUND, &mut hook_d)),
        ) {
            HostedCreateOutcome::Error(e) => {
                assert_eq!(e, "pty_host_session_exited_during_create");
            }
            _ => panic!("expected exited_during_create"),
        }
        assert_eq!(counts_d.close.load(SeqCst), 0);
        assert!(core_d.inner.lock().panes.is_empty());
        assert!(
            lookup_hosted_scrollback(&paths_d.terminal_dir.join("pane-ex1.log"), None).is_none()
        );
        drop(rt_d);
        let _ = th_d.join();

        // Subcase E: SessionExited at HOOK_BEFORE_FINISH (after AttachUiAck) -> Ok(Attached)
        // delivers early output + EOF via draining, alive == false, CloseSession == 0, route cleared!
        let hid_e = HostId::parse("h-mock-ex2").unwrap();
        let (paths_e, counts_e, th_e) = spawn_mock_host(
            &tmp,
            "ex2",
            &hid_e,
            &sha,
            MockAttachUiAction::Ok {
                snap_seq: 2,
                vt: b"FAST_EXIT_OUTPUT".to_vec(),
            },
            false,
            false,
            0,
        );
        let rt_e = HostedRuntime::new_enabled(paths_e, Some(art), "1.2.0".into());
        let core_e = Arc::clone(rt_e.core.as_ref().unwrap());
        let weak_e = Arc::downgrade(&core_e);
        let mut hook_e = move |pt: u8, hid: &HostId, hs: &HostSessionId| {
            if pt == HOOK_BEFORE_FINISH {
                handle_host_event(
                    &weak_e,
                    hid.clone(),
                    HostEvent::SessionExited {
                        host_session_id: hs.clone(),
                        pane_id: PaneId::parse("pane-ex2").unwrap(),
                        exit_code: Some(0),
                    },
                );
            }
        };
        let (ev_e, emit_e) = collector();
        let out_e = match try_create_or_attach_hosted(
            &core_e,
            PaneId::parse("pane-ex2").unwrap(),
            sh_params("pane-ex2", Vec::new()),
            Arc::clone(&ledger),
            emit_e,
            &snaps,
            Some((HOSTED_UI_CHANNEL_BOUND, &mut hook_e)),
        ) {
            HostedCreateOutcome::Attached(o) => o,
            HostedCreateOutcome::FallbackInProcess => panic!("unexpected fallback"),
            HostedCreateOutcome::Error(e) => {
                panic!("fast exit after ack should drain cleanly: {e}")
            }
        };
        assert!(!out_e.fresh_entry.as_ref().unwrap().alive.load(SeqCst));
        assert_eq!(counts_e.close.load(SeqCst), 0);
        assert!(core_e
            .manager
            .conn_for_pane(&PaneId::parse("pane-ex2").unwrap())
            .is_none());
        assert!(wait_until(Duration::from_secs(3), || {
            let s = stdout_joined(&ev_e, &out_e.gui_session_id);
            let has_eof = ev_e
                .lock()
                .unwrap()
                .iter()
                .any(|e| e.session_id == out_e.gui_session_id && e.kind == "eof");
            s.contains("FAST_EXIT_OUTPUT") && has_eof
        }));
        drop((out_e, rt_e));
        let _ = th_e.join();
    }

    #[test]
    fn unclosed_orphan_pane_fails_closed_across_repeated_retries_and_recovers_after_close() {
        let tmp = tempfile::tempdir().unwrap();
        let sha = "b".repeat(64);
        let art = PtyHostArtifact {
            source_path: PathBuf::from("/nonexistent/kaya-pty-host"),
            sha256: sha.clone(),
            version: "1.2.0".into(),
        };
        let hid_orp = HostId::parse("h-b1-orp").unwrap();
        // fail_first_close_n = 3: initial reap + Retry #1 + Retry #2 all fail CloseSession;
        // Retry #3 (4th close attempt) succeeds!
        let (paths, counts_orp, th_orp) = spawn_mock_host(
            &tmp,
            "b1orp",
            &hid_orp,
            &sha,
            MockAttachUiAction::DropSocket,
            false,
            false,
            3,
        );
        let ledger = Arc::new(ParserCreditLedger::default());
        let snaps = LiveAttachSnapshotStore::new();
        let (_, emit) = collector();

        // Call #1: CreateSession succeeds, AttachUi drops socket, CloseSession #1 fails ->
        // orphan (hid_orp, hs1) retained in pending_orphan_closes AND pending_orphan_panes["pane-orp"].
        let rt = HostedRuntime::new_enabled(paths.clone(), Some(art.clone()), "1.2.0".into());
        match rt.try_create_or_attach_hosted(
            sh_params("pane-orp", Vec::new()),
            Arc::clone(&ledger),
            Arc::clone(&emit),
            &snaps,
        ) {
            HostedCreateOutcome::Error(e) => {
                assert!(e.starts_with("pty_host_attach_ui_failed:"), "err={e}");
            }
            _ => panic!("expected attach_ui failure on dropped socket"),
        }
        assert_eq!(counts_orp.close.load(SeqCst), 1);

        // Demote h-b1-orp to Draining in registry.json so spawn_primary fails (Unavailable)!
        {
            let _lk = ClientRegLock::acquire(&paths.control_dir).unwrap();
            let mut m = crate::pty_host_client::conn::load_live_manifest_strict(&paths.control_dir)
                .unwrap();
            m.hosts[0].role = HostRole::Draining;
            write_manifest_atomic(&paths.control_dir, &m).unwrap();
        }

        // Retry #1 & Retry #2: BOTH MUST return pty_host_orphan_cleanup_pending (NEVER FallbackInProcess!)
        // even though manager.conn_for_pane("pane-orp") is None!
        for retry in 1..=2 {
            match rt.try_create_or_attach_hosted(
                sh_params("pane-orp", Vec::new()),
                Arc::clone(&ledger),
                Arc::clone(&emit),
                &snaps,
            ) {
                HostedCreateOutcome::Error(e) => {
                    assert_eq!(
                        e, "pty_host_orphan_cleanup_pending",
                        "retry #{retry} must stay fail-closed"
                    );
                }
                HostedCreateOutcome::FallbackInProcess => {
                    panic!("retry #{retry} MUST NOT fall back in-process while orphan is unclosed")
                }
                HostedCreateOutcome::Attached(_) => {
                    panic!("retry #{retry} MUST NOT attach while orphan is unclosed")
                }
            }
        }
        assert_eq!(counts_orp.close.load(SeqCst), 3);

        // Now add a healthy Primary host (h-b1-pri) into the same manifest; the 4th CloseSession
        // attempt on h-b1-orp succeeds, clearing pending_orphan_panes, and replacement on h-b1-pri succeeds!
        let hid_pri = HostId::parse("h-b1-pri").unwrap();
        let tok_pri = token_file_path(&paths.control_dir, &hid_pri);
        std::fs::write(&tok_pri, "a".repeat(64)).unwrap();
        std::fs::set_permissions(&tok_pri, std::fs::Permissions::from_mode(0o600)).unwrap();
        let sock_pri = socket_path_for(&paths.runtime_dir, &hid_pri).unwrap();
        let listener_pri = UnixListener::bind(&sock_pri).unwrap();
        listener_pri.set_nonblocking(true).unwrap();
        let pid = std::process::id();
        let started_at = kaya_pty_host::vt_state::process_started_at(pid as i32).max(1);
        {
            let _lk = ClientRegLock::acquire(&paths.control_dir).unwrap();
            let mut m = crate::pty_host_client::conn::load_live_manifest_strict(&paths.control_dir)
                .unwrap();
            m.hosts.push(HostRecord {
                host_id: hid_pri.clone(),
                protocol_version: PTY_HOST_PROTOCOL_VERSION,
                binary_version: "1.2.0".into(),
                binary_sha256: sha.clone(),
                pid,
                started_at,
                socket_path: sock_pri.to_string_lossy().into_owned(),
                token_file: tok_pri.to_string_lossy().into_owned(),
                role: HostRole::Primary,
            });
            write_manifest_atomic(&paths.control_dir, &m).unwrap();
        }
        let stop_pri = Arc::new(AtomicBool::new(false));
        let stop_pri_s = Arc::clone(&stop_pri);
        let (hid_pri_s, sha_s) = (hid_pri.clone(), sha);
        let th_pri = std::thread::spawn(move || {
            let dl = Instant::now() + Duration::from_secs(10);
            while !stop_pri_s.load(SeqCst) && Instant::now() < dl {
                let Ok((stream, _)) = listener_pri.accept() else {
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                };
                let _ = stream.set_nonblocking(false);
                while let Ok(Some(f)) = recv_frame_with_fd(&stream) {
                    let Ok(req) = serde_json::from_slice::<ControlRequest>(&f.payload) else {
                        break;
                    };
                    let resp = match req {
                        ControlRequest::Hello { .. } => ControlResponse::HelloAck {
                            protocol_version: PTY_HOST_PROTOCOL_VERSION,
                            host_id: hid_pri_s.clone(),
                            binary_version: "1.2.0".into(),
                            binary_sha256: sha_s.clone(),
                            role: HostRole::Primary,
                            sessions: vec![],
                        },
                        ControlRequest::CreateSession {
                            host_session_id, ..
                        } => ControlResponse::CreateSessionAck {
                            host_session_id: host_session_id.unwrap(),
                            shell_pid: Some(4343),
                            offset: ScrollbackOffset::default(),
                        },
                        ControlRequest::AttachUi {
                            host_session_id, ..
                        } => ControlResponse::AttachUiAck {
                            host_session_id,
                            snapshot_seq: 0,
                            primary_scrollback_tail: Vec::new(),
                            vt_state_snapshot: Vec::new(),
                            agy_status: None,
                        },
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
            }
        });
        let out_ok = match rt.try_create_or_attach_hosted(
            sh_params("pane-orp", Vec::new()),
            ledger,
            emit,
            &snaps,
        ) {
            HostedCreateOutcome::Attached(o) => o,
            HostedCreateOutcome::FallbackInProcess => panic!("unexpected fallback after recovery"),
            HostedCreateOutcome::Error(e) => panic!("expected recovery after close succeeded: {e}"),
        };
        assert!(!out_ok.reattached);
        assert_eq!(counts_orp.close.load(SeqCst), 4);
        assert!(rt
            .core
            .as_ref()
            .unwrap()
            .inner
            .lock()
            .pending_orphan_panes
            .is_empty());
        drop((out_ok, rt));
        stop_pri.store(true, SeqCst);
        let _ = th_pri.join();
        th_orp.join();
    }

    #[test]
    fn fresh_and_reattach_honor_scrollback_enabled_false_and_true_on_real_host() {
        let tmp = tempfile::tempdir().unwrap();
        let (paths, art, _hid, server) = start_real_server(&tmp, "sboff");
        let ledger = Arc::new(ParserCreditLedger::default());
        let snaps = LiveAttachSnapshotStore::new();

        // 1. Fresh create with scrollback_enabled: false -> UI receives stdout, disk log stays 0B!
        let rt1 = HostedRuntime::new_enabled(paths.clone(), Some(art.clone()), "1.2.0".into());
        let (ev_f, emit_f) = collector();
        let mut p_off = sh_params(
            "pane-fresh-sboff",
            vec![
                "-c".into(),
                "printf 'FRESH_NO_DISK\\r\\n'; exec /bin/sh".into(),
            ],
        );
        p_off.scrollback_enabled = false;
        let out_f =
            match rt1.try_create_or_attach_hosted(p_off, Arc::clone(&ledger), emit_f, &snaps) {
                HostedCreateOutcome::Attached(o) => o,
                _ => panic!("fresh scrollback_enabled=false must attach"),
            };
        let fresh_f = out_f.fresh_entry.unwrap();
        assert!(!fresh_f.scrollback_enabled.load(SeqCst));
        assert!(wait_until(Duration::from_secs(5), || {
            stdout_joined(&ev_f, &out_f.gui_session_id).contains("FRESH_NO_DISK")
        }));
        std::thread::sleep(Duration::from_millis(80));
        let log_fresh = paths.terminal_dir.join("pane-fresh-sboff.log");
        let fresh_len = std::fs::metadata(&log_fresh).map(|m| m.len()).unwrap_or(0);
        assert_eq!(
            fresh_len, 0,
            "scrollback_enabled=false must write 0 bytes to disk"
        );
        drop(fresh_f);

        // 2. Fresh create with scrollback_enabled: true -> persists BEFORE_OFF -> detach ->
        // Phase-1 AttachBackend (defaults true) -> Phase-2 reattach with scrollback_enabled: false ->
        // flips atomic to false & writes ZERO SECRET_AFTER_OFF to disk!
        let (ev_on, emit_on) = collector();
        let out_on = match rt1.try_create_or_attach_hosted(
            sh_params(
                "pane-reattach-sb",
                vec![
                    "-c".into(),
                    "printf 'BEFORE_OFF\\r\\n'; exec /bin/sh".into(),
                ],
            ),
            Arc::clone(&ledger),
            emit_on,
            &snaps,
        ) {
            HostedCreateOutcome::Attached(o) => o,
            _ => panic!("fresh scrollback_enabled=true must attach"),
        };
        let log_re = paths.terminal_dir.join("pane-reattach-sb.log");
        assert!(wait_until(Duration::from_secs(5), || {
            stdout_joined(&ev_on, &out_on.gui_session_id).contains("BEFORE_OFF")
                && std::fs::read_to_string(&log_re)
                    .map(|s| s.contains("BEFORE_OFF"))
                    .unwrap_or(false)
        }));
        drop((out_on, rt1));

        let rt2 = HostedRuntime::new_enabled(paths, Some(art), "1.2.0".into());
        let attached = rt2.backend_attach_surviving_sessions(&Catalog::default());
        let target = attached
            .iter()
            .find(|a| a.pane_id == "pane-reattach-sb")
            .expect("surviving pane-reattach-sb");
        assert!(target.scrollback_enabled.load(SeqCst));

        let (ev2, emit2) = collector();
        let mut p_re_off = sh_params("pane-reattach-sb", Vec::new());
        p_re_off.scrollback_enabled = false;
        let out2 =
            match rt2.try_create_or_attach_hosted(p_re_off, Arc::clone(&ledger), emit2, &snaps) {
                HostedCreateOutcome::Attached(o) => o,
                _ => panic!("reattach with scrollback_enabled=false must succeed"),
            };
        assert!(out2.reattached);
        assert!(
            !target.scrollback_enabled.load(SeqCst),
            "reattach with scrollback_enabled=false must update shared atomic to false"
        );
        {
            let mut w = target.writer.lock();
            w.write_all(b"printf 'SECRET_AFTER_OFF\\r\\n'\n").unwrap();
            w.flush().unwrap();
        }
        assert!(wait_until(Duration::from_secs(5), || {
            stdout_joined(&ev2, &out2.gui_session_id).contains("SECRET_AFTER_OFF")
        }));
        std::thread::sleep(Duration::from_millis(80));
        let disk = std::fs::read_to_string(&log_re).unwrap_or_default();
        assert!(disk.contains("BEFORE_OFF"));
        assert!(
            !disk.contains("SECRET_AFTER_OFF"),
            "post-reattach output must NOT reach disk when scrollback_enabled=false: {disk:?}"
        );

        drop(attached);
        let _ = rt2.core.as_ref().unwrap().manager.shutdown_all(1500);
        drop(rt2);
        server.request_shutdown();
        server.join();
    }

    #[test]
    fn post_commit_rollback_publishes_orphan_before_clearing_pane_and_closes_fg_fd_before_close() {
        let tmp = tempfile::tempdir().unwrap();
        let sha = "9".repeat(64);
        let art = PtyHostArtifact {
            source_path: PathBuf::from("/nonexistent/kaya-pty-host"),
            sha256: sha.clone(),
            version: "1.2.0".into(),
        };
        let ledger = Arc::new(ParserCreditLedger::default());
        let snaps = LiveAttachSnapshotStore::new();

        // Part 1: Tight observer across 16 AttachUi Internal rollbacks with pipe fg_fd verifies
        // zero window where pane has left core.inner.panes before pending_orphan_panes is published,
        // AND BOTH fg_fd copies are dropped before CloseSession reaches the mock server!
        let hid_obs = HostId::parse("h-b1-obs").unwrap();
        let (paths_obs, counts_obs, th_obs) = spawn_mock_host(
            &tmp,
            "b1obs",
            &hid_obs,
            &sha,
            MockAttachUiAction::Err(HostErrorCode::Internal),
            false,
            true,
            100, // Keep CloseSession failing so orphan stays in pending_orphan_panes throughout!
        );
        let rt_obs = HostedRuntime::new_enabled(paths_obs, Some(art.clone()), "1.2.0".into());
        let core_obs = Arc::clone(rt_obs.core.as_ref().unwrap());
        let pid_obs = PaneId::parse("pane-b1-obs").unwrap();
        for iter in 0..8usize {
            let core_watch = Arc::clone(&core_obs);
            let pid_watch = pid_obs.clone();
            let stop_watch = Arc::new(AtomicBool::new(false));
            let stop_w = Arc::clone(&stop_watch);
            let saw_pane = Arc::new(AtomicBool::new(false));
            let saw_p = Arc::clone(&saw_pane);
            let saw_gap = Arc::new(AtomicBool::new(false));
            let saw_g = Arc::clone(&saw_gap);
            let watcher = std::thread::spawn(move || {
                while !stop_w.load(SeqCst) {
                    let g = core_watch.inner.lock();
                    let in_panes = g.panes.contains_key(&pid_watch);
                    if in_panes {
                        saw_p.store(true, SeqCst);
                    } else if saw_p.load(SeqCst) {
                        let in_orp = g
                            .pending_orphan_panes
                            .iter()
                            .any(|(k, p)| p == &pid_watch && g.pending_orphan_closes.contains(k));
                        if !in_orp {
                            saw_g.store(true, SeqCst);
                            break;
                        }
                    }
                    drop(g);
                    std::thread::yield_now();
                }
            });
            // Wait inside HOOK_BEFORE_ATTACH until watcher observes pid_obs in panes,
            // guaranteeing watcher is active across the entire rollback transition!
            let saw_hook = Arc::clone(&saw_pane);
            let mut hook = move |pt: u8, _: &HostId, _: &HostSessionId| {
                if pt == HOOK_BEFORE_ATTACH {
                    assert!(wait_until(Duration::from_secs(2), || saw_hook.load(SeqCst)));
                }
            };
            let (_, emit) = collector();
            let out = try_create_or_attach_hosted(
                &core_obs,
                pid_obs.clone(),
                sh_params("pane-b1-obs", Vec::new()),
                Arc::clone(&ledger),
                emit,
                &snaps,
                Some((HOSTED_UI_CHANNEL_BOUND, &mut hook)),
            );
            stop_watch.store(true, SeqCst);
            watcher.join().unwrap();
            assert!(
                matches!(out, HostedCreateOutcome::Error(ref e) if e.starts_with("pty_host_attach_ui_failed:")),
                "iter {iter}: unexpected outcome"
            );
            assert!(
                !saw_gap.load(SeqCst),
                "iter {iter}: observed TOCTOU gap where pane left panes before pending_orphan_panes was published"
            );
            assert!(
                counts_obs.fg_closed_before_close.load(SeqCst),
                "iter {iter}: BOTH fg_fd copies must be closed before CloseSession reaches server"
            );
            assert!(has_pending_orphan_for_pane(&core_obs, &pid_obs));
            // Clear pending orphan tables manually between iterations so next iteration can run fresh.
            {
                let mut g = core_obs.inner.lock();
                g.pending_orphan_closes.clear();
                g.pending_orphan_panes.clear();
            }
            counts_obs.fg_closed_before_close.store(false, SeqCst);
        }
        drop((core_obs, rt_obs));
        th_obs.join();

        // Part 2: Deterministic paused-CloseSession barrier during AttachUi DropSocket rollback
        // with host demoted to Draining (Primary Unavailable): while Call #1 is paused at fallback
        // CloseSession (after pane left core.inner.panes), verify pane is absent from panes,
        // has_pending_orphan_for_pane is ALREADY true, fg_fd pipe is ALREADY EOF, and concurrent
        // Call #2 fails closed with pty_host_orphan_cleanup_pending (NEVER FallbackInProcess)!
        let hid_p = HostId::parse("h-b1-pause").unwrap();
        let paths_p = PtyHostPaths {
            control_dir: tmp.path().join("ctrl-b1p"),
            runtime_dir: tmp.path().join("rt-b1p"),
            terminal_dir: tmp.path().join("term-b1p"),
        };
        ensure_dir_0700(&paths_p.control_dir).unwrap();
        ensure_dir_0700(&paths_p.runtime_dir).unwrap();
        ensure_dir_0700(&paths_p.terminal_dir).unwrap();
        let tok_p = token_file_path(&paths_p.control_dir, &hid_p);
        std::fs::write(&tok_p, "a".repeat(64)).unwrap();
        std::fs::set_permissions(&tok_p, std::fs::Permissions::from_mode(0o600)).unwrap();
        let sock_p = socket_path_for(&paths_p.runtime_dir, &hid_p).unwrap();
        let listener_p = UnixListener::bind(&sock_p).unwrap();
        listener_p.set_nonblocking(true).unwrap();
        let pid = std::process::id();
        let started_at = kaya_pty_host::vt_state::process_started_at(pid as i32).max(1);
        {
            let _lk = ClientRegLock::acquire(&paths_p.control_dir).unwrap();
            write_manifest_atomic(
                &paths_p.control_dir,
                &RegistryManifest {
                    schema_version: 1,
                    hosts: vec![HostRecord {
                        host_id: hid_p.clone(),
                        protocol_version: PTY_HOST_PROTOCOL_VERSION,
                        binary_version: "1.2.0".into(),
                        binary_sha256: sha.clone(),
                        pid,
                        started_at,
                        socket_path: sock_p.to_string_lossy().into_owned(),
                        token_file: tok_p.to_string_lossy().into_owned(),
                        role: HostRole::Primary,
                    }],
                },
            )
            .unwrap();
        }
        let (close_hit_tx, close_hit_rx) = mpsc::channel::<bool>();
        let (close_go_tx, close_go_rx) = mpsc::channel::<()>();
        let stop_p = Arc::new(AtomicBool::new(false));
        let stop_ps = Arc::clone(&stop_p);
        let (hid_ps, sha_ps) = (hid_p.clone(), sha);
        let srv_p = std::thread::spawn(move || {
            let mut fg_read: Option<OwnedFd> = None;
            let mut close_n = 0usize;
            let dl = Instant::now() + Duration::from_secs(10);
            while !stop_ps.load(SeqCst) && Instant::now() < dl {
                let Ok((stream, _)) = listener_p.accept() else {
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
                            let resp = ControlResponse::HelloAck {
                                protocol_version: PTY_HOST_PROTOCOL_VERSION,
                                host_id: hid_ps.clone(),
                                binary_version: "1.2.0".into(),
                                binary_sha256: sha_ps.clone(),
                                role: HostRole::Primary,
                                sessions: vec![],
                            };
                            let _ = send_frame(
                                &stream,
                                FrameKind::ControlResp,
                                &serde_json::to_vec(&resp).unwrap(),
                            );
                        }
                        ControlRequest::CreateSession {
                            host_session_id, ..
                        } => {
                            let (r, w) = make_pipe();
                            fg_read = Some(r);
                            let resp = ControlResponse::CreateSessionAck {
                                host_session_id: host_session_id.unwrap(),
                                shell_pid: Some(4545),
                                offset: ScrollbackOffset::default(),
                            };
                            let _ = send_frame_with_fd(
                                &stream,
                                FrameKind::ControlResp,
                                &serde_json::to_vec(&resp).unwrap(),
                                Some(w.as_raw_fd()),
                            );
                            drop(w);
                        }
                        ControlRequest::AttachUi { .. } => {
                            break; // Drop socket to trigger rollback!
                        }
                        ControlRequest::CloseSession { .. } => {
                            close_n += 1;
                            if close_n == 1 {
                                let closed = fg_read.as_ref().is_some_and(pipe_writer_closed);
                                let _ = close_hit_tx.send(closed);
                                let _ = close_go_rx.recv_timeout(Duration::from_secs(5));
                            }
                            let resp = ControlResponse::Error {
                                code: HostErrorCode::Internal,
                                message: "close still busy".into(),
                            };
                            let _ = send_frame(
                                &stream,
                                FrameKind::ControlResp,
                                &serde_json::to_vec(&resp).unwrap(),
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
        let rt_p = HostedRuntime::new_enabled(paths_p.clone(), Some(art), "1.2.0".into());
        let core_p = Arc::clone(rt_p.core.as_ref().unwrap());
        let pid_p = PaneId::parse("pane-b1-pause").unwrap();
        let ctrl_hook = paths_p.control_dir.clone();
        let core_t1 = Arc::clone(&core_p);
        let pid_t1 = pid_p.clone();
        let led_t1 = Arc::clone(&ledger);
        let t1 = std::thread::spawn(move || {
            let snaps1 = LiveAttachSnapshotStore::new();
            let (_, em1) = collector();
            let mut hook = move |pt: u8, _: &HostId, _: &HostSessionId| {
                if pt == HOOK_BEFORE_ATTACH {
                    let _lk = ClientRegLock::acquire(&ctrl_hook).unwrap();
                    let mut m = crate::pty_host_client::conn::load_live_manifest_strict(&ctrl_hook)
                        .unwrap();
                    m.hosts[0].role = HostRole::Draining;
                    write_manifest_atomic(&ctrl_hook, &m).unwrap();
                }
            };
            try_create_or_attach_hosted(
                &core_t1,
                pid_t1,
                sh_params("pane-b1-pause", Vec::new()),
                led_t1,
                em1,
                &snaps1,
                Some((HOSTED_UI_CHANNEL_BOUND, &mut hook)),
            )
        });
        // Wait until Call #1 reaches fallback CloseSession!
        let fg_closed = close_hit_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(
            fg_closed,
            "both fg_fd copies must be closed before CloseSession"
        );
        assert!(!core_p.inner.lock().panes.contains_key(&pid_p));
        assert!(has_pending_orphan_for_pane(&core_p, &pid_p));
        // Spawn concurrent Call #2 while Call #1 is still in rollback; release CloseSession #1!
        let core_t2 = Arc::clone(&core_p);
        let pid_t2 = pid_p.clone();
        let led_t2 = Arc::clone(&ledger);
        let t2 = std::thread::spawn(move || {
            let snaps2 = LiveAttachSnapshotStore::new();
            let (_, em2) = collector();
            try_create_or_attach_hosted(
                &core_t2,
                pid_t2,
                sh_params("pane-b1-pause", Vec::new()),
                led_t2,
                em2,
                &snaps2,
                None,
            )
        });
        let _ = close_go_tx.send(());
        let out1 = t1.join().unwrap();
        let out2 = t2.join().unwrap();
        assert!(
            matches!(out1, HostedCreateOutcome::Error(ref e) if e.starts_with("pty_host_attach_ui_failed:"))
        );
        match out2 {
            HostedCreateOutcome::Error(e) => assert_eq!(e, "pty_host_orphan_cleanup_pending"),
            HostedCreateOutcome::FallbackInProcess => {
                panic!("concurrent create during rollback MUST NOT fall back in-process")
            }
            HostedCreateOutcome::Attached(_) => {
                panic!("concurrent create during rollback MUST NOT attach")
            }
        }
        drop((core_p, rt_p));
        stop_p.store(true, SeqCst);
        let _ = srv_p.join();
    }

    #[test]
    fn b2_admit_fresh_unavailable_returns_shutting_down_never_fallback_on_epoch_change() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = PtyHostPaths {
            control_dir: tmp.path().join("ctrl-b2admit"),
            runtime_dir: tmp.path().join("rt-b2admit"),
            terminal_dir: tmp.path().join("term-b2admit"),
        };
        // Artifact = None -> ensure_primary_with_epoch would normally return Unavailable -> FallbackInProcess.
        let rt = HostedRuntime::new_enabled(paths, None, "1.2.0".into());
        let core = Arc::clone(rt.core.as_ref().unwrap());
        let ledger = Arc::new(ParserCreditLedger::default());
        let snaps = LiveAttachSnapshotStore::new();
        let pid = PaneId::parse("pane-b2-admit").unwrap();

        // Hold connect_gate so admit_fresh enters ensure_primary_with_epoch, blocks on connect_gate,
        // and wakes up after shutdown_epoch bumps (with shutdown_all_active back to false)!
        let cg_guard = core.connect_gate.lock();
        let core_bg = Arc::clone(&core);
        let pid_bg = pid.clone();
        let led_bg = Arc::clone(&ledger);
        let th = std::thread::spawn(move || {
            let s = LiveAttachSnapshotStore::new();
            try_create_or_attach_hosted(
                &core_bg,
                pid_bg,
                sh_params("pane-b2-admit", Vec::new()),
                led_bg,
                collector().1,
                &s,
                None,
            )
        });
        // Give thread time to enter ensure_primary_with_epoch and block on connect_gate.
        std::thread::sleep(Duration::from_millis(40));
        {
            let mut g = core.inner.lock();
            g.shutdown_epoch = g.shutdown_epoch.wrapping_add(1);
        }
        drop(cg_guard);
        match th.join().unwrap() {
            HostedCreateOutcome::Error(e) => assert_eq!(e, "pty_host_shutting_down"),
            HostedCreateOutcome::FallbackInProcess => {
                panic!("stale epoch on Unavailable path MUST return pty_host_shutting_down, never FallbackInProcess")
            }
            HostedCreateOutcome::Attached(_) => panic!("unexpected attach"),
        }

        // Also verify blocking on PATH_LIFECYCLE_GATE across an epoch bump returns shutting_down!
        let log = core.paths.terminal_dir.join("pane-b2-admit.log");
        let path_guard = try_lock_hosted_scrollback_path(&log).unwrap();
        let core_bg2 = Arc::clone(&core);
        let th2 = std::thread::spawn(move || {
            let s = LiveAttachSnapshotStore::new();
            try_create_or_attach_hosted(
                &core_bg2,
                pid,
                sh_params("pane-b2-admit", Vec::new()),
                ledger,
                collector().1,
                &s,
                None,
            )
        });
        assert!(wait_until(Duration::from_secs(3), || path_gate_waiters() > 0));
        {
            let mut g = core.inner.lock();
            g.shutdown_epoch = g.shutdown_epoch.wrapping_add(1);
        }
        drop(path_guard);
        match th2.join().unwrap() {
            HostedCreateOutcome::Error(e) => assert_eq!(e, "pty_host_shutting_down"),
            HostedCreateOutcome::FallbackInProcess => {
                panic!("epoch bump while waiting on PATH_LIFECYCLE_GATE MUST NOT fallback")
            }
            HostedCreateOutcome::Attached(_) => panic!("unexpected attach"),
        }
        drop((snaps, core, rt));
    }
}
