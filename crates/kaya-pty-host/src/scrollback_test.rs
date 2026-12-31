use crate::scrollback::ScrollbackFile;
use kaya_pty_protocol::PaneId;

#[test]
fn cargo_toml_has_zero_heavy_dependencies() {
    let manifest = include_str!("../Cargo.toml");
    for forbidden in [
        "kaya-core",
        "reqwest",
        "rig-core",
        "axum",
        "tokio",
        "rusqlite",
        "tauri",
    ] {
        assert!(
            !manifest.contains(forbidden),
            "kaya-pty-host must not depend on {forbidden}"
        );
    }
}

#[test]
fn scrollback_rotation_multi_round_large_chunk_and_delete_boundaries() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pane-rot.log");
    // Cap = 100 bytes -> keep = 75 bytes on rotation
    let mut sb = ScrollbackFile::open_with_cap(path.clone(), 100).unwrap();

    let off1 = sb.append(b"0123456789".repeat(6).as_slice(), true).unwrap();
    assert_eq!(off1.monotonic_written, 60);
    assert_eq!(off1.file_start_offset, 0);

    // Disabled append writes nothing and leaves offsets unchanged
    assert_eq!(sb.append(b"IGNORED", false).unwrap(), off1);

    // Rotation #1: 60 + 60 = 120 -> 75 bytes kept, file_start = 45
    let chunk2: Vec<u8> = (0u8..60).map(|i| b'A' + (i % 26)).collect();
    let off2 = sb.append(&chunk2, true).unwrap();
    assert_eq!(off2.monotonic_written, 120);
    assert_eq!(off2.file_start_offset, 45);
    assert_eq!(std::fs::metadata(&path).unwrap().len(), 75);

    // Read range exact boundaries: baseline == file_start_offset, baseline == 60, exact max_bytes vs max_bytes - 1
    let exact = sb.read_range(60, 60).unwrap();
    assert_eq!(exact.data, chunk2);
    assert!(!exact.truncated_before_baseline);
    let cap_cut = sb.read_range(60, 59).unwrap();
    assert_eq!(cap_cut.data, &chunk2[1..]);
    assert!(cap_cut.truncated_before_baseline);
    let at_start = sb.read_range(45, 75).unwrap();
    assert_eq!(at_start.data.len(), 75);
    assert!(!at_start.truncated_before_baseline);
    let older = sb.read_range(10, 4096).unwrap();
    assert!(older.truncated_before_baseline);
    assert_eq!(older.data.len(), 75);

    // max_bytes == 0 boundary matrix
    assert!(!sb.read_range(120, 0).unwrap().truncated_before_baseline);
    assert!(!sb.read_range(200, 0).unwrap().truncated_before_baseline);
    assert!(sb.read_range(60, 0).unwrap().truncated_before_baseline);
    assert!(sb.read_range(10, 0).unwrap().truncated_before_baseline);
    assert!(sb.read_range(120, 1024).unwrap().data.is_empty());
    assert!(!sb.read_range(120, 1024).unwrap().truncated_before_baseline);

    // Rotation #2 (multi-round with file_start_offset > 0): 75 + 50 = 125 > 100 -> keep 75
    let chunk3 = vec![b'z'; 50];
    let off3 = sb.append(&chunk3, true).unwrap();
    assert_eq!(off3.monotonic_written, 170);
    assert_eq!(off3.file_start_offset, 95);
    let r3 = sb.read_range(120, 4096).unwrap();
    assert_eq!(r3.data, chunk3);
    assert!(!r3.truncated_before_baseline);

    // Rotation #3: single chunk larger than cap_bytes (add >= keep_bytes) on non-empty file
    let huge: Vec<u8> = (0u8..130).collect();
    let off4 = sb.append(&huge, true).unwrap();
    assert_eq!(off4.monotonic_written, 300);
    assert_eq!(off4.file_start_offset, 225);
    assert_eq!(std::fs::metadata(&path).unwrap().len(), 75);
    let r4 = sb.read_range(225, 4096).unwrap();
    assert_eq!(r4.data, &huge[55..]);
    assert!(!r4.truncated_before_baseline);

    // Delete + idempotent second delete + disabled/empty appends do NOT recreate file
    sb.delete().unwrap();
    sb.delete().unwrap();
    assert!(!path.exists());
    assert_eq!(sb.append(b"ignored", false).unwrap().monotonic_written, 300);
    assert_eq!(sb.append(b"", true).unwrap().monotonic_written, 300);
    assert!(!path.exists());
    let empty_at_head = sb.read_range(300, 4096).unwrap();
    assert!(empty_at_head.data.is_empty());
    assert!(!empty_at_head.truncated_before_baseline);
    let deleted_old = sb.read_range(200, 4096).unwrap();
    assert!(deleted_old.data.is_empty());
    assert!(deleted_old.truncated_before_baseline);

    // External stale file left at path after delete is truncated cleanly on recreate
    std::fs::write(&path, b"STALE_PREFIX_BYTES").unwrap();
    let off5 = sb.append(b"after-del", true).unwrap();
    assert_eq!(off5.monotonic_written, 309);
    assert_eq!(off5.file_start_offset, 300);
    let after = sb.read_range(300, 1024).unwrap();
    assert_eq!(after.data, b"after-del");
    assert!(!after.truncated_before_baseline);
}

#[test]
fn open_with_cap_rotates_oversized_existing_and_preserves_in_cap_existing() {
    let dir = tempfile::tempdir().unwrap();

    // Pre-existing oversized file (250B > cap 100 -> keep 75) rotates immediately on open
    let big_path = dir.path().join("oversized.log");
    let raw: Vec<u8> = (0u8..250).collect();
    std::fs::write(&big_path, &raw).unwrap();
    let mut sb_big = ScrollbackFile::open_with_cap(big_path.clone(), 100).unwrap();
    assert_eq!(std::fs::metadata(&big_path).unwrap().len(), 75);
    assert_eq!(sb_big.offset().monotonic_written, 250);
    assert_eq!(sb_big.offset().file_start_offset, 175);
    let all = sb_big.read_range(0, usize::MAX).unwrap();
    assert!(all.truncated_before_baseline);
    assert_eq!(all.data, &raw[175..]);
    let tail50 = sb_big.read_range(200, 4096).unwrap();
    assert!(!tail50.truncated_before_baseline);
    assert_eq!(tail50.data, &raw[200..]);

    // Pre-existing in-cap file (40B <= 100) preserves data and continues seamlessly
    let small_path = dir.path().join("small.log");
    std::fs::write(&small_path, b"0123456789".repeat(4)).unwrap();
    let mut sb_small = ScrollbackFile::open_with_cap(small_path, 100).unwrap();
    assert_eq!(sb_small.offset().monotonic_written, 40);
    assert_eq!(sb_small.offset().file_start_offset, 0);
    sb_small.append(b"TAIL", true).unwrap();
    let r = sb_small.read_range(40, 1024).unwrap();
    assert_eq!(r.data, b"TAIL");
    assert!(!r.truncated_before_baseline);

    // Single chunk > cap on an initially empty file
    let empty_path = dir.path().join("empty-huge.log");
    let mut sb_empty = ScrollbackFile::open_with_cap(empty_path.clone(), 100).unwrap();
    let payload: Vec<u8> = (0u8..120).collect();
    let off = sb_empty.append(&payload, true).unwrap();
    assert_eq!(off.monotonic_written, 120);
    assert_eq!(off.file_start_offset, 45);
    assert_eq!(std::fs::metadata(&empty_path).unwrap().len(), 75);
    assert_eq!(sb_empty.read_range(45, 4096).unwrap().data, &payload[45..]);
}

#[test]
fn scrollback_open_tightens_0644_rejects_symlink_parent_and_fifo() {
    let dir = tempfile::tempdir().unwrap();
    let pane = PaneId::parse("secure-pane").unwrap();
    let sb = ScrollbackFile::open_for_pane(dir.path(), &pane).unwrap();
    assert_eq!(sb.offset().monotonic_written, 0);

    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::{symlink, PermissionsExt};

        // Pre-existing 0o644 file is tightened to 0o600 via fd fchmod
        let loose = dir.path().join("loose.log");
        std::fs::write(&loose, b"abc").unwrap();
        std::fs::set_permissions(&loose, std::fs::Permissions::from_mode(0o644)).unwrap();
        let _ = ScrollbackFile::open_with_cap(loose.clone(), 1024).unwrap();
        assert_eq!(
            std::fs::metadata(&loose).unwrap().permissions().mode() & 0o777,
            0o600
        );

        // Symlink file rejected
        let target = dir.path().join("outside.txt");
        std::fs::write(&target, b"secret").unwrap();
        let link = dir.path().join("evil-pane.log");
        symlink(&target, &link).unwrap();
        assert!(ScrollbackFile::open_with_cap(link, 1024).is_err());

        // Symlink parent directory rejected
        let real_sub = dir.path().join("real-sub");
        std::fs::create_dir(&real_sub).unwrap();
        let link_dir = dir.path().join("link-sub");
        symlink(&real_sub, &link_dir).unwrap();
        assert!(ScrollbackFile::open_for_pane(&link_dir, &pane).is_err());

        // Pre-existing FIFO rejected
        let fifo = dir.path().join("pipe.log");
        let c_fifo = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
        assert!(ScrollbackFile::open_with_cap(fifo, 1024).is_err());
    }
}

#[cfg(unix)]
#[test]
fn open_before_lock_race_revalidates_inode_and_release_file_blocks_stale_delete() {
    use std::io::Write;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::{Duration, Instant};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pane-race.log");
    std::fs::write(&path, b"OLD_INODE").unwrap();

    // Interleaving 2: Thread B opens old inode and parks BEFORE flock; main thread
    // acquires flock, unlinks old inode, and releases lock; B must detect mismatch and reopen.
    let barrier = Arc::new((Mutex::new((false, false)), Condvar::new()));
    let b_open = Arc::clone(&barrier);
    let p_open = path.clone();
    let opener = std::thread::spawn(move || {
        let mut f = crate::scrollback::open_secure_log_with_hook(
            &p_open,
            Some(&move || {
                let mut g = b_open.0.lock().unwrap();
                g.0 = true;
                b_open.1.notify_all();
                while !g.1 {
                    g = b_open.1.wait(g).unwrap();
                }
            }),
        )
        .unwrap();
        f.write_all(b"LIVE_POST_RETRY").unwrap();
        f.sync_all().unwrap();
        f
    });
    {
        let mut g = barrier.0.lock().unwrap();
        let dl = Instant::now() + Duration::from_secs(2);
        while !g.0 {
            let rem = dl.saturating_duration_since(Instant::now());
            assert!(!rem.is_zero(), "opener never reached pre-flock barrier");
            g = barrier.1.wait_timeout(g, rem).unwrap().0;
        }
    }
    {
        let old_f = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
            .open(&path)
            .unwrap();
        assert_eq!(
            unsafe { libc::flock(old_f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
        std::fs::remove_file(&path).unwrap();
    }
    {
        let mut g = barrier.0.lock().unwrap();
        g.1 = true;
        barrier.1.notify_all();
    }
    let live_file = opener.join().unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "LIVE_POST_RETRY");
    unsafe {
        libc::flock(live_file.as_raw_fd(), libc::LOCK_UN);
    }
    drop(live_file);

    // Interleaving 1 unit proof: released ScrollbackFile::delete must NEVER unlink replacement by name
    let mut sb_old = ScrollbackFile::open_with_cap(path.clone(), 4096).unwrap();
    sb_old.release_file();
    let mut sb_new = ScrollbackFile::open_with_cap(path.clone(), 4096).unwrap();
    sb_new.append(b"\nNEW_OWNER_DATA", true).unwrap();
    sb_old.delete().unwrap();
    assert!(std::fs::read_to_string(&path)
        .unwrap()
        .contains("NEW_OWNER_DATA"));
    drop(sb_new);

    // B2 regression: failed delete (temporary inode swap -> WouldBlock) must retain ownership
    // so restoring the original inode and retrying delete() actually unlinks the file!
    let retry_path = dir.path().join("pane-retry.log");
    let backup_path = dir.path().join("pane-retry.bak");
    let mut sb_retry = ScrollbackFile::open_with_cap(retry_path.clone(), 4096).unwrap();
    sb_retry.append(b"SENSITIVE_SCROLLBACK", true).unwrap();
    std::fs::rename(&retry_path, &backup_path).unwrap();
    std::fs::write(&retry_path, b"OTHER_INODE").unwrap();
    let err = sb_retry.delete().unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);
    assert!(retry_path.exists());
    // Restore original inode at original pathname -> retry delete() MUST succeed and unlink it
    std::fs::rename(&backup_path, &retry_path).unwrap();
    sb_retry.delete().unwrap();
    assert!(
        !retry_path.exists(),
        "retried delete() after transient failure must unlink restored original inode"
    );
}
