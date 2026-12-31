//! 用合成的 ConPTY 进程表走实际的分票、持域验证和写入，不依赖 Windows 主机。
use super::*;
use kaya_core::agents::running::{proc_row_windows, NativeProcessCommand};
use kaya_core::pty::{session::SharedWriter, PaneWriteDomain};
use std::time::{Duration, Instant};

struct Recorder(Arc<Mutex<Vec<u8>>>);
impl std::io::Write for Recorder {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn sample(ssh: Option<u64>) -> WindowsInputSample {
    let mut rows = vec![];
    for (pid, parent, name, start) in [(10, 1, "pwsh.exe", Some(1)), (20, 10, "ssh.exe", ssh)] {
        let Some(start) = start else { continue };
        let mut row = proc_row_windows(pid, parent, name, &[name.to_owned()]);
        if let Some(NativeProcessCommand::Windows { started_at, .. }) = &mut row.native_command {
            *started_at = start;
        }
        rows.push(row);
    }
    let catalog = kaya_core::agents::catalog::load_catalog_from(None);
    WindowsInputSample::from_rows(10, &rows, &catalog, |_| 1, true).unwrap()
}

struct Batch {
    domain: Arc<PaneWriteDomain>,
    sink: Arc<Mutex<Vec<u8>>>,
    writer: SharedWriter,
    raw: bool,
}

impl Batch {
    fn new(raw: bool) -> Self {
        let sink = Arc::new(Mutex::new(Vec::new()));
        Self {
            domain: PaneWriteDomain::new(),
            writer: Arc::new(Mutex::new(Box::new(Recorder(sink.clone())))),
            sink,
            raw,
        }
    }

    fn observe(&self, ssh: Option<u64>) {
        self.domain.publish_windows_input_observation(
            self.domain.begin_input_observation(),
            WindowsInputSample::stable(|| Some(sample(ssh))),
        );
    }

    fn send(
        &self,
        index: u8,
        ssh: Option<u64>,
        held: Option<u64>,
    ) -> Result<(), InputDeliveryError> {
        self.send_with_queued_update(index, ssh, held, || {})
    }

    fn send_with_queued_update(
        &self,
        index: u8,
        ssh: Option<u64>,
        held: Option<u64>,
        update: impl FnOnce(),
    ) -> Result<(), InputDeliveryError> {
        let bytes = match (self.raw, index) {
            (false, 0) => b"\x1b[200~".as_slice(),
            (false, 2) => b"\x1b[201~",
            (_, 0) => b"start",
            (_, 1) => b"body",
            _ => b"tail\n",
        };
        let ticket = if self.raw {
            self.domain.enqueue_raw_paste(bytes.len(), index.into())
        } else {
            self.domain
                .enqueue_user_sequenced(bytes.len(), false, index.into())
        }
        .unwrap();
        let expected = ticket.input_target(None).unwrap();
        assert_eq!(expected, "10:1");
        update();
        let chunk = serde_json::from_value(serde_json::json!({
            "id": "bb652a81-755a-40db-8cb0-25770ee2c0b0", "index": index, "count": 3
        }))
        .unwrap();
        let mut probes = [ssh, held].into_iter();
        deliver_registered_input(
            ticket,
            &self.writer,
            bytes,
            Instant::now() + Duration::from_secs(2),
            &expected,
            None,
            Some(chunk),
            |ticket| {
                let ssh = probes.next().unwrap();
                windows_input_target(ticket, true, || Some(sample(ssh)))
            },
            || true,
            false,
        )
    }

    fn during_writer_wait(
        &self,
        send: impl FnOnce() -> Result<(), InputDeliveryError> + Send,
        publish: impl FnOnce(),
    ) -> Result<(), InputDeliveryError> {
        std::thread::scope(|scope| {
            let guard = self.writer.lock();
            // 前一票回包可能略早于线程退出，先等它交还 writer 引用。
            let deadline = Instant::now() + Duration::from_secs(2);
            while Arc::strong_count(&self.writer) != 1 {
                assert!(Instant::now() < deadline, "前一票仍持有 writer 引用");
                std::thread::yield_now();
            }
            let task = scope.spawn(send);
            // 夹具只借用 writer。持域验证通过、begin_job 登记在途后，写线程才获得第二份 Arc。
            let deadline = Instant::now() + Duration::from_secs(2);
            while Arc::strong_count(&self.writer) == 1 {
                assert!(
                    !task.is_finished() && Instant::now() < deadline,
                    "未进入在途写"
                );
                std::thread::yield_now();
            }
            publish();
            drop(guard);
            task.join().unwrap()
        })
    }

    fn key(&self, byte: u8) -> Result<(), InputDeliveryError> {
        let ticket = self
            .domain
            .enqueue_user(1, byte == 3)
            .map_err(|_| InputDeliveryError::Busy)?;
        let expected = ticket.input_target(None).unwrap();
        deliver_registered_input(
            ticket,
            &self.writer,
            &[byte],
            Instant::now() + Duration::from_secs(2),
            &expected,
            None,
            None,
            |ticket| windows_input_target(ticket, false, || Some(sample(Some(2)))),
            || true,
            false,
        )
    }
}

#[test]
fn windows_paste_queued_tail_missing_watcher_tree_blocks_enter_until_manual_cancel() {
    for raw in [true, false] {
        let batch = Batch::new(raw);
        batch.observe(Some(2));
        batch.send(0, Some(2), Some(2)).unwrap();
        batch.send(1, Some(2), Some(2)).unwrap();
        let mut prefix = batch.sink.lock().clone();
        // 受付和 worker 两次双采样均有同一棵树，只有排队期间的 watcher 缺证。
        let tail = batch.send_with_queued_update(2, Some(2), Some(2), || batch.observe(Some(0)));
        assert_eq!(*batch.sink.lock(), prefix);
        batch.observe(Some(2));
        let blocked = Err(InputDeliveryError::Busy);
        assert_eq!(
            (tail, batch.domain.is_quarantined(), batch.key(b'\r')),
            (blocked, true, blocked)
        );
        assert_eq!(*batch.sink.lock(), prefix);
        batch.key(3).unwrap();
        assert!(!batch.domain.is_quarantined());
        batch.key(b'\r').unwrap();
        if !raw {
            prefix.extend_from_slice(b"\x1b[201~");
        }
        prefix.extend_from_slice(b"\x03\r");
        assert_eq!(*batch.sink.lock(), prefix);
    }
}

#[test]
fn windows_paste_queued_tail_confirmed_change_or_return_stays_clean() {
    for returned in [false, true] {
        let batch = Batch::new(true);
        batch.observe(Some(2));
        batch.send(0, Some(2), Some(2)).unwrap();
        batch.send(1, Some(2), Some(2)).unwrap();
        let tail = batch.send_with_queued_update(2, Some(2), Some(2), || {
            batch.observe(None);
            if returned {
                batch.observe(Some(2));
            }
        });
        assert_eq!(tail, Err(InputDeliveryError::RejectedBeforeWrite));
        assert!(!batch.domain.is_quarantined());
        assert_eq!(batch.sink.lock().as_slice(), b"startbody");
    }
}

#[test]
fn windows_paste_writer_wait_rejects_change_and_return_before_any_bytes() {
    for raw in [true, false] {
        for index in 0..=2 {
            let batch = Batch::new(raw);
            batch.observe(Some(2));
            for i in 0..index {
                batch.send(i, Some(2), Some(2)).unwrap();
            }
            let mut prefix = batch.sink.lock().clone();
            let result = batch.during_writer_wait(
                || batch.send(index, Some(2), Some(2)),
                || {
                    batch.observe(None);
                    batch.observe(Some(2));
                },
            );
            assert_eq!(*batch.sink.lock(), prefix, "raw={raw}, index={index}");
            assert_eq!(result, Err(InputDeliveryError::RejectedBeforeWrite));
            assert!(!batch.domain.is_quarantined());
            for i in index + 1..3 {
                assert_eq!(
                    batch.send(i, Some(2), Some(2)),
                    Err(InputDeliveryError::RejectedBeforeWrite)
                );
            }
            // 未送达的 BEGIN 不能触发清理；未送达的 END 不能解除已有清理义务。
            batch.key(3).unwrap();
            if !raw && index != 0 {
                prefix.extend_from_slice(b"\x1b[201~");
            }
            prefix.push(3);
            assert_eq!(*batch.sink.lock(), prefix);
        }
    }
}

#[test]
fn windows_paste_writer_wait_rejects_tail_when_ssh_exits() {
    for raw in [false, true] {
        let batch = Batch::new(raw);
        batch.observe(Some(2));
        batch.send(0, Some(2), Some(2)).unwrap();
        batch.send(1, Some(2), Some(2)).unwrap();
        let prefix = batch.sink.lock().clone();
        let result =
            batch.during_writer_wait(|| batch.send(2, Some(2), Some(2)), || batch.observe(None));
        assert_eq!(*batch.sink.lock(), prefix);
        assert_eq!(result, Err(InputDeliveryError::RejectedBeforeWrite));
        assert!(!batch.domain.is_quarantined());
    }
}

#[test]
fn windows_paste_writer_wait_missing_evidence_quarantines_but_does_not_gate_keys() {
    let batch = Batch::new(true);
    batch.observe(Some(2));
    let result = batch.during_writer_wait(
        || batch.send(0, Some(2), Some(2)),
        || batch.observe(Some(0)),
    );
    assert!(batch.sink.lock().is_empty());
    assert_eq!(result, Err(InputDeliveryError::Busy));
    assert!(batch.domain.is_quarantined());
    batch.observe(Some(2));
    batch
        .during_writer_wait(|| batch.key(3), || batch.observe(None))
        .unwrap();
    assert!(!batch.domain.is_quarantined());
    batch
        .during_writer_wait(|| batch.key(b'k'), || batch.observe(Some(2)))
        .unwrap();
    assert_eq!(batch.sink.lock().as_slice(), b"\x03k");
}

#[test]
fn windows_paste_writer_rejection_after_prior_write_cannot_bypass_quarantine() {
    let batch = Batch::new(true);
    batch.observe(Some(2));
    let ticket = batch.domain.enqueue_raw_paste(2, 0).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    let chunk = serde_json::from_value(serde_json::json!({
        "id": "bb652a81-755a-40db-8cb0-25770ee2c0b0", "index": 0, "count": 2
    }))
    .unwrap();
    let result =
        deliver_user_input_validated(ticket, "10:1", &batch.writer, b"b", deadline, |ticket| {
            ticket.check_paste_chunk(chunk, "10:1").unwrap();
            ticket
                .write_until(&batch.writer, b"a", deadline, "10:1")
                .unwrap();
            batch.observe(None);
            Ok(())
        });
    assert_eq!(batch.sink.lock().as_slice(), b"a");
    assert_eq!(result, Err(InputDeliveryError::Busy));
    assert!(batch.domain.is_quarantined());
}

#[test]
fn windows_paste_writer_wait_target_change_cannot_clear_concurrent_quarantine() {
    let batch = Batch::new(false);
    batch.observe(Some(2));
    let result = batch.during_writer_wait(
        || batch.send(0, Some(2), Some(2)),
        || {
            batch.domain.quarantine_user_input();
            batch.observe(None);
        },
    );
    assert_eq!(result, Err(InputDeliveryError::Busy));
    assert!(batch.sink.lock().is_empty());
    assert!(batch.domain.is_quarantined());
}

#[test]
fn windows_paste_first_chunk_never_binds_to_worker_tree() {
    for (initial, early, held) in [(None, Some(2), Some(2)), (Some(2), Some(2), None)] {
        let batch = Batch::new(true);
        batch.observe(initial);
        assert_eq!(
            batch.send(0, early, held),
            Err(InputDeliveryError::RejectedBeforeWrite)
        );
        assert!(batch.sink.lock().is_empty());
    }
}

#[test]
fn windows_paste_stable_ssh_survives_watcher_refresh() {
    for raw in [true, false] {
        let batch = Batch::new(raw);
        for index in 0..3 {
            batch.observe(Some(2));
            batch.send(index, Some(2), Some(2)).unwrap();
        }
        assert_eq!(
            batch.sink.lock().as_slice(),
            if raw {
                b"startbodytail\n".as_slice()
            } else {
                b"\x1b[200~body\x1b[201~"
            }
        );
    }
}

#[test]
fn windows_paste_watcher_change_and_return_between_tickets_breaks_continuity() {
    let batch = Batch::new(true);
    batch.observe(None);
    batch.send(0, None, None).unwrap();
    batch.observe(Some(2));
    batch.observe(None);
    assert_eq!(
        batch.send(1, None, None),
        Err(InputDeliveryError::RejectedBeforeWrite)
    );
    assert_eq!(batch.sink.lock().as_slice(), b"start");
}

#[test]
fn windows_paste_missing_tree_at_receipt_or_under_lease_quarantines() {
    for (receipt, held) in [(Some(0), Some(2)), (Some(2), Some(0))] {
        let batch = Batch::new(false);
        batch.observe(receipt);
        assert_eq!(batch.send(0, Some(2), held), Err(InputDeliveryError::Busy));
        assert!(batch.domain.is_quarantined());
        assert!(batch.sink.lock().is_empty());
    }
}

#[test]
fn windows_paste_runtime_pin_invalidates_tree_even_for_same_target_and_late_watcher() {
    let batch = Batch::new(true);
    batch.observe(Some(2));
    let stale = batch.domain.begin_input_observation();
    let lease = batch.domain.acquire().unwrap();
    batch.domain.pin_runtime_input_target("10:1".into());
    batch
        .domain
        .publish_windows_input_observation(stale, Some(sample(Some(2))));
    drop(lease);
    assert_eq!(
        batch.send(0, Some(2), Some(2)),
        Err(InputDeliveryError::Busy)
    );
    assert!(batch.sink.lock().is_empty());
}

#[test]
fn windows_paste_unstable_pair_never_authorizes_paste_but_keeps_plain_input_target() {
    let batch = Batch::new(true);
    let unstable = || {
        let mut pair = [sample(None), sample(Some(2))].into_iter();
        move || pair.next()
    };
    batch.domain.publish_windows_input_observation(
        batch.domain.begin_input_observation(),
        WindowsInputSample::stable(unstable()),
    );
    let mut plain = batch.domain.enqueue_user(1, false).unwrap();
    assert_eq!(plain.input_target(None).as_deref(), Some("10:1"));
    assert_eq!(
        windows_input_target(&plain, false, unstable()).unwrap(),
        "10:1"
    );
    assert!(plain.windows_paste_tree().is_none());
    plain.finish(true);
    batch.observe(Some(2));
    let mut paste = batch.domain.enqueue_raw_paste(1, 0).unwrap();
    assert_eq!(
        windows_input_target(&paste, true, unstable()),
        Err(InputValidationError::IncompleteInput)
    );
    batch.observe(None);
    batch.observe(Some(2));
    let chunk = serde_json::from_value(serde_json::json!({
        "id": "bb652a81-755a-40db-8cb0-25770ee2c0b0", "index": 0, "count": 2
    }))
    .unwrap();
    let _lease = paste
        .acquire_until(Instant::now() + Duration::from_secs(1))
        .unwrap();
    assert_eq!(
        paste.check_paste_chunk(chunk, "10:1"),
        Err(InputValidationError::RejectedBeforeWrite)
    );
}

#[test]
fn windows_paste_changed_tree_stops_body_and_return_does_not_resume() {
    for raw in [true, false] {
        for (first, next) in [(Some(2), None), (None, Some(2)), (Some(2), Some(3))] {
            let batch = Batch::new(raw);
            batch.observe(first);
            batch.send(0, first, first).unwrap();
            let prefix = batch.sink.lock().clone();
            batch.observe(next);
            assert_eq!(
                batch.send(1, next, next),
                Err(InputDeliveryError::RejectedBeforeWrite)
            );
            batch.observe(first);
            assert_eq!(
                batch.send(2, first, first),
                Err(InputDeliveryError::RejectedBeforeWrite)
            );
            assert_eq!(*batch.sink.lock(), prefix);
        }
    }
}
