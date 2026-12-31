use super::*;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

fn mk_key(scope: u64, host: &str, hs: &str) -> FlowCreditKey {
    FlowCreditKey {
        scope_id: scope,
        host_id: HostId::parse(host).unwrap(),
        host_session_id: HostSessionId::parse(hs).unwrap(),
    }
}

fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
    let dl = Instant::now() + timeout;
    while Instant::now() < dl {
        if pred() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    pred()
}

struct GateRelease(Arc<(Mutex<(bool, bool)>, Condvar)>);
impl Drop for GateRelease {
    fn drop(&mut self) {
        let (m, cv) = &*self.0;
        let mut st = m.lock().unwrap_or_else(|e| e.into_inner());
        st.1 = true;
        cv.notify_all();
    }
}

fn wait_gate_entered(gate: &(Mutex<(bool, bool)>, Condvar), timeout: Duration) -> bool {
    let dl = Instant::now() + timeout;
    let mut st = gate.0.lock().unwrap_or_else(|e| e.into_inner());
    while !st.0 {
        let rem = dl.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return false;
        }
        st = gate
            .1
            .wait_timeout(st, rem)
            .unwrap_or_else(|e| e.into_inner())
            .0;
    }
    true
}

fn wait_gate_released(gate: &(Mutex<(bool, bool)>, Condvar), timeout: Duration) -> bool {
    let dl = Instant::now() + timeout;
    let mut st = gate.0.lock().unwrap_or_else(|e| e.into_inner());
    while !st.1 {
        let rem = dl.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return false;
        }
        st = gate
            .1
            .wait_timeout(st, rem)
            .unwrap_or_else(|e| e.into_inner())
            .0;
    }
    true
}

fn release_gate(gate: &(Mutex<(bool, bool)>, Condvar)) {
    let mut st = gate.0.lock().unwrap_or_else(|e| e.into_inner());
    st.1 = true;
    gate.1.notify_all();
}

#[test]
fn flow_credit_queue_coalesces_preserves_fifo_overflow_backpressure_and_cancel() {
    type Rec = (FlowCreditKey, u32, u64);
    let gate = Arc::new((Mutex::new((false, false)), Condvar::new()));
    let records = Arc::new(Mutex::new(Vec::<Rec>::new()));

    let g_cb = Arc::clone(&gate);
    let r_cb = Arc::clone(&records);
    let q = FlowCreditQueue::new(2, move |k, frames, bytes| {
        let mut recs = r_cb.lock().unwrap();
        let is_first = recs.is_empty();
        recs.push((k.clone(), frames, bytes));
        drop(recs);
        if is_first {
            {
                let mut st = g_cb.0.lock().unwrap_or_else(|e| e.into_inner());
                st.0 = true;
                g_cb.1.notify_all();
            }
            let _ = wait_gate_released(&g_cb, Duration::from_secs(5));
        }
    });
    // Declared AFTER `q` so reverse-drop unwinding releases the worker barrier before `q` drops.
    let _gate_release = GateRelease(Arc::clone(&gate));

    // Zero credit is a no-op and must not spawn the background worker.
    let k0 = mk_key(1, "h-1", "hs-0");
    let k1 = mk_key(1, "h-1", "hs-1");
    let k2 = mk_key(1, "h-1", "hs-2");
    let k3 = mk_key(1, "h-1", "hs-3");
    let k_other_scope = mk_key(2, "h-1", "hs-1");
    assert!(q.enqueue(k0.clone(), 0, 0));
    assert!(!q.has_worker());

    // First enqueue wakes worker and blocks inside dispatch barrier.
    assert!(q.enqueue(k0.clone(), 1, 10));
    assert!(q.has_worker());
    assert!(wait_gate_entered(&gate, Duration::from_secs(3)));

    // While worker is blocked on k0, fill capacity (2 keys: k1, k2) and coalesce.
    assert!(q.enqueue(k1.clone(), u32::MAX, 100));
    assert!(q.enqueue(k1.clone(), 17, 250)); // coalesces past u32::MAX on existing key
    assert!(q.enqueue(k2.clone(), 3, 300));
    // Distinct scope_id with same (host, host_session_id) counts as a separate key -> hits cap!
    assert!(!q.enqueue(k_other_scope.clone(), 1, 1));
    // Third distinct key rejected under max_pending_keys = 2.
    assert!(!q.enqueue(k3.clone(), 1, 1));
    // Existing key still accepts coalescing at cap.
    assert!(q.enqueue(k2.clone(), 4, 400));

    // Cancel k2 frees a slot so k_other_scope can enter; cancel_host(scope=2) then frees it for k3.
    assert!(q.cancel(&k2));
    assert!(!q.cancel(&k2));
    assert!(q.enqueue(k_other_scope.clone(), 5, 50));
    assert!(!q.enqueue(k3.clone(), 2, 20)); // cap = 2 full (k1 + k_other_scope)
    assert_eq!(q.cancel_host(2, &k_other_scope.host_id), 1);
    assert_eq!(q.cancel_host(2, &k_other_scope.host_id), 0);
    assert!(q.enqueue(k3.clone(), 2, 20));

    // Release worker barrier and verify exact coalesced sums, round-robin chunking, and dispatch count.
    release_gate(&gate);

    assert!(wait_until(Duration::from_secs(3), || {
        records.lock().unwrap().len() == 4
    }));
    // Wait briefly to confirm no stray extra dispatches arrive.
    std::thread::sleep(Duration::from_millis(40));
    let got = records.lock().unwrap().clone();
    assert_eq!(
        got,
        vec![
            (k0.clone(), 1, 10),
            (k1.clone(), u32::MAX, 350),
            (k3.clone(), 2, 20),
            (k1.clone(), 17, 0),
        ],
        "expected FIFO round-robin with exact u64 coalescing and cancelled keys omitted"
    );

    // Shutdown stops further enqueues (including zero-credit no-ops).
    q.shutdown();
    assert!(!q.enqueue(k0.clone(), 0, 0));
    assert!(!q.enqueue(k0, 1, 1));
    q.shutdown(); // idempotent
}

#[test]
fn flow_credit_queue_shutdown_waits_for_inflight_and_handles_self_shutdown() {
    let gate = Arc::new((Mutex::new((false, false)), Condvar::new()));
    let finished = Arc::new(AtomicBool::new(false));
    let q_slot: Arc<Mutex<Option<Arc<FlowCreditQueue>>>> = Arc::new(Mutex::new(None));

    // Case 1: concurrent external shutdowns deterministically wait on an explicit dispatch barrier,
    // exercising both the JoinHandle-owner path (t1) and the worker_running waiter path (t2).
    let g_cb = Arc::clone(&gate);
    let f_cb = Arc::clone(&finished);
    let dispatches = Arc::new(Mutex::new(0usize));
    let d_cb = Arc::clone(&dispatches);
    let q = Arc::new(FlowCreditQueue::new(16, move |_, _, _| {
        *d_cb.lock().unwrap() += 1;
        {
            let mut st = g_cb.0.lock().unwrap_or_else(|e| e.into_inner());
            st.0 = true;
            g_cb.1.notify_all();
        }
        assert!(
            wait_gate_released(&g_cb, Duration::from_secs(5)),
            "dispatch barrier timed out"
        );
        f_cb.store(true, Ordering::SeqCst);
    }));
    // Declared AFTER `q` so reverse-drop unwinding releases the dispatch barrier before `q` drops.
    let _gate_release = GateRelease(Arc::clone(&gate));

    assert!(q.enqueue(mk_key(1, "h-s", "hs-1"), 1, 1));
    assert!(wait_gate_entered(&gate, Duration::from_secs(3)));
    // Worker is deterministically paused on `gate`, so hs-2 stays queued until shutdown clears it.
    assert!(q.enqueue(mk_key(1, "h-s", "hs-2"), 2, 2));

    let t1_done = Arc::new(AtomicBool::new(false));
    let (q1, f1, d1) = (Arc::clone(&q), Arc::clone(&finished), Arc::clone(&t1_done));
    let t1 = std::thread::spawn(move || {
        q1.shutdown();
        assert!(f1.load(Ordering::SeqCst));
        d1.store(true, Ordering::SeqCst);
    });
    // Wait until t1 has acquired the queue lock, set `stopped = true`, and taken `st.worker`.
    assert!(wait_until(Duration::from_secs(3), || {
        !q.enqueue(mk_key(1, "h-s", "hs-probe"), 0, 0)
    }));

    // Now t2 is deterministically forced onto the `st.worker == None` -> `while st.worker_running` path.
    let t2_done = Arc::new(AtomicBool::new(false));
    let (q2_ref, f2, d2) = (Arc::clone(&q), Arc::clone(&finished), Arc::clone(&t2_done));
    let t2 = std::thread::spawn(move || {
        q2_ref.shutdown();
        assert!(f2.load(Ordering::SeqCst));
        d2.store(true, Ordering::SeqCst);
    });
    // Deterministically observe t2 parked inside `while st.worker_running` while t1 holds `h.join()`.
    assert!(wait_until(Duration::from_secs(3), || {
        q.shutdown_waiters() == 1
    }));
    assert!(
        !t1_done.load(Ordering::SeqCst)
            && !t2_done.load(Ordering::SeqCst)
            && !finished.load(Ordering::SeqCst),
        "both concurrent shutdown callers must stay blocked while dispatch is held at barrier"
    );

    release_gate(&gate);
    t1.join().unwrap();
    t2.join().unwrap();
    assert!(t1_done.load(Ordering::SeqCst));
    assert!(t2_done.load(Ordering::SeqCst));
    assert!(finished.load(Ordering::SeqCst));
    assert_eq!(
        *dispatches.lock().unwrap(),
        1,
        "queued hs-2 must be dropped on shutdown"
    );

    // Case 2: shutdown called from inside dispatch must not self-deadlock.
    let qs_cb = Arc::clone(&q_slot);
    let done_self = Arc::new(AtomicBool::new(false));
    let ds_cb = Arc::clone(&done_self);
    let q2 = Arc::new(FlowCreditQueue::new(8, move |_, _, _| {
        if let Some(q_ref) = qs_cb.lock().unwrap().as_ref() {
            q_ref.shutdown();
        }
        ds_cb.store(true, Ordering::SeqCst);
    }));
    *q_slot.lock().unwrap() = Some(Arc::clone(&q2));
    assert!(q2.enqueue(mk_key(1, "h-self", "hs-1"), 1, 1));
    assert!(wait_until(Duration::from_secs(3), || {
        done_self.load(Ordering::SeqCst)
    }));
    q_slot.lock().unwrap().take();
    q2.shutdown();
}

#[test]
fn flow_credit_queue_test_guard_drop_order_unwinds_promptly_on_panic() {
    let start = Instant::now();
    let res = std::panic::catch_unwind(|| {
        let gate = Arc::new((Mutex::new((false, false)), Condvar::new()));
        let g_cb = Arc::clone(&gate);
        let q = FlowCreditQueue::new(4, move |_, _, _| {
            {
                let mut st = g_cb.0.lock().unwrap_or_else(|e| e.into_inner());
                st.0 = true;
                g_cb.1.notify_all();
            }
            let _ = wait_gate_released(&g_cb, Duration::from_secs(5));
        });
        let _gate_release = GateRelease(Arc::clone(&gate));
        assert!(q.enqueue(mk_key(1, "h-unwind", "hs-1"), 1, 1));
        assert!(wait_gate_entered(&gate, Duration::from_secs(3)));
        panic!("deliberate assertion failure while dispatch barrier is held");
    });
    assert!(res.is_err());
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "unwinding must release barrier before FlowCreditQueue::drop joins worker"
    );
}

#[cfg(unix)]
mod unix_tests {
    use super::*;
    use crate::pty_host_client::conn::{write_manifest_atomic, ClientRegLock};
    use crate::pty_host_client::manager::{PtyHostManager, PtyHostPaths};
    use crate::pty_host_client::transport::{ensure_dir_0700, recv_frame_with_fd, send_frame};
    use crate::pty_host_client::PtyHostArtifact;
    use kaya_pty_protocol::{
        socket_path_for, token_file_path, ControlRequest, ControlResponse, FrameKind, HostRecord,
        HostRole, PaneId, SessionSummary, PTY_HOST_PROTOCOL_VERSION,
    };
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;
    use std::path::PathBuf;

    type CreditLog = Arc<Mutex<Vec<(HostId, HostSessionId, u32, u64)>>>;

    struct MockHost {
        log: CreditLog,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    fn spawn_recording_host(
        paths: &PtyHostPaths,
        host_id: HostId,
        role: HostRole,
        sha: &str,
        sessions: Vec<SessionSummary>,
        block_first: Option<Arc<(Mutex<(bool, bool)>, Condvar)>>,
    ) -> MockHost {
        let tok_path = token_file_path(&paths.control_dir, &host_id);
        std::fs::write(&tok_path, "c".repeat(64)).unwrap();
        std::fs::set_permissions(&tok_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let sock_path = socket_path_for(&paths.runtime_dir, &host_id).unwrap();
        let listener = UnixListener::bind(&sock_path).unwrap();
        let pid = std::process::id();
        let started_at = kaya_pty_host::vt_state::process_started_at(pid as i32).max(1);
        {
            let _lk = ClientRegLock::acquire(&paths.control_dir).unwrap();
            let mut m = crate::pty_host_client::conn::load_live_manifest(&paths.control_dir)
                .unwrap_or_default();
            m.hosts.push(HostRecord {
                host_id: host_id.clone(),
                protocol_version: PTY_HOST_PROTOCOL_VERSION,
                binary_version: "1.2.0".into(),
                binary_sha256: sha.into(),
                pid,
                started_at,
                socket_path: sock_path.to_string_lossy().into_owned(),
                token_file: tok_path.to_string_lossy().into_owned(),
                role,
            });
            write_manifest_atomic(&paths.control_dir, &m).unwrap();
        }
        let log: CreditLog = Arc::new(Mutex::new(Vec::new()));
        let log_srv = Arc::clone(&log);
        let hid_srv = host_id.clone();
        let sha_srv = sha.to_owned();
        let handle = std::thread::spawn(move || {
            let Ok((stream, _)) = listener.accept() else {
                return;
            };
            let mut first_credit = true;
            while let Ok(Some(frame)) = recv_frame_with_fd(&stream) {
                if frame.kind != FrameKind::ControlReq {
                    break;
                }
                let Ok(req) = serde_json::from_slice::<ControlRequest>(&frame.payload) else {
                    break;
                };
                let resp = match req {
                    ControlRequest::Hello { .. } => ControlResponse::HelloAck {
                        protocol_version: PTY_HOST_PROTOCOL_VERSION,
                        host_id: hid_srv.clone(),
                        binary_version: "1.2.0".into(),
                        binary_sha256: sha_srv.clone(),
                        role,
                        sessions: sessions.clone(),
                    },
                    ControlRequest::FlowCredit {
                        host_session_id,
                        frames,
                        bytes,
                    } => {
                        log_srv.lock().unwrap().push((
                            hid_srv.clone(),
                            host_session_id,
                            frames,
                            bytes,
                        ));
                        if first_credit {
                            first_credit = false;
                            if let Some(ref gate) = block_first {
                                {
                                    let mut st = gate.0.lock().unwrap_or_else(|e| e.into_inner());
                                    st.0 = true;
                                    gate.1.notify_all();
                                }
                                let _ = wait_gate_released(gate, Duration::from_secs(5));
                            }
                        }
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
        MockHost {
            log,
            handle: Some(handle),
        }
    }

    #[test]
    fn hosted_flow_credit_sender_isolates_managers_hosts_and_session_generations() {
        let tmp = tempfile::tempdir().unwrap();
        let paths1 = PtyHostPaths {
            control_dir: tmp.path().join("ctrl1"),
            runtime_dir: tmp.path().join("rt1"),
            terminal_dir: tmp.path().join("term1"),
        };
        let paths2 = PtyHostPaths {
            control_dir: tmp.path().join("ctrl2"),
            runtime_dir: tmp.path().join("rt2"),
            terminal_dir: tmp.path().join("term2"),
        };
        for p in [&paths1, &paths2] {
            ensure_dir_0700(&p.control_dir).unwrap();
            ensure_dir_0700(&p.runtime_dir).unwrap();
            ensure_dir_0700(&p.terminal_dir).unwrap();
        }
        let sha_primary = "1".repeat(64);
        let sha_draining = "2".repeat(64);
        let pane = PaneId::parse("pane-credit-shared").unwrap();
        let hs_old = HostSessionId::parse("hs-old-gen").unwrap();
        let hs_new = HostSessionId::parse("hs-new-gen").unwrap();
        let hs_mgr2 = HostSessionId::parse("hs-mgr2-only").unwrap();

        let h_drain_id = HostId::parse("h-drain").unwrap();
        let h_prim_id = HostId::parse("h-prim").unwrap();

        let block_drain = Arc::new((Mutex::new((false, false)), Condvar::new()));
        let h_drain = spawn_recording_host(
            &paths1,
            h_drain_id.clone(),
            HostRole::Draining,
            &sha_draining,
            vec![SessionSummary {
                host_session_id: hs_old.clone(),
                pane_id: pane.clone(),
                alive: true,
                shell_pid: Some(100),
                cols: 80,
                rows: 24,
                has_alt_screen: false,
            }],
            Some(Arc::clone(&block_drain)),
        );
        let h_prim = spawn_recording_host(
            &paths1,
            h_prim_id.clone(),
            HostRole::Primary,
            &sha_primary,
            vec![],
            None,
        );
        // Second independent manager with the SAME host_id & host_session_id names!
        let h_mgr2 = spawn_recording_host(
            &paths2,
            h_prim_id.clone(),
            HostRole::Primary,
            &sha_primary,
            vec![],
            None,
        );

        let mgr1 = Arc::new(PtyHostManager::new(
            paths1.clone(),
            Some(PtyHostArtifact {
                source_path: PathBuf::from("/unused"),
                sha256: sha_primary.clone(),
                version: "1.2.0".into(),
            }),
            "4.0.0".into(),
            Arc::new(|_, _| {}),
        ));
        let mgr2 = Arc::new(PtyHostManager::new(
            paths2.clone(),
            Some(PtyHostArtifact {
                source_path: PathBuf::from("/unused"),
                sha256: sha_primary,
                version: "1.2.0".into(),
            }),
            "4.0.0".into(),
            Arc::new(|_, _| {}),
        ));
        mgr1.connect_existing_and_ensure_primary().unwrap();
        mgr2.connect_existing_and_ensure_primary().unwrap();

        // Simulate pane-credit-shared moving to a brand-new host_session_id on h_prim.
        mgr1.register_pane(pane, h_prim_id.clone(), hs_new.clone());

        let sender1 = HostedFlowCreditSender::new(&mgr1);
        let sender2 = HostedFlowCreditSender::new(&mgr2);
        // Declared AFTER `sender1` so reverse-drop unwinding unblocks h_drain before sender1 drops.
        let _drain_release = GateRelease(Arc::clone(&block_drain));
        assert_ne!(sender1.scope_id(), sender2.scope_id());

        // 1. Send delayed credit for the OLD generation (h_drain, hs_old): must stay attributed
        //    to (h_drain, hs_old), NEVER routed to (h_prim, hs_new) even though pane moved!
        assert!(sender1.enqueue(h_drain_id.clone(), hs_old.clone(), 2, 128));
        assert!(wait_gate_entered(&block_drain, Duration::from_secs(3)));
        // Coalesce additional credits while first RPC is in flight on h_drain.
        assert!(sender1.enqueue(h_drain_id.clone(), hs_old.clone(), 3, 256));
        assert!(sender1.enqueue(h_drain_id.clone(), hs_old.clone(), 5, 512));
        assert!(sender1.enqueue(h_prim_id.clone(), hs_new.clone(), 4, 400));
        // Manager 2 credits must hit ONLY h_mgr2, never h_prim on mgr1.
        assert!(sender2.enqueue(h_prim_id.clone(), hs_mgr2.clone(), 9, 900));

        release_gate(&block_drain);

        assert!(wait_until(Duration::from_secs(3), || {
            h_drain.log.lock().unwrap().len() == 2
                && h_prim.log.lock().unwrap().len() == 1
                && h_mgr2.log.lock().unwrap().len() == 1
        }));
        std::thread::sleep(Duration::from_millis(40));

        assert_eq!(
            *h_drain.log.lock().unwrap(),
            vec![
                (h_drain_id.clone(), hs_old.clone(), 2, 128),
                (h_drain_id.clone(), hs_old.clone(), 8, 768),
            ]
        );
        assert_eq!(
            *h_prim.log.lock().unwrap(),
            vec![(h_prim_id.clone(), hs_new.clone(), 4, 400)]
        );
        assert_eq!(
            *h_mgr2.log.lock().unwrap(),
            vec![(h_prim_id.clone(), hs_mgr2.clone(), 9, 900)]
        );

        // Unknown host returns false cleanly from direct off-lock helper.
        let unknown = HostId::parse("h-missing").unwrap();
        assert!(!send_flow_credit_off_lock(&mgr1, &unknown, &hs_old, 1, 10));
        assert!(send_flow_credit_off_lock(&mgr1, &unknown, &hs_old, 0, 0));

        // Dropping manager before enqueue leaves Weak::upgrade() == None without panicking.
        sender1.shutdown();
        sender2.shutdown();
        mgr1.detach_all_clients();
        mgr2.detach_all_clients();
        let sender_dangling = HostedFlowCreditSender::new(&mgr2);
        drop(mgr2);
        assert!(sender_dangling.enqueue(h_prim_id, hs_mgr2, 1, 10));
        sender_dangling.shutdown();

        for mut h in [h_drain, h_prim, h_mgr2] {
            if let Some(th) = h.handle.take() {
                let _ = th.join();
            }
        }
        let _ = h_drain_id;
    }
}
