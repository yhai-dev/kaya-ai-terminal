use super::{AckRange, CreditBudgets, ParserCreditLedger};
use crate::pty::dispatcher::{run_dispatcher_gated, CreditGate, DispatchEnd};
use parking_lot::Mutex;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{mpsc, Arc};
use std::time::Duration;

#[test]
fn suspendable_ledger_unblocks_stalled_worker_without_eof_and_preserves_monotonic_seq_and_consumer()
{
    let ledger = Arc::new(ParserCreditLedger::new(CreditBudgets {
        per_session_bytes: 32,
        per_session_frames: 2,
        global_bytes: 128,
        global_frames: 8,
    }));
    let gen1 = ledger.begin_dispatcher_generation("gui-1");
    ledger.reset("gui-1", "consumer-1");

    let (tx1, rx1) = mpsc::channel();
    let alive = Arc::new(AtomicBool::new(true));
    let events: Arc<Mutex<Vec<(String, String, Option<u64>)>>> = Arc::new(Mutex::new(Vec::new()));
    let ev1 = Arc::clone(&events);
    let (emit_tx1, emit_rx1) = mpsc::channel();
    let l1 = Arc::clone(&ledger);
    let a1 = Arc::clone(&alive);
    let w1 = std::thread::spawn(move || {
        run_dispatcher_gated(
            rx1,
            a1,
            CreditGate::SuspendableLedger {
                ledger: l1,
                session_id: "gui-1".into(),
                generation: gen1,
            },
            move |chunk, kind, credit| {
                ev1.lock().push((
                    String::from_utf8_lossy(chunk).into_owned(),
                    kind.to_owned(),
                    credit.map(|c| c.seq),
                ));
                let _ = emit_tx1.send(());
                Ok(())
            },
        )
    });

    // Fill per-session frame budget (2 frames: seq 1 and seq 2)
    tx1.send(b"f1".to_vec()).unwrap();
    emit_rx1.recv_timeout(Duration::from_secs(3)).unwrap();
    tx1.send(b"f2".to_vec()).unwrap();
    emit_rx1.recv_timeout(Duration::from_secs(3)).unwrap();

    // 3rd frame blocks in reserve_for_generation
    let waits_before = ledger.reserve_wait_count();
    tx1.send(b"f3".to_vec()).unwrap();
    assert!(ledger.wait_for_reserve_waits(waits_before + 1, Duration::from_secs(3)));

    // Suspend generation 1: old worker wakes up, reserves 0 bytes, emits 0 "eof", leaves alive=true!
    assert!(ledger.suspend_generation("gui-1", gen1));
    assert!(!ledger.suspend_generation("gui-1", gen1));
    drop(tx1);
    assert_eq!(w1.join().unwrap(), DispatchEnd::Closed);
    assert!(
        alive.load(SeqCst),
        "suspending UI generation must not flip alive=false"
    );
    assert!(
        !events.lock().iter().any(|(_, k, _)| k == "eof"),
        "suspended worker must never emit synthetic eof"
    );
    assert_eq!(ledger.snapshot().global_bytes, 0);
    assert_eq!(ledger.snapshot().global_frames, 0);

    // Late ACK from frontend for pre-suspend seq 1..=2 returns clean zero-release Ok
    let late_ack = ledger
        .ack(
            "gui-1",
            "consumer-1",
            &[AckRange {
                start_seq: 1,
                end_seq: 2,
                raw_bytes: 4,
            }],
        )
        .unwrap();
    assert_eq!(late_ack.released_frames, 0);

    // Start generation 2 on the SAME session_id: seq continues monotonically at 3 (not reset to 1!)
    // and existing consumer-1 remains valid without requiring another reset!
    let gen2 = ledger.begin_dispatcher_generation("gui-1");
    assert!(gen2 > gen1);
    let (tx2, rx2) = mpsc::channel();
    let ev2 = Arc::clone(&events);
    let (emit_tx2, emit_rx2) = mpsc::channel();
    let l2 = Arc::clone(&ledger);
    let a2 = Arc::clone(&alive);
    let w2 = std::thread::spawn(move || {
        run_dispatcher_gated(
            rx2,
            a2,
            CreditGate::SuspendableLedger {
                ledger: l2,
                session_id: "gui-1".into(),
                generation: gen2,
            },
            move |chunk, kind, credit| {
                ev2.lock().push((
                    String::from_utf8_lossy(chunk).into_owned(),
                    kind.to_owned(),
                    credit.map(|c| c.seq),
                ));
                let _ = emit_tx2.send(());
                Ok(())
            },
        )
    });

    tx2.send(b"resumed".to_vec()).unwrap();
    emit_rx2.recv_timeout(Duration::from_secs(3)).unwrap();
    assert_eq!(
        events.lock().last().cloned(),
        Some(("resumed".into(), "stdout".into(), Some(3)))
    );

    let ack3 = ledger
        .ack(
            "gui-1",
            "consumer-1",
            &[AckRange {
                start_seq: 3,
                end_seq: 3,
                raw_bytes: 7,
            }],
        )
        .unwrap();
    assert_eq!(ack3.released_bytes, 7);
    assert_eq!(ack3.released_frames, 1);

    // Real channel close on current generation 2 DOES emit eof and flip alive=false!
    drop(tx2);
    assert_eq!(w2.join().unwrap(), DispatchEnd::Eof);
    assert!(!alive.load(SeqCst));
    assert_eq!(
        events.lock().iter().filter(|(_, k, _)| k == "eof").count(),
        1
    );
    assert!(!ledger.snapshot().sessions.contains_key("gui-1"));
}

#[test]
fn suspendable_ledger_idle_worker_disconnected_after_suspend_suppresses_eof_and_preserves_new_gen()
{
    let ledger = Arc::new(ParserCreditLedger::production());
    let gen1 = ledger.begin_dispatcher_generation("gui-idle");
    ledger.reset("gui-idle", "consumer-idle");

    let (tx1, rx1) = mpsc::channel::<Vec<u8>>();
    let alive = Arc::new(AtomicBool::new(true));
    let events: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let ev1 = Arc::clone(&events);
    let l1 = Arc::clone(&ledger);
    let a1 = Arc::clone(&alive);
    let w1 = std::thread::spawn(move || {
        run_dispatcher_gated(
            rx1,
            a1,
            CreditGate::SuspendableLedger {
                ledger: l1,
                session_id: "gui-idle".into(),
                generation: gen1,
            },
            move |_, kind, _| {
                ev1.lock().push(kind.to_owned());
                Ok(())
            },
        )
    });

    // Give w1 a moment to enter recv_timeout idle wait (NOT blocked in reserve),
    // then advance generation and drop tx1 so w1 hits RecvTimeoutError::Disconnected!
    std::thread::sleep(Duration::from_millis(20));
    assert!(ledger.suspend_generation("gui-idle", gen1));
    let gen2 = ledger.begin_dispatcher_generation("gui-idle");
    drop(tx1);

    assert_eq!(
        w1.join().unwrap(),
        DispatchEnd::Closed,
        "stale generation hitting Disconnected must return Closed without emitting eof"
    );
    assert!(alive.load(SeqCst), "stale Disconnected must not flip alive");
    assert!(
        events.lock().is_empty(),
        "stale Disconnected must emit zero eof events"
    );
    assert!(
        ledger.snapshot().sessions.contains_key("gui-idle"),
        "stale Disconnected must not delete replacement generation's ledger entry"
    );
    assert!(ledger.close_session_if_generation("gui-idle", gen2));
    assert!(!ledger.snapshot().sessions.contains_key("gui-idle"));
}
