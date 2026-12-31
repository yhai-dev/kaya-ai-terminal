#[cfg(unix)]
use crate::session::{HostSession, SpawnSpec};
#[cfg(target_os = "macos")]
use kaya_pty_protocol::AgyWireTurnStatus;
#[cfg(unix)]
use kaya_pty_protocol::{HostErrorCode, HostEvent, HostSessionId, PaneId};
#[cfg(unix)]
use parking_lot::Mutex;
#[cfg(unix)]
use std::os::fd::AsRawFd;
#[cfg(unix)]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(unix)]
use std::sync::Arc;
#[cfg(unix)]
use std::time::{Duration, Instant};

#[cfg(unix)]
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

#[cfg(unix)]
fn base_spec(pane: &str, hs: &str, cwd: &std::path::Path) -> SpawnSpec {
    SpawnSpec {
        pane_id: PaneId::parse(pane).unwrap(),
        host_session_id: HostSessionId::parse(hs).unwrap(),
        shell: "/bin/sh".into(),
        args: vec![],
        cwd: Some(cwd.to_string_lossy().into_owned()),
        env: vec![("TERM".into(), "xterm-256color".into())],
        zdotdir_path: None,
        cols: 80,
        rows: 24,
        scrollback_enabled: true,
        scrollback_cap_bytes: None,
    }
}

#[cfg(unix)]
#[test]
fn host_session_end_to_end_alt_screen_osc7501_winch_fence_and_close_reap() {
    let tmp = tempfile::tempdir().unwrap();
    let term_dir = tmp.path().join("terminal");
    let zdot = tmp.path().join("zdot-live");
    std::fs::create_dir_all(&zdot).unwrap();
    std::fs::write(zdot.join(".zshrc"), b"# dummy\n").unwrap();

    let mut spec = base_spec("pane-live-1", "hs-live-1", tmp.path());
    spec.zdotdir_path = Some(zdot.clone());
    let exited_count = Arc::new(Mutex::new(0usize));
    let exited_cb = Arc::clone(&exited_count);
    let session = HostSession::spawn(
        spec,
        term_dir.clone(),
        Arc::new(move |ev| {
            if matches!(ev, HostEvent::SessionExited { .. }) {
                *exited_cb.lock() += 1;
            }
            true
        }),
    )
    .unwrap();

    let dup_fd = session.dup_master_fd().unwrap();
    assert!(unsafe { libc::tcgetpgrp(dup_fd.as_raw_fd()) } > 0);

    // Disable TTY echo and install real SIGWINCH trap (split literals to avoid echo false-matches)
    session
        .write_input(
            b"stty -echo; trap 'printf WINCH_%s FIRED' WINCH; printf 'ECHO_%s\\r\\n' 'OFF'\r",
        )
        .unwrap();
    assert!(wait_until(Duration::from_secs(5), || {
        session.backend_seed().screen_text.contains("ECHO_OFF")
    }));

    // Emit OSC 7501 + alt screen + bracketed paste while detached (split "7501" so input echo can never false-match)
    session
        .write_input(
            b"printf 'PRE_SB\\r\\n\\033]%s%s;state=working\\007\\033[?1049h\\033[?2004hALT_SCREEN_MARKER' '75' '01'\r",
        )
        .unwrap();
    assert!(wait_until(Duration::from_secs(5), || {
        session
            .backend_seed()
            .screen_text
            .contains("ALT_SCREEN_MARKER")
    }));

    // OSC 7501 parsed and stripped before scrollback; fence settles even & flushed == enqueued
    #[cfg(target_os = "macos")]
    {
        let seed = session.backend_seed();
        assert_eq!(
            seed.agy_status.as_ref().and_then(|s| s.status),
            Some(AgyWireTurnStatus::Working)
        );
    }
    assert!(wait_until(Duration::from_secs(2), || {
        session.query_scrollback_fence().is_ok_and(|f| {
            f.reader_busy_seq.is_multiple_of(2) && f.flushed_bytes == f.enqueued_bytes
        })
    }));
    let log_bytes = std::fs::read(term_dir.join("pane-live-1.log")).unwrap();
    assert!(!log_bytes.windows(5).any(|w| w == b"7501;"));

    // Attach UI at same size -> size_changed == false & zero SIGWINCH delivered to shell
    type ChunkLog = Arc<Mutex<Vec<(u64, Vec<u8>)>>>;
    let live_chunks: ChunkLog = Arc::new(Mutex::new(Vec::new()));
    let live_cb = Arc::clone(&live_chunks);
    let (ui_id, snap) = session
        .attach_ui(
            80,
            24,
            Arc::new(move |ev| {
                if let HostEvent::OutputChunk { host_seq, data, .. } = ev {
                    live_cb.lock().push((host_seq, data));
                }
                true
            }),
        )
        .unwrap();
    assert!(!snap.size_changed);
    #[cfg(target_os = "macos")]
    assert_eq!(
        snap.agy_status.as_ref().and_then(|s| s.status),
        Some(AgyWireTurnStatus::Working)
    );
    assert!(session.summary().has_alt_screen);

    let mut fresh = vt100::Parser::new(24, 80, 1000);
    fresh.process(&snap.primary_scrollback_tail);
    fresh.process(&snap.vt_state_snapshot);
    assert!(fresh.screen().alternate_screen());
    assert!(fresh.screen().bracketed_paste());
    assert!(fresh.screen().contents().contains("ALT_SCREEN_MARKER"));

    // Confirm zero WINCH fired after same-size attach
    let baseline = session
        .query_scrollback_fence()
        .unwrap()
        .offset
        .monotonic_written;
    session.write_input(b"printf 'AFTER_ATTACH'\r").unwrap();
    assert!(wait_until(Duration::from_secs(5), || {
        live_chunks
            .lock()
            .iter()
            .any(|(_, d)| d.windows(12).any(|w| w == b"AFTER_ATTACH"))
    }));
    assert!(!session.backend_seed().screen_text.contains("WINCH_FIRED"));
    for (seq, _) in live_chunks.lock().iter() {
        assert!(*seq > snap.snapshot_seq);
    }
    let range = session.read_scrollback_range(baseline, 4096).unwrap();
    assert!(range.data.windows(12).any(|w| w == b"AFTER_ATTACH"));

    // Changed-size attach_ui fires real SIGWINCH and updates summary
    let (ui_id2, snap2) = session.attach_ui(100, 30, Arc::new(|_| true)).unwrap();
    assert!(snap2.size_changed);
    assert_eq!((session.summary().cols, session.summary().rows), (100, 30));
    assert!(wait_until(Duration::from_secs(3), || {
        session.backend_seed().screen_text.contains("WINCH_FIRED")
    }));
    session.detach_ui(ui_id);
    session.detach_ui(ui_id2);

    // Sink returning false auto-detaches UI while child keeps draining non-blocking
    let fired_once = Arc::new(AtomicBool::new(false));
    let f_cb = Arc::clone(&fired_once);
    let _ = session
        .attach_ui(
            100,
            30,
            Arc::new(move |_| {
                f_cb.store(true, Ordering::SeqCst);
                false
            }),
        )
        .unwrap();
    session.write_input(b"printf 'SINK_FAIL_OK'\r").unwrap();
    assert!(wait_until(Duration::from_secs(3), || {
        fired_once.load(Ordering::SeqCst)
            && session.backend_seed().screen_text.contains("SINK_FAIL_OK")
    }));

    // Scrollback persistence toggle false -> true works cleanly
    session.set_scrollback_persistence(false);
    let before_off = session
        .query_scrollback_fence()
        .unwrap()
        .offset
        .monotonic_written;
    session.write_input(b"printf 'NO_SB_RECORD'\r").unwrap();
    assert!(wait_until(Duration::from_secs(5), || {
        session.backend_seed().screen_text.contains("NO_SB_RECORD")
    }));
    assert_eq!(
        session
            .query_scrollback_fence()
            .unwrap()
            .offset
            .monotonic_written,
        before_off
    );
    session.set_scrollback_persistence(true);

    // Detached >2.2 MiB pump does not block child
    session
        .write_input(b"printf '\\033[?1049l'; dd if=/dev/zero bs=65536 count=36 2>/dev/null | tr '\\0' 'Z'; printf '\\nDRAIN_DONE\\n'\r")
        .unwrap();
    assert!(wait_until(Duration::from_secs(10), || {
        session.backend_seed().screen_text.contains("DRAIN_DONE")
    }));

    // Failed scrollback append leaves enqueued_bytes > flushed_bytes (fail-closed) while VtState still updates
    session.delete_scrollback().unwrap();
    let log_path = term_dir.join("pane-live-1.log");
    assert!(!log_path.exists());
    std::fs::create_dir(&log_path).unwrap();
    session.write_input(b"printf 'APPEND_FAIL_LIVE'\r").unwrap();
    assert!(wait_until(Duration::from_secs(5), || {
        session
            .backend_seed()
            .screen_text
            .contains("APPEND_FAIL_LIVE")
    }));
    let bad_fence = session.query_scrollback_fence().unwrap();
    assert!(bad_fence.enqueued_bytes > bad_fence.flushed_bytes);
    std::fs::remove_dir(&log_path).unwrap();

    // Close & reap: idempotent, rejects subsequent ops including dup_master_fd & fence, cleans zdotdir
    session.close_and_reap(Duration::from_secs(2));
    session.close_and_reap(Duration::from_secs(1));
    assert!(!session.is_alive());
    assert!(!zdot.exists());
    assert_eq!(session.write_input(b"x"), Err(HostErrorCode::SessionClosed));
    assert_eq!(session.resize(80, 24), Err(HostErrorCode::SessionClosed));
    assert_eq!(
        session.query_scrollback_fence(),
        Err(HostErrorCode::SessionClosed)
    );
    assert_eq!(
        session.dup_master_fd().err(),
        Some(HostErrorCode::SessionClosed)
    );
    assert!(session.attach_ui(80, 24, Arc::new(|_| true)).is_err());
    assert!(wait_until(Duration::from_secs(3), || *exited_count.lock() == 1));
}

#[cfg(unix)]
#[test]
fn close_and_reap_kills_fg_pgroup_preserves_zdotdir_until_exit_and_blocks_log_resurrection() {
    let tmp = tempfile::tempdir().unwrap();
    let term_dir = tmp.path().join("terminal");
    let zdot = tmp.path().join("zdot-hup");
    std::fs::create_dir_all(&zdot).unwrap();
    let sentinel = tmp.path().join("zdot_alive_in_hup");
    let fg_pid_file = tmp.path().join("fg_child.pid");

    // Interactive sh: traps HUP (verifying zdotdir still exists during trap),
    // spawns a detached slave holder that writes after 250ms, and runs a separate-pgroup foreground sleeper
    // that claims the controlling TTY foreground pgroup via tcsetpgrp inside the PTY session.
    let script = format!(
        "trap 'sleep 0.1; [ -d \"{z}\" ] && touch \"{s}\"; exit 0' HUP; \
         (sleep 0.25; printf 'GHOST_WRITE\\n') </dev/null & \
         python3 -c 'import os,signal,time; signal.signal(signal.SIGTTOU,signal.SIG_IGN); os.setpgrp(); os.tcsetpgrp(0,os.getpid()); open(\"{p}\",\"w\").write(str(os.getpid())); time.sleep(30)' & \
         wait",
        z = zdot.display(),
        s = sentinel.display(),
        p = fg_pid_file.display()
    );
    let mut spec = base_spec("pane-reap", "hs-reap", tmp.path());
    spec.args = vec!["-c".into(), script];
    spec.zdotdir_path = Some(zdot.clone());

    let exited = Arc::new(AtomicBool::new(false));
    let ex_cb = Arc::clone(&exited);
    let session = HostSession::spawn(
        spec,
        term_dir.clone(),
        Arc::new(move |_| {
            ex_cb.store(true, Ordering::SeqCst);
            true
        }),
    )
    .unwrap();

    // Wait for separate-pgroup foreground child to become controlling TTY fg pgroup
    assert!(wait_until(Duration::from_secs(5), || {
        std::fs::read_to_string(&fg_pid_file)
            .ok()
            .and_then(|s| s.trim().parse::<i32>().ok())
            .is_some()
    }));
    let fg_pid: i32 = std::fs::read_to_string(&fg_pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let dup = session.dup_master_fd().unwrap();
    assert!(wait_until(Duration::from_secs(2), || {
        unsafe { libc::tcgetpgrp(dup.as_raw_fd()) == fg_pid }
    }));
    drop(dup);

    session.delete_scrollback().unwrap();
    let t0 = Instant::now();
    session.close_and_reap(Duration::from_secs(2));
    assert!(wait_until(Duration::from_secs(1), || exited.load(Ordering::SeqCst)));
    assert!(t0.elapsed() < Duration::from_secs(2));
    assert!(
        sentinel.exists(),
        "zdotdir must remain alive while shell runs HUP trap"
    );
    assert!(
        !zdot.exists(),
        "zdotdir must be deleted after reap finishes"
    );
    assert!(wait_until(Duration::from_secs(1), || {
        unsafe { libc::kill(fg_pid, 0) != 0 }
    }));

    // Wait past the detached slave holder's 250ms write and verify log file was NOT resurrected
    std::thread::sleep(Duration::from_millis(350));
    assert!(
        !term_dir.join("pane-reap.log").exists(),
        "closed session must not recreate deleted scrollback log"
    );
}

#[cfg(unix)]
#[test]
fn concurrent_resize_and_attach_ui_keep_pty_and_vt_dimensions_in_sync_and_atomic_handoff() {
    let tmp = tempfile::tempdir().unwrap();
    let term_dir = tmp.path().join("terminal");
    let mut spec = base_spec("pane-conc", "hs-conc", tmp.path());
    spec.args = vec![
        "-c".into(),
        "i=1; while [ $i -le 40 ]; do printf 'LINE_%02d\\r\\n' $i; i=$((i+1)); sleep 0.01; done; sleep 5".into(),
    ];
    let session = HostSession::spawn(spec, term_dir, Arc::new(|_| true)).unwrap();

    // Wait briefly so output is actively streaming when attach_ui runs
    std::thread::sleep(Duration::from_millis(80));
    let live = Arc::new(Mutex::new(Vec::<(u64, Vec<u8>)>::new()));
    let live_cb = Arc::clone(&live);
    let (_ui, snap) = session
        .attach_ui(
            80,
            24,
            Arc::new(move |ev| {
                if let HostEvent::OutputChunk { host_seq, data, .. } = ev {
                    live_cb.lock().push((host_seq, data));
                }
                true
            }),
        )
        .unwrap();

    assert!(wait_until(Duration::from_secs(5), || {
        session.backend_seed().screen_text.contains("LINE_40")
    }));
    let chunks = live.lock().clone();
    let mut prev = snap.snapshot_seq;
    for (seq, _) in &chunks {
        assert!(
            *seq > prev,
            "live chunks must be strictly monotonic > snapshot_seq"
        );
        prev = *seq;
    }
    let mut reconstructed = vt100::Parser::new(24, 80, 1000);
    reconstructed.process(&snap.primary_scrollback_tail);
    reconstructed.process(&snap.vt_state_snapshot);
    for (_, bytes) in &chunks {
        reconstructed.process(bytes);
    }
    assert!(reconstructed.screen().contents().contains("LINE_40"));

    // Race concurrent resizes and verify summary() matches OS TIOCGWINSZ exactly
    let s1 = Arc::clone(&session);
    let s2 = Arc::clone(&session);
    let t1 = std::thread::spawn(move || {
        for i in 0..20u16 {
            let _ = s1.resize(80 + (i % 5) * 4, 24 + (i % 4) * 2);
        }
    });
    let t2 = std::thread::spawn(move || {
        for i in 0..20u16 {
            let _ = s2.attach_ui(90 + (i % 5) * 3, 28 + (i % 3) * 2, Arc::new(|_| true));
        }
    });
    t1.join().unwrap();
    t2.join().unwrap();

    let fd = session.dup_master_fd().unwrap();
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    assert_eq!(
        unsafe { libc::ioctl(fd.as_raw_fd(), libc::TIOCGWINSZ, &mut ws) },
        0
    );
    let summary = session.summary();
    assert_eq!((summary.cols, summary.rows), (ws.ws_col, ws.ws_row));
    session.close_and_reap(Duration::from_secs(2));
}

#[cfg(unix)]
#[test]
fn spawn_failure_cleans_zdotdir_and_symlink_zdotdir_preserves_target_and_natural_exit() {
    let tmp = tempfile::tempdir().unwrap();
    let term_dir = tmp.path().join("terminal");

    // 1. Failed spawn cleans up owned zdotdir
    let zdot_fail = tmp.path().join("zdot-fail");
    std::fs::create_dir_all(&zdot_fail).unwrap();
    let mut bad = base_spec("pane-bad", "hs-bad", tmp.path());
    bad.shell = "/nonexistent/kaya-missing-shell".into();
    bad.zdotdir_path = Some(zdot_fail.clone());
    assert!(HostSession::spawn(bad, term_dir.clone(), Arc::new(|_| true)).is_err());
    assert!(!zdot_fail.exists(), "failed spawn must clean up zdotdir");

    // 2. Symlink zdotdir does NOT delete symlink target on natural exit
    let real_target = tmp.path().join("real-target");
    std::fs::create_dir_all(&real_target).unwrap();
    std::fs::write(real_target.join("keep.txt"), b"safe").unwrap();
    let sym_zdot = tmp.path().join("zdot-sym");
    std::os::unix::fs::symlink(&real_target, &sym_zdot).unwrap();

    let exit_code_seen = Arc::new(Mutex::new(None::<Option<i32>>));
    let cb = Arc::clone(&exit_code_seen);
    let mut nat = base_spec("pane-nat", "hs-nat", tmp.path());
    nat.args = vec!["-c".into(), "exit 7".into()];
    nat.scrollback_enabled = false;
    nat.zdotdir_path = Some(sym_zdot);
    let session = HostSession::spawn(
        nat,
        term_dir.clone(),
        Arc::new(move |ev| {
            if let HostEvent::SessionExited { exit_code, .. } = ev {
                *cb.lock() = Some(exit_code);
            }
            true
        }),
    )
    .unwrap();

    assert!(wait_until(Duration::from_secs(5), || !session.is_alive()));
    assert!(wait_until(Duration::from_secs(3), || {
        exit_code_seen.lock().is_some()
    }));
    assert_eq!(*exit_code_seen.lock(), Some(Some(7)));
    assert!(
        real_target.join("keep.txt").exists(),
        "symlink target must never be deleted"
    );
    session.close_and_reap(Duration::from_millis(200));
}

#[cfg(unix)]
#[test]
fn close_does_not_execute_uncommitted_prompt_unblocks_full_write_and_kills_hup_ignoring_fg() {
    let tmp = tempfile::tempdir().unwrap();
    let term_dir = tmp.path().join("terminal");

    // 1. Uncommitted prompt input must NOT be executed by close_and_reap (no \n\x04 on writer drop)
    let sentinel = tmp.path().join("must_not_run");
    let s1 = HostSession::spawn(
        base_spec("pane-nocommit", "hs-nocommit", tmp.path()),
        term_dir.clone(),
        Arc::new(|_| true),
    )
    .unwrap();
    s1.write_input(format!("touch \"{}\"", sentinel.display()).as_bytes())
        .unwrap();
    std::thread::sleep(Duration::from_millis(80));
    s1.close_and_reap(Duration::from_millis(300));
    std::thread::sleep(Duration::from_millis(120));
    assert!(
        !sentinel.exists(),
        "close_and_reap must never inject newline that executes uncommitted prompt text"
    );

    // 2. Blocked large write_input on full non-canonical PTY input queue unblocks immediately on close_and_reap
    let mut spec2 = base_spec("pane-fullq", "hs-fullq", tmp.path());
    spec2.args = vec![
        "-c".into(),
        "stty -icanon -echo; printf 'RAW_%s\\n' 'ON'; (trap '' HUP; sleep 5) & trap '' HUP; sleep 30".into(),
    ];
    let s2 = HostSession::spawn(spec2, term_dir.clone(), Arc::new(|_| true)).unwrap();
    assert!(wait_until(Duration::from_secs(3), || {
        s2.backend_seed().screen_text.contains("RAW_ON")
    }));
    let s2_w = Arc::clone(&s2);
    let writer_handle = std::thread::spawn(move || s2_w.write_input(&vec![b'x'; 128 * 1024]));
    std::thread::sleep(Duration::from_millis(80));
    let t0 = Instant::now();
    s2.close_and_reap(Duration::from_millis(150));
    let write_res = writer_handle.join().unwrap();
    assert!(
        t0.elapsed() < Duration::from_secs(1),
        "close_and_reap must not deadlock on full PTY input queue"
    );
    assert_eq!(write_res, Err(HostErrorCode::SessionClosed));

    // 3. Separate-pgroup foreground process ignoring SIGHUP is still killed via SIGKILL escalation
    let fg_pid_file = tmp.path().join("fg_nohup.pid");
    let mut spec3 = base_spec("pane-nohup-fg", "hs-nohup-fg", tmp.path());
    spec3.args = vec![
        "-c".into(),
        format!(
            "python3 -c 'import os,signal,time; signal.signal(signal.SIGTTOU,signal.SIG_IGN); \
             signal.signal(signal.SIGHUP,signal.SIG_IGN); os.setpgrp(); os.tcsetpgrp(1,os.getpid()); \
             open(\"{p}\",\"w\").write(str(os.getpid())); time.sleep(30)' & trap '' HUP; wait",
            p = fg_pid_file.display()
        ),
    ];
    let s3 = HostSession::spawn(spec3, term_dir, Arc::new(|_| true)).unwrap();
    assert!(wait_until(Duration::from_secs(5), || {
        std::fs::read_to_string(&fg_pid_file)
            .ok()
            .and_then(|s| s.trim().parse::<i32>().ok())
            .is_some()
    }));
    let fg_pid: i32 = std::fs::read_to_string(&fg_pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let dup = s3.dup_master_fd().unwrap();
    assert!(wait_until(Duration::from_secs(2), || {
        unsafe { libc::tcgetpgrp(dup.as_raw_fd()) == fg_pid }
    }));
    drop(dup);
    let t1 = Instant::now();
    s3.close_and_reap(Duration::from_millis(150));
    assert!(t1.elapsed() < Duration::from_secs(1));
    assert!(wait_until(Duration::from_secs(1), || {
        unsafe { libc::kill(fg_pid, 0) != 0 }
    }));
}

#[cfg(unix)]
#[test]
fn session_exited_ui_sink_can_query_session_without_deadlock_and_detached_agy_events_forward() {
    let tmp = tempfile::tempdir().unwrap();
    let term_dir = tmp.path().join("terminal");

    // 1. UI sink receiving SessionExited may call session.summary() & detach_ui() without deadlock
    let mut spec1 = base_spec("pane-sink-reent", "hs-sink-reent", tmp.path());
    spec1.args = vec!["-c".into(), "sleep 0.15; exit 3".into()];
    let s1 = HostSession::spawn(spec1, term_dir.clone(), Arc::new(|_| true)).unwrap();
    let s1_ref = Arc::clone(&s1);
    let sink_checked = Arc::new(AtomicBool::new(false));
    let sc_cb = Arc::clone(&sink_checked);
    let _ = s1
        .attach_ui(
            80,
            24,
            Arc::new(move |ev| {
                if matches!(ev, HostEvent::SessionExited { .. }) {
                    let sum = s1_ref.summary();
                    assert!(!sum.alive);
                    s1_ref.detach_ui(0);
                    sc_cb.store(true, Ordering::SeqCst);
                }
                true
            }),
        )
        .unwrap();
    assert!(wait_until(Duration::from_secs(3), || {
        sink_checked.load(Ordering::SeqCst)
    }));

    // 2. Detached & sink-failed OSC 7501 AgyQuery and AgyStatus forward to on_lifecycle
    let lifecycle_events: Arc<Mutex<Vec<HostEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let lc_cb = Arc::clone(&lifecycle_events);
    let s2 = HostSession::spawn(
        base_spec("pane-agy-lc", "hs-agy-lc", tmp.path()),
        term_dir.clone(),
        Arc::new(move |ev| {
            lc_cb.lock().push(ev);
            true
        }),
    )
    .unwrap();
    s2.write_input(b"stty -echo; printf 'READY_%s\\r\\n' '1'\r")
        .unwrap();
    assert!(wait_until(Duration::from_secs(5), || {
        s2.backend_seed().screen_text.contains("READY_1")
    }));

    // While detached (no UI sink), emit AgyQuery + AgyStatus (wire "blocked" -> Waiting)
    s2.write_input(b"printf '\\033]7501;?\\007\\033]7501;state=blocked\\007DETACHED_DONE'\r")
        .unwrap();
    assert!(wait_until(Duration::from_secs(5), || {
        s2.backend_seed().screen_text.contains("DETACHED_DONE")
    }));

    // Also attach a failing UI sink (returns false) and emit another AgyQuery + AgyStatus
    let _ = s2.attach_ui(80, 24, Arc::new(|_| false)).unwrap();
    s2.write_input(b"printf '\\033]7501;?\\007\\033]7501;state=done\\007SINKFAIL_DONE'\r")
        .unwrap();
    assert!(wait_until(Duration::from_secs(5), || {
        s2.backend_seed().screen_text.contains("SINKFAIL_DONE")
    }));

    #[cfg(target_os = "macos")]
    {
        let evs = lifecycle_events.lock();
        let queries = evs
            .iter()
            .filter(|e| matches!(e, HostEvent::AgyQuery { .. }))
            .count();
        let waiting = evs.iter().any(|e| {
            matches!(
                e,
                HostEvent::AgyStatus { status, .. }
                    if status.status == Some(AgyWireTurnStatus::Waiting)
            )
        });
        let done = evs.iter().any(|e| {
            matches!(
                e,
                HostEvent::AgyStatus { status, .. }
                    if status.status == Some(AgyWireTurnStatus::Done)
            )
        });
        assert!(
            queries >= 2,
            "detached & sink-failed AgyQuery must forward: {queries}"
        );
        assert!(
            waiting,
            "detached AgyStatus(Waiting) must forward to on_lifecycle"
        );
        assert!(
            done,
            "sink-failed AgyStatus(Done) must forward to on_lifecycle"
        );
    }
    s2.close_and_reap(Duration::from_secs(2));
}

#[cfg(unix)]
#[test]
fn close_and_reap_while_actively_streaming_delivers_hup_and_suppresses_ui_exited_event() {
    let tmp = tempfile::tempdir().unwrap();
    let term_dir = tmp.path().join("terminal");
    let hup_sentinel = tmp.path().join("stream_hup_ran");
    let mut spec = base_spec("pane-stream-hup", "hs-stream-hup", tmp.path());
    spec.args = vec![
        "-c".into(),
        format!(
            "trap 'touch \"{}\"; exit 0' HUP; while :; do printf 'STREAM_LINE\\n'; done",
            hup_sentinel.display()
        ),
    ];

    let lc_exited = Arc::new(Mutex::new(0usize));
    let lc_cb = Arc::clone(&lc_exited);
    let session = HostSession::spawn(
        spec,
        term_dir.clone(),
        Arc::new(move |ev| {
            if matches!(ev, HostEvent::SessionExited { .. }) {
                *lc_cb.lock() += 1;
            }
            true
        }),
    )
    .unwrap();

    let ui_exited = Arc::new(Mutex::new(0usize));
    let ui_cb = Arc::clone(&ui_exited);
    let _ = session
        .attach_ui(
            80,
            24,
            Arc::new(move |ev| {
                if matches!(ev, HostEvent::SessionExited { .. }) {
                    *ui_cb.lock() += 1;
                }
                true
            }),
        )
        .unwrap();

    // Ensure reader loop is actively ingesting streaming output when close_and_reap fires
    assert!(wait_until(Duration::from_secs(3), || {
        session.backend_seed().screen_text.contains("STREAM_LINE")
    }));

    let t0 = Instant::now();
    session.close_and_reap(Duration::from_millis(800));
    assert!(
        t0.elapsed() < Duration::from_secs(1),
        "explicit close_and_reap must not stall on 2s natural-exit reap"
    );
    assert!(
        hup_sentinel.exists(),
        "SIGHUP must be delivered to actively streaming shell during close_and_reap"
    );
    assert!(wait_until(Duration::from_secs(2), || *lc_exited.lock() == 1));
    assert_eq!(
        *ui_exited.lock(),
        0,
        "attached ui_sink must receive 0 SessionExited events on explicit close_and_reap"
    );
}

#[cfg(unix)]
#[test]
fn query_scrollback_fence_rejects_session_closed_between_teardown_and_lifecycle_removal() {
    use std::sync::Condvar;
    let tmp = tempfile::tempdir().unwrap();
    let term_dir = tmp.path().join("terminal");
    let gate = Arc::new((std::sync::Mutex::new((false, false)), Condvar::new()));
    let gate_cb = Arc::clone(&gate);

    // Block on_lifecycle right after teardown_locked sets alive=false and before HostServer
    // would remove host_session_id from by_id.
    let session = HostSession::spawn(
        SpawnSpec {
            pane_id: PaneId::parse("pane-fence-td").unwrap(),
            host_session_id: HostSessionId::parse("hs-fence-td").unwrap(),
            shell: "/bin/sh".into(),
            args: vec!["-c".into(), "exit 0".into()],
            cwd: None,
            env: vec![],
            zdotdir_path: None,
            cols: 80,
            rows: 24,
            scrollback_enabled: true,
            scrollback_cap_bytes: None,
        },
        term_dir.clone(),
        Arc::new(move |ev| {
            if matches!(ev, HostEvent::SessionExited { .. }) {
                let mut g = gate_cb.0.lock().unwrap();
                g.0 = true;
                gate_cb.1.notify_all();
                while !g.1 {
                    g = gate_cb.1.wait(g).unwrap();
                }
            }
            true
        }),
    )
    .unwrap();

    // Wait deterministically until teardown has flipped alive=false and entered on_lifecycle barrier
    {
        let mut g = gate.0.lock().unwrap();
        let dl = Instant::now() + Duration::from_secs(3);
        while !g.0 {
            let rem = dl.saturating_duration_since(Instant::now());
            assert!(!rem.is_zero(), "session never entered on_lifecycle barrier");
            g = gate.1.wait_timeout(g, rem).unwrap().0;
        }
    }
    assert!(!session.is_alive());
    assert_eq!(
        session.query_scrollback_fence(),
        Err(HostErrorCode::SessionClosed)
    );
    // Delayed delete on retained dead Arc<HostSession> after teardown released its file must
    // return SessionClosed and NEVER unlink a replacement session's log on the same path!
    let log_path = term_dir.join("pane-fence-td.log");
    let mut replacement =
        crate::scrollback::ScrollbackFile::open_with_cap(log_path.clone(), 4096).unwrap();
    replacement.append(b"REPLACEMENT_LOG_INTACT", true).unwrap();
    assert_eq!(
        session.delete_scrollback(),
        Err(HostErrorCode::SessionClosed)
    );
    assert!(std::fs::read_to_string(&log_path)
        .unwrap()
        .contains("REPLACEMENT_LOG_INTACT"));
    drop(replacement);
    // Release lifecycle barrier so reader thread exits cleanly
    {
        let mut g = gate.0.lock().unwrap();
        g.1 = true;
        gate.1.notify_all();
    }
}
