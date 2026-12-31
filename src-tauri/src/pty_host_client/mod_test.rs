use super::*;
use std::io::Write;
use std::sync::atomic::Ordering;

#[test]
fn rollout_fence_and_verify_manifest_bypass_semantics() {
    assert!(HOSTED_PTY_ROLLOUT_ENABLED);
    assert!(!pty_host_runtime_allowed(None, true));
    #[cfg(target_os = "macos")]
    {
        assert!(pty_host_runtime_allowed(None, false));
        assert!(pty_host_runtime_allowed(Some(true), false));
        assert!(pty_host_runtime_allowed(Some(true), true));
        assert!(!pty_host_runtime_allowed(Some(false), false));
    }
    #[cfg(not(target_os = "macos"))]
    {
        assert!(!pty_host_runtime_allowed(None, false));
        assert!(!pty_host_runtime_allowed(Some(true), false));
    }
}

#[test]
fn verify_binary_sha256_nofollow_checks_hash_symlink_world_writable_and_clean_path() {
    let tmp = tempfile::tempdir().unwrap();
    let bin = tmp.path().join("kaya-pty-host");
    std::fs::write(&bin, b"fake-pty-host-binary-bytes").unwrap();
    let expected = format!("{:x}", Sha256::digest(b"fake-pty-host-binary-bytes"));

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    assert_eq!(
        verify_binary_sha256_nofollow(&bin, &expected).unwrap(),
        expected
    );
    assert_eq!(
        verify_binary_sha256_nofollow(&bin, &"0".repeat(64)).unwrap_err(),
        HostErrorCode::AuthFailed
    );
    assert_eq!(
        verify_binary_sha256_nofollow(&bin, "short").unwrap_err(),
        HostErrorCode::AuthFailed
    );
    assert_eq!(
        verify_binary_sha256_nofollow(&tmp.path().join(".").join("kaya-pty-host"), &expected)
            .unwrap_err(),
        HostErrorCode::InvalidId
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let sym = tmp.path().join("sym-host");
        std::os::unix::fs::symlink(&bin, &sym).unwrap();
        assert_eq!(
            verify_binary_sha256_nofollow(&sym, &expected).unwrap_err(),
            HostErrorCode::AuthFailed
        );

        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert_eq!(
            verify_binary_sha256_nofollow(&bin, &expected).unwrap_err(),
            HostErrorCode::AuthFailed
        );
    }
}

#[test]
fn host_pty_writer_and_master_cache_size_without_io_and_report_disconnect() {
    let alive = Arc::new(AtomicBool::new(true));
    let seen = Arc::new(parking_lot::Mutex::new(Vec::<u8>::new()));
    let seen_cb = Arc::clone(&seen);
    let mut writer = HostPtyWriter::new(
        Arc::clone(&alive),
        Arc::new(move |bytes| {
            seen_cb.lock().extend_from_slice(bytes);
            Ok(())
        }),
    );

    assert_eq!(writer.write(b"").unwrap(), 0);
    writer.write_all(b"hello\r").unwrap();
    writer.flush().unwrap();
    assert_eq!(*seen.lock(), b"hello\r");

    alive.store(false, Ordering::SeqCst);
    let err = writer.write(b"x").unwrap_err();
    assert_eq!(err.kind(), ErrorKind::BrokenPipe);
    assert!(err.to_string().contains("session_disconnected"));

    let master = HostPtyMaster::new(100, 32);
    let sz = master.get_size().unwrap();
    assert_eq!((sz.cols, sz.rows), (100, 32));
    master
        .resize(PtySize {
            cols: 120,
            rows: 40,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();
    let sz2 = master.get_size().unwrap();
    assert_eq!((sz2.cols, sz2.rows), (120, 40));
    assert!(master.try_clone_reader().is_err());
    assert!(master.take_writer().is_err());
    #[cfg(unix)]
    assert!(master.as_raw_fd().is_none());
}
