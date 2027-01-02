use crate::vt_state::{
    process_started_at, FgCandidate, VtState, DETACHED_RING_CAP_BYTES, MIN_COLS, MIN_ROWS,
};
use kaya_pty_protocol::{
    AgyWireTurnStatus, HostEvent, HostSessionId, Osc7501Event, ScrollbackOffset,
};
use std::sync::Arc;

fn collect_parser_scrollback_rows(parser: &mut vt100::Parser) -> Vec<String> {
    let cols = parser.screen().size().1;
    parser.screen_mut().set_scrollback(usize::MAX);
    let total = parser.screen().scrollback();
    let mut rows = Vec::with_capacity(total);
    for offset in (1..=total).rev() {
        parser.screen_mut().set_scrollback(offset);
        if let Some(row) = parser.screen().rows(0, cols).next() {
            rows.push(row);
        }
    }
    parser.screen_mut().set_scrollback(0);
    rows
}

#[test]
fn vt_state_primary_scrollback_survives_state_formatted_clear_and_resets_sgr() {
    let sid = HostSessionId::parse("hs-sb").unwrap();

    // Case 1: N < rows (only 3 scrollback rows in a 10-row terminal -> must NOT be wiped by \x1b[H\x1b[J)
    let mut vt_small = VtState::new(80, 10);
    let mut small_in = Vec::new();
    for i in 0..12 {
        small_in.extend_from_slice(format!("SMALL_{i:02}\r\n").as_bytes());
    }
    vt_small.ingest(&sid, small_in, vec![], ScrollbackOffset::default());
    let (_, snap_small) = vt_small.attach_ui(80, 10, Arc::new(|_| true));
    let mut fresh_small = vt100::Parser::new(10, 80, 1000);
    fresh_small.process(&snap_small.primary_scrollback_tail);
    fresh_small.process(&snap_small.vt_state_snapshot);
    let sb_small = collect_parser_scrollback_rows(&mut fresh_small);
    assert!(
        sb_small.iter().any(|r| r.contains("SMALL_02")),
        "N < rows latest scrollback row was wiped: {sb_small:?}"
    );
    assert!(fresh_small.screen().contents().contains("SMALL_11"));

    // Case 2: N >= rows with tight cap_bytes AND SGR color isolation across rows
    let mut vt = VtState::new(80, 5);
    let mut lines = Vec::new();
    for i in 0..15 {
        lines.extend_from_slice(format!("ROW_{i:02}\r\n").as_bytes());
    }
    // Colored scrollback line followed by plain scrollback line + viewport lines
    lines.extend_from_slice(b"\x1b[31;44mCOLORED_ROW\r\n");
    lines.extend_from_slice(b"\x1b[mPLAIN_AFTER_COLOR\r\n");
    for i in 17..22 {
        lines.extend_from_slice(format!("VIEW_{i:02}\r\n").as_bytes());
    }
    vt.ingest(&sid, lines, vec![], ScrollbackOffset::default());

    let cap = 75usize;
    let (_, snap) = vt.attach_ui_with_cap(80, 5, Arc::new(|_| true), cap);
    assert!(snap.primary_scrollback_tail.len() <= cap);
    let tail_str = String::from_utf8_lossy(&snap.primary_scrollback_tail);
    assert!(!tail_str.contains("ROW_00"), "oldest row must be dropped");

    let mut fresh = vt100::Parser::new(5, 80, 1000);
    fresh.process(&snap.primary_scrollback_tail);
    fresh.process(&snap.vt_state_snapshot);
    let sb = collect_parser_scrollback_rows(&mut fresh);
    assert!(
        sb.iter().any(|r| r.contains("PLAIN_AFTER_COLOR")),
        "newest scrollback row missing after state_formatted clear: {sb:?}"
    );
    assert!(fresh.screen().contents().contains("VIEW_21"));

    // Verify PLAIN_AFTER_COLOR row in fresh scrollback did NOT inherit red/blue SGR from COLORED_ROW
    fresh.screen_mut().set_scrollback(usize::MAX);
    let total = fresh.screen().scrollback();
    let mut checked_plain = false;
    for offset in 1..=total {
        fresh.screen_mut().set_scrollback(offset);
        if fresh
            .screen()
            .rows(0, 80)
            .next()
            .is_some_and(|r| r.contains("PLAIN_AFTER_COLOR"))
        {
            let cell = fresh.screen().cell(0, 0).unwrap();
            assert_eq!(cell.fgcolor(), vt100::Color::Default);
            assert_eq!(cell.bgcolor(), vt100::Color::Default);
            checked_plain = true;
            break;
        }
    }
    fresh.screen_mut().set_scrollback(0);
    assert!(
        checked_plain,
        "PLAIN_AFTER_COLOR row not found in scrollback"
    );
}

#[test]
fn vt_state_alt_screen_modes_osc7501_dual_state_and_single_attacher_takeover() {
    let sid = HostSessionId::parse("hs-vt-1").unwrap();
    let mut vt = VtState::new(80, 10);

    let cand = FgCandidate {
        pid: 77,
        started_at: 8888,
        exe: Some("/usr/local/bin/agy".into()),
    };
    let (slot, evs) = vt.ingest(
        &sid,
        b"\x1b[?1049h\x1b[?2004h\x1b[3;5HALT_SCREEN_BODY".to_vec(),
        vec![Osc7501Event::Status {
            candidate: cand.clone(),
            status: Some(AgyWireTurnStatus::Working),
        }],
        ScrollbackOffset::default(),
    );
    assert!(slot.is_none());
    assert!(evs.is_empty() || evs.len() == 1);
    assert!(vt.alternate_screen());

    let (ui1, snap) = vt.attach_ui(80, 10, Arc::new(|_| true));
    assert!(!snap.size_changed);
    assert!(snap.primary_scrollback_tail.is_empty());
    assert!(vt.detached_ring_bytes().is_empty());
    assert_eq!(snap.agy_status.as_ref().unwrap().owner_pid, 77);
    assert_eq!(
        snap.agy_status.as_ref().unwrap().status,
        Some(AgyWireTurnStatus::Working)
    );

    let mut fresh = vt100::Parser::new(10, 80, 1000);
    fresh.process(&snap.vt_state_snapshot);
    assert!(fresh.screen().alternate_screen());
    assert!(fresh.screen().bracketed_paste());
    assert!(fresh.screen().contents().contains("ALT_SCREEN_BODY"));

    let (live_slot, live_evs) = vt.ingest(
        &sid,
        b"LIVE_DELTA".to_vec(),
        vec![
            Osc7501Event::Status {
                candidate: cand.clone(),
                status: None,
            },
            Osc7501Event::Query { candidate: cand },
        ],
        ScrollbackOffset {
            monotonic_written: 10,
            file_start_offset: 0,
        },
    );
    assert_eq!(live_slot.unwrap().0, ui1);
    assert_eq!(live_evs.len(), 3);
    match &live_evs[0] {
        HostEvent::OutputChunk { host_seq, data, .. } => {
            assert!(*host_seq > snap.snapshot_seq);
            assert_eq!(data, b"LIVE_DELTA");
        }
        other => panic!("unexpected: {other:?}"),
    }
    assert!(matches!(
        &live_evs[1],
        HostEvent::AgyStatus { status, .. } if status.status.is_none()
    ));
    assert!(matches!(&live_evs[2], HostEvent::AgyQuery { .. }));
    assert_eq!(vt.agy_status_snapshot().unwrap().status, None);

    let (ui2, snap2) = vt.attach_ui(100, 30, Arc::new(|_| true));
    assert!(snap2.size_changed);
    vt.detach_ui(ui1);
    let (still_active, _) = vt.ingest(&sid, b"X".to_vec(), vec![], ScrollbackOffset::default());
    assert_eq!(still_active.unwrap().0, ui2);
    vt.detach_ui(ui2);
    assert!(vt.take_ui_sink().is_none());
}

#[test]
fn vt_state_recovers_cleanly_after_ingest_and_attach_panics() {
    let sid = HostSessionId::parse("hs-panic").unwrap();
    let mut vt = VtState::new(80, 12);
    vt.ingest(
        &sid,
        b"BEFORE\r\n".to_vec(),
        vec![],
        ScrollbackOffset::default(),
    );

    // Ingest panic resets parser cleanly and keeps session usable
    vt.arm_ingest_panic();
    vt.ingest(&sid, b"BAD".to_vec(), vec![], ScrollbackOffset::default());
    assert_eq!(vt.parser_scrollback_offset(), 0);
    vt.ingest(
        &sid,
        b"AFTER_INGEST".to_vec(),
        vec![],
        ScrollbackOffset::default(),
    );
    assert!(vt.screen_text().contains("AFTER_INGEST"));

    // Attach panic after mutating scrollback offset resets parser to scrollback == 0
    vt.arm_attach_panic();
    let (_, snap_err) = vt.attach_ui(80, 12, Arc::new(|_| true));
    assert!(snap_err.primary_scrollback_tail.is_empty());
    assert!(snap_err.vt_state_snapshot.is_empty());
    assert_eq!(vt.parser_scrollback_offset(), 0);

    vt.ingest(
        &sid,
        b"RECOVERED_OK".to_vec(),
        vec![],
        ScrollbackOffset::default(),
    );
    let (_, snap_ok) = vt.attach_ui(80, 12, Arc::new(|_| true));
    assert!(vt.screen_text().contains("RECOVERED_OK"));
    let mut fresh = vt100::Parser::new(12, 80, 1000);
    fresh.process(&snap_ok.vt_state_snapshot);
    assert!(fresh.screen().contents().contains("RECOVERED_OK"));
}

#[test]
fn detached_ring_enforces_cap_and_keeps_newest_bytes_and_clamps_dimensions() {
    let sid = HostSessionId::parse("hs-cap").unwrap();
    let mut vt = VtState::new(1, 1);
    assert_eq!((vt.cols, vt.rows), (MIN_COLS, MIN_ROWS));
    vt.set_size(2, 3);
    assert_eq!((vt.cols, vt.rows), (MIN_COLS, MIN_ROWS));

    let mut big = vec![b'A'; DETACHED_RING_CAP_BYTES];
    big.extend_from_slice(b"TAIL_1");
    vt.ingest(&sid, big, vec![], ScrollbackOffset::default());
    let ring = vt.detached_ring_bytes();
    assert_eq!(ring.len(), DETACHED_RING_CAP_BYTES);
    assert!(ring.ends_with(b"TAIL_1"));

    vt.ingest(
        &sid,
        b"TAIL_2".to_vec(),
        vec![],
        ScrollbackOffset::default(),
    );
    let ring2 = vt.detached_ring_bytes();
    assert_eq!(ring2.len(), DETACHED_RING_CAP_BYTES);
    assert!(ring2.ends_with(b"TAIL_1TAIL_2"));
}

#[cfg(unix)]
#[test]
fn sample_fg_candidate_validates_invalid_fds_real_pty_and_toctou_mismatch() {
    use crate::vt_state::{sample_fg_candidate, sample_fg_candidate_with};
    use portable_pty::{native_pty_system, CommandBuilder, PtySize};
    use std::os::fd::AsRawFd;

    assert!(sample_fg_candidate(None).is_none());
    assert!(sample_fg_candidate(Some(-1)).is_none());
    let devnull = std::fs::File::open("/dev/null").unwrap();
    assert!(sample_fg_candidate(Some(devnull.as_raw_fd())).is_none());

    // TOCTOU mismatch: pgrp switches between initial read and post-exe verify -> None
    let mut pgrp_calls = 0;
    assert!(sample_fg_candidate_with(
        || {
            pgrp_calls += 1;
            if pgrp_calls == 1 {
                100
            } else {
                200
            }
        },
        |_| 555,
        |_| Some("/bin/sh".into()),
    )
    .is_none());

    // TOCTOU mismatch: started_at changes (PID reuse) -> None
    let mut start_calls = 0;
    assert!(sample_fg_candidate_with(
        || 100,
        |_| {
            start_calls += 1;
            if start_calls == 1 {
                555
            } else {
                666
            }
        },
        |_| Some("/bin/sh".into()),
    )
    .is_none());

    // Happy path through injected callbacks (runs on all Unix platforms)
    let injected = sample_fg_candidate_with(
        || 4242,
        |pid| if pid == 4242 { 777 } else { 0 },
        |pid| {
            if pid == 4242 {
                Some("/usr/bin/env".into())
            } else {
                None
            }
        },
    )
    .expect("consistent injected callbacks must yield foreground candidate");
    assert_eq!(injected.pid, 4242);
    assert_eq!(injected.started_at, 777);
    assert_eq!(injected.exe.as_deref(), Some("/usr/bin/env"));

    // Real PTY spawn + foreground candidate sampling
    let pair = native_pty_system()
        .openpty(PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();
    let mut cmd = CommandBuilder::new("/bin/sleep");
    cmd.arg("5");
    let mut child = pair.slave.spawn_command(cmd).unwrap();
    drop(pair.slave);
    let raw_fd = pair.master.as_raw_fd().unwrap();
    #[cfg(target_os = "macos")]
    {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let mut sampled = None;
        while std::time::Instant::now() < deadline {
            if let Some(c) = sample_fg_candidate(Some(raw_fd)) {
                sampled = Some(c);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        let _ = child.kill();
        let _ = child.wait();
        let cand = sampled.expect("real PTY must yield foreground candidate");
        assert!(cand.pid > 0);
        assert!(cand.started_at > 0);
        let exe = cand.exe.expect("macOS proc_pidpath must return exe path");
        assert!(!exe.is_empty() && !exe.contains('\0'));
    }
    #[cfg(not(target_os = "macos"))]
    {
        assert_eq!(process_started_at(std::process::id() as i32), 0);
        assert!(sample_fg_candidate(Some(raw_fd)).is_none());
        let _ = child.kill();
        let _ = child.wait();
    }
}

#[cfg(target_os = "macos")]
#[test]
fn macos_process_started_at_handles_self_and_invalid_pids() {
    let me = std::process::id() as i32;
    assert!(process_started_at(me) > 0);
    assert_eq!(process_started_at(0), 0);
    assert_eq!(process_started_at(-1), 0);
}

#[test]
fn sync_screen_chunk_covers_primary_alt_prefixes_and_atomic_rebind_rollback_on_full_queue() {
    let mut vt = VtState::new(80, 24);
    let sid = HostSessionId::parse("hs-sync-rollback").unwrap();
    let (uid1, snap1) = vt.attach_ui(80, 24, Arc::new(|_| true));
    assert_eq!(snap1.snapshot_seq, 0);

    // 1. Primary screen resync emits \x1b[?1049l prefix and monotonic host_seq.
    vt.ingest(
        &sid,
        b"PRIMARY_LINE".to_vec(),
        vec![],
        ScrollbackOffset::default(),
    );
    let mut seen_primary = None;
    assert_eq!(
        vt.sync_screen_chunk(&sid, uid1, None, ScrollbackOffset::default(), |id, ev| {
            seen_primary = Some((id, ev));
            true
        }),
        Some(true)
    );
    let (id_p, ev_p) = seen_primary.unwrap();
    assert_eq!(id_p, uid1);
    let seq_p = match ev_p {
        HostEvent::OutputChunk { host_seq, data, .. } => {
            assert!(data.starts_with(b"\x1b[?1049l"));
            assert!(data.windows(12).any(|w| w == b"PRIMARY_LINE"));
            host_seq
        }
        other => panic!("expected OutputChunk, got {other:?}"),
    };
    assert_eq!(seq_p, 2);

    // 2. Alternate screen resync emits \x1b[?1049h prefix and strictly higher host_seq.
    vt.ingest(
        &sid,
        b"\x1b[?1049hALT_TUI_VIEW".to_vec(),
        vec![],
        ScrollbackOffset::default(),
    );
    let mut seen_alt = None;
    assert_eq!(
        vt.sync_screen_chunk(&sid, uid1, None, ScrollbackOffset::default(), |id, ev| {
            seen_alt = Some((id, ev));
            true
        }),
        Some(true)
    );
    let seq_alt = match seen_alt.unwrap().1 {
        HostEvent::OutputChunk { host_seq, data, .. } => {
            assert!(data.starts_with(b"\x1b[?1049h"));
            assert!(data.windows(12).any(|w| w == b"ALT_TUI_VIEW"));
            host_seq
        }
        other => panic!("expected OutputChunk, got {other:?}"),
    };
    assert_eq!(seq_alt, 4);

    // 3. Auto-detach + rebind rollback when enqueue fails (queue full): must NOT advance next_ui_id,
    //    must NOT advance host_seq, and must NOT clear detached_ring, so retry after drain succeeds!
    vt.detach_ui(uid1);
    vt.ingest(
        &sid,
        b"\r\nDETACHED_RING_PAYLOAD".to_vec(),
        vec![],
        ScrollbackOffset::default(),
    );
    assert!(!vt.detached_ring_bytes().is_empty());

    assert_eq!(
        vt.sync_screen_chunk(
            &sid,
            uid1,
            Some(Arc::new(|_| true)),
            ScrollbackOffset::default(),
            |_, _| false,
        ),
        Some(false)
    );
    assert!(
        !vt.detached_ring_bytes().is_empty(),
        "failed rebind enqueue must preserve detached_ring"
    );

    // Retry after queue drains succeeds, assigns uid1 + 1, clears detached_ring, and streams live!
    let live_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let lc = Arc::clone(&live_count);
    let mut rebound = None;
    assert_eq!(
        vt.sync_screen_chunk(
            &sid,
            uid1,
            Some(Arc::new(move |_| {
                lc.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                true
            })),
            ScrollbackOffset::default(),
            |id, ev| {
                rebound = Some((id, ev));
                true
            },
        ),
        Some(true)
    );
    let (uid2, ev_re) = rebound.unwrap();
    assert_eq!(uid2, uid1 + 1);
    assert!(vt.detached_ring_bytes().is_empty());
    match ev_re {
        HostEvent::OutputChunk { host_seq, data, .. } => {
            assert_eq!(host_seq, 6);
            assert!(data.windows(21).any(|w| w == b"DETACHED_RING_PAYLOAD"));
        }
        other => panic!("expected OutputChunk, got {other:?}"),
    }
    let (slot, out) = vt.ingest(
        &sid,
        b"LIVE_OK".to_vec(),
        vec![],
        ScrollbackOffset::default(),
    );
    let (active_id, sink) = slot.expect("rebound UiSlot must be active");
    assert_eq!(active_id, uid2);
    for e in out {
        assert!(sink(e));
    }
    assert_eq!(live_count.load(std::sync::atomic::Ordering::SeqCst), 1);
}
