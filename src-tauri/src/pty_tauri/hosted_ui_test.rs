use super::*;
use kaya_core::pty::parser_credit::{AckRange, CreditBudgets, ResetOutcome};
use parking_lot::Mutex;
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

fn small_ledger() -> Arc<ParserCreditLedger> {
    Arc::new(ParserCreditLedger::new(CreditBudgets {
        per_session_bytes: 64,
        per_session_frames: 8,
        global_bytes: 128,
        global_frames: 16,
    }))
}

#[test]
fn hosted_ui_dispatcher_detach_emits_no_eof_and_spawn_failure_rolls_back_ledger() {
    let ledger = small_ledger();
    let events = Arc::new(Mutex::new(Vec::<HostedUiEvent>::new()));
    let ev_cb = Arc::clone(&events);
    let emit: HostedUiEmitFn = Arc::new(move |ev| {
        ev_cb.lock().push(ev);
        Ok(())
    });

    // B4: spawn failure must propagate error and roll back ledger registration
    let err = HostedUiDispatcher::spawn_with_spawner(
        "gui-spawn-fail".into(),
        0,
        4,
        false,
        Arc::clone(&ledger),
        Arc::clone(&emit),
        |_| Err(std::io::Error::other("injected_spawn_fail")),
    )
    .err()
    .expect("spawn failure must return Err");
    assert_eq!(err, "hosted_ui_dispatcher_spawn_failed");
    assert_eq!(
        ledger.reset("gui-spawn-fail", "c1"),
        ResetOutcome::UnknownSession
    );
    assert!(ledger.snapshot().sessions.is_empty());

    // Detach path: filters host_seq <= min_host_seq, emits seq=1.., and detach emits ZERO eof
    let disp = HostedUiDispatcher::spawn("gui-1".into(), 5, Arc::clone(&ledger), Arc::clone(&emit))
        .unwrap();
    assert!(disp.push_output(4, b"stale".to_vec()));
    assert!(disp.push_output(5, b"snapshot-boundary".to_vec()));
    assert!(disp.push_output(6, b"hello".to_vec()));
    assert!(wait_until(Duration::from_secs(2), || {
        events.lock().iter().any(|e| e.kind == "stdout")
    }));
    {
        let evs = events.lock();
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].session_id, "gui-1");
        assert_eq!(evs[0].seq.as_deref(), Some("1"));
        assert_eq!(evs[0].raw_bytes.as_deref(), Some("5"));
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(&evs[0].data)
            .unwrap();
        assert_eq!(decoded, b"hello");
    }
    disp.emit_agy_query(AgyQueryIdentity {
        generation: "10:1".into(),
        query_id: "1".into(),
    });
    assert!(events.lock().iter().any(|e| e.kind == "agy_query"));
    disp.detach_and_join();
    assert!(
        !events.lock().iter().any(|e| e.kind == "eof"),
        "detach() must NEVER emit eof"
    );
    assert_eq!(ledger.reset("gui-1", "c1"), ResetOutcome::UnknownSession);
}

#[test]
fn hosted_ui_dispatcher_finish_eof_supports_ack_resumed_drain_and_abandoned_cancel() {
    let ledger = small_ledger();
    let events = Arc::new(Mutex::new(Vec::<HostedUiEvent>::new()));
    let ev_cb = Arc::clone(&events);
    let emit: HostedUiEmitFn = Arc::new(move |ev| {
        ev_cb.lock().push(ev);
        Ok(())
    });

    // Case 1 (B1): stalled consumer resumes via ACK after finish_eof -> drains & emits eof
    let disp1 = HostedUiDispatcher::spawn_with_bound(
        "gui-drain-ok".into(),
        0,
        4,
        Arc::clone(&ledger),
        Arc::clone(&emit),
    )
    .unwrap();
    let _ = ledger.reset("gui-drain-ok", "c-ok");
    let waits_before = ledger.reserve_wait_count();
    assert!(disp1.push_output(1, vec![b'a'; 64]));
    assert!(wait_until(Duration::from_secs(2), || {
        events
            .lock()
            .iter()
            .any(|e| e.session_id == "gui-drain-ok" && e.kind == "stdout")
    }));
    assert!(disp1.push_output(2, vec![b'b'; 32]));
    assert!(ledger.wait_for_reserve_waits(waits_before + 1, Duration::from_secs(2)));
    let drain1 = disp1.finish_eof();
    assert!(!drain1.is_finished());
    let receipt = ledger
        .ack(
            "gui-drain-ok",
            "c-ok",
            &[AckRange {
                start_seq: 1,
                end_seq: 1,
                raw_bytes: 64,
            }],
        )
        .unwrap();
    assert_eq!(receipt.released_bytes, 64);
    drain1.join_worker();
    {
        let evs = events.lock();
        let ok_evs: Vec<_> = evs
            .iter()
            .filter(|e| e.session_id == "gui-drain-ok")
            .collect();
        assert_eq!(
            ok_evs.iter().filter(|e| e.kind == "stdout").count(),
            2,
            "both frames must drain before eof"
        );
        assert_eq!(ok_evs.last().unwrap().kind, "eof");
    }
    assert_eq!(ledger.snapshot().global_bytes, 0);

    // Case 2 (B1): abandoned consumer stalls in reserve(), finish_eof -> cancel() wakes & reclaims credit
    let disp2 = HostedUiDispatcher::spawn_with_bound(
        "gui-drain-abort".into(),
        0,
        1,
        Arc::clone(&ledger),
        Arc::clone(&emit),
    )
    .unwrap();
    let waits_before2 = ledger.reserve_wait_count();
    assert!(disp2.push_output(1, vec![b'x'; 64]));
    assert!(wait_until(Duration::from_secs(2), || {
        events
            .lock()
            .iter()
            .any(|e| e.session_id == "gui-drain-abort" && e.kind == "stdout")
    }));
    assert!(disp2.push_output(2, vec![b'y'; 32]));
    assert!(ledger.wait_for_reserve_waits(waits_before2 + 1, Duration::from_secs(2)));
    assert!(disp2.push_output(3, vec![b'z'; 16]));
    assert!(
        !disp2.push_output(4, vec![b'w'; 16]),
        "bounded channel must fail non-blockingly when full"
    );
    let drain2 = disp2.finish_eof();
    assert!(!drain2.is_finished());
    drain2.cancel_and_join();
    assert!(
        !events
            .lock()
            .iter()
            .any(|e| e.session_id == "gui-drain-abort" && e.kind == "eof"),
        "cancelled drain must not emit eof"
    );
    let snap = ledger.snapshot();
    assert_eq!(snap.global_bytes, 0);
    assert_eq!(snap.global_frames, 0);
    assert!(!snap.sessions.contains_key("gui-drain-abort"));
}

#[test]
fn staged_dispatcher_holds_initial_bytes_until_activated_and_emits_zero_on_cancel() {
    let ledger = Arc::new(ParserCreditLedger::new(CreditBudgets::PRODUCTION));
    let events = Arc::new(Mutex::new(Vec::<HostedUiEvent>::new()));
    let ev_cb = Arc::clone(&events);
    let emit: HostedUiEmitFn = Arc::new(move |ev| {
        ev_cb.lock().push(ev);
        Ok(())
    });

    // 1. Detached while pending: ZERO bytes emitted & credit released
    let disp1 = HostedUiDispatcher::spawn_staged_with_bound(
        "gui-staged-cancel".into(),
        5,
        8,
        Arc::clone(&ledger),
        Arc::clone(&emit),
    )
    .unwrap();
    assert!(disp1.push_initial_bytes(b"INIT_SHOULD_NOT_ESCAPE".to_vec()));
    assert!(disp1.push_output(6, b"POST_SHOULD_NOT_ESCAPE".to_vec()));
    std::thread::sleep(Duration::from_millis(60));
    assert!(
        events.lock().is_empty(),
        "staged dispatcher must not emit before activate()"
    );
    disp1.detach_and_join();
    assert!(
        events.lock().is_empty(),
        "cancelled staged dispatcher must emit zero events"
    );
    assert!(!ledger.snapshot().sessions.contains_key("gui-staged-cancel"));

    // 2. finish_eof + cancel while pending: ZERO stdout and ZERO eof emitted
    let disp2 = HostedUiDispatcher::spawn_staged_with_bound(
        "gui-staged-eof-cancel".into(),
        5,
        8,
        Arc::clone(&ledger),
        Arc::clone(&emit),
    )
    .unwrap();
    assert!(disp2.push_initial_bytes(b"INIT_EOF_CANCEL".to_vec()));
    let drain2 = disp2.finish_eof();
    drain2.cancel_and_join();
    assert!(events.lock().is_empty());

    // 3. Activated: emits initial bytes BEFORE post-snapshot output in exact order
    let disp3 = HostedUiDispatcher::spawn_staged_with_bound(
        "gui-staged-ok".into(),
        5,
        8,
        Arc::clone(&ledger),
        Arc::clone(&emit),
    )
    .unwrap();
    let gate3 = disp3.activation_gate();
    assert!(disp3.push_initial_bytes(b"FIRST_INIT|".to_vec()));
    assert!(disp3.push_output(6, b"SECOND_LIVE".to_vec()));
    assert!(events.lock().is_empty());
    gate3.activate();
    let drain3 = disp3.finish_eof();
    drain3.join_worker();
    let got: String = events
        .lock()
        .iter()
        .filter(|e| e.session_id == "gui-staged-ok" && e.kind == "stdout")
        .map(|e| {
            String::from_utf8(
                base64::engine::general_purpose::STANDARD
                    .decode(&e.data)
                    .unwrap(),
            )
            .unwrap()
        })
        .collect();
    assert_eq!(got, "FIRST_INIT|SECOND_LIVE");
    assert!(events
        .lock()
        .iter()
        .any(|e| e.session_id == "gui-staged-ok" && e.kind == "eof"));
}

#[test]
fn detach_preserving_ledger_seq_retains_monotonic_seq_and_consumer_with_zero_eof() {
    let ledger = Arc::new(ParserCreditLedger::new(CreditBudgets {
        per_session_bytes: 32,
        per_session_frames: 1,
        global_bytes: 64,
        global_frames: 2,
    }));
    let events = Arc::new(Mutex::new(Vec::<HostedUiEvent>::new()));
    let ev_cb = Arc::clone(&events);
    let emit: HostedUiEmitFn = Arc::new(move |ev| {
        ev_cb.lock().push(ev);
        Ok(())
    });

    let disp1 = HostedUiDispatcher::spawn_with_bound(
        "gui-susp-seq".into(),
        0,
        4,
        Arc::clone(&ledger),
        Arc::clone(&emit),
    )
    .unwrap();
    let _ = ledger.reset("gui-susp-seq", "c-keep");
    let waits0 = ledger.reserve_wait_count();
    assert!(disp1.push_output(1, b"FIRST".to_vec()));
    assert!(wait_until(Duration::from_secs(2), || {
        events.lock().len() == 1
    }));
    assert_eq!(events.lock()[0].seq.as_deref(), Some("1"));
    assert!(disp1.push_output(2, b"BLOCKED".to_vec()));
    assert!(ledger.wait_for_reserve_waits(waits0 + 1, Duration::from_secs(2)));

    let (sid, led2, emit2) = disp1.detach_preserving_ledger_seq();
    assert_eq!(sid, "gui-susp-seq");
    let snap = ledger.snapshot();
    assert_eq!(snap.global_frames, 0);
    assert_eq!(snap.global_bytes, 0);
    let sess = snap
        .sessions
        .get("gui-susp-seq")
        .expect("suspended session must stay registered in ledger");
    assert_eq!(sess.outstanding_frames, 0);
    assert_eq!(sess.outstanding_bytes, 0);
    assert!(!events.lock().iter().any(|e| e.kind == "eof"));

    // Spawn 2nd generation on the SAME gui_session_id without calling reset():
    // seq must continue at >= 2 and original consumer "c-keep" must successfully ack!
    let disp2 = HostedUiDispatcher::spawn_with_bound(sid, 2, 4, led2, emit2).unwrap();
    assert!(disp2.push_output(3, b"RESUMED".to_vec()));
    assert!(wait_until(Duration::from_secs(2), || {
        events.lock().len() == 2
    }));
    let (seq2, raw2) = {
        let evs = events.lock();
        (
            evs[1].seq.as_ref().unwrap().parse::<u64>().unwrap(),
            evs[1].raw_bytes.as_ref().unwrap().parse::<u64>().unwrap(),
        )
    };
    assert!(seq2 >= 2, "seq must strictly advance past generation 1");
    let rec = ledger
        .ack(
            "gui-susp-seq",
            "c-keep",
            &[AckRange {
                start_seq: seq2,
                end_seq: seq2,
                raw_bytes: raw2,
            }],
        )
        .expect("consumer c-keep must remain valid across detach_preserving_ledger_seq");
    assert_eq!(rec.released_frames, 1);
    disp2.detach_and_join();
    assert!(!ledger.snapshot().sessions.contains_key("gui-susp-seq"));
}
