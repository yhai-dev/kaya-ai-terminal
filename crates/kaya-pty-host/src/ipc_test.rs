use crate::ipc::{ct_eq, is_valid_auth_token};

#[test]
fn ct_eq_and_token_validation_cover_equal_diff_len_and_charset() {
    assert!(ct_eq(b"abcdef", b"abcdef"));
    assert!(!ct_eq(b"abcdef", b"abcdeg"));
    assert!(!ct_eq(b"abc", b"abcdef"));
    assert!(!ct_eq(&vec![b'a'; 256], &[]));
    assert!(is_valid_auth_token(&"a1".repeat(32)));
    assert!(!is_valid_auth_token(&"a1".repeat(31)));
    assert!(!is_valid_auth_token(&format!("{}g", "a".repeat(63))));
}

#[cfg(unix)]
mod unix_tests {
    use crate::ipc::{
        bind_secure_unix_listener, ensure_secure_dir_0700, generate_auth_token_hex, peer_pid,
        recv_frame_with_fd, send_frame_with_fd, verify_peer_uid, verify_secure_dir_0700,
    };
    use kaya_pty_protocol::{socket_path_for, FrameKind, HostErrorCode, HostId};
    use portable_pty::{native_pty_system, PtySize};
    use std::fs::Permissions;
    use std::io::Write;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixStream;
    use std::path::PathBuf;
    use std::time::Duration;

    #[test]
    fn secure_dir_and_listener_enforce_0700_0600_symlink_path_len_and_peer_creds() {
        let tmp = tempfile::tempdir().unwrap();
        let tok1 = generate_auth_token_hex().unwrap();
        let tok2 = generate_auth_token_hex().unwrap();
        assert_eq!(tok1.len(), 64);
        assert_ne!(tok1, tok2);

        // Symlink dir and dot-segment dir rejected
        let target = tmp.path().join("real-target");
        std::fs::create_dir_all(&target).unwrap();
        let sym_dir = tmp.path().join("sym-dir");
        std::os::unix::fs::symlink(&target, &sym_dir).unwrap();
        assert!(ensure_secure_dir_0700(&sym_dir).is_err());
        assert!(verify_secure_dir_0700(&sym_dir).is_err());
        assert_eq!(
            ensure_secure_dir_0700(&tmp.path().join("sub").join("..")),
            Err(HostErrorCode::InvalidId)
        );

        // Loose 0o755 dir rejected by verify, tightened by ensure
        let loose = tmp.path().join("loose-dir");
        std::fs::create_dir(&loose).unwrap();
        std::fs::set_permissions(&loose, Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            verify_secure_dir_0700(&loose),
            Err(HostErrorCode::AuthFailed)
        );
        ensure_secure_dir_0700(&loose).unwrap();
        verify_secure_dir_0700(&loose).unwrap();
        assert_eq!(
            std::fs::metadata(&loose).unwrap().permissions().mode() & 0o777,
            0o700
        );

        // Listener rejects >100B path and pre-existing non-socket file
        let long_path = PathBuf::from(format!("/{}.s", "a".repeat(105)));
        assert_eq!(
            bind_secure_unix_listener(&long_path).err(),
            Some(HostErrorCode::PathTooLong)
        );
        let non_sock = loose.join("occupied.s");
        std::fs::write(&non_sock, b"keep").unwrap();
        assert_eq!(
            bind_secure_unix_listener(&non_sock).err(),
            Some(HostErrorCode::AuthFailed)
        );
        assert!(non_sock.exists());

        // Bind, replace stale socket, verify 0o600 + peer UID & PID
        let hid = HostId::parse("host-sec-1").unwrap();
        let sock = socket_path_for(&loose, &hid).unwrap();
        let stale = bind_secure_unix_listener(&sock).unwrap();
        drop(stale);
        let listener = bind_secure_unix_listener(&sock).unwrap();
        assert_eq!(
            std::fs::symlink_metadata(&sock)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );

        let client = UnixStream::connect(&sock).unwrap();
        let (server, _) = listener.accept().unwrap();
        verify_peer_uid(&server).unwrap();
        assert_eq!(peer_pid(&server), Some(std::process::id()));
        drop((client, server, listener));
    }

    #[test]
    fn scm_rights_roundtrip_handles_large_payload_cloexec_eof_timeout_truncation_and_sigpipe() {
        let tmp = tempfile::tempdir().unwrap();
        let sock = tmp.path().join("rt").join("fd.s");
        let listener = bind_secure_unix_listener(&sock).unwrap();

        let pair = native_pty_system()
            .openpty(PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        let raw_master = pair.master.as_raw_fd().unwrap();

        let client = UnixStream::connect(&sock).unwrap();
        let (server, _) = listener.accept().unwrap();

        let payload = vec![b'P'; 96 * 1024];
        let payload_copy = payload.clone();
        let srv_handle = std::thread::spawn(move || {
            send_frame_with_fd(
                &server,
                FrameKind::ControlResp,
                &payload_copy,
                Some(raw_master),
            )
            .unwrap();
            send_frame_with_fd(&server, FrameKind::HostEvent, b"no-fd", None).unwrap();
            drop(server);
        });

        let f1 = recv_frame_with_fd(&client).unwrap().unwrap();
        assert_eq!(f1.kind, FrameKind::ControlResp);
        assert_eq!(f1.payload, payload);
        let received_fd = f1.fd.expect("SCM_RIGHTS fd must be received");
        let flags = unsafe { libc::fcntl(received_fd.as_raw_fd(), libc::F_GETFD) };
        assert_ne!(
            flags & libc::FD_CLOEXEC,
            0,
            "received fd must have FD_CLOEXEC"
        );
        let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
        assert_eq!(
            unsafe { libc::ioctl(received_fd.as_raw_fd(), libc::TIOCGWINSZ, &mut ws) },
            0
        );
        assert_eq!((ws.ws_col, ws.ws_row), (80, 24));

        let f2 = recv_frame_with_fd(&client).unwrap().unwrap();
        assert_eq!(f2.kind, FrameKind::HostEvent);
        assert_eq!(f2.payload, b"no-fd");
        assert!(f2.fd.is_none());
        assert!(recv_frame_with_fd(&client).unwrap().is_none());
        srv_handle.join().unwrap();

        // Clean-boundary timeout returns Err(Timeout)
        let client2 = UnixStream::connect(&sock).unwrap();
        let (mut server2, _) = listener.accept().unwrap();
        client2
            .set_read_timeout(Some(Duration::from_millis(50)))
            .unwrap();
        assert_eq!(
            recv_frame_with_fd(&client2).err(),
            Some(HostErrorCode::Timeout)
        );

        // Mid-frame truncation returns Err(InvalidFrame)
        server2.write_all(&[0, 0, 0, 10, 1, 2]).unwrap();
        drop(server2);
        assert_eq!(
            recv_frame_with_fd(&client2).err(),
            Some(HostErrorCode::InvalidFrame)
        );

        // Writing to closed peer returns Err(IoFatal) without raising SIGPIPE
        let client3 = UnixStream::connect(&sock).unwrap();
        let (server3, _) = listener.accept().unwrap();
        drop(client3);
        let mut hit_err = false;
        for _ in 0..8 {
            if send_frame_with_fd(&server3, FrameKind::ControlResp, b"dead", None)
                == Err(HostErrorCode::IoFatal)
            {
                hit_err = true;
                break;
            }
        }
        assert!(hit_err);
    }

    #[test]
    fn recv_frame_survives_mid_frame_read_slice_delays_and_fails_fatal_when_body_deadline_expires()
    {
        use crate::ipc::recv_frame_with_fd_timeout;

        // 1. Mid-frame body delayed across multiple SO_RCVTIMEO slices must succeed.
        let (mut tx, rx) = UnixStream::pair().unwrap();
        rx.set_read_timeout(Some(Duration::from_millis(40)))
            .unwrap();
        let frame =
            kaya_pty_protocol::encode_frame(FrameKind::ControlReq, b"delayed-body").unwrap();
        let split = 6; // 4-byte length header + 2 body bytes sent first
        tx.write_all(&frame[..split]).unwrap();
        let sender = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(130));
            tx.write_all(&frame[split..]).unwrap();
            tx
        });
        let got = recv_frame_with_fd(&rx)
            .expect("delayed mid-frame body must survive read-slice timeouts")
            .expect("frame");
        assert_eq!(got.kind, FrameKind::ControlReq);
        assert_eq!(got.payload, b"delayed-body");
        let _keep = sender.join().unwrap();

        // 2. Truly stalled mid-frame body exceeding frame deadline returns IoFatal (never Timeout).
        let (mut tx2, rx2) = UnixStream::pair().unwrap();
        rx2.set_read_timeout(Some(Duration::from_millis(30)))
            .unwrap();
        tx2.write_all(&16u32.to_be_bytes()).unwrap();
        tx2.write_all(&[1, 2]).unwrap();
        let t0 = std::time::Instant::now();
        let err = recv_frame_with_fd_timeout(&rx2, Duration::from_millis(120)).err();
        assert_eq!(err, Some(HostErrorCode::IoFatal));
        assert!(t0.elapsed() >= Duration::from_millis(90));
        drop(tx2);
    }
}
