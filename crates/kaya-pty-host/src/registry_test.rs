#[cfg(unix)]
mod unix_tests {
    use crate::ipc::{bind_secure_unix_listener, ensure_secure_dir_0700, generate_auth_token_hex};
    use crate::registry::{
        is_host_alive, open_regular_nofollow_rw, read_host_role, read_token_file, write_token_file,
        RegistryLock,
    };
    use kaya_pty_protocol::{
        registry_lock_path, registry_path, socket_path_for, token_file_path, HostErrorCode, HostId,
        HostRecord, HostRole,
    };
    use std::fs::Permissions;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    #[test]
    fn open_regular_nofollow_rw_and_token_file_reject_fifo_symlink_and_loose_perms() {
        let tmp = tempfile::tempdir().unwrap();
        let control = tmp.path().join("control");
        ensure_secure_dir_0700(&control).unwrap();

        // open_regular_nofollow_rw tightens 0o644 and rejects symlink & FIFO
        let real = control.join("lock.file");
        std::fs::write(&real, b"").unwrap();
        std::fs::set_permissions(&real, Permissions::from_mode(0o644)).unwrap();
        let f = open_regular_nofollow_rw(&real).unwrap();
        drop(f);
        assert_eq!(
            std::fs::symlink_metadata(&real)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        let sym = control.join("sym.file");
        std::os::unix::fs::symlink(&real, &sym).unwrap();
        assert!(open_regular_nofollow_rw(&sym).is_err());

        let fifo = control.join("pipe.fifo");
        let cpath = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(cpath.as_ptr(), 0o600) }, 0);
        assert_eq!(
            open_regular_nofollow_rw(&fifo).err(),
            Some(HostErrorCode::AuthFailed)
        );
        // read_token_file also rejects FIFO without blocking
        assert_eq!(read_token_file(&fifo), Err(HostErrorCode::AuthFailed));

        // Token write/read: 0o600, rejects invalid hex, loose 0o644, symlink, oversized
        let tok = generate_auth_token_hex().unwrap();
        let tok_path = token_file_path(&control, &HostId::parse("tok-1").unwrap());
        assert_eq!(
            write_token_file(&tok_path, "not-hex"),
            Err(HostErrorCode::InvalidId)
        );
        write_token_file(&tok_path, &tok).unwrap();
        assert_eq!(
            std::fs::symlink_metadata(&tok_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(read_token_file(&tok_path).unwrap(), tok);

        std::fs::set_permissions(&tok_path, Permissions::from_mode(0o644)).unwrap();
        assert_eq!(read_token_file(&tok_path), Err(HostErrorCode::AuthFailed));
        write_token_file(&tok_path, &tok).unwrap();

        let sym_tok = control.join("token-sym.key");
        std::os::unix::fs::symlink(&tok_path, &sym_tok).unwrap();
        assert_eq!(read_token_file(&sym_tok), Err(HostErrorCode::AuthFailed));

        let big_tok = control.join("token-big.key");
        std::fs::write(&big_tok, vec![b'a'; 512]).unwrap();
        std::fs::set_permissions(&big_tok, Permissions::from_mode(0o600)).unwrap();
        assert_eq!(read_token_file(&big_tok), Err(HostErrorCode::AuthFailed));
    }

    #[test]
    fn registry_lock_excludes_concurrent_acquirer_until_release() {
        let tmp = tempfile::tempdir().unwrap();
        let control = tmp.path().join("control-lock");
        let lock = RegistryLock::acquire(&control).unwrap();

        let entered = Arc::new(AtomicUsize::new(0));
        let entered_bg = Arc::clone(&entered);
        let c_bg = control.clone();
        let handle = std::thread::spawn(move || {
            let _lock2 = RegistryLock::acquire(&c_bg).unwrap();
            entered_bg.fetch_add(1, Ordering::SeqCst);
        });

        // Deterministic assertion BEFORE releasing lock: second acquirer must remain blocked
        std::thread::sleep(Duration::from_millis(80));
        assert_eq!(
            entered.load(Ordering::SeqCst),
            0,
            "second RegistryLock acquirer must block while first holds flock"
        );
        drop(lock);
        handle.join().unwrap();
        assert_eq!(entered.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn registry_pruning_draining_corrupt_recovery_unregister_and_confined_cleanup() {
        let tmp = tempfile::tempdir().unwrap();
        let control = tmp.path().join("control");
        let runtime = tmp.path().join("runtime");
        ensure_secure_dir_0700(&control).unwrap();
        ensure_secure_dir_0700(&runtime).unwrap();

        let lock = RegistryLock::acquire(&control).unwrap();
        let my_pid = std::process::id();
        #[cfg(target_os = "macos")]
        let my_started = crate::vt_state::process_started_at(my_pid as i32);
        #[cfg(not(target_os = "macos"))]
        let my_started = 1u64;
        assert!(is_host_alive(my_pid, my_started));
        assert!(!is_host_alive(0, my_started));
        assert!(!is_host_alive(1, my_started));
        assert!(!is_host_alive(my_pid, 0));
        #[cfg(target_os = "macos")]
        assert!(!is_host_alive(my_pid, my_started.wrapping_add(1)));

        // Corrupt 0o600 registry.json self-heals to empty manifest; loose 0o644 fails closed
        let reg_file = registry_path(&control);
        std::fs::write(&reg_file, b"{corrupt json").unwrap();
        std::fs::set_permissions(&reg_file, Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            lock.load_pruned(&control, &runtime),
            Err(HostErrorCode::AuthFailed)
        );
        std::fs::set_permissions(&reg_file, Permissions::from_mode(0o600)).unwrap();
        assert!(lock
            .load_pruned(&control, &runtime)
            .unwrap()
            .hosts
            .is_empty());

        // Register live host + dead host + out-of-bounds canary host
        let hid_live = HostId::parse("host-live").unwrap();
        let live_sock = socket_path_for(&runtime, &hid_live).unwrap();
        let _live_l = bind_secure_unix_listener(&live_sock).unwrap();
        let live_tok = token_file_path(&control, &hid_live);
        write_token_file(&live_tok, &generate_auth_token_hex().unwrap()).unwrap();
        lock.register_host(
            &control,
            &runtime,
            HostRecord {
                host_id: hid_live.clone(),
                protocol_version: 1,
                binary_version: "1.2.0".into(),
                binary_sha256: "a".repeat(64),
                pid: my_pid,
                started_at: my_started,
                socket_path: live_sock.to_string_lossy().into_owned(),
                token_file: live_tok.to_string_lossy().into_owned(),
                role: HostRole::Primary,
            },
        )
        .unwrap();

        let hid_dead = HostId::parse("host-dead").unwrap();
        let dead_sock = socket_path_for(&runtime, &hid_dead).unwrap();
        drop(bind_secure_unix_listener(&dead_sock).unwrap());
        let dead_tok = token_file_path(&control, &hid_dead);
        write_token_file(&dead_tok, &generate_auth_token_hex().unwrap()).unwrap();
        lock.register_host(
            &control,
            &runtime,
            HostRecord {
                host_id: hid_dead.clone(),
                protocol_version: 1,
                binary_version: "1.1.0".into(),
                binary_sha256: "b".repeat(64),
                pid: 999_999,
                started_at: 12345,
                socket_path: dead_sock.to_string_lossy().into_owned(),
                token_file: dead_tok.to_string_lossy().into_owned(),
                role: HostRole::Primary,
            },
        )
        .unwrap();

        let outside = tmp.path().join("outside-keep.txt");
        std::fs::write(&outside, b"precious").unwrap();
        let hid_oob = HostId::parse("host-oob").unwrap();
        lock.register_host(
            &control,
            &runtime,
            HostRecord {
                host_id: hid_oob.clone(),
                protocol_version: 1,
                binary_version: "1.0.0".into(),
                binary_sha256: "c".repeat(64),
                pid: my_pid,
                started_at: my_started,
                socket_path: outside.to_string_lossy().into_owned(),
                token_file: outside.to_string_lossy().into_owned(),
                role: HostRole::Primary,
            },
        )
        .unwrap();

        let pruned = lock.load_pruned(&control, &runtime).unwrap();
        assert!(!pruned.hosts.iter().any(|h| h.host_id == hid_dead));
        assert!(!dead_sock.exists(), "dead host socket must be unlinked");
        assert!(!dead_tok.exists(), "dead host token must be unlinked");

        assert!(lock.mark_draining(&control, &runtime, &hid_live).unwrap());
        assert!(!lock.mark_draining(&control, &runtime, &hid_live).unwrap());
        assert_eq!(
            read_host_role(&control, &hid_live),
            Some(HostRole::Draining)
        );

        lock.unregister_host(&control, &runtime, &hid_oob).unwrap();
        assert!(
            outside.exists(),
            "out-of-bounds files must never be unlinked"
        );

        lock.unregister_host(&control, &runtime, &hid_live).unwrap();
        lock.unregister_host(&control, &runtime, &hid_live).unwrap();
        assert!(!live_sock.exists());
        assert!(!live_tok.exists());
        assert_eq!(read_host_role(&control, &hid_live), None);
    }

    #[test]
    fn cleanup_blocks_registry_lock_live_host_collateral_and_symlinked_runtime_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let control = tmp.path().join("control");
        let runtime = tmp.path().join("runtime");
        ensure_secure_dir_0700(&control).unwrap();
        ensure_secure_dir_0700(&runtime).unwrap();

        let lock = RegistryLock::acquire(&control).unwrap();
        let my_pid = std::process::id();
        #[cfg(target_os = "macos")]
        let my_started = crate::vt_state::process_started_at(my_pid as i32);
        #[cfg(not(target_os = "macos"))]
        let my_started = 1u64;

        let hid_live = HostId::parse("live-keep").unwrap();
        let live_sock = socket_path_for(&runtime, &hid_live).unwrap();
        let _live_l = bind_secure_unix_listener(&live_sock).unwrap();
        let live_tok = token_file_path(&control, &hid_live);
        write_token_file(&live_tok, &generate_auth_token_hex().unwrap()).unwrap();

        let lock_file = registry_lock_path(&control);
        let manifest = kaya_pty_protocol::RegistryManifest {
            schema_version: 1,
            hosts: vec![
                HostRecord {
                    host_id: hid_live.clone(),
                    protocol_version: 1,
                    binary_version: "1.2.0".into(),
                    binary_sha256: "a".repeat(64),
                    pid: my_pid,
                    started_at: my_started,
                    socket_path: live_sock.to_string_lossy().into_owned(),
                    token_file: live_tok.to_string_lossy().into_owned(),
                    role: HostRole::Primary,
                },
                HostRecord {
                    host_id: HostId::parse("dead-lock-atk").unwrap(),
                    protocol_version: 1,
                    binary_version: "1.0.0".into(),
                    binary_sha256: "b".repeat(64),
                    pid: 999_998,
                    started_at: 111,
                    socket_path: live_sock.to_string_lossy().into_owned(),
                    token_file: lock_file.to_string_lossy().into_owned(),
                    role: HostRole::Primary,
                },
                HostRecord {
                    host_id: HostId::parse("dead-live-atk").unwrap(),
                    protocol_version: 1,
                    binary_version: "1.0.0".into(),
                    binary_sha256: "c".repeat(64),
                    pid: 999_997,
                    started_at: 222,
                    socket_path: live_sock.to_string_lossy().into_owned(),
                    token_file: live_tok.to_string_lossy().into_owned(),
                    role: HostRole::Primary,
                },
            ],
        };
        let reg_file = registry_path(&control);
        std::fs::write(&reg_file, serde_json::to_vec(&manifest).unwrap()).unwrap();
        std::fs::set_permissions(&reg_file, Permissions::from_mode(0o600)).unwrap();

        let pruned = lock.load_pruned(&control, &runtime).unwrap();
        assert_eq!(pruned.hosts.len(), 1);
        assert!(lock_file.exists(), "registry.lock must never be unlinked");
        assert!(
            live_sock.exists(),
            "live host socket must never be unlinked"
        );
        assert!(live_tok.exists(), "live host token must never be unlinked");

        // Symlinked runtime_dir must NOT traverse and unlink a socket in target dir
        let victim_dir = tmp.path().join("victim-target");
        ensure_secure_dir_0700(&victim_dir).unwrap();
        let hid_sym = HostId::parse("dead-sym-rt").unwrap();
        let victim_sock = socket_path_for(&victim_dir, &hid_sym).unwrap();
        let _victim_l = bind_secure_unix_listener(&victim_sock).unwrap();
        let sym_rt = tmp.path().join("sym-runtime");
        std::os::unix::fs::symlink(&victim_dir, &sym_rt).unwrap();
        let fake_sock_through_sym = socket_path_for(&sym_rt, &hid_sym).unwrap();
        let manifest2 = kaya_pty_protocol::RegistryManifest {
            schema_version: 1,
            hosts: vec![HostRecord {
                host_id: hid_sym.clone(),
                protocol_version: 1,
                binary_version: "1.0.0".into(),
                binary_sha256: "d".repeat(64),
                pid: 999_996,
                started_at: 333,
                socket_path: fake_sock_through_sym.to_string_lossy().into_owned(),
                token_file: token_file_path(&control, &hid_sym)
                    .to_string_lossy()
                    .into_owned(),
                role: HostRole::Primary,
            }],
        };
        std::fs::write(&reg_file, serde_json::to_vec(&manifest2).unwrap()).unwrap();
        std::fs::set_permissions(&reg_file, Permissions::from_mode(0o600)).unwrap();

        let pruned2 = lock.load_pruned(&control, &sym_rt).unwrap();
        assert!(pruned2.hosts.is_empty());
        assert!(
            victim_sock.exists(),
            "symlinked runtime_dir must not traverse and unlink socket in target dir"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_is_host_alive_treats_unreaped_zombie_as_dead() {
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "sleep 0.05"])
            .spawn()
            .unwrap();
        let pid = child.id();
        let started_at = crate::vt_state::process_started_at(pid as i32);
        assert_ne!(started_at, 0);
        assert!(is_host_alive(pid, started_at));

        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while std::time::Instant::now() < deadline && is_host_alive(pid, started_at) {
            std::thread::sleep(Duration::from_millis(15));
        }
        assert!(
            !is_host_alive(pid, started_at),
            "unreaped SZOMB child must be treated as dead before wait()"
        );
        let _ = child.wait();
    }
}
