#[cfg(unix)]
use crate::pty_os::{
    fg_pgrp, fg_pgrp_raw, flush_pty, is_pty_drained, is_pty_drained_raw, make_poll_fd,
    make_poll_fd_raw, make_pty_writer, make_wake_pipe, reap_child_locked, remove_zdotdir_safe,
    sample_fg, signal_pgroups, signal_pgroups_with, trigger_wake, wait_readable, write_pty,
    ChildState, ZdotdirGuard,
};
#[cfg(unix)]
use kaya_pty_protocol::HostErrorCode;
#[cfg(unix)]
use parking_lot::Mutex;
#[cfg(unix)]
use portable_pty::{native_pty_system, CommandBuilder, PtySize};
#[cfg(unix)]
use std::io::Read;
#[cfg(unix)]
use std::os::fd::AsRawFd;
#[cfg(unix)]
use std::path::PathBuf;
#[cfg(unix)]
use std::sync::Arc;
#[cfg(unix)]
use std::time::{Duration, Instant};

#[cfg(unix)]
#[test]
fn signal_pgroups_rejects_pid_1_zero_overflow_self_and_deduplicates_targets() {
    let mut calls = Vec::new();
    signal_pgroups_with(Some(0), Some(1), true, 1000, 1001, |p, s| {
        calls.push((p, s))
    });
    signal_pgroups_with(Some(u32::MAX), Some(1000), false, 1000, 1001, |p, s| {
        calls.push((p, s))
    });
    signal_pgroups_with(Some(1001), None, true, 1000, 1001, |p, s| {
        calls.push((p, s))
    });
    assert!(
        calls.is_empty(),
        "invalid/self/pid-1 targets must never signal"
    );

    // Live self-pid/self-pgrp survival test
    let my_pid = unsafe { libc::getpid() } as u32;
    let my_pgrp = unsafe { libc::getpgrp() } as u32;
    signal_pgroups(Some(my_pid), Some(my_pgrp), true);

    // Identical fg_pgrp == shell_pid deduplicates to single target
    signal_pgroups_with(Some(2000), Some(2000), false, 1000, 1001, |p, s| {
        calls.push((p, s))
    });
    assert_eq!(calls, vec![(-2000, libc::SIGHUP), (-2000, libc::SIGCONT)]);

    // Distinct fg_pgrp & shell_pid signals fg first, then shell, in both graceful & force modes
    calls.clear();
    signal_pgroups_with(Some(2000), Some(3000), false, 1000, 1001, |p, s| {
        calls.push((p, s))
    });
    assert_eq!(
        calls,
        vec![
            (-3000, libc::SIGHUP),
            (-3000, libc::SIGCONT),
            (-2000, libc::SIGHUP),
            (-2000, libc::SIGCONT),
        ]
    );
    calls.clear();
    signal_pgroups_with(Some(2000), Some(3000), true, 1000, 1001, |p, s| {
        calls.push((p, s))
    });
    assert_eq!(calls, vec![(-3000, libc::SIGKILL), (-2000, libc::SIGKILL)]);
}

#[cfg(unix)]
#[test]
fn wait_readable_covers_pollin_pollhup_wake_blocking_and_wake_priority() {
    let pair = native_pty_system()
        .openpty(PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();
    let poll_fd = make_poll_fd(pair.master.as_ref()).unwrap();
    let (wake_rx, wake_tx) = make_wake_pipe().unwrap();

    for raw in [
        poll_fd.as_raw_fd(),
        wake_rx.as_raw_fd(),
        wake_tx.as_ref().unwrap().as_raw_fd(),
    ] {
        let flags = unsafe { libc::fcntl(raw, libc::F_GETFD) };
        assert_ne!(flags & libc::FD_CLOEXEC, 0, "fd must have FD_CLOEXEC");
    }

    // 1. Idle blocks until wake_tx is dropped (>= 40ms wait proves real blocking)
    let tx_slot = Arc::new(Mutex::new(wake_tx));
    let tx_bg = Arc::clone(&tx_slot);
    let t0 = Instant::now();
    let handle = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(60));
        trigger_wake(&tx_bg);
    });
    assert!(!wait_readable(&poll_fd, &wake_rx));
    let elapsed = t0.elapsed();
    assert!(elapsed >= Duration::from_millis(40) && elapsed < Duration::from_secs(2));
    handle.join().unwrap();

    // 2. POLLIN returns true when slave produces output, and sample_fg works on macOS
    let (wake_rx2, wake_tx2) = make_wake_pipe().unwrap();
    let mut cmd = CommandBuilder::new("/bin/sh");
    cmd.args(["-c", "printf 'HELLO_POLLIN'; exec sleep 5"]);
    let mut child = pair.slave.spawn_command(cmd).unwrap();
    drop(pair.slave);
    assert!(wait_readable(&poll_fd, &wake_rx2));
    #[cfg(target_os = "macos")]
    assert!(sample_fg(&poll_fd).is_some());

    // 3. Wake priority: even with unread POLLIN bytes present, triggered wake_tx returns false
    let tx2_slot = Mutex::new(wake_tx2);
    trigger_wake(&tx2_slot);
    assert!(!wait_readable(&poll_fd, &wake_rx2));

    // 4. After draining bytes and child exit (slave EOF / POLLHUP), wait_readable returns true
    let (wake_rx3, _wake_tx3) = make_wake_pipe().unwrap();
    let mut rdr = pair.master.try_clone_reader().unwrap();
    let mut buf = [0u8; 64];
    let _ = rdr.read(&mut buf);
    let _ = child.kill();
    let _ = child.wait();
    assert!(wait_readable(&poll_fd, &wake_rx3));
}

#[cfg(unix)]
#[test]
fn trigger_wake_unblocks_readers_and_writers_even_with_inherited_tx_dup() {
    let pair = native_pty_system()
        .openpty(PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();
    let poll_fd = make_poll_fd(pair.master.as_ref()).unwrap();
    let (wake_rx, wake_tx) = make_wake_pipe().unwrap();

    // Both pipe ends must have FD_CLOEXEC and O_NONBLOCK set
    for raw in [wake_rx.as_raw_fd(), wake_tx.as_ref().unwrap().as_raw_fd()] {
        let fd_flags = unsafe { libc::fcntl(raw, libc::F_GETFD) };
        assert_ne!(
            fd_flags & libc::FD_CLOEXEC,
            0,
            "wake pipe must set FD_CLOEXEC"
        );
        let fl_flags = unsafe { libc::fcntl(raw, libc::F_GETFL) };
        assert_ne!(
            fl_flags & libc::O_NONBLOCK,
            0,
            "wake pipe must set O_NONBLOCK"
        );
    }

    // 1. Simulate a concurrent fork/posix_spawn inheriting wake_tx before FD_CLOEXEC took effect:
    //    keep a live dup of wake_tx open while triggering wake.
    let _leaked_tx_dup = wake_tx.as_ref().unwrap().try_clone().unwrap();
    let tx_slot = Mutex::new(wake_tx);
    trigger_wake(&tx_slot);
    let t0 = Instant::now();
    assert!(
        !wait_readable(&poll_fd, &wake_rx),
        "wake byte must make wait_readable return false even when a dup of wake_tx remains open"
    );
    assert!(t0.elapsed() < Duration::from_millis(500));

    // 2. Same inherited-tx-dup guarantee for wait_writable (blocked write_pty on full buffer)
    let (wake_rx2, wake_tx2) = make_wake_pipe().unwrap();
    let _leaked_tx_dup2 = wake_tx2.as_ref().unwrap().try_clone().unwrap();
    let mut writer = make_pty_writer(pair.master.as_ref(), &wake_rx2).unwrap();
    let mut cmd = CommandBuilder::new("/bin/sh");
    cmd.args(["-c", "stty -icanon -echo; printf 'R'; exec sleep 10"]);
    let mut child = pair.slave.spawn_command(cmd).unwrap();
    drop(pair.slave);
    let mut rdr = pair.master.try_clone_reader().unwrap();
    let mut ready = [0u8; 1];
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && !matches!(rdr.read(&mut ready), Ok(1)) {
        std::thread::sleep(Duration::from_millis(10));
    }

    let tx2 = Arc::new(Mutex::new(wake_tx2));
    let tx2_bg = Arc::clone(&tx2);
    let t1 = Instant::now();
    let handle = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(40));
        trigger_wake(&tx2_bg);
    });
    let res = write_pty(&mut writer, &vec![b'x'; 128 * 1024]);
    assert_eq!(res, Err(HostErrorCode::SessionClosed));
    assert!(t1.elapsed() < Duration::from_secs(2));
    handle.join().unwrap();

    // 3. Calling trigger_wake after wake_rx is already closed must not raise SIGPIPE or panic
    let (closed_rx, closed_tx) = make_wake_pipe().unwrap();
    drop(closed_rx);
    let closed_slot = Mutex::new(closed_tx);
    trigger_wake(&closed_slot);
    trigger_wake(&closed_slot);

    drop(writer);
    let _ = child.kill();
    flush_pty(pair.master.as_ref());
    drop(pair.master);
    let _ = child.wait();
}

#[cfg(unix)]
#[test]
fn is_pty_drained_flush_pty_and_missing_fd_fail_closed() {
    // Missing or invalid raw fd must fail-closed across all helpers
    assert!(!is_pty_drained_raw(None));
    assert!(!is_pty_drained_raw(Some(-1)));
    assert_eq!(fg_pgrp_raw(None), None);
    assert_eq!(fg_pgrp_raw(Some(-1)), None);
    assert_eq!(make_poll_fd_raw(None).err(), Some(HostErrorCode::IoFatal));
    assert_eq!(
        make_poll_fd_raw(Some(-1)).err(),
        Some(HostErrorCode::IoFatal)
    );

    let pair = native_pty_system()
        .openpty(PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();
    assert!(is_pty_drained(pair.master.as_ref()));

    let mut cmd = CommandBuilder::new("/bin/sh");
    cmd.args(["-c", "printf 'UNREAD_KERNEL_BYTES'; sleep 5"]);
    let mut child = pair.slave.spawn_command(cmd).unwrap();
    drop(pair.slave);

    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && is_pty_drained(pair.master.as_ref()) {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!is_pty_drained(pair.master.as_ref()));
    assert!(fg_pgrp(pair.master.as_ref()).is_some());

    flush_pty(pair.master.as_ref());
    assert!(is_pty_drained(pair.master.as_ref()));

    let _ = child.kill();
    flush_pty(pair.master.as_ref());
    drop(pair.master);
    let _ = child.wait();
}

#[cfg(unix)]
#[test]
fn zdotdir_safe_cleanup_rejects_parent_traversal_curdir_relative_file_root_and_symlink() {
    let tmp = tempfile::tempdir().unwrap();
    let owned = tmp.path().join("owned-zdot");
    std::fs::create_dir_all(&owned).unwrap();
    std::fs::write(owned.join(".zshrc"), b"# test").unwrap();
    {
        let _g = ZdotdirGuard(Some(owned.clone()));
        let _empty = ZdotdirGuard(None);
    }
    assert!(!owned.exists());

    // ParentDir (".../sub/..") and CurDir (".../sub/.") must NEVER delete parent or inner files
    let keep = tmp.path().join("keep");
    std::fs::write(&keep, b"safe").unwrap();
    let sub = tmp.path().join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    let inner_keep = sub.join("inner_keep");
    std::fs::write(&inner_keep, b"still-here").unwrap();
    remove_zdotdir_safe(sub.join(".."));
    assert!(keep.exists(), "ParentDir traversal must be rejected");
    remove_zdotdir_safe(sub.join("."));
    assert!(
        inner_keep.exists(),
        "CurDir segment must not wipe inner files"
    );
    remove_zdotdir_safe(PathBuf::from(format!("{}/", sub.display())));
    assert!(inner_keep.exists(), "trailing separator must be rejected");

    // Regular file (non-dir), existing relative path ".", and root "/" must be ignored
    remove_zdotdir_safe(keep.clone());
    assert!(keep.exists());
    remove_zdotdir_safe(PathBuf::from("."));
    assert!(PathBuf::from(".").exists());
    remove_zdotdir_safe(PathBuf::from("/"));

    // Symlink (bare, with "/.", and with trailing "/") must never delete symlink target contents
    let target = tmp.path().join("target-dir");
    std::fs::create_dir_all(&target).unwrap();
    std::fs::write(target.join("keep"), b"ok").unwrap();
    let link = tmp.path().join("sym-zdot");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    remove_zdotdir_safe(link.clone());
    assert!(target.join("keep").exists());
    remove_zdotdir_safe(link.join("."));
    assert!(target.join("keep").exists());
    remove_zdotdir_safe(PathBuf::from(format!("{}/", link.display())));
    assert!(target.join("keep").exists());
}

#[cfg(unix)]
#[test]
fn reap_child_locked_unblocks_ttywait_with_open_dup_fd_graceful_hup_and_sigkill_escalation() {
    let tmp = tempfile::tempdir().unwrap();

    // 1. XNU ttywait regression: normal exit with unread t_outq + open external dup'd PollFd
    let pair1 = native_pty_system()
        .openpty(PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();
    let _ext_dup = make_poll_fd(pair1.master.as_ref()).unwrap();
    let mut cmd1 = CommandBuilder::new("/bin/sh");
    cmd1.args(["-c", "printf 'unread_tail\\n'; exit 7"]);
    let child1 = pair1.slave.spawn_command(cmd1).unwrap();
    let pid1 = child1.process_id();
    drop(pair1.slave);

    let mut cs1 = ChildState {
        child: Some(child1),
        zdotdir: None,
    };
    let t1 = Instant::now();
    let code1 = reap_child_locked(
        &mut cs1,
        pid1,
        None,
        Some(pair1.master.as_ref()),
        Duration::from_secs(3),
        false,
    );
    assert_eq!(code1, Some(7));
    assert!(
        t1.elapsed() < Duration::from_millis(800),
        "flush_pty must unblock ttywait promptly even with open external dup fd"
    );

    // 2. Graceful send_hup = true exits promptly well before 3s timeout
    let pair2 = native_pty_system()
        .openpty(PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();
    let mut cmd2 = CommandBuilder::new("/bin/sh");
    cmd2.args(["-c", "sleep 30"]);
    let child2 = pair2.slave.spawn_command(cmd2).unwrap();
    let pid2 = child2.process_id();
    drop(pair2.slave);
    let mut cs2 = ChildState {
        child: Some(child2),
        zdotdir: None,
    };
    let t2 = Instant::now();
    let code2 = reap_child_locked(
        &mut cs2,
        pid2,
        fg_pgrp(pair2.master.as_ref()),
        Some(pair2.master.as_ref()),
        Duration::from_secs(3),
        true,
    );
    assert!(code2.is_some());
    assert!(t2.elapsed() < Duration::from_millis(800));

    // 3. HUP-ignoring child escalates to SIGKILL after short timeout and cleans zdotdir
    let zdot = tmp.path().join("zdot-reap-test");
    std::fs::create_dir_all(&zdot).unwrap();
    let pair3 = native_pty_system()
        .openpty(PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();
    let mut cmd3 = CommandBuilder::new("/bin/sh");
    cmd3.args(["-c", "trap '' HUP; sleep 30"]);
    let child3 = pair3.slave.spawn_command(cmd3).unwrap();
    let pid3 = child3.process_id();
    drop(pair3.slave);
    let mut cs3 = ChildState {
        child: Some(child3),
        zdotdir: Some(zdot.clone()),
    };
    let t3 = Instant::now();
    let code3 = reap_child_locked(
        &mut cs3,
        pid3,
        fg_pgrp(pair3.master.as_ref()),
        Some(pair3.master.as_ref()),
        Duration::from_millis(80),
        true,
    );
    assert!(code3.is_some());
    assert!(t3.elapsed() < Duration::from_secs(2));
    assert!(cs3.child.is_none() && cs3.zdotdir.is_none() && !zdot.exists());
    assert_eq!(
        reap_child_locked(&mut cs3, pid3, None, None, Duration::from_millis(50), false),
        None
    );
}

#[cfg(unix)]
#[test]
fn pty_writer_sets_nonblock_does_not_inject_eof_on_drop_and_unblocks_on_wake() {
    let pair = native_pty_system()
        .openpty(PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();
    let (wake_rx, wake_tx) = make_wake_pipe().unwrap();
    let mut writer = make_pty_writer(pair.master.as_ref(), &wake_rx).unwrap();

    // Master fd must now have O_NONBLOCK set
    let fl = unsafe { libc::fcntl(pair.master.as_raw_fd().unwrap(), libc::F_GETFL) };
    assert_ne!(fl & libc::O_NONBLOCK, 0);

    // Empty write succeeds as no-op
    write_pty(&mut writer, b"").unwrap();

    // Put slave into non-canonical no-echo mode and leave stdin unread so large write hits EAGAIN
    let mut cmd = CommandBuilder::new("/bin/sh");
    cmd.args(["-c", "stty -icanon -echo; printf 'R'; sleep 10"]);
    let mut child = pair.slave.spawn_command(cmd).unwrap();
    drop(pair.slave);
    let mut rdr = pair.master.try_clone_reader().unwrap();
    let mut b = [0u8; 1];
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && !matches!(rdr.read(&mut b), Ok(1)) {
        std::thread::sleep(Duration::from_millis(10));
    }

    let tx = Arc::new(Mutex::new(wake_tx));
    let tx_bg = Arc::clone(&tx);
    let t0 = Instant::now();
    let handle = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(60));
        trigger_wake(&tx_bg);
    });
    let res = write_pty(&mut writer, &vec![b'x'; 128 * 1024]);
    assert_eq!(res, Err(HostErrorCode::SessionClosed));
    assert!(t0.elapsed() >= Duration::from_millis(40) && t0.elapsed() < Duration::from_secs(2));
    handle.join().unwrap();

    // Dropping PtyWriter must not block or inject \n\x04
    drop(writer);
    let _ = child.kill();
    flush_pty(pair.master.as_ref());
    drop(pair.master);
    let _ = child.wait();
}

#[cfg(unix)]
#[test]
fn pty_writer_multi_chunk_roundtrip_drop_no_eot_and_slave_close_eio_pollhup() {
    let tmp = tempfile::tempdir().unwrap();
    let captured = tmp.path().join("captured.bin");

    // 1. Multi-chunk write (> 24 KiB > TTYHOG/4096) + drop(writer1) on non-full buffer injects zero \n\x04
    let prefix = b"PREFIX_NO_EOT_";
    let payload: Vec<u8> = (0..(24 * 1024)).map(|i| b'A' + (i % 26) as u8).collect();
    let total = prefix.len() + payload.len();

    let pair1 = native_pty_system()
        .openpty(PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();
    let (wake_rx1, _wake_tx1) = make_wake_pipe().unwrap();
    let mut writer1 = make_pty_writer(pair1.master.as_ref(), &wake_rx1).unwrap();
    let mut cmd1 = CommandBuilder::new("/bin/sh");
    cmd1.args([
        "-c",
        &format!(
            "stty -icanon -echo; printf 'R'; dd bs=1 count={} 2>/dev/null > \"{}\"",
            total,
            captured.display()
        ),
    ]);
    let mut child1 = pair1.slave.spawn_command(cmd1).unwrap();
    drop(pair1.slave);
    let mut rdr1 = pair1.master.try_clone_reader().unwrap();
    let mut ready = [0u8; 1];
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && !matches!(rdr1.read(&mut ready), Ok(1)) {
        std::thread::sleep(Duration::from_millis(10));
    }

    // Write short prefix, drop writer1 on non-full buffer (must NOT inject \n\x04!), then stream 24 KiB
    write_pty(&mut writer1, prefix).unwrap();
    drop(writer1);
    let mut writer2 = make_pty_writer(pair1.master.as_ref(), &wake_rx1).unwrap();
    write_pty(&mut writer2, &payload).unwrap();
    assert!(child1.wait().unwrap().success());
    let mut expected = Vec::with_capacity(total);
    expected.extend_from_slice(prefix);
    expected.extend_from_slice(&payload);
    assert_eq!(std::fs::read(&captured).unwrap(), expected);

    // 2a. Writing after slave exit while wake_tx is still open returns Err(SessionClosed) (EIO branch)
    assert_eq!(
        write_pty(&mut writer2, b"x"),
        Err(HostErrorCode::SessionClosed)
    );

    // 2b. Blocked write_pty on full buffer unblocks with Err(SessionClosed) on slave exit (POLLHUP branch)
    let pair2 = native_pty_system()
        .openpty(PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();
    let (wake_rx2, _wake_tx2) = make_wake_pipe().unwrap();
    let mut writer3 = make_pty_writer(pair2.master.as_ref(), &wake_rx2).unwrap();
    let mut cmd2 = CommandBuilder::new("/bin/sh");
    cmd2.args(["-c", "stty -icanon -echo; printf 'R'; sleep 0.08; exit 0"]);
    let mut child2 = pair2.slave.spawn_command(cmd2).unwrap();
    drop(pair2.slave);
    let mut rdr2 = pair2.master.try_clone_reader().unwrap();
    let deadline2 = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline2 && !matches!(rdr2.read(&mut ready), Ok(1)) {
        std::thread::sleep(Duration::from_millis(10));
    }
    let t0 = Instant::now();
    let res = write_pty(&mut writer3, &vec![b'y'; 128 * 1024]);
    assert_eq!(res, Err(HostErrorCode::SessionClosed));
    assert!(t0.elapsed() < Duration::from_secs(2));
    let _ = child2.wait();
}

#[cfg(unix)]
#[test]
fn write_pty_with_timeout_returns_timeout_on_full_pty_buffer_without_hanging() {
    use crate::pty_os::{write_pty_with_timeout, PTY_WRITE_TIMEOUT};

    assert!(
        PTY_WRITE_TIMEOUT < Duration::from_secs(5),
        "default PTY write timeout must stay strictly below client DEFAULT_RPC_TIMEOUT (5s)"
    );

    let pair = native_pty_system()
        .openpty(PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();
    let (wake_rx, _wake_tx) = make_wake_pipe().unwrap();
    let mut writer = make_pty_writer(pair.master.as_ref(), &wake_rx).unwrap();

    let mut cmd = CommandBuilder::new("/bin/sh");
    cmd.args(["-c", "stty -icanon -echo; printf 'R'; sleep 10"]);
    let mut child = pair.slave.spawn_command(cmd).unwrap();
    drop(pair.slave);
    let mut rdr = pair.master.try_clone_reader().unwrap();
    let mut ready = [0u8; 1];
    let dl = Instant::now() + Duration::from_secs(3);
    while Instant::now() < dl && !matches!(rdr.read(&mut ready), Ok(1)) {
        std::thread::sleep(Duration::from_millis(10));
    }

    let t0 = Instant::now();
    let res = write_pty_with_timeout(
        &mut writer,
        &vec![b'z'; 128 * 1024],
        Duration::from_millis(120),
    );
    let elapsed = t0.elapsed();
    assert_eq!(res, Err(HostErrorCode::Timeout));
    assert!(
        elapsed >= Duration::from_millis(80) && elapsed < Duration::from_secs(2),
        "write_pty_with_timeout must return Timeout promptly: elapsed={elapsed:?}"
    );

    drop(writer);
    let _ = child.kill();
    flush_pty(pair.master.as_ref());
    drop(pair.master);
    let _ = child.wait();
}
