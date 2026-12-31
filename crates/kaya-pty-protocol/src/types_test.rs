use crate::*;
use std::collections::VecDeque;
use std::io::{self, Cursor, ErrorKind, Read};
use std::path::Path;

struct ScriptedReader(VecDeque<io::Result<Vec<u8>>>);

impl Read for ScriptedReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let Some(next) = self.0.pop_front() else {
            return Ok(0);
        };
        let bytes = next?;
        if bytes.is_empty() {
            return Ok(0);
        }
        let n = bytes.len().min(buf.len());
        buf[..n].copy_from_slice(&bytes[..n]);
        if n < bytes.len() {
            self.0.push_front(Ok(bytes[n..].to_vec()));
        }
        Ok(n)
    }
}

#[test]
fn newtype_ids_validate_strict_charset_and_reject_traversal() {
    assert!(PaneId::parse("pane_01-abc").is_ok());
    assert!(HostId::parse("550e8400-e29b-41d4-a716-446655440000").is_ok());
    assert!(HostSessionId::parse("hs-001").is_ok());

    for bad in [
        "",
        " ",
        "..",
        "a/b",
        "a\\b",
        "a..b",
        "bad\0id",
        "bad\nid",
        &"a".repeat(65),
    ] {
        assert_eq!(PaneId::parse(bad), Err(HostErrorCode::InvalidId), "{bad:?}");
        assert_eq!(HostId::parse(bad), Err(HostErrorCode::InvalidId), "{bad:?}");
        assert_eq!(
            HostSessionId::parse(bad),
            Err(HostErrorCode::InvalidId),
            "{bad:?}"
        );
        let json = serde_json::to_string(bad).unwrap();
        assert!(serde_json::from_str::<PaneId>(&json).is_err());
        assert!(serde_json::from_str::<HostId>(&json).is_err());
        assert!(serde_json::from_str::<HostSessionId>(&json).is_err());
    }
}

#[test]
fn error_code_all_variants_roundtrip_retryability_and_unknown_fallback() {
    let retryable = [
        (HostErrorCode::Busy, "\"busy\""),
        (HostErrorCode::HostStarting, "\"host_starting\""),
        (HostErrorCode::Timeout, "\"timeout\""),
        (HostErrorCode::IoTransient, "\"io_transient\""),
    ];
    for (code, wire) in retryable {
        assert!(code.is_retryable(), "{code:?}");
        assert_eq!(serde_json::to_string(&code).unwrap(), wire);
        assert_eq!(serde_json::from_str::<HostErrorCode>(wire).unwrap(), code);
    }

    let terminal = [
        (HostErrorCode::AuthFailed, "\"auth_failed\""),
        (
            HostErrorCode::ProtocolUnsupported,
            "\"protocol_unsupported\"",
        ),
        (HostErrorCode::InvalidId, "\"invalid_id\""),
        (HostErrorCode::PathTooLong, "\"path_too_long\""),
        (HostErrorCode::AlreadyExists, "\"already_exists\""),
        (HostErrorCode::NotFound, "\"not_found\""),
        (HostErrorCode::SessionClosed, "\"session_closed\""),
        (HostErrorCode::InvalidFrame, "\"invalid_frame\""),
        (HostErrorCode::IoFatal, "\"io_fatal\""),
        (HostErrorCode::Internal, "\"internal\""),
        (HostErrorCode::Unknown, "\"unknown\""),
    ];
    for (code, wire) in terminal {
        assert!(!code.is_retryable(), "{code:?}");
        assert_eq!(serde_json::to_string(&code).unwrap(), wire);
        assert_eq!(serde_json::from_str::<HostErrorCode>(wire).unwrap(), code);
    }

    let parsed: HostErrorCode = serde_json::from_str("\"future_error_code_v9\"").unwrap();
    assert_eq!(parsed, HostErrorCode::Unknown);
}

#[test]
fn registry_summary_and_scrollback_dual_state_roundtrip_and_compat() {
    let host_id = HostId::parse("host-1234567890ab").unwrap();
    let manifest = RegistryManifest {
        schema_version: 1,
        hosts: vec![HostRecord {
            host_id: host_id.clone(),
            protocol_version: PTY_HOST_PROTOCOL_VERSION,
            binary_version: "1.2.0".into(),
            binary_sha256: "a".repeat(64),
            pid: 42,
            started_at: 12345,
            socket_path: "/tmp/kp-0123456789ab/abcdef012345.s".into(),
            token_file: "token-host-1234567890ab.key".into(),
            role: HostRole::Primary,
        }],
    };
    let json = serde_json::to_string(&manifest).unwrap();
    assert_eq!(
        serde_json::from_str::<RegistryManifest>(&json).unwrap(),
        manifest
    );

    let forward: RegistryManifest = serde_json::from_str(
        r#"{"future_flag":true,"hosts":[{"host_id":"host-1","protocol_version":1,"pid":99,"started_at":123,"socket_path":"/tmp/a.s","role":"future_role","extra_col":42}]}"#,
    )
    .unwrap();
    assert_eq!(forward.schema_version, 1);
    assert_eq!(forward.hosts.len(), 1);
    assert_eq!(forward.hosts[0].role, HostRole::Unknown);
    assert!(forward.hosts[0].token_file.is_empty());

    // SessionSummary: omitted optional fields, explicit null, and populated dual-state
    let minimal: SessionSummary = serde_json::from_str(
        r#"{"pane_id":"p1","host_session_id":"s1","alive":true,"cols":120,"rows":40}"#,
    )
    .unwrap();
    assert_eq!(minimal.shell_pid, None);
    assert!(!minimal.has_alt_screen);

    let explicit_null: SessionSummary = serde_json::from_str(
        r#"{"pane_id":"p1","host_session_id":"s1","shell_pid":null,"alive":false,"cols":80,"rows":24,"has_alt_screen":false}"#,
    )
    .unwrap();
    assert_eq!(explicit_null.shell_pid, None);
    assert!(!explicit_null.alive);

    let populated = SessionSummary {
        pane_id: PaneId::parse("p2").unwrap(),
        host_session_id: HostSessionId::parse("s2").unwrap(),
        shell_pid: Some(4321),
        alive: false,
        cols: 160,
        rows: 50,
        has_alt_screen: true,
    };
    assert_eq!(
        serde_json::from_str::<SessionSummary>(&serde_json::to_string(&populated).unwrap())
            .unwrap(),
        populated
    );

    // ScrollbackRangeChunk: true/false round-trip + omitted default false
    let offset = ScrollbackOffset {
        monotonic_written: 4096,
        file_start_offset: 1024,
    };
    for truncated in [false, true] {
        let chunk = ScrollbackRangeChunk {
            data: b"tail-bytes".to_vec(),
            offset,
            truncated_before_baseline: truncated,
        };
        assert_eq!(
            serde_json::from_str::<ScrollbackRangeChunk>(&serde_json::to_string(&chunk).unwrap())
                .unwrap(),
            chunk
        );
    }
    let legacy_chunk: ScrollbackRangeChunk = serde_json::from_str(
        r#"{"data":[65,66],"offset":{"monotonic_written":2,"file_start_offset":0}}"#,
    )
    .unwrap();
    assert_eq!(legacy_chunk.data, b"AB");
    assert!(!legacy_chunk.truncated_before_baseline);

    let fence = ScrollbackFenceInfo {
        reader_busy_seq: 4,
        enqueued_bytes: 2048,
        flushed_bytes: 2048,
        offset,
    };
    assert_eq!(
        serde_json::from_str::<ScrollbackFenceInfo>(&serde_json::to_string(&fence).unwrap())
            .unwrap(),
        fence
    );
}

#[test]
fn frame_codec_all_kinds_empty_payload_bounds_and_io_state_machine() {
    for (kind, payload) in [
        (FrameKind::ControlReq, b"{}".as_slice()),
        (FrameKind::ControlResp, b"{\"kind\":\"ok\"}".as_slice()),
        (FrameKind::HostEvent, b"{\"event\":\"unknown\"}".as_slice()),
        (FrameKind::RawOutput, b"".as_slice()),
    ] {
        let encoded = encode_frame(kind, payload).unwrap();
        let mut cur = Cursor::new(encoded);
        let (got_kind, got_payload) = read_frame(&mut cur).unwrap().unwrap();
        assert_eq!(got_kind, kind);
        assert_eq!(got_payload, payload);
        assert_eq!(read_frame(&mut cur).unwrap(), None);
    }

    // Zero-length & MAX_FRAME_BYTES + 1 boundaries
    let mut zero = Cursor::new(vec![0, 0, 0, 0]);
    assert_eq!(read_frame(&mut zero), Err(HostErrorCode::InvalidFrame));
    let just_over = (MAX_FRAME_BYTES as u32) + 1;
    let mut over = Cursor::new(just_over.to_be_bytes().to_vec());
    assert_eq!(read_frame(&mut over), Err(HostErrorCode::InvalidFrame));
    assert_eq!(
        encode_frame(FrameKind::RawOutput, &vec![0u8; MAX_FRAME_BYTES]),
        Err(HostErrorCode::InvalidFrame)
    );

    // Byte-by-byte fragmented read + EINTR during header and body recovers cleanly
    let frame = encode_frame(FrameKind::HostEvent, b"hello").unwrap();
    let mut chunks = VecDeque::new();
    chunks.push_back(Err(io::Error::from(ErrorKind::Interrupted)));
    for b in frame {
        chunks.push_back(Ok(vec![b]));
        chunks.push_back(Err(io::Error::from(ErrorKind::Interrupted)));
    }
    let mut reader = ScriptedReader(chunks);
    assert_eq!(
        read_frame(&mut reader).unwrap(),
        Some((FrameKind::HostEvent, b"hello".to_vec()))
    );

    // Clean boundary (read_n == 0): WouldBlock/TimedOut is retryable; ConnectionReset is IoFatal
    for kind in [ErrorKind::WouldBlock, ErrorKind::TimedOut] {
        let mut r = ScriptedReader(VecDeque::from([Err(io::Error::from(kind))]));
        let err = read_frame(&mut r).unwrap_err();
        assert_eq!(err, HostErrorCode::Timeout);
        assert!(err.is_retryable());
    }
    let mut r_reset = ScriptedReader(VecDeque::from([Err(io::Error::from(
        ErrorKind::ConnectionReset,
    ))]));
    let err_reset = read_frame(&mut r_reset).unwrap_err();
    assert_eq!(err_reset, HostErrorCode::IoFatal);
    assert!(!err_reset.is_retryable());

    // Mid-header (read_n == 2) TimedOut MUST be non-retryable IoFatal to prevent frame desync
    let mut r_mid_hdr = ScriptedReader(VecDeque::from([
        Ok(vec![0, 0]),
        Err(io::Error::from(ErrorKind::TimedOut)),
    ]));
    let err_mid = read_frame(&mut r_mid_hdr).unwrap_err();
    assert_eq!(err_mid, HostErrorCode::IoFatal);
    assert!(!err_mid.is_retryable());

    // Body UnexpectedEof -> InvalidFrame; Body ConnectionReset -> IoFatal
    let mut r_eof = ScriptedReader(VecDeque::from([
        Ok(vec![0, 0, 0, 5]),
        Ok(vec![1, b'a']),
        Err(io::Error::from(ErrorKind::UnexpectedEof)),
    ]));
    assert_eq!(read_frame(&mut r_eof), Err(HostErrorCode::InvalidFrame));

    let mut r_body_reset = ScriptedReader(VecDeque::from([
        Ok(vec![0, 0, 0, 5]),
        Ok(vec![1, b'a']),
        Err(io::Error::from(ErrorKind::ConnectionReset)),
    ]));
    assert_eq!(read_frame(&mut r_body_reset), Err(HostErrorCode::IoFatal));

    let mut bad_kind = Cursor::new(vec![0, 0, 0, 2, 99, b'x']);
    assert_eq!(read_frame(&mut bad_kind), Err(HostErrorCode::InvalidFrame));
}

#[test]
fn socket_paths_respect_macos_sun_len_and_avoid_prefix_collisions() {
    let long_home = Path::new("/Users/very-long-username/.kaya-dev-home/profiles")
        .join("a".repeat(80))
        .join("b".repeat(80));
    let control = host_control_dir(&long_home);
    assert!(control.ends_with(".kaya-host/pty-host"));
    assert!(registry_path(&control).ends_with("registry.json"));
    assert!(registry_lock_path(&control).ends_with("registry.lock"));

    // Real 67-byte canonicalized macOS tempfile::TempDir path must stay <= 100 bytes
    let macos_canonical_tmp =
        Path::new("/private/var/folders/g7/j8ld_1r91dzghj6y98b1cx080000gn/T/.tmpAbCdEf");
    assert_eq!(macos_canonical_tmp.as_os_str().as_encoded_bytes().len(), 67);
    let runtime = runtime_socket_dir(macos_canonical_tmp, &control);

    // Two HostIds sharing a 16+ char prefix must hash to distinct socket paths
    let host_a = HostId::parse("kaya-pty-host-v1-550e8400").unwrap();
    let host_b = HostId::parse("kaya-pty-host-v1-99999999").unwrap();
    let sock_a = socket_path_for(&runtime, &host_a).unwrap();
    let sock_b = socket_path_for(&runtime, &host_b).unwrap();
    assert_ne!(sock_a, sock_b);
    assert!(
        sock_a.as_os_str().as_encoded_bytes().len() <= MAX_UNIX_SOCKET_PATH_BYTES,
        "socket path too long: {}",
        sock_a.display()
    );

    assert!(token_file_path(&control, &host_a).ends_with("token-kaya-pty-host-v1-550e8400.key"));

    let runtime2 = runtime_socket_dir(macos_canonical_tmp, &host_control_dir(Path::new("/other")));
    assert_ne!(runtime, runtime2);

    let huge_tmp = Path::new("/").join("x".repeat(120));
    assert_eq!(
        socket_path_for(&huge_tmp, &host_a),
        Err(HostErrorCode::PathTooLong)
    );
}
