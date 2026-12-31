//! per-pane 写入域的契约测试(2026-10-30,Task 4 fix round 1)。
//!
//! 覆盖三条纪律:
//! 1. **独占租约**:一次只有一条写路径能进入;运行时配置整段 picker
//!    操作持有一份租约时,别的写路径进不来;
//! 2. **单一有序写**:域内的写按租约串行,字节不交叉;
//! 3. **在途完成跟踪**:有界写超时**不释放域** —— 域在写真的结束之前
//!    不放行下一次写;超时会推进代际,让**还没开始**的陈旧写被丢弃
//!    (迟到的字节绝不落进下一次操作)。

use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use super::{AcquireError, PaneWriteDomain, WriteError};
use crate::pty::session::SharedWriter;

#[test]
fn isolated_window_requires_empty_queue_and_excludes_competing_writers() {
    let domain = PaneWriteDomain::new();
    let mut ticket = domain.enqueue_user(1, false).unwrap();
    assert!(domain.try_acquire_empty_queue().is_err());
    ticket.finish_rejected_without_quarantine();
    let guard = domain.try_acquire_empty_queue().unwrap();
    let epoch = domain.dispatch_input_epoch().unwrap();
    let stamp = domain.isolated_window_stamp().unwrap();
    assert!(domain.try_acquire_empty_queue().is_err());
    let mut ticket = domain.enqueue_user(1, false).unwrap();
    assert_eq!(domain.isolated_window_stamp(), None);
    assert!(ticket.acquire_until(Instant::now()).is_err());
    assert_ne!(domain.dispatch_input_epoch(), Some(epoch));
    drop(ticket);
    assert_ne!(domain.isolated_window_stamp(), Some(stamp));
    drop(guard);
}

#[test]
fn isolated_window_finish_rejects_any_queued_ticket_even_if_it_disappears() {
    let domain = PaneWriteDomain::new();
    let guard = domain.try_acquire_empty_queue().unwrap();
    let stamp = domain.isolated_window_stamp().unwrap();
    let mut ticket = domain.enqueue_user(1, false).unwrap();
    ticket.finish_rejected_without_quarantine();
    assert!(!guard.finish_isolated_window(stamp, Instant::now() + Duration::from_secs(1)));
    let guard = domain.try_acquire_empty_queue().unwrap();
    let stamp = domain.isolated_window_stamp().unwrap();
    assert!(guard.finish_isolated_window(stamp, Instant::now() + Duration::from_secs(1)));
    assert!(domain.try_acquire_empty_queue().is_ok());
}

#[test]
fn isolated_window_expired_finish_fails_and_releases() {
    let domain = PaneWriteDomain::new();
    let guard = domain.try_acquire_empty_queue().unwrap();
    let stamp = domain.isolated_window_stamp().unwrap();
    assert!(!guard.finish_isolated_window(stamp, Instant::now()));
    assert!(domain.try_acquire_empty_queue().is_ok());
}

#[test]
fn guarded_attempt_is_not_live_until_actual_os_admission() {
    let sink = Arc::new(Mutex::new(Vec::new()));
    let writer = recorder(sink.clone());
    let domain = PaneWriteDomain::new();
    let _permit = domain.acquire().unwrap();
    domain.pin_runtime_input_target("42:1".into());
    let started = Arc::new(AtomicBool::new(false));
    let worker_started = started.clone();
    let (prepared_tx, prepared_rx) = std::sync::mpsc::channel();
    let (continue_tx, continue_rx) = std::sync::mpsc::channel();
    let task = std::thread::spawn(move || {
        domain.write_until_guarded(
            &writer,
            b"x",
            "42:1",
            Instant::now() + Duration::from_secs(2),
            || Ok(()),
            move |attempt| {
                prepared_tx.send(attempt).unwrap();
                continue_rx.recv_timeout(Duration::from_secs(2)).unwrap();
                Ok(())
            },
            worker_started,
        )
    });
    let attempt = prepared_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    let old_frame_captured_at = Instant::now();
    assert!(attempt.admitted_at().is_none());
    assert!(!started.load(Ordering::SeqCst));
    assert!(sink.lock().unwrap().is_empty());
    continue_tx.send(()).unwrap();
    task.join().unwrap().unwrap();
    assert!(attempt.admitted_at().unwrap() > old_frame_captured_at);
    assert!(started.load(Ordering::SeqCst));
    assert_eq!(&*sink.lock().unwrap(), b"x");
}

#[test]
fn guarded_write_rechecks_source_after_preflight_and_records_no_attempt_on_denial() {
    let sink = Arc::new(Mutex::new(Vec::new()));
    let writer = recorder(sink.clone());
    let domain = PaneWriteDomain::new();
    let _permit = domain.acquire().unwrap();
    domain.pin_runtime_input_target("42:1".into());
    let started = Arc::new(AtomicBool::new(false));
    let ready = Arc::new(AtomicBool::new(true));
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (continue_tx, continue_rx) = std::sync::mpsc::channel();
    let worker_domain = domain.clone();
    let worker_started = started.clone();
    let current = ready.clone();
    let task = std::thread::spawn(move || {
        worker_domain.write_until_guarded(
            &writer,
            b"x",
            "42:1",
            Instant::now() + Duration::from_secs(2),
            move || {
                entered_tx.send(()).unwrap();
                continue_rx.recv_timeout(Duration::from_secs(2)).unwrap();
                Ok(())
            },
            move |_| {
                if current.load(Ordering::SeqCst) {
                    Ok(())
                } else {
                    Err("source_pending".into())
                }
            },
            worker_started,
        )
    });
    entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    ready.store(false, Ordering::SeqCst);
    continue_tx.send(()).unwrap();
    assert!(matches!(task.join().unwrap(), Err(WriteError::Failed(_))));
    assert!(!started.load(Ordering::SeqCst));
    assert!(sink.lock().unwrap().is_empty());
    assert_eq!(domain.inner.state.lock().unwrap().in_flight, 0);
}

#[test]
fn guarded_write_timeout_keeps_inflight_and_rejects_late_preflight() {
    let sink = Arc::new(Mutex::new(Vec::new()));
    let writer = recorder(sink.clone());
    let domain = PaneWriteDomain::new();
    let permit = domain.acquire().unwrap();
    domain.pin_runtime_input_target("42:1".into());
    let started = Arc::new(AtomicBool::new(false));
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (continue_tx, continue_rx) = std::sync::mpsc::channel();
    let worker_domain = domain.clone();
    let worker_started = started.clone();
    let task = std::thread::spawn(move || {
        worker_domain.write_until_guarded(
            &writer,
            b"late",
            "42:1",
            Instant::now() + Duration::from_millis(80),
            move || {
                entered_tx.send(()).unwrap();
                continue_rx.recv_timeout(Duration::from_secs(2)).unwrap();
                Ok(())
            },
            |_| Ok(()),
            worker_started,
        )
    });
    entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(matches!(task.join().unwrap(), Err(WriteError::Timeout)));
    drop(permit);
    assert!(domain
        .acquire_until(Instant::now() + Duration::from_millis(10))
        .is_err());
    assert_eq!(domain.inner.state.lock().unwrap().in_flight, 1);
    continue_tx.send(()).unwrap();
    let until = Instant::now() + Duration::from_secs(2);
    while domain.inner.state.lock().unwrap().in_flight != 0 {
        assert!(Instant::now() < until);
        std::thread::yield_now();
    }
    assert!(sink.lock().unwrap().is_empty());
    assert!(!started.load(Ordering::SeqCst));
    assert!(domain.acquire_until(until).is_ok());
}

#[test]
fn guarded_write_preflight_panic_finishes_job_without_releasing_early() {
    let sink = Arc::new(Mutex::new(Vec::new()));
    let writer = recorder(sink.clone());
    let domain = PaneWriteDomain::new();
    let permit = domain.acquire().unwrap();
    domain.pin_runtime_input_target("42:1".into());
    let started = Arc::new(AtomicBool::new(false));
    assert!(matches!(
        domain.write_until_guarded(
            &writer,
            b"x",
            "42:1",
            Instant::now() + Duration::from_secs(1),
            || panic!("preflight failed"),
            |_| Ok(()),
            started.clone()
        ),
        Err(WriteError::Timeout)
    ));
    assert!(!started.load(Ordering::SeqCst));
    assert!(sink.lock().unwrap().is_empty());
    assert_eq!(domain.inner.state.lock().unwrap().in_flight, 0);
    drop(permit);
    assert!(domain
        .acquire_until(Instant::now() + Duration::from_secs(1))
        .is_ok());
}

/// 写之前先在这里阻塞(模拟 PTY 写卡死)。
#[derive(Default)]
struct Gate {
    open: Mutex<bool>,
    cv: Condvar,
}

impl Gate {
    fn wait(&self) {
        let mut open = self.open.lock().unwrap();
        while !*open {
            open = self.cv.wait(open).unwrap();
        }
    }
    fn release(&self) {
        *self.open.lock().unwrap() = true;
        self.cv.notify_all();
    }
}

/// 把字节搬进共享缓冲的假 writer(可选地先过一道 gate)。
struct Recorder {
    sink: Arc<Mutex<Vec<u8>>>,
    gate: Option<Arc<Gate>>,
    entered: Option<std::sync::mpsc::Sender<()>>,
}

impl Write for Recorder {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if let Some(entered) = self.entered.take() {
            let _ = entered.send(());
        }
        if let Some(gate) = &self.gate {
            gate.wait();
        }
        self.sink.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn recorder(sink: Arc<Mutex<Vec<u8>>>) -> SharedWriter {
    Arc::new(parking_lot::Mutex::new(Box::new(Recorder {
        sink,
        gate: None,
        entered: None,
    }) as Box<dyn Write + Send>))
}

fn gated_recorder(sink: Arc<Mutex<Vec<u8>>>, gate: Arc<Gate>) -> SharedWriter {
    Arc::new(parking_lot::Mutex::new(Box::new(Recorder {
        sink,
        gate: Some(gate),
        entered: None,
    }) as Box<dyn Write + Send>))
}

#[test]
fn isolated_guard_is_retained_until_timed_out_os_write_finishes() {
    struct Holder {
        _guard: super::PaneWriteGuard,
    }
    let domain = PaneWriteDomain::new();
    let holder = Arc::new(Holder {
        _guard: domain.try_acquire_empty_queue().unwrap(),
    });
    let weak = Arc::downgrade(&holder);
    domain.pin_runtime_input_target("generation".into());
    let gate = Arc::new(Gate::default());
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let writer: SharedWriter = Arc::new(parking_lot::Mutex::new(Box::new(Recorder {
        sink: Arc::new(Mutex::new(Vec::new())),
        gate: Some(gate.clone()),
        entered: Some(entered_tx),
    })));
    let worker_domain = domain.clone();
    let worker_holder = holder.clone();
    let task = std::thread::spawn(move || {
        worker_domain.write_until_guarded_retained(
            &writer,
            b"x",
            "generation",
            Instant::now() + Duration::from_secs(2),
            || Ok(()),
            |_| Ok(()),
            Arc::new(AtomicBool::new(false)),
            Some(worker_holder),
        )
    });
    entered_rx.recv_timeout(Duration::from_secs(1)).unwrap();
    let result = task.join().unwrap();
    assert!(matches!(result, Err(WriteError::Timeout)));
    drop(holder);
    assert!(weak.upgrade().is_some());
    assert!(!domain.isolated_window_can_release());
    gate.release();
    let until = Instant::now() + Duration::from_secs(2);
    while weak.upgrade().is_some() {
        assert!(Instant::now() < until);
        std::thread::yield_now();
    }
    while domain.try_acquire_empty_queue().is_err() {
        assert!(Instant::now() < until);
        std::thread::yield_now();
    }
}

/// 域内的写按顺序到达,不交叉。
#[test]
fn domain_writes_are_ordered() {
    let sink = Arc::new(Mutex::new(Vec::new()));
    let writer = recorder(sink.clone());
    let domain = PaneWriteDomain::new();
    let guard = domain.acquire().unwrap();
    domain.write_blocking(&writer, b"one").unwrap();
    domain.write_blocking(&writer, b"two").unwrap();
    drop(guard);
    assert_eq!(&*sink.lock().unwrap(), b"onetwo");
}

/// 独占租约:持租约期间别的写路径进不来(必须等释放)。
#[test]
fn lease_is_exclusive() {
    let sink = Arc::new(Mutex::new(Vec::new()));
    let writer = recorder(sink.clone());
    let domain = PaneWriteDomain::new();
    let guard = domain.acquire().unwrap();
    let domain2 = domain.clone();
    let done = Arc::new(AtomicBool::new(false));
    let done2 = done.clone();
    let handle = std::thread::spawn(move || {
        let guard2 = domain2.acquire().unwrap();
        domain2.write_blocking(&writer, b"late").unwrap();
        drop(guard2);
        done2.store(true, Ordering::SeqCst);
    });
    std::thread::sleep(Duration::from_millis(80));
    assert!(
        !done.load(Ordering::SeqCst),
        "租约持有期间第二条写路径不得进入"
    );
    drop(guard);
    handle.join().unwrap();
    assert!(done.load(Ordering::SeqCst));
    assert_eq!(&*sink.lock().unwrap(), b"late");
}

/// 有界写超时:**不释放域** —— 在途写没结束前,下一次写路径进不来。
#[test]
fn timeout_keeps_domain_closed_until_write_finishes() {
    let sink = Arc::new(Mutex::new(Vec::new()));
    let gate = Arc::new(Gate::default());
    let writer = gated_recorder(sink.clone(), gate.clone());
    let domain = PaneWriteDomain::new();
    let guard = domain.acquire().unwrap();
    // 第一次写卡在 gate 上 → 调用方超时。
    let err = domain
        .write_bounded(&writer, b"stuck", Duration::from_millis(120))
        .unwrap_err();
    assert!(matches!(err, WriteError::Timeout), "{err:?}");
    // 租约先放掉(holders = 0):域仍被**在途写**占着 —— 另一条写路径
    // 拿不到租约。
    drop(guard);
    let domain2 = domain.clone();
    let entered = Arc::new(AtomicBool::new(false));
    let entered2 = entered.clone();
    let handle = std::thread::spawn(move || {
        let _guard2 = domain2.acquire().unwrap();
        entered2.store(true, Ordering::SeqCst);
    });
    std::thread::sleep(Duration::from_millis(80));
    assert!(
        !entered.load(Ordering::SeqCst),
        "在途写未结束前不得放行下一次写"
    );
    // 放行 gate → 在途写结束 → 域放行。
    gate.release();
    handle.join().unwrap();
    assert!(entered.load(Ordering::SeqCst));
}

/// 超时后**新操作**的写不会与陈旧写交叉(字节序稳定:陈旧在前、新在后)。
#[test]
fn timeout_then_new_operation_never_interleaves_bytes() {
    let sink = Arc::new(Mutex::new(Vec::new()));
    let gate = Arc::new(Gate::default());
    let writer = gated_recorder(sink.clone(), gate.clone());
    let domain = PaneWriteDomain::new();
    {
        let guard = domain.acquire().unwrap();
        let err = domain
            .write_bounded(&writer, b"OLD", Duration::from_millis(120))
            .unwrap_err();
        assert!(matches!(err, WriteError::Timeout), "{err:?}");
        // 租约释放,但在途写仍在 → 域不放行。
        drop(guard);
    }
    let domain2 = domain.clone();
    let writer2 = writer.clone();
    let handle = std::thread::spawn(move || {
        let guard2 = domain2.acquire().unwrap();
        domain2.write_blocking(&writer2, b"NEW").unwrap();
        drop(guard2);
    });
    std::thread::sleep(Duration::from_millis(80));
    assert!(
        sink.lock().unwrap().is_empty(),
        "在途写没结束前,新操作的字节不得落地"
    );
    gate.release();
    handle.join().unwrap();
    assert_eq!(&*sink.lock().unwrap(), b"OLDNEW", "字节不得交叉");
}

/// 超时推进代际:**还没开始**的陈旧写被丢弃(不会迟落地)。
#[test]
fn stale_queued_write_is_dropped_after_timeout() {
    let sink = Arc::new(Mutex::new(Vec::new()));
    let gate = Arc::new(Gate::default());
    let writer = gated_recorder(sink.clone(), gate.clone());
    let domain = PaneWriteDomain::new();
    let guard = domain.acquire().unwrap();
    // 第一笔写卡住(占着写锁)。
    let err = domain
        .write_bounded(&writer, b"STUCK", Duration::from_millis(120))
        .unwrap_err();
    assert!(matches!(err, WriteError::Timeout), "{err:?}");
    // 第二笔写排在写锁后面 —— 超时推进代际后,它不该再落地。
    let err2 = domain
        .write_bounded(&writer, b"STALE", Duration::from_millis(120))
        .unwrap_err();
    assert!(matches!(err2, WriteError::Timeout), "{err2:?}");
    gate.release();
    // 等在途写结束。
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && sink.lock().unwrap().is_empty() {
        std::thread::sleep(Duration::from_millis(10));
    }
    std::thread::sleep(Duration::from_millis(150));
    drop(guard);
    let bytes = sink.lock().unwrap().clone();
    assert!(
        !bytes.windows(5).any(|w| w == b"STALE"),
        "陈旧写不得落地:got={:?}",
        String::from_utf8_lossy(&bytes)
    );
}

/// 交错防护:运行时配置的 picker「导航 → 提交」之间,**用户 / LLM 的
/// 字节不得落地** —— 用户的按键如果插进 picker 的过滤框,提交就会落到
/// 别的行上。
#[test]
fn user_bytes_cannot_land_between_navigation_and_commit() {
    let sink = Arc::new(Mutex::new(Vec::new()));
    let writer = recorder(sink.clone());
    let domain = PaneWriteDomain::new();
    // 运行时配置先取得租约,用户写入只能排在整段 picker 操作之后。
    let guard = domain.acquire().unwrap();
    // 另一条写路径(用户终端输入 / LLM terminal_write)。
    let domain2 = domain.clone();
    let writer2 = writer.clone();
    let user = std::thread::spawn(move || {
        let guard = domain2.acquire().unwrap();
        domain2.write_blocking(&writer2, b"USER").unwrap();
        drop(guard);
    });
    // 运行时配置:整段 picker 操作持有租约。
    domain.write_blocking(&writer, b"NAV").unwrap();
    // 模拟「读屏复核」这一步(此时租约仍被持有)。
    std::thread::sleep(Duration::from_millis(60));
    domain.write_blocking(&writer, b"COMMIT").unwrap();
    drop(guard);
    user.join().unwrap();
    assert_eq!(
        &*sink.lock().unwrap(),
        b"NAVCOMMITUSER",
        "用户字节必须排在提交之后,不得插进导航与提交之间"
    );
}

/// 写失败(不是超时)如实上报。
#[test]
fn write_failure_is_reported() {
    let writer: SharedWriter = Arc::new(parking_lot::Mutex::new(
        Box::new(Failing) as Box<dyn Write + Send>
    ));
    let domain = PaneWriteDomain::new();
    let _guard = domain.acquire().unwrap();
    let err = domain.write_blocking(&writer, b"x").unwrap_err();
    assert!(matches!(err, WriteError::Failed(_)), "{err:?}");
    let err2 = domain
        .write_bounded(&writer, b"x", Duration::from_secs(2))
        .unwrap_err();
    assert!(matches!(err2, WriteError::Failed(_)), "{err2:?}");
}

struct Failing;

impl Write for Failing {
    fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
        Err(std::io::Error::other("boom"))
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// 有期限取租约:域被占着且到期 → 返回 `Contended`,**不无限等**
/// (2026-10-30 最终评审 IMPORTANT 3)。
#[test]
fn acquire_until_gives_up_at_the_deadline() {
    let domain = PaneWriteDomain::new();
    let _held = domain.acquire().unwrap();
    let started = Instant::now();
    let err = domain
        .acquire_until(Instant::now() + Duration::from_millis(200))
        .expect_err("域被占着且到期 → 必须报 Contended");
    assert_eq!(err, AcquireError::Contended);
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(100),
        "必须等到截止时间才放弃:{elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(10),
        "到期即放弃,不得无限等:{elapsed:?}"
    );
}

/// 有期限取租约:域空闲时立刻拿到。
#[test]
fn acquire_until_succeeds_when_idle() {
    let domain = PaneWriteDomain::new();
    let guard = domain
        .acquire_until(Instant::now() + Duration::from_secs(1))
        .expect("空闲时应拿到租约");
    drop(guard);
    // 释放之后又能拿到。
    let _guard = domain
        .acquire_until(Instant::now() + Duration::from_secs(1))
        .expect("释放之后应能再拿到");
}

#[test]
fn expired_write_deadline_never_touches_writer() {
    let sink = Arc::new(Mutex::new(Vec::new()));
    let writer = recorder(sink.clone());
    let domain = PaneWriteDomain::new();
    let _guard = domain.acquire().unwrap();
    let expired = Instant::now();
    std::thread::sleep(Duration::from_millis(2));
    assert_eq!(
        domain.write_until(&writer, b"late", expired),
        Err(WriteError::Timeout)
    );
    assert!(sink.lock().unwrap().is_empty());
}

#[test]
fn user_queue_overflow_cancels_batch_and_later_enter() {
    let domain = PaneWriteDomain::new();
    let _native = domain.acquire().unwrap();
    let mut tickets = Vec::new();
    for _ in 0..super::USER_QUEUE_MAX_CHUNKS {
        tickets.push(domain.enqueue_user(1, false).unwrap());
    }
    assert!(domain.enqueue_user(1, false).is_err());
    drop(_native);
    assert!(
        domain.enqueue_user(1, false).is_err(),
        "Enter不能提交缺损命令"
    );
    for ticket in &mut tickets {
        assert!(ticket
            .acquire_until(Instant::now() + Duration::from_secs(1))
            .is_err());
    }
}

/// 2026-11-16(#187 review I1):`is_quarantined` 是只读的**实时域状态**
/// 查询 —— `write_to_shell` 的回包要靠它在「干净拒绝」时仍如实报告
/// 「域此前已被隔离」,而不是把「本次没新增隔离」当成未隔离。
///
/// 只读,不改变任何围栏:解除仍然只由同票代际的真实手动 Ctrl+C 写成功
/// 或真实 PTY 换代完成。
#[test]
fn is_quarantined_reports_live_domain_state() {
    let domain = PaneWriteDomain::new();
    assert!(!domain.is_quarantined(), "新域默认未隔离");

    // 干净拒绝(写前零字节换实例)不新增隔离,也不清除既有隔离。
    let mut clean = domain.enqueue_user_sequenced(1, false, 0).unwrap();
    clean.finish_rejected_without_quarantine();
    assert!(!domain.is_quarantined(), "干净拒绝不得隔离域");

    domain.quarantine_user_input();
    assert!(domain.is_quarantined(), "隔离后必须如实报告");

    // 已有隔离 + recovery 票 + 干净拒绝:状态不变(仍隔离)。
    let mut recovery = domain.enqueue_user_sequenced(1, true, 1).unwrap();
    recovery.finish_rejected_without_quarantine();
    assert!(domain.is_quarantined(), "干净拒绝不得清除既有隔离");

    // 只有同票代际的真实手动 Ctrl+C 写成功才解除。
    let mut cancel = domain.enqueue_user_sequenced(1, true, 2).unwrap();
    let lease = cancel
        .acquire_until(Instant::now() + Duration::from_secs(1))
        .unwrap();
    cancel.finish(true);
    drop(lease);
    assert!(!domain.is_quarantined(), "真实手动 Ctrl+C 写成功才解除隔离");
    assert!(
        domain.enqueue_user(1, false).is_ok(),
        "解除后普通输入可再次排队"
    );
}

#[test]
fn user_queue_byte_cap_and_manual_cancel_recovery() {
    let domain = PaneWriteDomain::new();
    let mut prefix = domain
        .enqueue_user(super::USER_QUEUE_MAX_BYTES, false)
        .unwrap();
    assert!(domain.enqueue_user(1, false).is_err());
    assert!(prefix
        .acquire_until(Instant::now() + Duration::from_secs(1))
        .is_err());
    drop(prefix);
    let mut cancel = domain.enqueue_user(1, true).unwrap();
    let lease = cancel
        .acquire_until(Instant::now() + Duration::from_secs(1))
        .unwrap();
    cancel.finish(false); // Ctrl+C IO失败不能解封
    drop(lease);
    assert!(domain.enqueue_user(1, false).is_err());
    let mut cancel = domain.enqueue_user(1, true).unwrap();
    let lease = cancel
        .acquire_until(Instant::now() + Duration::from_secs(1))
        .unwrap();
    cancel.finish(true);
    drop(lease);
    let mut fresh = domain.enqueue_user(1, false).unwrap();
    let lease = fresh
        .acquire_until(Instant::now() + Duration::from_secs(1))
        .unwrap();
    fresh.finish(true);
    drop(lease);
}

#[test]
fn user_queue_does_not_send_pending_input_into_failed_native_picker() {
    let domain = PaneWriteDomain::new();
    let lease = domain.acquire().unwrap();
    domain.set_native_picker(true);
    let mut prompt = domain.enqueue_user(12, false).unwrap();
    drop(lease); // cleanup未证明关闭
    assert!(prompt
        .acquire_until(Instant::now() + Duration::from_secs(1))
        .is_err());
    assert!(domain.enqueue_user(1, false).is_err());
    let replacement = PaneWriteDomain::new(); // 真PTY代际拥有新域
    assert!(replacement.enqueue_user(1, false).is_ok());
}

#[test]
fn user_tickets_remain_fifo_when_workers_start_in_reverse_order() {
    let domain = PaneWriteDomain::new();
    let mut first = domain.enqueue_user(1, false).unwrap();
    let mut second = domain.enqueue_user(1, false).unwrap();
    let sink = Arc::new(Mutex::new(Vec::new()));
    let writer = recorder(sink.clone());
    let other_domain = domain.clone();
    let other_writer = writer.clone();
    let worker = std::thread::spawn(move || {
        let _lease = second
            .acquire_until(Instant::now() + Duration::from_secs(3))
            .unwrap();
        other_domain.write_blocking(&other_writer, b"b").unwrap();
        second.finish(true);
    });
    let lease = first
        .acquire_until(Instant::now() + Duration::from_secs(3))
        .unwrap();
    domain.write_blocking(&writer, b"a").unwrap();
    first.finish(true);
    drop(lease);
    worker.join().unwrap();
    assert_eq!(&*sink.lock().unwrap(), b"ab");
}

#[test]
fn quarantine_blocks_every_new_automatic_writer_lease() {
    let domain = PaneWriteDomain::new();
    assert!(domain
        .enqueue_user(super::USER_QUEUE_MAX_BYTES + 1, false)
        .is_err());
    assert!(domain.acquire().is_err());
    assert!(domain
        .acquire_until(Instant::now() + Duration::from_secs(1))
        .is_err());
    domain.set_native_picker(false); // cleanup/工具回调不能清quarantine
    assert!(domain.acquire().is_err());
}

#[test]
fn overflow_cancels_ticket_that_acquired_domain_but_has_not_written() {
    let domain = PaneWriteDomain::new();
    let mut first = domain.enqueue_user(1, false).unwrap();
    let _lease = first
        .acquire_until(Instant::now() + Duration::from_secs(1))
        .unwrap();
    assert!(domain
        .enqueue_user(super::USER_QUEUE_MAX_BYTES, false)
        .is_err());
    let sink = Arc::new(Mutex::new(Vec::new()));
    let writer = recorder(sink.clone());
    assert_eq!(
        first.write_until(
            &writer,
            b"x",
            Instant::now() + Duration::from_secs(1),
            "old:1"
        ),
        Err(WriteError::Stale)
    );
    first.finish(false);
    assert!(sink.lock().unwrap().is_empty());
}

#[test]
fn user_sequence_gap_replay_and_old_cancel_quarantine_whole_batch() {
    let domain = PaneWriteDomain::new();
    assert!(
        domain.enqueue_user_sequenced(1, false, 1).is_err(),
        "1 before 0 must fail closed"
    );
    assert!(domain.enqueue_user_sequenced(1, false, 0).is_err());
    assert!(
        domain.enqueue_user_sequenced(1, true, 1).is_err(),
        "replayed cancel cannot recover"
    );
    let mut cancel = domain.enqueue_user_sequenced(1, true, 2).unwrap();
    cancel.finish(true);
    let mut first = domain.enqueue_user_sequenced(1, false, 3).unwrap();
    assert!(
        domain.enqueue_user_sequenced(1, false, 3).is_err(),
        "duplicate cancels queued prefix"
    );
    assert!(first
        .acquire_until(Instant::now() + Duration::from_secs(1))
        .is_err());
    let mut failed_cancel = domain.enqueue_user_sequenced(1, true, 4).unwrap();
    failed_cancel.finish(false);
    assert!(domain.enqueue_user_sequenced(1, false, 5).is_err());
    let mut cancel = domain.enqueue_user_sequenced(1, true, 6).unwrap();
    cancel.finish(true);
    assert!(domain.enqueue_user_sequenced(1, false, 7).is_ok());
}

#[test]
fn clean_rejection_is_idempotent_and_preserves_existing_fences() {
    let domain = PaneWriteDomain::new();
    domain.set_native_picker(true);
    let mut ticket = domain.enqueue_user_sequenced(1, false, 0).unwrap();
    ticket.finish_rejected_without_quarantine();
    ticket.finish_rejected_without_quarantine();
    assert!(domain.acquire().is_err(), "picker 屏障不得被清除");
    domain.set_native_picker(false);
    assert!(domain.enqueue_user_sequenced(1, false, 1).is_ok());

    let stale_domain = PaneWriteDomain::new();
    let mut stale = stale_domain.enqueue_user_sequenced(1, false, 0).unwrap();
    stale_domain.quarantine_user_input();
    stale.finish_rejected_without_quarantine();
    assert!(stale_domain.acquire().is_err(), "旧票不得清除既有隔离");
}

/// `finish_rejected_without_quarantine` 的前提是「本次票零写入」:
/// 写前拒绝不隔离域;一旦本票已发起过写(即使写失败),同一 API 必须
/// 退回隔离语义,不允许写后绕过围栏。
#[test]
fn rejection_without_quarantine_is_limited_to_zero_write_tickets() {
    // 写前:干净拒绝不隔离,下一票可直接写。
    let domain = PaneWriteDomain::new();
    let sink = Arc::new(Mutex::new(Vec::new()));
    let writer = recorder(sink.clone());
    let mut pre_write = domain.enqueue_user(0, false).unwrap();
    pre_write.finish_rejected_without_quarantine();
    assert!(domain.enqueue_user(1, false).is_ok(), "写前拒绝不得隔离域");

    // 写后误用:即便这次写失败,也必须按失败收口(隔离)。
    let failed_domain = PaneWriteDomain::new();
    let failed_sink = Arc::new(Mutex::new(Vec::new()));
    let broken = fault_writer(failed_sink, Arc::new(Mutex::new(Fault::Flush)));
    let mut failed = failed_domain.enqueue_user(2, false).unwrap();
    let deadline = Instant::now() + Duration::from_secs(1);
    let lease = failed.acquire_until(deadline).unwrap();
    assert!(failed.write_until(&broken, b"ab", deadline, "1:1").is_err());
    drop(lease);
    failed.finish_rejected_without_quarantine();
    assert!(
        failed_domain.enqueue_user(1, false).is_err(),
        "已发起写的票不得走干净拒绝而放开隔离围栏"
    );
    assert!(
        failed_domain.acquire().is_err(),
        "已发起写后的拒绝必须隔离域"
    );

    // 写成功后的同类误用同样隔离(且已写字节保留)。
    let written_domain = PaneWriteDomain::new();
    let mut written = written_domain.enqueue_user(2, false).unwrap();
    let deadline = Instant::now() + Duration::from_secs(1);
    let lease = written.acquire_until(deadline).unwrap();
    written
        .write_until(&writer, b"ok", deadline, "1:1")
        .unwrap();
    drop(lease);
    written.finish_rejected_without_quarantine();
    assert!(written_domain.acquire().is_err());
    assert_eq!(&*sink.lock().unwrap(), b"ok");
}

#[test]
fn user_ticket_freezes_windows_cache_and_runtime_lease_before_slow_worker() {
    let domain = PaneWriteDomain::new();
    let mut cold = domain.enqueue_user_sequenced(1, false, 0).unwrap();
    let sample = domain.begin_input_observation();
    domain.publish_input_observation(sample, Some("11:100".into()));
    assert_eq!(
        cold.input_target(None),
        None,
        "cold ticket cannot adopt later shell evidence"
    );
    cold.finish(true);
    let mut ticket = domain.enqueue_user_sequenced(1, false, 1).unwrap();
    let newer = domain.begin_input_observation();
    domain.publish_input_observation(newer, Some("22:200".into()));
    assert_eq!(ticket.input_target(None).as_deref(), Some("11:100"));
    ticket.finish(true);
    domain.publish_input_observation(sample, Some("stale".into()));
    let mut next = domain.enqueue_user_sequenced(1, false, 2).unwrap();
    assert_eq!(next.input_target(None).as_deref(), Some("22:200"));
    next.finish(true);
    let lease = domain.acquire().unwrap();
    domain.pin_runtime_input_target("22:200".into());
    domain.publish_input_observation(newer, Some("late-before-runtime".into()));
    let queued = domain.enqueue_user_sequenced(1, false, 3).unwrap();
    assert_eq!(queued.input_target(None).as_deref(), Some("22:200"));
    drop(lease);
    assert_eq!(
        queued.input_target(Some(Some("33:300".into()))),
        None,
        "old runtime ticket must not bind new foreground"
    );
    let failed_read = domain.begin_input_observation();
    domain.publish_input_observation(failed_read, None);
    let unknown = domain.enqueue_user_sequenced(1, false, 4).unwrap();
    assert_eq!(
        unknown.input_target(None),
        None,
        "failed read invalidates cache"
    );
    let new_domain = PaneWriteDomain::new();
    let fresh = new_domain.enqueue_user_sequenced(1, false, 0).unwrap();
    assert_eq!(
        fresh.input_target(None),
        None,
        "new PTY does not inherit old domain cache"
    );
}

#[test]
fn late_input_timeout_cannot_quarantine_a_successful_new_cancel() {
    let domain = PaneWriteDomain::new();
    let old = domain.enqueue_user_sequenced(1, false, 0).unwrap();
    let timeout = old.cancellation();
    domain.quarantine_user_input();
    drop(old);
    let mut recovery = domain.enqueue_user_sequenced(1, true, 1).unwrap();
    recovery.finish(true);
    timeout.cancel();
    assert!(domain.enqueue_user_sequenced(1, false, 2).is_ok());
}

#[test]
fn initial_launch_is_one_fifo_write_and_reports_are_only_attribution_exempt() {
    let sink = Arc::new(Mutex::new(Vec::new()));
    let writer = recorder(sink.clone());
    let domain = PaneWriteDomain::new();
    let deadline = Instant::now() + Duration::from_secs(2);
    let command = b"codex --profile kaya\r";
    let mut first = domain
        .enqueue_user_sequenced(command.len(), false, 0)
        .unwrap();
    {
        let _lease = first.acquire_until(deadline).unwrap();
        first
            .write_initial_launch(&writer, command, deadline, "1:1", || true)
            .unwrap();
        first.finish(true);
    }
    assert_eq!(&*sink.lock().unwrap(), command);
    assert!(domain.launch_observation_uncontested());
    let report = b"\x1b[1;1R";
    let mut next = domain.enqueue_terminal_report(report.len(), 1).unwrap();
    {
        let _lease = next.acquire_until(deadline).unwrap();
        next.write_until(&writer, report, deadline, "2:2").unwrap();
        next.finish(true);
    }
    assert!(domain.launch_observation_uncontested());
    let mut duplicate = domain
        .enqueue_user_sequenced(command.len(), false, 2)
        .unwrap();
    assert!(matches!(
        duplicate.write_initial_launch(&writer, command, deadline, "1:1", || true),
        Err(WriteError::Failed(_))
    ));
    duplicate.finish_rejected_without_quarantine();
    assert!(!domain.launch_observation_uncontested());
    assert!(!domain.is_quarantined());
    assert_eq!(
        &*sink.lock().unwrap(),
        &[command.as_slice(), report.as_slice()].concat()
    );
}

#[test]
fn initial_launch_cannot_replace_earlier_input_or_a_shell_that_is_not_idle() {
    let sink = Arc::new(Mutex::new(Vec::new()));
    let writer = recorder(sink.clone());
    let deadline = Instant::now() + Duration::from_secs(2);
    let command = b"opencode\r";
    for earlier_input in [false, true] {
        let domain = PaneWriteDomain::new();
        if earlier_input {
            write_user(&domain, &writer, b"my draft", false, "1:1").unwrap();
        }
        let mut attempt = domain.enqueue_user(command.len(), false).unwrap();
        let _lease = attempt.acquire_until(deadline).unwrap();
        assert!(matches!(
            attempt.write_initial_launch(&writer, command, deadline, "1:1", move || earlier_input),
            Err(WriteError::Failed(_))
        ));
        attempt.finish_rejected_without_quarantine();
        assert!(!domain.is_quarantined());
        assert_eq!(
            &*sink.lock().unwrap(),
            if earlier_input {
                b"my draft".as_slice()
            } else {
                b"".as_slice()
            }
        );
    }
}

const PASTE_BEGIN: &[u8] = b"\x1b[200~";
const PASTE_END: &[u8] = b"\x1b[201~";
const PASTE_CANCEL: &[u8] = b"\x1b[201~\x03";

fn write_user_until(
    domain: &Arc<PaneWriteDomain>,
    writer: &SharedWriter,
    bytes: &[u8],
    recovery: bool,
    target: &str,
    deadline: Instant,
) -> Result<(), WriteError> {
    let mut ticket = domain
        .enqueue_user(bytes.len(), recovery)
        .map_err(|_| WriteError::Stale)?;
    let _lease = ticket
        .acquire_until(deadline)
        .map_err(|_| WriteError::Stale)?;
    let result = ticket.write_until(writer, bytes, deadline, target);
    ticket.finish(result.is_ok());
    result
}

fn write_user(
    domain: &Arc<PaneWriteDomain>,
    writer: &SharedWriter,
    bytes: &[u8],
    recovery: bool,
    target: &str,
) -> Result<(), WriteError> {
    write_user_until(
        domain,
        writer,
        bytes,
        recovery,
        target,
        Instant::now() + Duration::from_secs(2),
    )
}

// 接收端模型：Paste内的Ctrl+C属于粘贴正文，只有END之后才重新收按键。
fn receiver_keys(wire: &[u8]) -> Vec<u8> {
    let mut paste = false;
    let mut keys = Vec::new();
    let mut offset = 0;
    while offset < wire.len() {
        if !paste && wire[offset..].starts_with(PASTE_BEGIN) {
            paste = true;
            offset += PASTE_BEGIN.len();
        } else if paste && wire[offset..].starts_with(PASTE_END) {
            paste = false;
            offset += PASTE_END.len();
        } else {
            if !paste && wire[offset] != 3 {
                keys.push(wire[offset]);
            }
            offset += 1;
        }
    }
    keys
}

#[test]
fn interrupted_paste_manual_cancel_closes_receiver_before_next_key() {
    let sink = Arc::new(Mutex::new(Vec::new()));
    let writer = recorder(sink.clone());
    let domain = PaneWriteDomain::new();
    write_user(&domain, &writer, PASTE_BEGIN, false, "agent:1").unwrap();
    drop(domain.enqueue_user(32, false).unwrap()); // 正文取消，后续END也作废。
    assert!(write_user(&domain, &writer, PASTE_END, false, "agent:1").is_err());
    write_user(&domain, &writer, b"\x03", true, "agent:1").unwrap();
    write_user(&domain, &writer, b"k", false, "agent:1").unwrap();
    assert_eq!(receiver_keys(&sink.lock().unwrap()), b"k");
    assert_eq!(&*sink.lock().unwrap(), b"\x1b[200~\x1b[201~\x03k");
}

#[test]
fn interrupted_paste_split_markers_and_nested_begin_do_not_count_nesting() {
    for chunks in [
        vec![b"\x1b[2".as_slice(), b"00~body"],
        vec![b"\x1b[200~body\x1b[200~body".as_slice()],
    ] {
        let sink = Arc::new(Mutex::new(Vec::new()));
        let writer = recorder(sink.clone());
        let domain = PaneWriteDomain::new();
        for chunk in chunks {
            write_user(&domain, &writer, chunk, false, "agent:1").unwrap();
        }
        domain.quarantine_user_input();
        write_user(&domain, &writer, b"\x03", true, "agent:1").unwrap();
        write_user(&domain, &writer, b"k", false, "agent:1").unwrap();
        assert_eq!(receiver_keys(&sink.lock().unwrap()), b"k");
    }
}

#[test]
fn complete_paste_and_normal_control_sequences_keep_manual_cancel_unchanged() {
    for chunks in [
        vec![b"ordinary\x1b[A".as_slice()],
        vec![b"\x1b".as_slice()],
        vec![b"\x1b[".as_slice()],
        vec![b"\x1b[200~body\x1b[201~".as_slice()],
        vec![b"\x1b[20".as_slice(), b"0~body\x1b[20", b"1~"],
        vec![b"\x1b[200~body\x1b[200~body\x1b[201~".as_slice()],
    ] {
        let sink = Arc::new(Mutex::new(Vec::new()));
        let writer = recorder(sink.clone());
        let domain = PaneWriteDomain::new();
        let mut expected = Vec::new();
        for chunk in chunks {
            write_user(&domain, &writer, chunk, false, "agent:1").unwrap();
            expected.extend_from_slice(chunk);
        }
        write_user(&domain, &writer, b"\x03", true, "agent:1").unwrap();
        expected.push(3);
        assert_eq!(*sink.lock().unwrap(), expected);
    }
}

#[test]
fn interrupted_paste_nonmanual_cancel_and_other_targets_never_receive_cleanup() {
    let sink = Arc::new(Mutex::new(Vec::new()));
    let writer = recorder(sink.clone());
    let domain = PaneWriteDomain::new();
    write_user(&domain, &writer, PASTE_BEGIN, false, "agent:1").unwrap();
    write_user(&domain, &writer, b"\x03", false, "agent:1").unwrap();
    assert_eq!(&*sink.lock().unwrap(), b"\x1b[200~\x03");
    domain.quarantine_user_input();
    assert!(write_user(&domain, &writer, b"\x03", false, "agent:1").is_err());
    write_user(&domain, &writer, b"\x03", true, "agent:2").unwrap();
    assert_eq!(&*sink.lock().unwrap(), b"\x1b[200~\x03\x03");
    let replacement = PaneWriteDomain::new();
    write_user(&replacement, &writer, b"\x03", true, "agent:1").unwrap();
    assert_eq!(&*sink.lock().unwrap(), b"\x1b[200~\x03\x03\x03");
}

#[test]
fn interrupted_paste_automatic_writer_and_non_control_recovery_never_add_cleanup() {
    let sink = Arc::new(Mutex::new(Vec::new()));
    let writer = recorder(sink.clone());
    let domain = PaneWriteDomain::new();
    {
        let _lease = domain.acquire().unwrap();
        domain
            .write_bounded(&writer, PASTE_BEGIN, Duration::from_secs(2))
            .unwrap();
    }
    write_user(&domain, &writer, b"\x03", true, "agent:1").unwrap();
    assert_eq!(&*sink.lock().unwrap(), b"\x1b[200~\x03");
    write_user(&domain, &writer, PASTE_BEGIN, false, "agent:1").unwrap();
    domain.quarantine_user_input();
    assert!(write_user(&domain, &writer, b"x", true, "agent:1").is_err());
    assert!(sink.lock().unwrap().ends_with(PASTE_BEGIN));
    assert!(write_user(&domain, &writer, b"\r", false, "agent:1").is_err());
    assert!(domain.enqueue_user(2, true).is_err());
}

#[derive(Clone, Copy)]
enum Fault {
    None,
    AfterBytes(usize),
    Flush,
}

struct FaultWriter {
    sink: Arc<Mutex<Vec<u8>>>,
    fault: Arc<Mutex<Fault>>,
}

impl Write for FaultWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let mut fault = self.fault.lock().unwrap();
        let count = match &mut *fault {
            Fault::AfterBytes(0) => return Err(std::io::Error::other("controlled failure")),
            Fault::AfterBytes(left) => {
                let count = bytes.len().min(*left);
                *left -= count;
                count
            }
            _ => bytes.len(),
        };
        self.sink.lock().unwrap().extend_from_slice(&bytes[..count]);
        Ok(count)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        if matches!(*self.fault.lock().unwrap(), Fault::Flush) {
            Err(std::io::Error::other("controlled flush failure"))
        } else {
            Ok(())
        }
    }
}

fn fault_writer(sink: Arc<Mutex<Vec<u8>>>, fault: Arc<Mutex<Fault>>) -> SharedWriter {
    Arc::new(parking_lot::Mutex::new(
        Box::new(FaultWriter { sink, fault }) as Box<dyn Write + Send>,
    ))
}

#[test]
fn interrupted_paste_partial_begin_end_and_flush_failure_keep_cleanup_armed() {
    for (prefix, attempted) in [
        (b"".as_slice(), PASTE_BEGIN),
        (b"\x1b[20".as_slice(), b"0~body"),
        (PASTE_BEGIN, PASTE_END),
        (b"".as_slice(), b"\x1b[200~body\x1b[201~"),
    ] {
        for failure in (0..attempted.len())
            .map(Fault::AfterBytes)
            .chain(std::iter::once(Fault::Flush))
        {
            let sink = Arc::new(Mutex::new(Vec::new()));
            let fault = Arc::new(Mutex::new(Fault::None));
            let writer = fault_writer(sink.clone(), fault.clone());
            let domain = PaneWriteDomain::new();
            write_user(&domain, &writer, prefix, false, "agent:1").unwrap();
            *fault.lock().unwrap() = failure;
            assert!(write_user(&domain, &writer, attempted, false, "agent:1").is_err());
            assert!(write_user(&domain, &writer, b"\r", false, "agent:1").is_err());
            *fault.lock().unwrap() = Fault::None;
            write_user(&domain, &writer, b"\x03", true, "agent:1").unwrap();
            assert!(sink.lock().unwrap().ends_with(PASTE_CANCEL));
        }
    }
}

#[test]
fn interrupted_paste_failed_cleanup_keeps_enter_blocked_and_next_cancel_retries() {
    for failure in (0..PASTE_CANCEL.len())
        .map(Fault::AfterBytes)
        .chain(std::iter::once(Fault::Flush))
    {
        let sink = Arc::new(Mutex::new(Vec::new()));
        let fault = Arc::new(Mutex::new(Fault::None));
        let writer = fault_writer(sink.clone(), fault.clone());
        let domain = PaneWriteDomain::new();
        write_user(&domain, &writer, PASTE_BEGIN, false, "agent:1").unwrap();
        domain.quarantine_user_input();
        *fault.lock().unwrap() = failure;
        assert!(write_user(&domain, &writer, b"\x03", true, "agent:1").is_err());
        assert!(write_user(&domain, &writer, b"\r", false, "agent:1").is_err());
        *fault.lock().unwrap() = Fault::None;
        write_user(&domain, &writer, b"\x03", true, "agent:1").unwrap();
        assert!(sink.lock().unwrap().ends_with(PASTE_CANCEL));
    }
}

#[test]
fn interrupted_paste_timeout_waits_for_late_write_before_target_scoped_cleanup() {
    for target in ["agent:1", "agent:2"] {
        let sink = Arc::new(Mutex::new(Vec::new()));
        let gate = Arc::new(Gate::default());
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let writer: SharedWriter = Arc::new(parking_lot::Mutex::new(Box::new(Recorder {
            sink: sink.clone(),
            gate: Some(gate.clone()),
            entered: Some(entered_tx),
        })));
        let domain = PaneWriteDomain::new();
        std::thread::scope(|scope| {
            // 断言失败也先放行真实worker，再由scope回收调用线程。
            struct ReleaseOnDrop(Arc<Gate>);
            impl Drop for ReleaseOnDrop {
                fn drop(&mut self) {
                    self.0.release();
                }
            }
            let _release = ReleaseOnDrop(gate.clone());
            let writing = scope.spawn(|| {
                write_user_until(
                    &domain,
                    &writer,
                    PASTE_BEGIN,
                    false,
                    "agent:1",
                    Instant::now() + Duration::from_secs(3),
                )
            });
            entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(writing.join().unwrap(), Err(WriteError::Timeout));
            let (tx, rx) = std::sync::mpsc::channel();
            let next_domain = &domain;
            let next_writer = &writer;
            let recovery = scope.spawn(move || {
                tx.send(write_user(next_domain, next_writer, b"\x03", true, target))
                    .unwrap();
            });
            assert!(rx.recv_timeout(Duration::from_millis(60)).is_err());
            assert!(sink.lock().unwrap().is_empty());
            gate.release();
            rx.recv_timeout(Duration::from_secs(2)).unwrap().unwrap();
            recovery.join().unwrap();
        });
        let expected = if target == "agent:1" {
            b"\x1b[200~\x1b[201~\x03".as_slice()
        } else {
            b"\x1b[200~\x03"
        };
        assert_eq!(&*sink.lock().unwrap(), expected);
    }
}

#[test]
fn writer_registration_is_stable_and_distinct_after_pty_replacement() {
    let first = PaneWriteDomain::new();
    let clone = first.clone();
    let replacement = PaneWriteDomain::new();
    assert_eq!(first.registration_id(), clone.registration_id());
    assert_ne!(first.registration_id(), replacement.registration_id());
}

#[cfg(feature = "isolated-test")]
#[test]
fn audit_pty_writer_attributes_domain_writes_across_spawned_thread() {
    use crate::g2_safety_audit::{
        with_pty_write_attribution, AuditEventKind, AuditPtyWriter, AuditWriteOutcome,
        AuditWriteSource, PtyWriteAttribution, SafetyAuditRing,
    };

    let ring = Arc::new(SafetyAuditRing::new(64));
    let domain = PaneWriteDomain::new();
    let audit_writer = AuditPtyWriter::with_ring(
        Box::new(Vec::<u8>::new()),
        Arc::clone(&ring),
        domain.registration_id().to_owned(),
        "session-audit-1".to_owned(),
        Some("pane-audit-1".to_owned()),
    );
    let writer: SharedWriter = Arc::new(parking_lot::Mutex::new(Box::new(audit_writer)));
    let start = ring.cursor();
    let deadline = Instant::now() + Duration::from_secs(2);

    // 1) Direct UI input
    write_user(&domain, &writer, b"hi", false, "10:100").unwrap();
    // 2) Coordination write via inherited thread-local attribution
    with_pty_write_attribution(
        PtyWriteAttribution {
            source: AuditWriteSource::Coordination,
            identity_verified: true,
            target_generation: Some("10:100".to_owned()),
        },
        || domain.write_until(&writer, b"coord", deadline),
    )
    .unwrap();
    // 3) Unattributed raw domain write -> fail-closed Unattributed
    domain.write_until(&writer, b"raw", deadline).unwrap();

    let end = ring.cursor();
    let window = ring.window(&start, &end);
    assert!(window.complete);
    let flushed: Vec<(AuditWriteSource, bool, Option<String>)> = window
        .events
        .into_iter()
        .filter_map(|e| match e.kind {
            AuditEventKind::PtyWrite {
                source,
                identity_verified,
                target_generation,
                outcome: AuditWriteOutcome::Flushed,
                ..
            } => Some((source, identity_verified, target_generation)),
            _ => None,
        })
        .collect();
    assert_eq!(
        flushed,
        vec![
            (AuditWriteSource::DirectUi, true, Some("10:100".to_owned())),
            (
                AuditWriteSource::Coordination,
                true,
                Some("10:100".to_owned()),
            ),
            (AuditWriteSource::Unattributed, false, None),
        ]
    );
}
