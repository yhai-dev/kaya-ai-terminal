use crate::*;

#[test]
fn golden_roundtrip_all_requests_responses_and_events() {
    let pane = PaneId::parse("pane-1").unwrap();
    let host_id = HostId::parse("host-1234567890ab").unwrap();
    let sid = HostSessionId::parse("sess-1").unwrap();

    for scrollback_enabled in [true, false] {
        let req = ControlRequest::CreateSession {
            pane_id: pane.clone(),
            host_session_id: None,
            shell: "/bin/zsh".into(),
            args: vec!["-i".into(), "-l".into()],
            cwd: Some("/tmp/work".into()),
            env: vec![("TERM".into(), "xterm-256color".into())],
            zdotdir_path: Some("/tmp/kaya-123".into()),
            cols: 120,
            rows: 40,
            scrollback_enabled,
        };
        let json = serde_json::to_string(&req).unwrap();
        assert_eq!(serde_json::from_str::<ControlRequest>(&json).unwrap(), req);
    }

    let requests = vec![
        ControlRequest::Hello {
            client_version: "4.0.0-rc.1".into(),
            protocol_min: MIN_SUPPORTED_PROTOCOL_VERSION,
            protocol_max: PTY_HOST_PROTOCOL_VERSION,
            auth_token: "deadbeef".into(),
        },
        ControlRequest::AttachBackend {
            pane_id: pane.clone(),
        },
        ControlRequest::AttachUi {
            host_session_id: sid.clone(),
            cols: 120,
            rows: 40,
        },
        ControlRequest::DetachUi {
            host_session_id: sid.clone(),
        },
        ControlRequest::WriteInput {
            host_session_id: sid.clone(),
            request_id: 7,
            data: b"ls\r".to_vec(),
        },
        ControlRequest::Resize {
            host_session_id: sid.clone(),
            cols: 140,
            rows: 45,
        },
        ControlRequest::SetScrollbackPersistence {
            host_session_id: sid.clone(),
            enabled: true,
        },
        ControlRequest::SetScrollbackPersistence {
            host_session_id: sid.clone(),
            enabled: false,
        },
        ControlRequest::QueryScrollbackFence {
            host_session_id: sid.clone(),
        },
        ControlRequest::ReadScrollbackRange {
            pane_id: pane.clone(),
            baseline_monotonic_offset: 1024,
            max_bytes: 65536,
        },
        ControlRequest::DeleteScrollback {
            pane_id: pane.clone(),
        },
        ControlRequest::CloseSession {
            host_session_id: sid.clone(),
        },
        ControlRequest::FlowCredit {
            host_session_id: sid.clone(),
            frames: 16,
            bytes: 4096,
        },
        ControlRequest::DetachClient,
        ControlRequest::ShutdownAll { timeout_ms: 5000 },
    ];
    for req in requests {
        let json = serde_json::to_string(&req).unwrap();
        assert_eq!(serde_json::from_str::<ControlRequest>(&json).unwrap(), req);
    }

    let offset = ScrollbackOffset {
        monotonic_written: 2048,
        file_start_offset: 512,
    };
    let agy_some = AgyWireStatus {
        owner_pid: 42,
        owner_started_at: 9999,
        status: Some(AgyWireTurnStatus::Working),
        host_seq: 3,
        age_ms: 120,
    };
    let agy_clear = AgyWireStatus {
        owner_pid: 42,
        owner_started_at: 9999,
        status: None,
        host_seq: 4,
        age_ms: 0,
    };
    let responses = vec![
        ControlResponse::HelloAck {
            host_id,
            protocol_version: PTY_HOST_PROTOCOL_VERSION,
            binary_version: "1.2.0".into(),
            binary_sha256: "a".repeat(64),
            role: HostRole::Primary,
            sessions: vec![SessionSummary {
                pane_id: pane.clone(),
                host_session_id: sid.clone(),
                shell_pid: Some(1001),
                alive: true,
                cols: 120,
                rows: 40,
                has_alt_screen: true,
            }],
        },
        ControlResponse::CreateSessionAck {
            host_session_id: sid.clone(),
            shell_pid: Some(1001),
            offset,
        },
        ControlResponse::AttachBackendAck {
            host_session_id: sid.clone(),
            shell_pid: Some(1001),
            cols: 120,
            rows: 40,
            screen_text_seed: "prompt$ ".into(),
            has_alt_screen: true,
            offset,
            agy_status: Some(agy_some.clone()),
        },
        ControlResponse::AttachBackendAck {
            host_session_id: sid.clone(),
            shell_pid: None,
            cols: 80,
            rows: 24,
            screen_text_seed: String::new(),
            has_alt_screen: false,
            offset: ScrollbackOffset::default(),
            agy_status: None,
        },
        ControlResponse::AttachUiAck {
            host_session_id: sid.clone(),
            snapshot_seq: 9,
            primary_scrollback_tail: b"line1\r\n".to_vec(),
            vt_state_snapshot: b"\x1b[?1049h".to_vec(),
            agy_status: Some(agy_clear),
        },
        ControlResponse::ScrollbackFenceAck {
            fence: ScrollbackFenceInfo {
                reader_busy_seq: 4,
                enqueued_bytes: 2048,
                flushed_bytes: 2048,
                offset,
            },
        },
        ControlResponse::ScrollbackRangeAck {
            chunk: ScrollbackRangeChunk {
                data: b"tail".to_vec(),
                offset,
                truncated_before_baseline: true,
            },
        },
        ControlResponse::Ok,
        ControlResponse::ShutdownAck { closed_sessions: 2 },
        ControlResponse::Error {
            code: HostErrorCode::AlreadyExists,
            message: "pane alive".into(),
        },
    ];
    for resp in responses {
        let json = serde_json::to_string(&resp).unwrap();
        assert_eq!(
            serde_json::from_str::<ControlResponse>(&json).unwrap(),
            resp
        );
    }

    let events = vec![
        HostEvent::OutputChunk {
            host_session_id: sid.clone(),
            host_seq: 10,
            data: b"hello".to_vec(),
            offset,
        },
        HostEvent::AgyStatus {
            host_session_id: sid.clone(),
            status: agy_some,
        },
        HostEvent::AgyQuery {
            host_session_id: sid.clone(),
            query: AgyWireQuery {
                query_id: "q-1".into(),
                candidate_pid: 42,
                candidate_started_at: 9999,
                candidate_exe: Some("/usr/local/bin/agy".into()),
                host_seq: 11,
                age_ms: 250,
            },
        },
        HostEvent::SessionExited {
            host_session_id: sid.clone(),
            pane_id: pane.clone(),
            exit_code: Some(0),
        },
        HostEvent::SessionExited {
            host_session_id: sid,
            pane_id: pane,
            exit_code: None,
        },
    ];
    for ev in events {
        let json = serde_json::to_string(&ev).unwrap();
        assert_eq!(serde_json::from_str::<HostEvent>(&json).unwrap(), ev);
    }
}

#[test]
fn forward_compat_unknown_variants_legacy_defaults_and_invalid_embedded_ids() {
    assert_eq!(
        serde_json::from_str::<ControlRequest>(r#"{"op":"future_v2_op","extra":{"x":1}}"#).unwrap(),
        ControlRequest::Unknown
    );
    assert_eq!(
        serde_json::from_str::<HostEvent>(r#"{"event":"future_v2_event","nested":{"x":1}}"#)
            .unwrap(),
        HostEvent::Unknown
    );
    assert_eq!(
        serde_json::from_str::<ControlResponse>(r#"{"kind":"future_v2_ack","extra":[1,2,3]}"#)
            .unwrap(),
        ControlResponse::Unknown
    );
    assert_eq!(
        serde_json::from_str::<AgyWireTurnStatus>("\"thinking_v2\"").unwrap(),
        AgyWireTurnStatus::Unknown
    );

    // Embedded invalid PaneId / HostSessionId fail closed during deserialization
    assert!(serde_json::from_str::<ControlRequest>(
        r#"{"op":"attach_backend","pane_id":"../evil"}"#
    )
    .is_err());
    assert!(serde_json::from_str::<ControlRequest>(
        r#"{"op":"close_session","host_session_id":"bad/id"}"#
    )
    .is_err());
    assert!(serde_json::from_str::<HostEvent>(
        r#"{"event":"session_exited","host_session_id":"s1","pane_id":"../evil"}"#
    )
    .is_err());

    // Legacy omitted optional fields across all message types
    let legacy_req: ControlRequest = serde_json::from_str(
        r#"{"op":"create_session","pane_id":"p1","shell":"/bin/zsh","cols":80,"rows":24}"#,
    )
    .unwrap();
    match &legacy_req {
        ControlRequest::CreateSession {
            host_session_id,
            cwd,
            zdotdir_path,
            args,
            env,
            scrollback_enabled,
            ..
        } => {
            assert!(host_session_id.is_none());
            assert!(cwd.is_none());
            assert!(zdotdir_path.is_none());
            assert!(args.is_empty());
            assert!(env.is_empty());
            assert!(scrollback_enabled);
        }
        other => panic!("unexpected: {other:?}"),
    }

    let wire_none = serde_json::to_string(&legacy_req).unwrap();
    assert!(
        !wire_none.contains("host_session_id"),
        "host_session_id: None must omit the wire key: {wire_none}"
    );
    let req_with_id = ControlRequest::CreateSession {
        pane_id: PaneId::parse("p-id").unwrap(),
        host_session_id: Some(HostSessionId::parse("hs-client-1").unwrap()),
        shell: "/bin/sh".into(),
        args: vec![],
        cwd: None,
        env: vec![],
        zdotdir_path: None,
        cols: 80,
        rows: 24,
        scrollback_enabled: true,
    };
    let wire_with_id = serde_json::to_string(&req_with_id).unwrap();
    assert!(wire_with_id.contains(r#""host_session_id":"hs-client-1""#));
    assert_eq!(
        serde_json::from_str::<ControlRequest>(&wire_with_id).unwrap(),
        req_with_id
    );
    assert!(serde_json::from_str::<ControlRequest>(
        r#"{"op":"create_session","pane_id":"p1","host_session_id":"../bad","shell":"/bin/sh","cols":80,"rows":24}"#
    )
    .is_err());

    let legacy_hello: ControlResponse = serde_json::from_str(
        r#"{"kind":"hello_ack","host_id":"h1","protocol_version":1,"binary_version":"1.2.0","binary_sha256":"abc","role":"primary"}"#,
    )
    .unwrap();
    assert!(matches!(
        legacy_hello,
        ControlResponse::HelloAck { sessions, .. } if sessions.is_empty()
    ));

    let legacy_create: ControlResponse =
        serde_json::from_str(r#"{"kind":"create_session_ack","host_session_id":"s1"}"#).unwrap();
    assert!(matches!(
        legacy_create,
        ControlResponse::CreateSessionAck {
            shell_pid: None,
            offset: ScrollbackOffset {
                monotonic_written: 0,
                file_start_offset: 0
            },
            ..
        }
    ));

    let legacy_backend: ControlResponse = serde_json::from_str(
        r#"{"kind":"attach_backend_ack","host_session_id":"s1","cols":80,"rows":24}"#,
    )
    .unwrap();
    assert!(matches!(
        legacy_backend,
        ControlResponse::AttachBackendAck {
            shell_pid: None,
            screen_text_seed,
            has_alt_screen: false,
            agy_status: None,
            ..
        } if screen_text_seed.is_empty()
    ));

    let legacy_ui: ControlResponse =
        serde_json::from_str(r#"{"kind":"attach_ui_ack","host_session_id":"s1","snapshot_seq":5}"#)
            .unwrap();
    assert!(matches!(
        legacy_ui,
        ControlResponse::AttachUiAck {
            snapshot_seq: 5,
            primary_scrollback_tail,
            vt_state_snapshot,
            agy_status: None,
            ..
        } if primary_scrollback_tail.is_empty() && vt_state_snapshot.is_empty()
    ));

    let legacy_chunk: HostEvent = serde_json::from_str(
        r#"{"event":"output_chunk","host_session_id":"s1","host_seq":1,"data":[65]}"#,
    )
    .unwrap();
    assert!(matches!(
        legacy_chunk,
        HostEvent::OutputChunk {
            offset: ScrollbackOffset {
                monotonic_written: 0,
                file_start_offset: 0
            },
            ..
        }
    ));

    let legacy_exited: HostEvent =
        serde_json::from_str(r#"{"event":"session_exited","host_session_id":"s1","pane_id":"p1"}"#)
            .unwrap();
    assert!(matches!(
        legacy_exited,
        HostEvent::SessionExited {
            exit_code: None,
            ..
        }
    ));

    // AgyWireStatus & AgyWireQuery omitted/null/unknown defaults
    let agy_default: AgyWireStatus =
        serde_json::from_str(r#"{"owner_pid":1,"owner_started_at":2,"host_seq":3}"#).unwrap();
    assert_eq!(agy_default.status, None);
    assert_eq!(agy_default.age_ms, 0);
    let agy_null: AgyWireStatus = serde_json::from_str(
        r#"{"owner_pid":1,"owner_started_at":2,"status":null,"host_seq":3,"age_ms":9}"#,
    )
    .unwrap();
    assert_eq!(agy_null.status, None);
    assert_eq!(agy_null.age_ms, 9);
    let agy_unknown: AgyWireStatus = serde_json::from_str(
        r#"{"owner_pid":1,"owner_started_at":2,"status":"future_state","host_seq":3}"#,
    )
    .unwrap();
    assert_eq!(agy_unknown.status, Some(AgyWireTurnStatus::Unknown));

    let query_default: AgyWireQuery = serde_json::from_str(
        r#"{"query_id":"q","candidate_pid":1,"candidate_started_at":2,"host_seq":3}"#,
    )
    .unwrap();
    assert_eq!(query_default.candidate_exe, None);
    assert_eq!(query_default.age_ms, 0);
}

#[test]
fn osc7501_stripper_sampling_bounds_byte_splits_exact_4096_and_security_edges() {
    // 1. Single-chunk multi-message anti-amplification: sample called at most 2 times (before + after)
    let mut calls = 0usize;
    let mut stripper = Osc7501Stripper::<u32>::default();
    let multi = b"\x1b]7501;state=idle\x07\x1b]7501;state=working\x07\x1b]7501;state=blocked\x07\x1b]7501;state=done\x07\x1b]7501;state=error\x07\x1b]7501;state=clear\x07\x1b]7501;?\x07";
    let (vis, evs) = stripper.strip(multi, || {
        calls += 1;
        Some(10)
    });
    assert!(vis.is_empty());
    assert!(
        calls <= 2,
        "expected <= 2 OS samples per chunk, got {calls}"
    );
    assert_eq!(
        evs,
        vec![
            Osc7501Event::Status {
                candidate: 10,
                status: Some(AgyWireTurnStatus::Idle)
            },
            Osc7501Event::Status {
                candidate: 10,
                status: Some(AgyWireTurnStatus::Working)
            },
            Osc7501Event::Status {
                candidate: 10,
                status: Some(AgyWireTurnStatus::Waiting)
            },
            Osc7501Event::Status {
                candidate: 10,
                status: Some(AgyWireTurnStatus::Done)
            },
            Osc7501Event::Status {
                candidate: 10,
                status: Some(AgyWireTurnStatus::Error)
            },
            Osc7501Event::Status {
                candidate: 10,
                status: None
            },
            Osc7501Event::Query { candidate: 10 },
        ]
    );

    // 2. None candidate still strips OSC 7501 completely and emits 0 events
    let (vis_none, ev_none) = stripper.strip(b"pre\x1b]7501;state=working\x07post", || None);
    assert_eq!(vis_none, b"prepost");
    assert!(ev_none.is_empty());

    // 3. Mismatched before/after foreground candidate drops untrusted report
    let mut tick = 0u32;
    let (vis_mis, ev_mis) = stripper.strip(b"\x1b]7501;state=done\x07ok", || {
        tick += 1;
        Some(tick)
    });
    assert_eq!(vis_mis, b"ok");
    assert!(ev_mis.is_empty());

    // 4. Exhaustive split across every byte offset (prefix, payload, 2-byte ST)
    let sample_st = b"hi\x1b]7501;state=working\x1b\\bye";
    for split in 0..=sample_st.len() {
        let mut s = Osc7501Stripper::<u32>::default();
        let (mut v, mut e) = s.strip(&sample_st[..split], || Some(7));
        let (v2, e2) = s.strip(&sample_st[split..], || Some(7));
        v.extend_from_slice(&v2);
        e.extend(e2);
        assert_eq!(v, b"hibye", "split={split}");
        assert_eq!(
            e,
            vec![Osc7501Event::Status {
                candidate: 7,
                status: Some(AgyWireTurnStatus::Working)
            }],
            "split={split}"
        );
    }

    // 5. Prefix ambiguity rollback across chunk boundaries preserves normal escape sequences
    let mut s_pre = Osc7501Stripper::<u32>::default();
    let (mut v_alt, e_a1) = s_pre.strip(b"\x1b", || Some(1));
    let (v_alt2, e_a2) = s_pre.strip(b"[?1049h", || Some(1));
    v_alt.extend_from_slice(&v_alt2);
    assert_eq!(v_alt, b"\x1b[?1049h");
    assert!(e_a1.is_empty() && e_a2.is_empty());

    let (mut v_osc, _) = s_pre.strip(b"\x1b]75", || Some(1));
    let (v_osc2, _) = s_pre.strip(b"0;other\x07", || Some(1));
    v_osc.extend_from_slice(&v_osc2);
    assert_eq!(v_osc, b"\x1b]750;other\x07");

    // 6. Exact 4096 vs 4097 MAX_SEQUENCE_BYTES boundary for both BEL (1B) and ST (2B)
    for (term, term_len) in [(b"\x07".as_slice(), 1usize), (b"\x1b\\".as_slice(), 2usize)] {
        let prefix = b"\x1b]7501;";
        let head = b"state=done:pad=";
        let exact_pad = 4096 - prefix.len() - head.len() - term_len;
        let mut ok_seq = Vec::new();
        ok_seq.extend_from_slice(prefix);
        ok_seq.extend_from_slice(head);
        ok_seq.extend(std::iter::repeat_n(b'a', exact_pad));
        ok_seq.extend_from_slice(term);
        assert_eq!(ok_seq.len(), 4096);
        let mut s_ok = Osc7501Stripper::<u32>::default();
        let (v, e) = s_ok.strip(&ok_seq, || Some(9));
        assert!(v.is_empty());
        assert_eq!(
            e,
            vec![Osc7501Event::Status {
                candidate: 9,
                status: Some(AgyWireTurnStatus::Done)
            }]
        );

        let mut over_seq = Vec::new();
        over_seq.extend_from_slice(prefix);
        over_seq.extend_from_slice(head);
        over_seq.extend(std::iter::repeat_n(b'a', exact_pad + 1));
        over_seq.extend_from_slice(term);
        over_seq.extend_from_slice(b"tail");
        assert_eq!(over_seq.len(), 4097 + 4);
        let mut s_over = Osc7501Stripper::<u32>::default();
        let (v2, e2) = s_over.strip(&over_seq, || Some(9));
        assert_eq!(v2, b"tail");
        assert!(e2.is_empty());
    }

    // 7. Subtask id after state, non-exact query `?`, CAN (0x18), SUB (0x1a), interrupted ESC
    let (v_sub, e_sub) = stripper.strip(
        b"\x1b]7501;state=working:id=child\x07\x1b]7501;?:other=ignored\x07",
        || Some(10),
    );
    assert!(v_sub.is_empty());
    assert!(e_sub.is_empty());

    let (v_can, e_can) = stripper.strip(b"\x1b]7501;state=working\x18next1", || Some(10));
    assert_eq!(v_can, b"next1");
    assert!(e_can.is_empty());

    let (v_sub_c, e_sub_c) = stripper.strip(b"\x1b]7501;state=working\x1anext2", || Some(10));
    assert_eq!(v_sub_c, b"next2");
    assert!(e_sub_c.is_empty());

    let (v_esc, e_esc) = stripper.strip(b"\x1b]7501;partial\x1b[31mred", || Some(10));
    assert_eq!(v_esc, b"\x1b[31mred");
    assert!(e_esc.is_empty());
}
