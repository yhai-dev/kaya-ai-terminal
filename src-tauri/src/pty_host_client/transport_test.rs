use super::transport::*;
use kaya_pty_host::server::{HostServer, HostServerConfig};
use kaya_pty_protocol::{
    ControlRequest, ControlResponse, FrameKind, HostErrorCode, HostId, HostRole, PaneId,
};
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::time::Duration;

#[test]
fn dir_0700_and_regular_token_readers_reject_symlinks_fifo_loose_perms_and_oversize() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("sec");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(verify_dir_0700(&dir), Err(HostErrorCode::AuthFailed));
    ensure_dir_0700(&dir).unwrap();
    verify_dir_0700(&dir).unwrap();

    // Symlink dir rejected
    let sym_dir = tmp.path().join("sym-sec");
    std::os::unix::fs::symlink(&dir, &sym_dir).unwrap();
    assert_eq!(verify_dir_0700(&sym_dir), Err(HostErrorCode::AuthFailed));
    assert_eq!(ensure_dir_0700(&sym_dir), Err(HostErrorCode::AuthFailed));

    // Dirty path rejected
    assert_eq!(
        verify_dir_0700(&dir.join(".")),
        Err(HostErrorCode::InvalidId)
    );

    // Token file checks: NotFound, loose 0o644, invalid hex, oversized, symlink, FIFO, valid 0o600
    let tok = dir.join("token-h1.key");
    assert_eq!(read_token_file_0600(&tok), Err(HostErrorCode::NotFound));

    let valid_hex = "a".repeat(64);
    std::fs::write(&tok, &valid_hex).unwrap();
    std::fs::set_permissions(&tok, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(read_token_file_0600(&tok), Err(HostErrorCode::AuthFailed));

    std::fs::set_permissions(&tok, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(read_token_file_0600(&tok).unwrap(), valid_hex);

    std::fs::write(&tok, "not-hex").unwrap();
    assert_eq!(read_token_file_0600(&tok), Err(HostErrorCode::AuthFailed));

    std::fs::write(&tok, "b".repeat(512)).unwrap();
    assert_eq!(read_token_file_0600(&tok), Err(HostErrorCode::AuthFailed));

    let sym_tok = dir.join("sym-tok.key");
    std::fs::write(&tok, &valid_hex).unwrap();
    std::os::unix::fs::symlink(&tok, &sym_tok).unwrap();
    assert_eq!(
        read_token_file_0600(&sym_tok),
        Err(HostErrorCode::AuthFailed)
    );

    // FIFO rejected without blocking thanks to O_NONBLOCK
    let fifo = dir.join("fifo.key");
    let c_fifo = std::ffi::CString::new(fifo.to_string_lossy().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
    assert_eq!(read_token_file_0600(&fifo), Err(HostErrorCode::AuthFailed));

    // read_regular_0600 enforces max_bytes
    let reg = dir.join("registry.json");
    std::fs::write(&reg, b"{\"hosts\":[]}").unwrap();
    std::fs::set_permissions(&reg, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(read_regular_0600(&reg, 64).unwrap(), b"{\"hosts\":[]}");
    assert_eq!(read_regular_0600(&reg, 4), Err(HostErrorCode::AuthFailed));
}

#[test]
fn is_process_alive_with_start_handles_self_invalid_and_macos_zombie() {
    assert!(!is_process_alive_with_start(0, 1));
    assert!(!is_process_alive_with_start(1, 1));
    assert!(!is_process_alive_with_start(std::process::id(), 0));
    assert!(!is_process_alive_with_start(999_999, 1));

    #[cfg(target_os = "macos")]
    {
        let self_pid = std::process::id();
        let self_start = kaya_pty_host::vt_state::process_started_at(self_pid as i32);
        assert!(self_start > 0);
        assert!(is_process_alive_with_start(self_pid, self_start));
        assert!(!is_process_alive_with_start(self_pid, self_start + 1));

        // Unreaped zombie child must be treated as dead
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .spawn()
            .unwrap();
        let cpid = child.id();
        let cstart = kaya_pty_host::vt_state::process_started_at(cpid as i32);
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while std::time::Instant::now() < deadline && is_process_alive_with_start(cpid, cstart) {
            std::thread::sleep(Duration::from_millis(15));
        }
        assert!(!is_process_alive_with_start(cpid, cstart));
        let _ = child.wait();
    }
}

#[test]
fn transport_handshakes_verifies_peer_pid_scm_rights_cloexec_timeout_and_eof() {
    let tmp = tempfile::tempdir().unwrap();
    let handle = HostServer::start(HostServerConfig {
        host_id: HostId::parse("h-l4b2").unwrap(),
        binary_version: "1.2.0".into(),
        binary_sha256: "a".repeat(64),
        control_dir: tmp.path().join("ctrl"),
        runtime_dir: tmp.path().join("rt"),
        terminal_dir: tmp.path().join("term"),
        idle_grace: Duration::from_secs(5),
        initial_role: HostRole::Primary,
    })
    .unwrap();

    let token = read_token_file_0600(&handle.token_path).unwrap();
    assert_eq!(token, handle.auth_token);

    let stream = UnixStream::connect(&handle.socket_path).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let pid = verify_peer_uid_and_pid(&stream, Some(std::process::id())).unwrap();
    assert_eq!(pid, std::process::id());
    assert_eq!(
        verify_peer_uid_and_pid(&stream, Some(std::process::id() + 999)).unwrap_err(),
        HostErrorCode::AuthFailed
    );

    // Hello round-trip
    let hello = serde_json::to_vec(&ControlRequest::Hello {
        client_version: "1.2.0".into(),
        protocol_min: 1,
        protocol_max: 1,
        auth_token: token,
    })
    .unwrap();
    send_frame(&stream, FrameKind::ControlReq, &hello).unwrap();
    let ack = recv_frame_with_fd(&stream).unwrap().unwrap();
    assert_eq!(ack.kind, FrameKind::ControlResp);
    assert!(matches!(
        serde_json::from_slice::<ControlResponse>(&ack.payload).unwrap(),
        ControlResponse::HelloAck { .. }
    ));

    // Timeout on idle read returns HostErrorCode::Timeout without corrupting stream
    stream
        .set_read_timeout(Some(Duration::from_millis(60)))
        .unwrap();
    assert_eq!(
        recv_frame_with_fd(&stream).err(),
        Some(HostErrorCode::Timeout)
    );
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();

    // CreateSession receives SCM_RIGHTS fd with FD_CLOEXEC and valid foreground pgrp
    let create = serde_json::to_vec(&ControlRequest::CreateSession {
        pane_id: PaneId::parse("p-l4b2").unwrap(),
        host_session_id: None,
        shell: "/bin/sh".into(),
        args: vec![],
        cwd: None,
        env: vec![],
        zdotdir_path: None,
        cols: 80,
        rows: 24,
        scrollback_enabled: false,
    })
    .unwrap();
    send_frame(&stream, FrameKind::ControlReq, &create).unwrap();
    let resp = recv_frame_with_fd(&stream).unwrap().unwrap();
    let fd = resp.fd.expect("CreateSessionAck must carry SCM_RIGHTS fd");
    let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFD) };
    assert_ne!(flags & libc::FD_CLOEXEC, 0);
    assert!(unsafe { libc::tcgetpgrp(fd.as_raw_fd()) } > 0);
    drop(fd);

    // ShutdownAll -> ShutdownAck -> drain any trailing HostEvent -> clean EOF (Ok(None))
    let shut = serde_json::to_vec(&ControlRequest::ShutdownAll { timeout_ms: 1500 }).unwrap();
    send_frame(&stream, FrameKind::ControlReq, &shut).unwrap();
    let sack = loop {
        let f = recv_frame_with_fd(&stream).unwrap().unwrap();
        if f.kind == FrameKind::ControlResp {
            break f;
        }
        assert_eq!(f.kind, FrameKind::HostEvent);
    };
    assert_eq!(
        serde_json::from_slice::<ControlResponse>(&sack.payload).unwrap(),
        ControlResponse::ShutdownAck { closed_sessions: 1 }
    );
    while let Some(f) = recv_frame_with_fd(&stream).unwrap() {
        assert_eq!(f.kind, FrameKind::HostEvent);
    }
    drop(stream);
    handle.join();
}

#[test]
fn send_frame_distinguishes_partial_write_io_fatal_from_zero_offset_timeout_and_sigpipe() {
    let (a, b) = UnixStream::pair().unwrap();
    a.set_write_timeout(Some(Duration::from_millis(40)))
        .unwrap();

    // (a) Large payload (>512 KiB) against unread peer writes >0 bytes then times out -> IoFatal
    let big = vec![b'X'; 600 * 1024];
    assert_eq!(
        send_frame(&a, FrameKind::ControlReq, &big),
        Err(HostErrorCode::IoFatal)
    );

    // (b) Subsequent send on already-full socket writes 0 bytes before timeout -> Timeout
    assert_eq!(
        send_frame(&a, FrameKind::ControlReq, b"tiny"),
        Err(HostErrorCode::Timeout)
    );

    // (c) Dropped peer returns IoFatal without raising SIGPIPE
    drop(b);
    assert_eq!(
        send_frame(&a, FrameKind::ControlReq, b"after-close"),
        Err(HostErrorCode::IoFatal)
    );
}

#[test]
fn recv_frame_rejects_extra_scm_rights_without_fd_leak_and_rejects_malformed_headers_and_eof() {
    use kaya_pty_protocol::MAX_FRAME_BYTES;
    use std::io::Write;
    use std::os::fd::{FromRawFd, OwnedFd, RawFd};

    // 1. Frame carrying 2 SCM_RIGHTS FDs must return InvalidFrame and close both received FDs
    let (sender, receiver) = UnixStream::pair().unwrap();
    receiver
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let make_pipe = || -> (OwnedFd, OwnedFd) {
        let mut fds = [0 as RawFd; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        unsafe {
            assert_eq!(libc::fcntl(fds[0], libc::F_SETFD, libc::FD_CLOEXEC), 0);
            assert_eq!(libc::fcntl(fds[1], libc::F_SETFD, libc::FD_CLOEXEC), 0);
            assert_eq!(libc::fcntl(fds[0], libc::F_SETFL, libc::O_NONBLOCK), 0);
            (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1]))
        }
    };
    let (r1, w1) = make_pipe();
    let (r2, w2) = make_pipe();
    let frame = kaya_pty_protocol::encode_frame(FrameKind::ControlResp, b"{}").unwrap();
    #[repr(C, align(8))]
    struct TwoFdCmsg([u8; 64]);
    let mut cbuf = TwoFdCmsg([0u8; 64]);
    let mut iov = libc::iovec {
        iov_base: frame.as_ptr() as *mut libc::c_void,
        iov_len: frame.len(),
    };
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    let payload_bytes = (2 * std::mem::size_of::<RawFd>()) as u32;
    msg.msg_control = cbuf.0.as_mut_ptr().cast();
    msg.msg_controllen = unsafe { libc::CMSG_SPACE(payload_bytes) } as _;
    unsafe {
        let hdr = libc::CMSG_FIRSTHDR(&msg);
        (*hdr).cmsg_level = libc::SOL_SOCKET;
        (*hdr).cmsg_type = libc::SCM_RIGHTS;
        (*hdr).cmsg_len = libc::CMSG_LEN(payload_bytes) as _;
        let data = libc::CMSG_DATA(hdr).cast::<RawFd>();
        std::ptr::write_unaligned(data, w1.as_raw_fd());
        std::ptr::write_unaligned(data.add(1), w2.as_raw_fd());
        assert!(libc::sendmsg(sender.as_raw_fd(), &msg, 0) > 0);
    }
    // Drop sender's copies of w1 & w2 so ONLY receiver's received FDs could keep pipes open
    drop((w1, w2));
    assert_eq!(
        recv_frame_with_fd(&receiver).err(),
        Some(HostErrorCode::InvalidFrame)
    );
    // Both pipe read-ends must immediately report 0 (EOF), proving received FDs were closed
    let mut byte = [0u8; 1];
    assert_eq!(
        unsafe { libc::read(r1.as_raw_fd(), byte.as_mut_ptr().cast(), 1) },
        0
    );
    assert_eq!(
        unsafe { libc::read(r2.as_raw_fd(), byte.as_mut_ptr().cast(), 1) },
        0
    );

    // 2. Invalid body_len = 0 and > MAX_FRAME_BYTES -> InvalidFrame
    for bad_len in [0u32, (MAX_FRAME_BYTES as u32) + 1] {
        let (mut tx, rx) = UnixStream::pair().unwrap();
        tx.write_all(&bad_len.to_be_bytes()).unwrap();
        drop(tx);
        assert_eq!(
            recv_frame_with_fd(&rx).err(),
            Some(HostErrorCode::InvalidFrame)
        );
    }

    // 3. Mid-frame EOF (declares 16 bytes, closes after 3 bytes) -> InvalidFrame
    let (mut tx, rx) = UnixStream::pair().unwrap();
    tx.write_all(&16u32.to_be_bytes()).unwrap();
    tx.write_all(&[1, 2, 3]).unwrap();
    drop(tx);
    assert_eq!(
        recv_frame_with_fd(&rx).err(),
        Some(HostErrorCode::InvalidFrame)
    );
}

#[test]
fn recv_frame_survives_mid_frame_read_slice_delays_and_fails_fatal_when_body_deadline_expires() {
    use std::io::Write;

    // 1. Mid-frame body delayed across multiple 40ms SO_RCVTIMEO slices succeeds.
    let (mut tx, rx) = UnixStream::pair().unwrap();
    rx.set_read_timeout(Some(Duration::from_millis(40)))
        .unwrap();
    let frame = kaya_pty_protocol::encode_frame(FrameKind::HostEvent, b"delayed-client").unwrap();
    let split = 6;
    tx.write_all(&frame[..split]).unwrap();
    let sender = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(130));
        tx.write_all(&frame[split..]).unwrap();
        tx
    });
    let got = recv_frame_with_fd(&rx)
        .expect("delayed mid-frame body must survive client read-slice timeouts")
        .expect("frame");
    assert_eq!(got.kind, FrameKind::HostEvent);
    assert_eq!(got.payload, b"delayed-client");
    let _keep = sender.join().unwrap();

    // 2. Truly stalled mid-frame body exceeding body deadline returns IoFatal (never Timeout).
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
