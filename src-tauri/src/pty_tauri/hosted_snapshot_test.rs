use super::*;
use crate::pty_tauri::CreateSessionResult;

#[test]
fn create_session_result_wire_contract_is_backward_compatible() {
    // 1. Cold start serializes byte-identically to legacy `{ "session_id": ... }`
    let cold = CreateSessionResult::cold("sid-1".into());
    let cold_json = serde_json::to_value(&cold).unwrap();
    assert_eq!(cold_json, serde_json::json!({ "session_id": "sid-1" }));

    // 2. Legacy JSON without optional fields deserializes with defaults
    let legacy: CreateSessionResult =
        serde_json::from_str(r#"{"session_id":"sid-legacy"}"#).unwrap();
    assert_eq!(legacy.session_id, "sid-legacy");
    assert!(!legacy.reattached);
    assert!(legacy.live_snapshot_id.is_none());

    // 3. Reattached result carries reattached=true and live_snapshot_id round-trip
    let reattached = CreateSessionResult {
        session_id: "sid-2".into(),
        reattached: true,
        live_snapshot_id: Some("snap-abc".into()),
    };
    let wire = serde_json::to_string(&reattached).unwrap();
    let parsed: CreateSessionResult = serde_json::from_str(&wire).unwrap();
    assert_eq!(parsed, reattached);
    let val: serde_json::Value = serde_json::from_str(&wire).unwrap();
    assert_eq!(val["reattached"], true);
    assert_eq!(val["live_snapshot_id"], "snap-abc");
}

#[test]
fn pty_host_status_and_args_wire_contracts_roundtrip_and_accept_forward_compat_unknown() {
    let mut agents = HashMap::new();
    agents.insert("pane-1".into(), "claude".into());
    let dto = PtyHostStatusDto {
        mode: PtyHostMode::Hosted,
        host_count: 2,
        live_sessions: 3,
        live_pane_ids: vec!["pane-1".into(), "pane-2".into()],
        live_pane_agents: agents,
        degraded_reason: None,
    };
    let wire = serde_json::to_value(&dto).unwrap();
    assert_eq!(wire["mode"], "hosted");
    assert!(wire.get("degraded_reason").is_none());
    let parsed: PtyHostStatusDto = serde_json::from_value(wire).unwrap();
    assert_eq!(parsed, dto);

    // Unknown mode variant & omitted optional fields deserialize cleanly (forward-compat)
    let future: PtyHostStatusDto =
        serde_json::from_str(r#"{"mode":"future_mode","degraded_reason":"x"}"#).unwrap();
    assert_eq!(future.mode, PtyHostMode::Unknown);
    assert_eq!(future.host_count, 0);
    assert!(future.live_pane_ids.is_empty());
    assert!(future.live_pane_agents.is_empty());
    assert_eq!(future.degraded_reason.as_deref(), Some("x"));

    // IPC args snake_case deserialization + offset default
    let read_args: ReadLiveAttachSnapshotArgs =
        serde_json::from_str(r#"{"snapshot_id":"s-1"}"#).unwrap();
    assert_eq!(read_args.snapshot_id, "s-1");
    assert_eq!(read_args.offset, 0);
    let discard_args: DiscardLiveAttachSnapshotArgs =
        serde_json::from_str(r#"{"snapshot_id":"s-1"}"#).unwrap();
    assert_eq!(discard_args.snapshot_id, "s-1");
}

#[test]
fn compose_live_snapshot_preserves_vt_state_and_trims_tail_on_utf8_boundary() {
    // 4-byte emoji + ASCII tail trimmed so vt_state stays intact and leading continuation bytes skipped
    let tail = "你好世界-tail".as_bytes(); // 4*3 + 5 = 17 bytes
    let vt = b"\x1b[?1049h\x1b[H";
    let composed = compose_live_snapshot_bytes(tail, vt, vt.len() + 10).unwrap();
    assert!(composed.ends_with(vt));
    let prefix = &composed[..composed.len() - vt.len()];
    assert!(
        std::str::from_utf8(prefix).is_ok(),
        "trimmed prefix must not start mid-UTF-8 codepoint"
    );
    assert!(prefix.ends_with(b"-tail"));

    // Oversized vt_state itself fails closed
    let err = compose_live_snapshot_bytes(b"", b"12345", 4).unwrap_err();
    assert_eq!(err, "live_snapshot_too_large");
}

#[test]
fn snapshot_store_streams_chunks_auto_releases_and_enforces_ttl_capacity_and_per_pane_replacement()
{
    let store = LiveAttachSnapshotStore::with_limits(2, 16, Duration::from_secs(60), 4);
    let t0 = Instant::now();

    // Empty bytes return None and allocate no slot
    assert_eq!(store.insert_at("p0".into(), vec![], t0).unwrap(), None);
    assert_eq!(store.len(), 0);

    // Oversized rejected
    assert_eq!(
        store
            .insert_at("p0".into(), vec![b'a'; 17], t0)
            .unwrap_err(),
        "live_snapshot_too_large"
    );

    // Chunked read across 3 chunks (10 bytes / 4-byte chunk) auto-removes entry on final chunk
    let id1 = store
        .insert_at("p1".into(), b"0123456789".to_vec(), t0)
        .unwrap()
        .unwrap();
    assert_eq!(store.len(), 1);
    let mut assembled = Vec::new();
    let mut off = 0;
    let mut chunks = 0;
    loop {
        let c = store.read_chunk_at(&id1, off, t0).unwrap();
        let raw = base64::engine::general_purpose::STANDARD
            .decode(&c.data)
            .unwrap();
        assembled.extend_from_slice(&raw);
        off = c.next_offset;
        chunks += 1;
        if c.done {
            break;
        }
    }
    assert_eq!(chunks, 3);
    assert_eq!(assembled, b"0123456789");
    assert_eq!(store.len(), 0, "final chunk must reclaim snapshot slot");
    assert_eq!(
        store.read_chunk_at(&id1, 0, t0).unwrap_err(),
        "live_snapshot_not_found"
    );

    // Per-pane replacement frees previous unconsumed snapshot without hitting capacity
    let old_p1 = store
        .insert_at("p1".into(), b"old".to_vec(), t0)
        .unwrap()
        .unwrap();
    let new_p1 = store
        .insert_at("p1".into(), b"new".to_vec(), t0)
        .unwrap()
        .unwrap();
    assert_eq!(store.len(), 1);
    assert_eq!(
        store.read_chunk_at(&old_p1, 0, t0).unwrap_err(),
        "live_snapshot_not_found"
    );

    // Capacity cap (2) enforced across distinct panes; out-of-bounds offset fails closed
    let p2 = store
        .insert_at("p2".into(), b"abcd".to_vec(), t0)
        .unwrap()
        .unwrap();
    assert_eq!(
        store.read_chunk_at(&p2, 5, t0).unwrap_err(),
        "live_snapshot_offset_out_of_bounds"
    );
    assert_eq!(
        store
            .insert_at("p3".into(), b"xy".to_vec(), t0)
            .unwrap_err(),
        "live_snapshot_capacity_reached"
    );

    // TTL expiration frees slots cleanly
    let t_expired = t0 + Duration::from_secs(61);
    let p3 = store
        .insert_at("p3".into(), b"xy".to_vec(), t_expired)
        .unwrap()
        .unwrap();
    assert_eq!(store.len(), 1);
    assert!(store.read_chunk_at(&new_p1, 0, t_expired).is_err());
    assert!(store.discard(&p3));
    assert!(!store.discard(&p3));
    assert_eq!(store.len(), 0);
}
