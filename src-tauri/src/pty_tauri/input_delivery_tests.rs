//! 同步command入口（真实PTY身份、人工writer）与慢采样交错；不启动用户shell/Agent。
use super::*;
use std::time::Duration;
use tauri::Manager;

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
struct Fixture {
    app: tauri::App<tauri::test::MockRuntime>,
    sink: Arc<Mutex<Vec<u8>>>,
    domain: Arc<kaya_core::pty::PaneWriteDomain>,
    identity: String,
    _home: tempfile::TempDir,
}
impl Fixture {
    fn new(probe: Option<Arc<dyn Fn(u64) -> Option<String> + Send + Sync>>) -> Self {
        Self::new_with_samples(probe, None)
    }

    fn new_with_samples(
        probe: Option<Arc<dyn Fn(u64) -> Option<String> + Send + Sync>>,
        input_sample_override: Option<InputSampleOverride>,
    ) -> Self {
        let home = tempfile::tempdir().unwrap();
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        let mut command = portable_pty::CommandBuilder::new("/bin/cat");
        command.env_clear();
        command.env("HOME", home.path());
        command.cwd(home.path());
        let child = pair.slave.spawn_command(command).unwrap();
        drop(pair.slave);
        let domain = kaya_core::pty::PaneWriteDomain::new();
        let sink = Arc::new(Mutex::new(Vec::new()));
        let entry = PtyEntry {
            launch: None,
            agy_display: Default::default(),
            session: PtySession {
                id: "fixture-session".into(),
                master: pair.master,
                writer: Arc::new(Mutex::new(Box::new(Recorder(sink.clone())))),
                alive: Arc::new(AtomicBool::new(true)),
            },
            tab_id: Some("fixture-tab".into()),
            scrollback_enabled: Arc::new(AtomicBool::new(false)),
            child: Mutex::new(Some(child)),
            zdotdir: Mutex::new(None),
            domain: domain.clone(),
            hosted_shell_pid: None,
            hosted_pane_id: None,
            #[cfg(unix)]
            hosted_fg_fd: None,
        };
        let writer_entry = make_writer_entry(&entry).unwrap();
        let identity = fast_input_identity(&writer_entry.fg_fd).unwrap();
        // 真实runtime同源foreground_instance与受付快路径必须完全相同。
        let state = PtyState {
            input_probe_override: probe,
            input_sample_override,
            ..Default::default()
        };
        state
            .terminal_writers
            .insert("fixture-tab".into(), writer_entry);
        assert_eq!(
            kaya_core::agents::instance::foreground_instance(
                &state.terminal_writers,
                "fixture-tab",
                &kaya_core::agents::catalog::load_catalog_from(None)
            )
            .unwrap()
            .generation(),
            identity
        );
        state.sessions.lock().push(entry);
        let app = tauri::test::mock_builder()
            .manage(state)
            .invoke_handler(tauri::generate_handler![write_to_shell])
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        Self {
            app,
            sink,
            domain,
            identity,
            _home: home,
        }
    }
    fn send(
        &self,
        sequence: &str,
        data: &str,
        manual_cancel: bool,
    ) -> std::sync::mpsc::Receiver<serde_json::Value> {
        self.send_with(sequence, data, manual_cancel, false)
    }

    fn send_with(
        &self,
        sequence: &str,
        data: &str,
        manual_cancel: bool,
        require_shell_idle: bool,
    ) -> std::sync::mpsc::Receiver<serde_json::Value> {
        self.send_args(serde_json::json!({
            "data": data,
            "input_sequence": sequence,
            "manual_cancel": manual_cancel,
            "require_shell_idle": require_shell_idle,
        }))
    }

    fn send_args(
        &self,
        mut args: serde_json::Value,
    ) -> std::sync::mpsc::Receiver<serde_json::Value> {
        if args.get("session_id").is_none() {
            args["session_id"] = "fixture-session".into();
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let completion = tauri::ipc::Channel::new(move |body| {
            let tauri::ipc::InvokeResponseBody::Json(body) = body else {
                panic!("fixed JSON reply required")
            };
            tx.send(serde_json::from_str(&body).unwrap()).unwrap();
            Ok(())
        });
        write_to_shell(
            self.app.state(),
            serde_json::from_value(args).unwrap(),
            completion,
        );
        rx
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        for entry in self.app.state::<PtyState>().sessions.lock().iter_mut() {
            entry.session.alive.store(false, Ordering::SeqCst);
            if let Some(mut child) = entry.child.lock().take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }
}
fn reply(rx: std::sync::mpsc::Receiver<serde_json::Value>) -> serde_json::Value {
    let value = rx.recv_timeout(Duration::from_secs(3)).unwrap();
    let object = value.as_object().unwrap();
    // 固定回包:只有 code / high_water 与可选 quarantine(2026-11-16
    // #187 的向后兼容位),绝不回显输入正文或其它诊断。
    assert!(
        object.len() == 2 || object.len() == 3,
        "only fixed code, sequence metadata and the optional quarantine flag"
    );
    for key in object.keys() {
        assert!(
            ["code", "high_water", "quarantine"].contains(&key.as_str()),
            "unexpected reply field"
        );
    }
    if let Some(flag) = object.get("quarantine") {
        assert!(flag.is_boolean(), "quarantine 必须是布尔位");
    }
    value
}
fn code(rx: std::sync::mpsc::Receiver<serde_json::Value>) -> String {
    reply(rx)["code"].as_str().unwrap().into()
}

fn cross_uid_sample(
    allow_fallback: bool,
) -> Option<(kaya_core::agents::instance::InstanceIdentity, bool)> {
    allow_fallback.then_some((
        kaya_core::agents::instance::InstanceIdentity {
            pid: 42,
            started_at: 1,
        },
        true,
    ))
}

#[test]
fn agy_query_reply_with_no_current_origin_is_zero_bytes_at_the_ipc_entry() {
    let f = Fixture::new(None);
    assert_eq!(
        code(f.send_args(serde_json::json!({
            "session_id": "retired-pty",
            "data": "\x1b]7501;?\x1b\\",
            "input_sequence": "0",
            "terminal_report": true,
            "input_source": "xterm_reply",
            "agy_query": { "generation": f.identity, "query_id": "1" },
        }))),
        SESSION_DISCONNECTED_CODE
    );
    let result = reply(f.send_args(serde_json::json!({
        "data": "\x1b]7501;?\x1b\\",
        "input_sequence": "0",
        "terminal_report": true,
        "input_source": "xterm_reply",
        "agy_query": { "generation": f.identity, "query_id": "1" },
    })));
    assert_eq!(result["code"], USER_WRITE_DOMAIN_BUSY_CODE);
    assert_eq!(result["quarantine"], false);
    assert!(f.sink.lock().is_empty());
    assert_eq!(code(f.send("1", "typed", false)), INPUT_WRITTEN_CODE);
    assert_eq!(&*f.sink.lock(), b"typed");
}

#[test]
fn agy_query_reply_rechecks_the_owner_after_the_actual_writer_lock() {
    use kaya_core::agents::instance::InstanceIdentity;
    use kaya_core::pty::agy_status::{AgyOscFilter, TERMINAL_REPLY};
    use std::sync::atomic::AtomicUsize;

    let old = InstanceIdentity {
        pid: 42,
        started_at: 1,
    };
    let new = InstanceIdentity {
        pid: 42,
        started_at: 2,
    };
    let sampled = Arc::new(AtomicUsize::new(0));
    let switched = Arc::new(AtomicBool::new(false));
    let f = Fixture::new_with_samples(
        None,
        Some(Arc::new({
            let sampled = sampled.clone();
            let switched = switched.clone();
            move |_, fallback| {
                assert!(!fallback);
                sampled.fetch_add(1, Ordering::SeqCst);
                Some((
                    if switched.load(Ordering::SeqCst) {
                        new
                    } else {
                        old
                    },
                    false,
                ))
            }
        })),
    );
    let receipt = input_receipt(&f.app.state::<PtyState>(), "fixture-session").unwrap();
    let register = |owner| {
        let mut filter = AgyOscFilter::default();
        let (output, _) = filter.strip(TERMINAL_REPLY.as_bytes(), || Some(owner));
        assert!(output.is_empty());
        receipt
            .agy_display
            .lock()
            .register_query(filter.take_query().unwrap())
            .unwrap()
    };
    let send = |sequence, query| {
        f.send_args(serde_json::json!({
            "data": TERMINAL_REPLY,
            "input_sequence": sequence,
            "terminal_report": true,
            "input_source": "xterm_reply",
            "agy_query": query,
        }))
    };

    let held = receipt.writer.lock();
    let old_reply = send("0", register(old));
    assert_eq!(
        sampled.load(Ordering::SeqCst),
        1,
        "the receipt checked the original foreground"
    );
    assert!(old_reply.try_recv().is_err(), "writer still held");
    switched.store(true, Ordering::SeqCst);
    drop(held);
    let stale = reply(old_reply);
    assert_eq!(stale["code"], USER_WRITE_DOMAIN_BUSY_CODE);
    assert_eq!(stale["quarantine"], false);
    assert_eq!(sampled.load(Ordering::SeqCst), 2);
    assert!(f.sink.lock().is_empty());

    let fresh = register(new);
    assert_eq!(code(send("1", fresh.clone())), INPUT_WRITTEN_CODE);
    assert_eq!(&*f.sink.lock(), TERMINAL_REPLY.as_bytes());
    assert_eq!(code(send("2", fresh)), USER_WRITE_DOMAIN_BUSY_CODE);
    assert_eq!(&*f.sink.lock(), TERMINAL_REPLY.as_bytes());
}

#[test]
fn cross_uid_identity_is_reserved_for_direct_input_and_independent_cancel() {
    let f = Fixture::new_with_samples(
        None,
        Some(Arc::new(|_, allow_fallback| {
            cross_uid_sample(allow_fallback)
        })),
    );
    assert_eq!(
        code(f.send("0", "legacy input", false)),
        USER_WRITE_DOMAIN_BUSY_CODE
    );
    assert!(f.sink.lock().is_empty());
    assert!(f.domain.is_quarantined());

    assert_eq!(
        code(f.send_args(serde_json::json!({
            "data": "\u{03}",
            "input_sequence": "1",
            "input_source": "direct_ui",
            "manual_cancel": true,
        }))),
        "written"
    );
    assert!(!f.domain.is_quarantined());
    let direct = f.send_args(serde_json::json!({
        "data": "typed input",
        "input_sequence": "2",
        "input_source": "direct_ui",
    }));
    assert_eq!(code(direct), "written");
    assert_eq!(&*f.sink.lock(), b"\x03typed input");
}

#[test]
fn cross_uid_xterm_reply_does_not_cancel_queued_direct_input() {
    let f = Fixture::new_with_samples(
        None,
        Some(Arc::new(|_, allow_fallback| {
            cross_uid_sample(allow_fallback)
        })),
    );
    let lease = f.domain.acquire().unwrap();
    let before = f.send_args(serde_json::json!({
        "data": "a", "input_sequence": "0", "input_source": "direct_ui",
    }));
    let report = f.send_args(serde_json::json!({
        "data": "\u{1b}[1;1R", "input_sequence": "1", "input_source": "xterm_reply", "terminal_report": true,
    }));
    let other_reply = f.send_args(serde_json::json!({
        "data": "0c", "input_sequence": "2", "input_source": "xterm_reply",
    }));
    let after = f.send_args(serde_json::json!({
        "data": "b", "input_sequence": "3", "input_source": "direct_ui",
    }));
    drop(lease);
    let result = reply(report);
    assert_eq!(result["code"], USER_WRITE_DOMAIN_BUSY_CODE);
    assert_eq!(result["quarantine"], false);
    assert_eq!(code(other_reply), USER_WRITE_DOMAIN_BUSY_CODE);
    assert_eq!(code(before), "written");
    assert_eq!(code(after), "written");
    assert_eq!(&*f.sink.lock(), b"ab");
}

#[test]
fn cross_uid_transition_during_lease_validation_obeys_input_source() {
    use std::sync::atomic::AtomicUsize;

    for (source, report, data, code, quarantine) in [
        (
            "xterm_reply",
            true,
            "\u{1b}[1;1R",
            USER_WRITE_DOMAIN_BUSY_CODE,
            Some(false),
        ),
        (
            "direct_ui",
            true,
            "\u{1b}[1;1R",
            USER_WRITE_DOMAIN_BUSY_CODE,
            Some(true),
        ),
        ("direct_ui", false, "typed input", "written", None),
    ] {
        let samples = AtomicUsize::new(0);
        let (worker_sample_tx, worker_sample_rx) = std::sync::mpsc::channel();
        let f = Fixture::new_with_samples(
            None,
            Some(Arc::new(move |_, allow_fallback| {
                let sample = samples.fetch_add(1, Ordering::SeqCst);
                if sample == 3 {
                    worker_sample_tx.send(()).unwrap();
                }
                // The two locked samples see different UID access but the same
                // foreground process and start time.
                if sample < 5 {
                    return Some((
                        kaya_core::agents::instance::InstanceIdentity {
                            pid: 42,
                            started_at: 1,
                        },
                        false,
                    ));
                }
                cross_uid_sample(allow_fallback)
            })),
        );
        let lease = f.domain.acquire().unwrap();
        let call = f.send_args(serde_json::json!({
            "data": data, "input_sequence": "0", "input_source": source,
            "terminal_report": report,
        }));
        worker_sample_rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        drop(lease);
        let result = reply(call);
        assert_eq!(result["code"], code);
        assert_eq!(
            result
                .get("quarantine")
                .and_then(serde_json::Value::as_bool),
            quarantine
        );
        let expected = if code == "written" {
            data.as_bytes()
        } else {
            b""
        };
        assert_eq!(&*f.sink.lock(), expected);
    }
}

/// Codex 的 raw-mode 接收约束：BEGIN 后只有 END 才生成 Paste 事件，
/// 中间的 Ctrl+C 仍是粘贴正文，不会生成取消按键。本模型只解释本用例
/// 的协议帧，不启动真实 Agent，也不复用生产端的状态机。
fn keys_after_first_paste(bytes: &[u8]) -> &[u8] {
    assert!(bytes.starts_with(b"\x1b[200~"));
    let Some(end) = bytes[6..].windows(6).position(|part| part == b"\x1b[201~") else {
        return &[];
    };
    &bytes[6 + end + 6..]
}

#[test]
fn contended_session_lock_reports_busy_not_disconnect() {
    let f = Fixture::new(None);
    let state = f.app.state::<PtyState>();
    let _guard = state.sessions.lock();
    assert_eq!(code(f.send("0", "x", false)), USER_WRITE_DOMAIN_BUSY_CODE);
}

#[test]
fn interrupted_paste_manual_cancel_reaches_receiver_before_next_key() {
    let f = Fixture::new(None);
    assert_eq!(code(f.send("0", "\x1b[200~", false)), "written");
    assert_eq!(code(f.send("1", "unfinished paste", false)), "written");
    // 真实中段拒绝会取消整批，因此排在后面的 END 也不会送达。
    let rejected_body = "x".repeat(MAX_WRITE_BYTES + 1);
    assert_eq!(
        code(f.send("2", &rejected_body, false)),
        USER_WRITE_DOMAIN_BUSY_CODE
    );
    assert_eq!(
        code(f.send("3", "\x1b[201~", false)),
        USER_WRITE_DOMAIN_BUSY_CODE
    );
    assert_eq!(code(f.send("4", "\x03", true)), "written");
    assert_eq!(code(f.send("5", "z", false)), "written");
    let received = f.sink.lock();
    assert_eq!(
        keys_after_first_paste(&received),
        b"\x03z",
        "成功回包必须意味着接收端已结束粘贴，Ctrl+C 和下一字符成为按键"
    );
    assert_eq!(&*received, b"\x1b[200~unfinished paste\x1b[201~\x03z");
}

#[test]
fn complete_paste_does_not_add_cleanup_to_manual_cancel() {
    let f = Fixture::new(None);
    assert_eq!(
        code(f.send("0", "\x1b[200~complete\x1b[201~", false)),
        "written"
    );
    assert_eq!(code(f.send("1", "\x03", true)), "written");
    assert_eq!(&*f.sink.lock(), b"\x1b[200~complete\x1b[201~\x03");
}

fn paste_part(seq: u64, index: u8, count: u8, raw: bool, data: &str) -> serde_json::Value {
    serde_json::json!({
        "data": data, "input_sequence": seq.to_string(), "input_source": "direct_ui",
        "raw_paste": raw,
        "paste_chunk": { "id": "bb652a81-755a-40db-8cb0-25770ee2c0b0", "index": index, "count": count },
    })
}

#[test]
fn raw_paste_tail_cannot_bind_to_new_foreground_before_receipt() {
    let f = Fixture::new_with_samples(
        None,
        Some(Arc::new(|seq, _| {
            Some((
                kaya_core::agents::instance::InstanceIdentity {
                    pid: 42,
                    started_at: if seq == 0 { 1 } else { 2 },
                },
                false,
            ))
        })),
    );
    let first = "x".repeat(60 * 1024);
    assert_eq!(
        code(f.send_args(paste_part(0, 0, 2, true, &first))),
        "written"
    );
    // 第二票受付和持域复验都已稳定在新实例，不能只比较这张票的两次身份。
    let result = reply(f.send_args(paste_part(1, 1, 2, true, "tail\n")));
    assert_eq!(result["code"], USER_WRITE_DOMAIN_BUSY_CODE);
    assert_eq!(result["quarantine"], false);
    assert_eq!(f.sink.lock().as_slice(), first.as_bytes());
    assert_eq!(code(f.send("2", "new input", false)), "written");
}

#[test]
fn bracketed_paste_rejects_remaining_chunks_even_when_original_target_returns() {
    let f = Fixture::new_with_samples(
        None,
        Some(Arc::new(|seq, _| {
            Some((
                kaya_core::agents::instance::InstanceIdentity {
                    pid: if seq == 1 { 43 } else { 42 },
                    started_at: 1,
                },
                false,
            ))
        })),
    );
    assert_eq!(
        code(f.send_args(paste_part(0, 0, 4, false, "\x1b[200~"))),
        "written"
    );
    for (seq, data) in [(1, "body"), (2, "tail\n"), (3, "\x1b[201~")] {
        assert_eq!(
            code(f.send_args(paste_part(seq, seq as u8, 4, false, data))),
            USER_WRITE_DOMAIN_BUSY_CODE
        );
    }
    assert_eq!(&*f.sink.lock(), b"\x1b[200~");
    assert_eq!(code(f.send("4", "\x03", true)), "written");
    assert_eq!(&*f.sink.lock(), b"\x1b[200~\x1b[201~\x03");
}

#[test]
fn paste_tail_cannot_follow_a_first_ticket_rejected_by_worker() {
    let f = Fixture::new_with_samples(
        Some(Arc::new(|seq| {
            Some(if seq == 0 { "42:2" } else { "42:1" }.into())
        })),
        Some(Arc::new(|_, _| cross_uid_sample(true))),
    );
    let lease = f.domain.acquire().unwrap();
    let first = f.send_args(paste_part(0, 0, 2, true, "first"));
    let tail = f.send_args(paste_part(1, 1, 2, true, "tail\n"));
    drop(lease);
    assert_eq!(code(first), USER_WRITE_DOMAIN_BUSY_CODE);
    assert_eq!(code(tail), USER_WRITE_DOMAIN_BUSY_CODE);
    assert!(f.sink.lock().is_empty());
    assert!(!f.domain.is_quarantined());
}

#[test]
fn paste_chunks_require_matching_batch_mode_and_consecutive_tickets() {
    for change in ["batch", "mode", "index", "count", "interleaved"] {
        let f = Fixture::new(None);
        assert_eq!(
            code(f.send_args(paste_part(0, 0, 3, true, "first"))),
            "written"
        );
        let mut next = paste_part(1, 1, 3, true, "tail\n");
        match change {
            "batch" => next["paste_chunk"]["id"] = uuid::Uuid::new_v4().to_string().into(),
            "mode" => next["raw_paste"] = false.into(),
            "index" => next["paste_chunk"]["index"] = 2.into(),
            "count" => next["paste_chunk"]["count"] = 4.into(),
            _ => {
                assert_eq!(code(f.send("1", "typed", false)), "written");
                next["input_sequence"] = "2".into();
            }
        }
        assert_eq!(
            code(f.send_args(next)),
            USER_WRITE_DOMAIN_BUSY_CODE,
            "{change}"
        );
        assert!(!f.sink.lock().ends_with(b"tail\n"));
    }
}

#[test]
fn paste_chunks_queue_in_order_and_do_not_grant_recovery() {
    for raw in [true, false] {
        let f = Fixture::new(None);
        let lease = f.domain.acquire().unwrap();
        let parts = if raw {
            vec!["a", "b\n"]
        } else {
            vec!["\x1b[200~", "a", "b\n", "\x1b[201~"]
        };
        let replies: Vec<_> = parts
            .iter()
            .enumerate()
            .map(|(i, part)| {
                f.send_args(paste_part(i as u64, i as u8, parts.len() as u8, raw, part))
            })
            .collect();
        drop(lease);
        for rx in replies {
            assert_eq!(code(rx), "written");
        }
        assert_eq!(f.sink.lock().as_slice(), parts.concat().as_bytes());
        f.domain.quarantine_user_input();
        let mut invalid = paste_part(parts.len() as u64, 0, 2, raw, "\x03");
        invalid["manual_cancel"] = true.into();
        assert_eq!(code(f.send_args(invalid)), USER_WRITE_DOMAIN_BUSY_CODE);
        assert!(f.domain.is_quarantined());
    }
}

#[test]
fn raw_paste_literal_begin_keeps_next_manual_cancel_single_byte() {
    let first = format!("{}\x1b[2", "x".repeat(60 * 1024 - 3));
    for chunks in [
        vec!["log:\x1b[200~literal"],
        vec![first.as_str(), "00~literal"],
    ] {
        let f = Fixture::new(None);
        for (seq, data) in chunks.iter().enumerate() {
            assert_eq!(
                code(f.send_args(serde_json::json!({
                    "data": data, "input_sequence": seq.to_string(),
                    "input_source": "direct_ui", "raw_paste": true,
                }))),
                "written"
            );
        }
        assert_eq!(f.sink.lock().as_slice(), chunks.concat().as_bytes());
        f.sink.lock().clear();
        assert_eq!(
            code(f.send_args(serde_json::json!({
                "data": "\x03", "input_sequence": chunks.len().to_string(),
                "input_source": "direct_ui", "manual_cancel": true,
            }))),
            "written"
        );
        assert_eq!(f.sink.lock().as_slice(), b"\x03");
    }
}

#[test]
fn raw_paste_rejects_conflicting_input_sources_before_writing() {
    for (source, manual) in [("xterm_reply", false), ("direct_ui", true)] {
        let f = Fixture::new(None);
        let result = reply(f.send_args(serde_json::json!({
            "data": "\x03", "input_sequence": "0", "input_source": source,
            "raw_paste": true, "manual_cancel": manual,
        })));
        assert_eq!(result["code"], USER_WRITE_DOMAIN_BUSY_CODE);
        assert_eq!(result["quarantine"], true);
        assert!(f.sink.lock().is_empty());
    }
}

#[test]
fn raw_paste_literal_end_cannot_disarm_interrupted_paste_recovery() {
    let f = Fixture::new(None);
    assert_eq!(code(f.send("0", "\x1b[200~", false)), "written");
    assert_eq!(
        code(f.send_args(serde_json::json!({
            "data": "\x1b[201~", "input_sequence": "1",
            "input_source": "direct_ui", "raw_paste": true,
        }))),
        "written"
    );
    f.domain.quarantine_user_input();
    assert_eq!(
        code(f.send_args(serde_json::json!({
            "data": "\x03", "input_sequence": "2", "input_source": "direct_ui",
            "raw_paste": true, "manual_cancel": true,
        }))),
        USER_WRITE_DOMAIN_BUSY_CODE
    );
    assert!(f.domain.is_quarantined());
    assert_eq!(code(f.send("3", "\x03", true)), "written");
    assert_eq!(&*f.sink.lock(), b"\x1b[200~\x1b[201~\x1b[201~\x03");
}

#[test]
fn only_standalone_manual_cancel_can_close_quarantined_paste() {
    let f = Fixture::new(None);
    assert_eq!(code(f.send("0", "\x1b[200~", false)), "written");
    f.domain.quarantine_user_input();
    for (sequence, data, manual) in [
        ("1", "\x03", false),
        ("2", "\x1b[201~\x03", true),
        ("3", "\r", true),
    ] {
        assert_eq!(
            code(f.send(sequence, data, manual)),
            USER_WRITE_DOMAIN_BUSY_CODE
        );
    }
    assert_eq!(&*f.sink.lock(), b"\x1b[200~");
    assert!(f.domain.acquire().is_err(), "自动写路径不能解封残留粘贴");
    assert_eq!(code(f.send("4", "\x03", true)), "written");
    assert_eq!(&*f.sink.lock(), b"\x1b[200~\x1b[201~\x03");
}

#[test]
fn manual_input_retires_peer_waiting_ticket_before_identical_menu_returns() {
    use kaya_core::remote::peer_agent_access::{waiting_tickets, INVALID_TICKET};

    let f = Fixture::new(None);
    let token = {
        let mut tickets = waiting_tickets().lock().unwrap_or_else(|p| p.into_inner());
        tickets.observe(
            "fixture-tab",
            "codex",
            Some(&f.identity),
            Some(("same menu", vec![])),
        );
        tickets
            .projection("fixture-tab", "codex", &f.identity)
            .unwrap()
            .token
            .clone()
    };
    assert_eq!(code(f.send("0", "1", false)), "written");
    let mut tickets = waiting_tickets().lock().unwrap_or_else(|p| p.into_inner());
    // watcher 没见到中间的 resolved；同一个菜单再次出现也不能复用旧票。
    tickets.observe(
        "fixture-tab",
        "codex",
        Some(&f.identity),
        Some(("same menu", vec![])),
    );
    assert_eq!(
        tickets.consume("fixture-tab", "codex", &f.identity, &token, "same menu"),
        Err(INVALID_TICKET)
    );
    assert_eq!(*f.sink.lock(), b"1");
}

#[test]
fn synchronous_receipt_numbers_before_slow_probe_and_channel_waits_for_real_write() {
    let target = Arc::new(Mutex::new(None));
    let source = target.clone();
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let release = Mutex::new(release_rx);
    let first = AtomicBool::new(true);
    let f = Fixture::new(Some(Arc::new(move |sequence| {
        if sequence == 0 && first.swap(false, Ordering::SeqCst) {
            started_tx.send(()).unwrap();
            release.lock().recv_timeout(Duration::from_secs(2)).unwrap();
        }
        source.lock().clone()
    })));
    *target.lock() = Some(f.identity.clone());
    let first = f.send("0", "a", false);
    started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    let second = f.send("1", "b", false);
    assert_eq!(f.domain.input_high_water(), Some(1)); // registration completed synchronously
    assert!(first.try_recv().is_err());
    assert!(second.try_recv().is_err());
    assert!(f.sink.lock().is_empty());
    release_tx.send(()).unwrap();
    assert_eq!(code(first), "written");
    assert_eq!(code(second), "written");
    assert_eq!(&*f.sink.lock(), b"ab");
}

#[test]
fn receipt_target_survives_slow_probe_and_domain_wait_without_rebinding() {
    for change_before_first_probe in [true, false] {
        let target = Arc::new(Mutex::new(None));
        let source = target.clone();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let release = Mutex::new(release_rx);
        let first = AtomicBool::new(true);
        let f = Fixture::new(Some(Arc::new(move |_| {
            if first.swap(false, Ordering::SeqCst) {
                let initial = source.lock().clone();
                started_tx.send(()).unwrap();
                release.lock().recv_timeout(Duration::from_secs(2)).unwrap();
                if !change_before_first_probe {
                    return initial;
                }
            }
            source.lock().clone()
        })));
        *target.lock() = Some(f.identity.clone());
        let lease = f.domain.acquire().unwrap();
        let result = f.send("0", "old-intent\r", false);
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        *target.lock() = Some("replacement:instance".into());
        release_tx.send(()).unwrap();
        drop(lease);
        assert_eq!(code(result), USER_WRITE_DOMAIN_BUSY_CODE);
        assert!(f.sink.lock().is_empty());
    }
}

#[test]
fn confirmed_foreground_change_before_write_does_not_quarantine_later_input() {
    let target = Arc::new(Mutex::new(None));
    let source = target.clone();
    let f = Fixture::new(Some(Arc::new(move |_| source.lock().clone())));
    *target.lock() = Some("replacement:instance".into());

    // 干净拒绝的 wire 形状:同一个 busy code,但明确未隔离 ——
    // 前端据此显示「可直接重试」而不是「必须按 Ctrl+C」。
    let clean = reply(f.send("0", "old-intent", false));
    assert_eq!(clean["code"].as_str().unwrap(), USER_WRITE_DOMAIN_BUSY_CODE);
    assert_eq!(clean["quarantine"], serde_json::json!(false));
    assert!(f.sink.lock().is_empty());

    *target.lock() = Some(f.identity.clone());
    assert_eq!(code(f.send("1", "new-input", false)), "written");
    assert_eq!(&*f.sink.lock(), b"new-input");
}

#[test]
fn foreground_change_after_domain_acquisition_does_not_quarantine_later_input() {
    let target = Arc::new(Mutex::new(None));
    let source = target.clone();
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let release = Mutex::new(release_rx);
    let first = AtomicBool::new(true);
    let f = Fixture::new(Some(Arc::new(move |_| {
        if first.swap(false, Ordering::SeqCst) {
            let initial = source.lock().clone();
            started_tx.send(()).unwrap();
            release.lock().recv_timeout(Duration::from_secs(2)).unwrap();
            return initial;
        }
        source.lock().clone()
    })));
    *target.lock() = Some(f.identity.clone());

    let lease = f.domain.acquire().unwrap();
    let old = f.send("0", "old-intent", false);
    started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    *target.lock() = Some("replacement:instance".into());
    release_tx.send(()).unwrap();
    drop(lease);
    assert_eq!(code(old), USER_WRITE_DOMAIN_BUSY_CODE);
    assert!(f.sink.lock().is_empty());

    *target.lock() = Some(f.identity.clone());
    assert_eq!(code(f.send("1", "new-input", false)), "written");
    assert_eq!(&*f.sink.lock(), b"new-input");
}

#[test]
fn unreadable_foreground_still_requires_manual_recovery() {
    let target = Arc::new(Mutex::new(None));
    let source = target.clone();
    let f = Fixture::new(Some(Arc::new(move |_| source.lock().clone())));

    // 身份不可得 = 保守隔离:wire 上的 quarantine 位为 true,前端据此
    // 显示「已隔离,需要独立手动 Ctrl+C」而不是「可直接重试」。
    let isolated = reply(f.send("0", "unknown-target", false));
    assert_eq!(
        isolated["code"].as_str().unwrap(),
        USER_WRITE_DOMAIN_BUSY_CODE
    );
    assert_eq!(isolated["quarantine"], serde_json::json!(true));
    assert!(f.sink.lock().is_empty());

    *target.lock() = Some(f.identity.clone());
    assert_eq!(
        code(f.send("1", "still-blocked", false)),
        USER_WRITE_DOMAIN_BUSY_CODE
    );
    assert_eq!(code(f.send("2", "\x03", true)), "written");
    assert_eq!(code(f.send("3", "z", false)), "written");
    assert_eq!(&*f.sink.lock(), b"\x03z");
}

/// `require_shell_idle=true` + 零字节 + 前台换实例:分类顺序保证
/// **idle 优先**,因此走保守隔离而不是「干净拒绝」—— 零字节也不得
/// 绕过隔离围栏(没有正向 idle 证据时不给后续输入放行)。
#[test]
fn idle_requirement_wins_over_zero_byte_instance_change() {
    let target = Arc::new(Mutex::new(None));
    let source = target.clone();
    let probes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let probe_count = probes.clone();
    let f = Fixture::new(Some(Arc::new(move |_| {
        probe_count.fetch_add(1, Ordering::SeqCst);
        source.lock().clone()
    })));
    *target.lock() = Some("replacement:instance".into());
    // 夹具的前台进程是 /bin/cat(不是 shell),require_shell_idle 恒为
    // false —— 与「换实例」同时成立,正好锁住 idle 优先级。
    assert_eq!(
        code(f.send_with("0", "", false, true)),
        USER_WRITE_DOMAIN_BUSY_CODE
    );
    assert_eq!(
        probes.load(Ordering::SeqCst),
        0,
        "非 idle 时不得读取前台身份(否则会把不稳定采样当成换实例)"
    );
    assert!(f.sink.lock().is_empty(), "零字节拒绝也不得写入");
    // 外层分类(见 `classify_dispatch_outcome`):Busy 必须隔离域。
    assert!(
        f.domain.acquire().is_err(),
        "Busy(非 idle)拒绝后写域必须隔离"
    );

    // 拒绝已隔离:后续普通输入仍被拒,只有独立人工 Ctrl+C 能恢复。
    assert_eq!(
        code(f.send("1", "still-blocked", false)),
        USER_WRITE_DOMAIN_BUSY_CODE
    );
    *target.lock() = Some(f.identity.clone());
    assert_eq!(
        code(f.send("2", "bound-with-idle-requirement", false)),
        USER_WRITE_DOMAIN_BUSY_CODE,
        "隔离解除前即便身份恢复也不放行"
    );
    assert_eq!(code(f.send("3", "\x03", true)), "written");
    assert_eq!(code(f.send("4", "z", false)), "written");
    assert_eq!(&*f.sink.lock(), b"\x03z");
}

#[test]
fn clean_rejection_never_clears_an_existing_quarantine() {
    let target = Arc::new(Mutex::new(None));
    let source = target.clone();
    let f = Fixture::new(Some(Arc::new(move |_| source.lock().clone())));
    f.domain.quarantine_user_input();
    *target.lock() = Some("replacement:instance".into());

    // 2026-11-16(#187 review I1):人工 Ctrl+C recovery 票 + 前台换实例 =
    // 干净拒绝(零写入、不清隔离),但域**此前**已被隔离 —— 回包必须如实
    // 报 `true`;报 false 会让文案让用户「直接重试」,而输入仍被拒绝。
    let clean = reply(f.send("0", "\x03", true));
    assert_eq!(clean["code"].as_str().unwrap(), USER_WRITE_DOMAIN_BUSY_CODE);
    assert_eq!(clean["quarantine"], serde_json::json!(true));
    assert!(f.sink.lock().is_empty());
    assert!(f.domain.is_quarantined(), "干净拒绝不得清除既有隔离");

    *target.lock() = Some(f.identity.clone());
    assert_eq!(
        code(f.send("1", "still-blocked", false)),
        USER_WRITE_DOMAIN_BUSY_CODE
    );
    assert_eq!(code(f.send("2", "\x03", true)), "written");
    assert_eq!(code(f.send("3", "z", false)), "written");
    assert_eq!(&*f.sink.lock(), b"\x03z");
}

/// 2026-11-16(#187 review):`session_disconnected` 不是恢复路径判决 ——
/// 即使手上有域(会话条目还在、只是 `alive` 已置 false),回包也不得携带
/// `quarantine`。AGENTS.md 的口径是「成功 / `session_disconnected` /
/// 无判决点都不上 wire」,前端对该码也不使用此位。
#[test]
fn disconnected_reply_never_carries_the_isolation_flag_even_with_a_domain() {
    let f = Fixture::new(None);
    f.app.state::<PtyState>().sessions.lock()[0]
        .session
        .alive
        .store(false, Ordering::SeqCst);
    let value = reply(f.send("0", "x", false));
    assert_eq!(value["code"].as_str().unwrap(), "session_disconnected");
    assert!(
        value.get("quarantine").is_none(),
        "session_disconnected 回包不携带恢复位(有域也一样)"
    );
    assert!(f.sink.lock().is_empty());
}

/// 2026-11-16(#187 review I2):`quarantine` 是**失败恢复位** —— 成功回包
/// 不得序列化它(旧前端即便误读也不会把「written」当成隔离态判断依据)。
#[test]
fn written_reply_never_serializes_the_optional_isolation_flag() {
    let f = Fixture::new(None);
    let value = reply(f.send("0", "ok", false));
    assert_eq!(value["code"].as_str().unwrap(), "written");
    assert!(
        value.get("quarantine").is_none(),
        "成功回包不携带失败恢复位"
    );
    assert_eq!(&*f.sink.lock(), b"ok");
}

#[test]
fn receipt_rejects_closed_pane_or_replaced_domain_after_slow_probe() {
    for (close, recovery) in [(false, false), (true, false), (false, true), (true, true)] {
        let target = Arc::new(Mutex::new(None));
        let source = target.clone();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let release = Mutex::new(release_rx);
        let first = AtomicBool::new(true);
        let f = Fixture::new(Some(Arc::new(move |sequence| {
            if sequence == u64::from(recovery) && first.swap(false, Ordering::SeqCst) {
                started_tx.send(()).unwrap();
                release.lock().recv_timeout(Duration::from_secs(2)).unwrap();
            }
            source.lock().clone()
        })));
        *target.lock() = Some(f.identity.clone());
        if recovery {
            assert_eq!(code(f.send("0", "\x1b[200~", false)), "written");
            f.domain.quarantine_user_input();
        }
        // 隔离时普通lease不能进入；恢复票自己仍须等待持域后复验。
        let lease = (!recovery).then(|| f.domain.acquire().unwrap());
        let result = if recovery {
            f.send("1", "\x03", true)
        } else {
            f.send("0", "old-intent\r", false)
        };
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        {
            let state = f.app.state::<PtyState>();
            let sessions = state.sessions.lock();
            if close {
                sessions[0].session.alive.store(false, Ordering::SeqCst);
            } else {
                let mut replacement = make_writer_entry(&sessions[0]).unwrap();
                replacement.domain = kaya_core::pty::PaneWriteDomain::new();
                state
                    .terminal_writers
                    .insert("fixture-tab".into(), replacement);
            }
        }
        release_tx.send(()).unwrap();
        drop(lease);
        assert_eq!(code(result), USER_WRITE_DOMAIN_BUSY_CODE);
        assert_eq!(
            &*f.sink.lock(),
            if recovery { &b"\x1b[200~"[..] } else { &[] }
        );
    }
}

#[test]
fn real_receipt_gap_oversize_replay_and_manual_recovery_keep_partial_input_safe() {
    let f = Fixture::new(None);
    assert_eq!(code(f.send("0", "ec", false)), "written");
    assert_eq!(code(f.send("2", "ho", false)), USER_WRITE_DOMAIN_BUSY_CODE);
    assert_eq!(code(f.send("1", "\r", false)), USER_WRITE_DOMAIN_BUSY_CODE);
    assert_eq!(code(f.send("2", "\x03", true)), USER_WRITE_DOMAIN_BUSY_CODE);
    assert_eq!(code(f.send("3", "\x03", true)), "written");
    assert_eq!(
        code(f.send("4", &"x".repeat(MAX_WRITE_BYTES + 1), false)),
        USER_WRITE_DOMAIN_BUSY_CODE
    );
    assert_eq!(code(f.send("5", "\r", false)), USER_WRITE_DOMAIN_BUSY_CODE);
    assert_eq!(code(f.send("6", "\x03", true)), "written");
    assert_eq!(code(f.send("7", "ok\r", false)), "written");
    assert_eq!(&*f.sink.lock(), b"ec\x03\x03ok\r");
}

#[test]
fn real_ipc_accepts_sdk_channel_and_decimal_sequence_shape() {
    let f = Fixture::new(None);
    let view = tauri::WebviewWindowBuilder::new(&f.app, "main", Default::default())
        .build()
        .unwrap();
    let response = tauri::test::get_ipc_response(
        &view,
        tauri::webview::InvokeRequest {
            cmd: "write_to_shell".into(),
            callback: tauri::ipc::CallbackFn(0),
            error: tauri::ipc::CallbackFn(1),
            url: "tauri://localhost".parse().unwrap(),
            headers: Default::default(),
            invoke_key: tauri::test::INVOKE_KEY.into(),
            body: tauri::ipc::InvokeBody::Json(
                serde_json::json!({"args":{"session_id":"missing", "data":"", "input_sequence":"0"},"completion":"__CHANNEL__:42"}),
            ),
        },
    );
    assert!(
        response.is_ok(),
        "synchronous acknowledgement is valid, delivery comes via Channel"
    );
}

/// macOS 真实 shell 夹具(2026-11-28,`ls -lt | less` 死组长回归):
/// 与 `Fixture` 同形状,但 spawn `zsh -f -l` 并保留**真实** master writer
/// (不用 Recorder),`write_to_shell` 的字节真实到达前台进程组。输出由
/// 后台线程持续排干 —— tty 缓冲写满后 zsh/less 会阻塞。
#[cfg(target_os = "macos")]
struct LiveShellFixture {
    app: tauri::App<tauri::test::MockRuntime>,
    domain: Arc<kaya_core::pty::PaneWriteDomain>,
    fd: kaya_core::pty::FgDetectFd,
    shell_pid: i32,
    /// drain 线程保留的有界输出尾部(最多约 4 KiB),只供就绪条件判定
    /// (如 less 首屏绘制);不输出、不记录终端正文。
    output_tail: Arc<Mutex<Vec<u8>>>,
    _home: tempfile::TempDir,
}

#[cfg(target_os = "macos")]
impl LiveShellFixture {
    fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        for i in 0..3 {
            std::fs::write(home.path().join(format!("file-{i}.txt")), b"x\n").unwrap();
        }
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        let mut command = portable_pty::CommandBuilder::new("/bin/zsh");
        command.args(["-f", "-l"]);
        command.env_clear();
        command.env("HOME", home.path());
        command.env("TERM", "xterm-256color");
        command.env("LESS", "");
        command.env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin");
        command.cwd(home.path());
        let child = pair.slave.spawn_command(command).unwrap();
        drop(pair.slave);
        let writer = pair.master.take_writer().unwrap();
        let mut reader = pair.master.try_clone_reader().unwrap();
        let output_tail = Arc::new(Mutex::new(Vec::new()));
        let drain_tail = output_tail.clone();
        std::thread::spawn(move || {
            const TAIL_KEEP: usize = 4096;
            let mut buf = [0u8; 8192];
            loop {
                match std::io::Read::read(&mut reader, &mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        // 就绪判定的 needle 可能横跨两次 read,必须累积
                        // 真实读到的字节后只保留有界尾部,不能按单次
                        // read 判定。
                        let mut tail = drain_tail.lock();
                        tail.extend_from_slice(&buf[..n]);
                        if tail.len() > TAIL_KEEP {
                            let cut = tail.len() - TAIL_KEEP;
                            tail.drain(..cut);
                        }
                    }
                }
            }
        });
        let domain = kaya_core::pty::PaneWriteDomain::new();
        let shell_pid = child.process_id().unwrap() as i32;
        let entry = PtyEntry {
            launch: None,
            agy_display: Default::default(),
            session: PtySession {
                id: "fixture-session".into(),
                master: pair.master,
                writer: Arc::new(Mutex::new(writer)),
                alive: Arc::new(AtomicBool::new(true)),
            },
            tab_id: Some("fixture-tab".into()),
            scrollback_enabled: Arc::new(AtomicBool::new(false)),
            child: Mutex::new(Some(child)),
            zdotdir: Mutex::new(None),
            domain: domain.clone(),
            hosted_shell_pid: None,
            hosted_pane_id: None,
            #[cfg(unix)]
            hosted_fg_fd: None,
        };
        let writer_entry = make_writer_entry(&entry).unwrap();
        let fd = kaya_core::pty::dup_master_fd(&*entry.session.master).unwrap();
        let state = PtyState::default();
        state
            .terminal_writers
            .insert("fixture-tab".into(), writer_entry);
        state.sessions.lock().push(entry);
        let app = tauri::test::mock_builder()
            .manage(state)
            .invoke_handler(tauri::generate_handler![write_to_shell])
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        Self {
            app,
            domain,
            fd,
            shell_pid,
            output_tail,
            _home: home,
        }
    }

    fn send(
        &self,
        sequence: &str,
        data: &str,
        manual_cancel: bool,
    ) -> std::sync::mpsc::Receiver<serde_json::Value> {
        self.send_args(serde_json::json!({
            "data": data,
            "input_sequence": sequence,
            "manual_cancel": manual_cancel,
            "require_shell_idle": false,
        }))
    }

    fn send_args(
        &self,
        mut args: serde_json::Value,
    ) -> std::sync::mpsc::Receiver<serde_json::Value> {
        args["session_id"] = "fixture-session".into();
        let (tx, rx) = std::sync::mpsc::channel();
        let completion = tauri::ipc::Channel::new(move |body| {
            let tauri::ipc::InvokeResponseBody::Json(body) = body else {
                panic!("fixed JSON reply required")
            };
            tx.send(serde_json::from_str(&body).unwrap()).unwrap();
            Ok(())
        });
        write_to_shell(
            self.app.state(),
            serde_json::from_value(args).unwrap(),
            completion,
        );
        rx
    }

    fn foreground_pgid(&self) -> i32 {
        nix::unistd::tcgetpgrp(self.fd.as_fd())
            .map(|pid| pid.as_raw())
            .unwrap_or(-1)
    }

    /// 执行精确的 `ls -lt | less` 并条件轮询到「组长已退出且被回收、
    /// 组内仍有存活成员」的死组长状态;不靠固定 sleep 判断就绪。
    fn wait_for_dead_leader(&self) -> i32 {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let pgid = self.foreground_pgid();
            if pgid > 0 && pgid != self.shell_pid && process_gone(pgid) && group_alive(pgid) {
                return pgid;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "死组长 less 状态未就绪: pgid={pgid} shell={}",
                self.shell_pid
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// 条件等待 less 完成首屏绘制:输出尾部出现目录列表内容 `file-0`。
    /// GNU less 在 main() 里、首次绘制之前安装全部信号 handler,且 less
    /// 终身保持 ISIG(\x03 始终经 SIGINT 由 handler 捕获),因此「已绘制」
    /// 是「人工 Ctrl+C 不会杀死 less」的可靠就绪证据;termios 的 ISIG 位
    /// 在 less 运行期间不变,不能用作判据。不靠固定 sleep。
    fn wait_for_less_painted(&self) {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let painted = {
                let tail = self.output_tail.lock();
                tail.windows(b"file-0".len()).any(|w| w == b"file-0")
            };
            if painted {
                return;
            }
            assert!(std::time::Instant::now() < deadline, "less 首屏绘制未就绪");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn wait_for_shell_foreground(&self) {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            if self.foreground_pgid() == self.shell_pid {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "less 退出后原 shell 未回到前台"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

#[cfg(target_os = "macos")]
impl Drop for LiveShellFixture {
    fn drop(&mut self) {
        for entry in self.app.state::<PtyState>().sessions.lock().iter_mut() {
            entry.session.alive.store(false, Ordering::SeqCst);
            if let Some(mut child) = entry.child.lock().take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }
}

/// 进程是否确已退出(ESRCH);跨 UID 存活进程返回 EPERM,不算退出。
#[cfg(target_os = "macos")]
fn process_gone(pid: i32) -> bool {
    // SAFETY:signal 0 只做存在性探测,不发送实际信号。
    (unsafe { libc::kill(pid, 0) }) != 0
        && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

/// 进程组内是否仍有存活成员(负 pid = 进程组)。
#[cfg(target_os = "macos")]
fn group_alive(pgid: i32) -> bool {
    // SAFETY:signal 0 只做存在性探测,不发送实际信号。
    (unsafe { libc::kill(-pgid, 0) }) == 0
}

/// 2026-11-28 真实回归:`ls -lt | less` 的组长(ls)先退出,less 以另一
/// PID 留在同一前台进程组。修复前 q 被同一身份校验挡成
/// `write_domain_busy` + quarantine=true,终端看似卡死;修复后身份锚
/// 回退到组内最新存活成员,q 真实送达并退出 less。
#[cfg(target_os = "macos")]
#[test]
fn dead_group_leader_pipeline_accepts_quit_and_keeps_domain_open() {
    let f = LiveShellFixture::new();
    assert_eq!(code(f.send("0", "ls -lt | less\r", false)), "written");
    f.wait_for_dead_leader();
    let quit = reply(f.send("1", "q", false));
    assert_eq!(
        quit["code"].as_str().unwrap(),
        "written",
        "死组长场景下 q 必须真实写入 less"
    );
    assert!(quit.get("quarantine").is_none(), "成功回包不携带隔离位");
    assert!(!f.domain.is_quarantined(), "不得误隔离");
    // less 退出、原 shell 回前台 = q 真实送达的旁证。
    f.wait_for_shell_foreground();
    // 域保持健康:后续普通输入照常写入原 shell。
    assert_eq!(code(f.send("2", "echo ok\r", false)), "written");
}

/// 死组长 + 已隔离域:独立人工 Ctrl+C 仍须真实写入并解除隔离。
/// 隔离由超限写入经生产同一路径真实造成,不 mock 身份。
#[cfg(target_os = "macos")]
#[test]
fn dead_group_leader_manual_ctrl_c_clears_real_quarantine() {
    let f = LiveShellFixture::new();
    assert_eq!(code(f.send("0", "ls -lt | less\r", false)), "written");
    f.wait_for_dead_leader();
    // \x03 在 ISIG 下是 SIGINT:必须等 less 装好 handler(首屏绘制),
    // 否则高负载下 Ctrl+C 会杀死未就绪的 less,后续 q 落入「前台组空、
    // zsh 未收回」的身份未知窗口被 fail-closed 拒绝 —— 那是生产正确
    // 行为,不是本用例要验的恢复路径。
    f.wait_for_less_painted();
    // 真实隔离:超限写入被拒绝并隔离域(生产同一裁决路径)。
    let oversize = "x".repeat(MAX_WRITE_BYTES + 1);
    let rejected = reply(f.send("1", &oversize, false));
    assert_eq!(
        rejected["code"].as_str().unwrap(),
        USER_WRITE_DOMAIN_BUSY_CODE
    );
    assert_eq!(rejected["quarantine"], serde_json::json!(true));
    assert!(f.domain.is_quarantined());
    // 域已隔离 + 死组长:独立人工 Ctrl+C 仍须写入并解除隔离。
    let cancel = f.send_args(serde_json::json!({
        "data": "\u{03}",
        "input_sequence": "2",
        "input_source": "direct_ui",
        "manual_cancel": true,
    }));
    assert_eq!(
        code(cancel),
        "written",
        "死组长场景下独立人工 Ctrl+C 不得被同一身份校验挡死"
    );
    assert!(!f.domain.is_quarantined(), "Ctrl+C 成功后必须解除隔离");
    // 解除后 less 仍可被 q 退出 —— 写入确实到达前台进程组。
    assert_eq!(code(f.send("3", "q", false)), "written");
    f.wait_for_shell_foreground();
}

#[test]
fn input_fd_missing_quarantines_domain_and_preserves_high_water() {
    let f = Fixture::new(None);
    assert_eq!(code(f.send("0", "ok", false)), INPUT_WRITTEN_CODE);
    assert_eq!(&*f.sink.lock(), b"ok");

    f.app
        .state::<PtyState>()
        .force_input_fd_missing
        .store(true, Ordering::SeqCst);
    let busy = reply(f.send("1", "blocked", false));
    assert_eq!(busy["code"], USER_WRITE_DOMAIN_BUSY_CODE);
    assert_eq!(busy["quarantine"], serde_json::json!(true));
    assert_eq!(busy["high_water"], serde_json::json!("0"));
    assert!(f.domain.is_quarantined());
    assert_eq!(&*f.sink.lock(), b"ok");
}

#[test]
fn missing_session_on_normal_user_input_returns_disconnected_without_quarantine() {
    let f = Fixture::new(None);
    let disconnected = reply(f.send_args(serde_json::json!({
        "session_id": "nonexistent-session",
        "data": "typed",
        "input_sequence": "0",
        "manual_cancel": false,
    })));
    assert_eq!(disconnected["code"], SESSION_DISCONNECTED_CODE);
    assert_eq!(disconnected["high_water"], serde_json::Value::Null);
    assert!(disconnected.get("quarantine").is_none());
    assert!(!f.domain.is_quarantined());
    assert!(f.sink.lock().is_empty());
}

#[test]
fn require_shell_idle_rejects_unbound_agy_resume_even_with_override() {
    let f = Fixture::new(None);
    let mut catalog = kaya_core::agents::catalog::load_catalog_from(None);
    catalog
        .agents
        .iter_mut()
        .find(|entry| entry.id == kaya_core::agents::catalog::ANTIGRAVITY_CLI_ID)
        .unwrap()
        .extra_commands = vec!["my-agy".into()];
    // Fixture 里通过 send_args 直接验证未绑定 agy_resume_cwd 时 agy -c\r 的拦截路径。
    let r = reply(f.send_with("0", "agy -c\r", false, true));
    assert_eq!(r["code"], USER_WRITE_DOMAIN_BUSY_CODE);
    assert_eq!(r["quarantine"], serde_json::json!(false));
    assert!(!f.domain.is_quarantined());
    assert!(f.sink.lock().is_empty());

    // 直接校验 is_agy_resume_command_data 在覆盖与禁用两种 catalog 下均能识别默认与覆盖命令。
    assert!(is_agy_resume_command_data(
        "agy -c\r",
        Some(&catalog),
        Some("my-agy -c\r")
    ));
    assert!(is_agy_resume_command_data(
        "my-agy -c\r",
        Some(&catalog),
        Some("my-agy -c\r")
    ));
    assert!(is_agy_resume_command_data("agy -c\r", Some(&catalog), None));
    assert!(!is_agy_resume_command_data(
        "echo ok\r",
        Some(&catalog),
        Some("my-agy -c\r")
    ));
}
