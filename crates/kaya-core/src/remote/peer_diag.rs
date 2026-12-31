//! 跨机发现链路的按需诊断：只记录强类型解码与白名单校验后的枚举标签及有界脱敏标识，
//! 绝不记录未解码对端自由文本或凭据。默认关闭；`KAYA_PEER_DIAG=1` 时写入 tag=`peer` 的 app_log。

use std::ffi::OsStr;
use std::sync::OnceLock;

use serde_json::{json, Value};

use super::is_bidi_or_zero_width;
use super::peer_protocol::{
    decode_peer_envelope, is_valid_peer_id, PeerAccessMode, PeerByeReason, PeerDecodeOutcome,
    PeerErrorCode, PeerFrameV2, PeerGrantAction, PeerReadOp, PeerReadResult, PeerWriteOp,
    PeerWriteResult,
};
use super::protocol::{AppFrame, HelloOkFrame, PresenceFrame};
use crate::history::io::is_valid_tab_id;
use crate::llm::scrub::{self, ScrubLevel};

pub const PEER_DIAG_ENV: &str = "KAYA_PEER_DIAG";

const DIAG_TEXT_MAX: usize = 128;
const DIAG_LIST_MAX: usize = 32;
const CROCKFORD_UPPER: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

fn strip_control_and_bidi(raw: &str) -> String {
    raw.chars()
        .filter(|&c| !c.is_control() && !is_bidi_or_zero_width(c))
        .collect()
}

fn is_canonical_ulid(s: &str) -> bool {
    let bytes = s.as_bytes();
    bytes.len() == 26
        && matches!(bytes[0], b'0'..=b'7')
        && bytes.iter().all(|b| CROCKFORD_UPPER.contains(b))
}

fn is_canonical_uuid(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 36 {
        return false;
    }
    b.iter().enumerate().all(|(i, &c)| match i {
        8 | 13 | 18 | 23 => c == b'-',
        _ => c.is_ascii_hexdigit(),
    })
}

fn diag_text(text: &str) -> String {
    let cleaned = strip_control_and_bidi(text);
    let scrubbed = scrub::scrub_text(&cleaned, ScrubLevel::Strict).text;
    scrubbed.chars().take(DIAG_TEXT_MAX).collect()
}

fn diag_id(raw: &str, allow_tab_id: bool) -> String {
    let valid = if allow_tab_id {
        is_valid_tab_id(raw)
    } else {
        is_valid_peer_id(raw)
    };
    if !valid {
        return "<invalid>".to_owned();
    }
    if is_canonical_ulid(raw) || is_canonical_uuid(raw) {
        return raw.to_owned();
    }
    diag_text(raw)
}

fn peer_access_mode_str(mode: PeerAccessMode) -> &'static str {
    match mode {
        PeerAccessMode::Off => "off",
        PeerAccessMode::Observe => "observe",
        PeerAccessMode::Control => "control",
    }
}

fn peer_bye_reason_str(reason: PeerByeReason) -> &'static str {
    match reason {
        PeerByeReason::Shutdown => "shutdown",
        PeerByeReason::Disabled => "disabled",
        PeerByeReason::Logout => "logout",
    }
}

fn peer_read_op_str(op: PeerReadOp) -> &'static str {
    match op {
        PeerReadOp::Screen => "screen",
        PeerReadOp::Report => "report",
        PeerReadOp::StateSnapshot => "state_snapshot",
    }
}

fn peer_error_code_str(code: PeerErrorCode) -> &'static str {
    match code {
        PeerErrorCode::AccessDenied => "access_denied",
        PeerErrorCode::OutOfScope => "out_of_scope",
        PeerErrorCode::StaleInstance => "stale_instance",
        PeerErrorCode::Busy => "busy",
        PeerErrorCode::BadRequest => "bad_request",
        PeerErrorCode::Ambiguous => "ambiguous",
        PeerErrorCode::Internal => "internal",
    }
}

fn diag_enabled_for(value: Option<&OsStr>) -> bool {
    value == Some(OsStr::new("1"))
}

pub fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| diag_enabled_for(std::env::var_os(PEER_DIAG_ENV).as_deref()))
}

pub async fn emit(event: &str, payload: Value) {
    if !enabled() {
        return;
    }
    let mut body = json!({ "event": event });
    if let (Some(obj), Some(extra)) = (body.as_object_mut(), payload.as_object()) {
        for (key, value) in extra {
            obj.insert(key.clone(), value.clone());
        }
    }
    let _ = crate::app_log::io::append_line("peer", "info", body).await;
}

pub fn hello_ok_metadata(frame: &HelloOkFrame) -> Value {
    json!({
        "room_device_count": frame.room_devices.len(),
        "room_devices": frame.room_devices.iter().take(DIAG_LIST_MAX).map(|device| {
            json!({
                "device_id": diag_id(&device.device_id, false),
                "connected_at": device.connected_at,
            })
        }).collect::<Vec<_>>(),
    })
}

pub fn presence_metadata(frame: &PresenceFrame) -> Value {
    json!({
        "device_id": diag_id(&frame.device_id, false),
        "online": frame.online,
        "has_meta": frame.meta.is_some(),
    })
}

/// 投影 peer v2 信封元数据：必须先通过强类型 `decode_peer_envelope` 解码与形状校验，
/// 仅输出固定枚举标签与经严格脱敏/白名单校验的顶层标识；畸形或版本不兼容帧绝不读取未验证原始字符串。
pub fn peer_app_metadata(frame: &AppFrame) -> Option<Value> {
    let from_device_id = frame.from_device_id.as_deref().map(|s| diag_id(s, false));
    let target_device_id = frame.target_device_id.as_deref().map(|s| diag_id(s, false));

    match decode_peer_envelope(&frame.payload) {
        PeerDecodeOutcome::NotPeer => None,
        PeerDecodeOutcome::IncompatibleVersion { v } => Some(json!({
            "decode_status": "incompatible_version",
            "v": v,
            "from_device_id": from_device_id,
            "target_device_id": target_device_id,
        })),
        PeerDecodeOutcome::Malformed => Some(json!({
            "decode_status": "malformed",
            "from_device_id": from_device_id,
            "target_device_id": target_device_id,
        })),
        PeerDecodeOutcome::Valid(env) => {
            let mut body = json!({
                "decode_status": "valid",
                "v": env.v,
                "from_device_id": from_device_id,
                "target_device_id": target_device_id,
                "stream_id": diag_id(&env.stream_id, false),
                "stream_seq": env.stream_seq.to_string(),
                "frame_type": env.frame.frame_type_name(),
            });
            match &env.frame {
                PeerFrameV2::Hello(h) => {
                    body["protocol_v"] = json!(h.protocol_v);
                    body["has_challenge_nonce"] = json!(h.challenge_nonce.is_some());
                    body["has_ack_nonce"] = json!(h.ack_nonce.is_some());
                }
                PeerFrameV2::Bye(b) => {
                    body["reason"] = json!(peer_bye_reason_str(b.reason));
                }
                PeerFrameV2::AgentEvent(ev) => {
                    body["pane_id"] = json!(diag_id(&ev.pane_id, true));
                    body["agent_id"] = json!(diag_id(&ev.agent_id, false));
                    body["event_kind"] = json!(ev.event_kind.as_str());
                    body["access_mode"] = json!(peer_access_mode_str(ev.access_mode));
                }
                PeerFrameV2::ReadRequest(req) => {
                    body["request_id"] = json!(diag_id(&req.request_id, false));
                    body["pane_id"] = json!(diag_id(&req.pane_id, true));
                    body["agent_id"] = json!(diag_id(&req.agent_id, false));
                    body["op"] = json!(peer_read_op_str(req.op));
                }
                PeerFrameV2::ReadReply(rep) => {
                    body["request_id"] = json!(diag_id(&rep.request_id, false));
                    match &rep.result {
                        PeerReadResult::Ok { .. } => {
                            body["status"] = json!("ok");
                        }
                        PeerReadResult::Err { code } => {
                            body["status"] = json!("err");
                            body["error_code"] = json!(peer_error_code_str(*code));
                        }
                    }
                }
                PeerFrameV2::WriteRequest(req) => {
                    body["request_id"] = json!(diag_id(&req.request_id, false));
                    body["pane_id"] = json!(diag_id(&req.pane_id, true));
                    body["agent_id"] = json!(diag_id(&req.agent_id, false));
                    body["op"] = json!(match &req.op {
                        PeerWriteOp::Input { .. } => "input",
                        PeerWriteOp::MenuAnswer { .. } => "menu_answer",
                    });
                }
                PeerFrameV2::WriteReply(rep) => {
                    body["request_id"] = json!(diag_id(&rep.request_id, false));
                    match &rep.result {
                        PeerWriteResult::Ok { .. } => {
                            body["status"] = json!("ok");
                        }
                        PeerWriteResult::NeedGrant { grant_id, .. } => {
                            body["status"] = json!("need_grant");
                            body["grant_id"] = json!(diag_id(grant_id, false));
                        }
                        PeerWriteResult::Err { code } => {
                            body["status"] = json!("err");
                            body["error_code"] = json!(peer_error_code_str(*code));
                        }
                    }
                }
                PeerFrameV2::GrantSync(gs) => {
                    body["grant_id"] = json!(diag_id(&gs.grant_id, false));
                    body["pane_id"] = json!(diag_id(&gs.pane_id, true));
                    body["agent_id"] = json!(diag_id(&gs.agent_id, false));
                    body["action"] = json!(match &gs.action {
                        PeerGrantAction::Decision { .. } => "decision",
                        PeerGrantAction::Resolved(_) => "resolved",
                    });
                }
            }
            Some(body)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use serde_json::json;

    use super::{
        diag_enabled_for, diag_text, hello_ok_metadata, peer_app_metadata, presence_metadata,
        DIAG_TEXT_MAX,
    };
    use crate::remote::peer_protocol::{
        encode_peer_envelope, PeerAccessMode, PeerAgentEventKind, PeerAgentEventV2, PeerEnvelopeV2,
        PeerFrameV2, PeerHelloV2, PeerReadReply, PeerReadResult, PeerWriteReply, PeerWriteResult,
        PEER_PROTOCOL_VERSION,
    };
    use crate::remote::protocol::{
        AppFrame, HelloOkFrame, PresenceFrame, PresenceMeta, RoomDevice,
    };

    #[test]
    fn hello_ok_metadata_keeps_room_device_details() {
        let frame = HelloOkFrame {
            v: 1,
            room_devices: vec![RoomDevice {
                device_id: "dev-b".into(),
                device_name: "Office Mac".into(),
                app_version: "3.3.6".into(),
                connected_at: 42,
            }],
            server_time: 100,
        };
        assert_eq!(
            hello_ok_metadata(&frame),
            json!({
                "room_device_count": 1,
                "room_devices": [{
                    "device_id": "dev-b",
                    "connected_at": 42,
                }],
            })
        );
    }

    #[test]
    fn presence_metadata_keeps_device_details() {
        let with_meta = PresenceFrame {
            v: 1,
            device_id: "dev-b".into(),
            online: true,
            meta: Some(PresenceMeta {
                device_name: "Office Mac".into(),
                app_version: "3.3.6".into(),
            }),
        };
        assert_eq!(
            presence_metadata(&with_meta),
            json!({
                "device_id": "dev-b",
                "online": true,
                "has_meta": true,
            })
        );

        let without_meta = PresenceFrame {
            v: 1,
            device_id: "dev-b".into(),
            online: false,
            meta: None,
        };
        assert_eq!(
            presence_metadata(&without_meta),
            json!({
                "device_id": "dev-b",
                "online": false,
                "has_meta": false,
            })
        );
    }

    #[test]
    fn peer_v2_metadata_requires_typed_decode_and_omits_payload_text() {
        let frame = AppFrame {
            v: 1,
            target_device_id: Some("dev-b".into()),
            from_device_id: Some("dev-a".into()),
            from_client_id: None,
            payload: json!({
                "kind": "peer",
                "v": 2,
                "stream_id": "s1",
                "stream_seq": "5",
                "frame": {
                    "type": "agent_event",
                    "pane_id": "pane-1",
                    "agent_id": "codex",
                    "generation": "1:1",
                    "event_kind": "waiting",
                    "access_mode": "control",
                    "excerpt": "sk-ant-api03-1234567890abcdef1234567890",
                    "cwd": "/Users/secret",
                },
            }),
        };
        let meta = peer_app_metadata(&frame).unwrap();
        assert_eq!(meta["decode_status"], "valid");
        assert_eq!(meta["v"], 2);
        assert_eq!(meta["frame_type"], "agent_event");
        assert_eq!(meta["pane_id"], "pane-1");
        assert_eq!(meta["agent_id"], "codex");
        assert_eq!(meta["event_kind"], "waiting");
        assert_eq!(meta["access_mode"], "control");
        assert!(meta.get("device_name").is_none());
        let wire = serde_json::to_string(&meta).unwrap();
        assert!(!wire.contains("sk-ant-api03-"));
        assert!(!wire.contains("/Users/secret"));
    }

    #[test]
    fn overlong_diag_fields_are_truncated_and_ulids_preserved() {
        let ulid = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
        let long = "Office Mac ".repeat(30);
        let hello_ok = HelloOkFrame {
            v: 1,
            room_devices: vec![RoomDevice {
                device_id: ulid.into(),
                device_name: long.clone(),
                app_version: long.clone(),
                connected_at: 42,
            }],
            server_time: 100,
        };
        let meta = hello_ok_metadata(&hello_ok);
        assert_eq!(meta["room_devices"][0]["device_id"], ulid);
        assert!(meta["room_devices"][0].get("device_name").is_none());
        assert!(meta["room_devices"][0].get("app_version").is_none());
        assert_eq!(diag_text(&long).chars().count(), DIAG_TEXT_MAX);
    }

    #[test]
    fn free_text_device_name_and_app_version_never_enter_diag_logs() {
        let sentinels = [
            "Alice-Private-Laptop-ProjectX",
            "3.3.6-internal-corp-build",
            "Bob Office Mac",
        ];

        let assert_closed_set = |label: &str, value: &serde_json::Value| {
            let wire = serde_json::to_string(value).unwrap();
            for sentinel in sentinels {
                assert!(
                    !wire.contains(sentinel),
                    "{label} 不得输出自由文本哨兵 {sentinel:?}: {wire}"
                );
            }
            assert!(
                !wire.contains("\"device_name\""),
                "{label} 不得输出 device_name 键: {wire}"
            );
            assert!(
                !wire.contains("\"app_version\""),
                "{label} 不得输出 app_version 键: {wire}"
            );
        };

        let hello_ok = HelloOkFrame {
            v: 1,
            room_devices: vec![
                RoomDevice {
                    device_id: "dev-alice".into(),
                    device_name: sentinels[0].into(),
                    app_version: sentinels[1].into(),
                    connected_at: 10,
                },
                RoomDevice {
                    device_id: "dev-bob".into(),
                    device_name: sentinels[2].into(),
                    app_version: sentinels[1].into(),
                    connected_at: 20,
                },
            ],
            server_time: 30,
        };
        assert_closed_set("hello_ok_metadata", &hello_ok_metadata(&hello_ok));

        let presence = PresenceFrame {
            v: 1,
            device_id: "dev-alice".into(),
            online: true,
            meta: Some(PresenceMeta {
                device_name: sentinels[0].into(),
                app_version: sentinels[1].into(),
            }),
        };
        let presence_meta = presence_metadata(&presence);
        assert_eq!(presence_meta["has_meta"], true);
        assert_closed_set("presence_metadata", &presence_meta);

        let wrap_peer = |seq: u64, frame: PeerFrameV2| AppFrame {
            v: 1,
            target_device_id: Some("dev-b".into()),
            from_device_id: Some("dev-a".into()),
            from_client_id: None,
            payload: encode_peer_envelope(&PeerEnvelopeV2::new("s-diag", seq, frame)).unwrap(),
        };

        let peer_cases = [
            (
                "PeerFrameV2::Hello",
                PeerFrameV2::Hello(PeerHelloV2 {
                    device_name: sentinels[0].into(),
                    protocol_v: PEER_PROTOCOL_VERSION,
                    challenge_nonce: None,
                    ack_nonce: None,
                }),
            ),
            (
                "PeerFrameV2::AgentEvent",
                PeerFrameV2::AgentEvent(PeerAgentEventV2 {
                    pane_id: "pane-1".into(),
                    agent_id: "codex".into(),
                    generation: "1:1".into(),
                    event_kind: PeerAgentEventKind::Waiting,
                    access_mode: PeerAccessMode::Control,
                    instance_number: Some(1),
                    excerpt: Some(format!("{} {}", sentinels[0], sentinels[1])),
                    cwd: Some(format!("/Users/{}/{}", sentinels[0], sentinels[2])),
                    project: Some(sentinels[2].into()),
                    repo_key: Some(sentinels[0].into()),
                    git_branch: Some(sentinels[1].into()),
                    options: vec![],
                    waiting_token: None,
                    status: None,
                    native_observation: None,
                    state_projection: None,
                }),
            ),
            (
                "PeerFrameV2::ReadReply",
                PeerFrameV2::ReadReply(PeerReadReply {
                    request_id: "req-1".into(),
                    result: PeerReadResult::Ok {
                        text: format!("{} / {} / {}", sentinels[0], sentinels[1], sentinels[2]),
                        truncated: false,
                        state: None,
                    },
                }),
            ),
            (
                "PeerFrameV2::WriteReply",
                PeerFrameV2::WriteReply(PeerWriteReply {
                    request_id: "req-2".into(),
                    result: PeerWriteResult::NeedGrant {
                        grant_id: "grant-1".into(),
                        preview: format!("{} {}", sentinels[2], sentinels[1]),
                    },
                }),
            ),
        ];

        for (idx, (label, peer_frame)) in peer_cases.into_iter().enumerate() {
            let meta = peer_app_metadata(&wrap_peer((idx + 1) as u64, peer_frame))
                .expect("合法 peer v2 帧必须产出诊断元数据");
            assert_eq!(meta["decode_status"], "valid", "{label} 必须通过强类型解码");
            assert_closed_set(label, &meta);
        }
    }

    #[test]
    fn malformed_and_untrusted_peer_strings_never_leak_secrets_into_diag() {
        use crate::llm::scrub::{scrub_text, ScrubLevel};

        let secret_ant = "sk-ant-api03-1234567890abcdef1234567890";
        let secret_ghp = "ghp_1234567890abcdefghijklmnopqrstuvwxyz1234";
        let secret_bearer = "Authorization: Bearer sk-proj-9876543210fedcba98765432";

        // 正向基线：确认注入凭据本身会被严格脱敏器命中。
        for secret in [secret_ant, secret_ghp, secret_bearer] {
            let baseline = scrub_text(secret, ScrubLevel::Strict);
            assert!(baseline.had_redactions, "基线必须识别密钥: {secret}");
            assert!(!baseline.text.contains(secret));
        }

        // 1) 畸形 peer 帧（解码失败前不得读取任何原始字段）。
        let malformed = AppFrame {
            v: 1,
            target_device_id: Some(format!("bad/{secret_ghp}")),
            from_device_id: Some(secret_bearer.into()),
            from_client_id: None,
            payload: json!({
                "kind": "peer",
                "v": 2,
                "frame": {
                    "type": secret_ant,
                    "device_name": secret_bearer,
                    "reason": secret_ghp,
                    "pane_id": secret_ant,
                },
            }),
        };
        let malformed_wire =
            serde_json::to_string(&peer_app_metadata(&malformed).unwrap()).unwrap();
        assert!(malformed_wire.contains("\"decode_status\":\"malformed\""));
        assert!(!malformed_wire.contains(secret_ant));
        assert!(!malformed_wire.contains(secret_ghp));
        assert!(!malformed_wire.contains(secret_bearer));

        // 2) 不兼容版本 peer 帧。
        let incompat = AppFrame {
            v: 1,
            target_device_id: Some("dev-b".into()),
            from_device_id: Some("dev-a".into()),
            from_client_id: None,
            payload: json!({
                "kind": "peer",
                "v": 99,
                "frame": {
                    "type": secret_ant,
                    "reason": secret_bearer,
                },
            }),
        };
        let incompat_wire = serde_json::to_string(&peer_app_metadata(&incompat).unwrap()).unwrap();
        assert!(incompat_wire.contains("\"decode_status\":\"incompatible_version\""));
        assert!(!incompat_wire.contains(secret_ant));
        assert!(!incompat_wire.contains(secret_bearer));

        // 3) 合法强类型信封但 ID/device_name 字段携带密钥。
        let valid_hello = AppFrame {
            v: 1,
            target_device_id: Some("dev-b".into()),
            from_device_id: Some("dev-a".into()),
            from_client_id: None,
            payload: json!({
                "kind": "peer",
                "v": 2,
                "stream_id": secret_ghp,
                "stream_seq": "1",
                "frame": {
                    "type": "hello",
                    "device_name": format!("Mac {secret_bearer}"),
                    "protocol_v": 2,
                },
            }),
        };
        let hello_wire = serde_json::to_string(&peer_app_metadata(&valid_hello).unwrap()).unwrap();
        assert!(!hello_wire.contains(secret_ghp));
        assert!(!hello_wire.contains(secret_bearer));

        let valid_read_req = AppFrame {
            v: 1,
            target_device_id: Some("dev-b".into()),
            from_device_id: Some("dev-a".into()),
            from_client_id: None,
            payload: json!({
                "kind": "peer",
                "v": 2,
                "stream_id": "s1",
                "stream_seq": "2",
                "frame": {
                    "type": "read_request",
                    "request_id": secret_ant,
                    "pane_id": secret_ghp,
                    "agent_id": "codex",
                    "generation": "1:1",
                    "op": "screen",
                    "strict_scrub": true,
                },
            }),
        };
        let req_wire = serde_json::to_string(&peer_app_metadata(&valid_read_req).unwrap()).unwrap();
        assert!(!req_wire.contains(secret_ant));
        assert!(!req_wire.contains(secret_ghp));

        // 4) HelloOk / Presence 元数据中的 device_name / app_version / device_id 同样不得泄漏密钥。
        let hello_ok = HelloOkFrame {
            v: 1,
            room_devices: vec![RoomDevice {
                device_id: secret_ghp.into(),
                device_name: secret_bearer.into(),
                app_version: secret_ant.into(),
                connected_at: 1,
            }],
            server_time: 2,
        };
        let hello_ok_wire = serde_json::to_string(&hello_ok_metadata(&hello_ok)).unwrap();
        assert!(!hello_ok_wire.contains(secret_ghp));
        assert!(!hello_ok_wire.contains(secret_bearer));
        assert!(!hello_ok_wire.contains(secret_ant));

        let presence = PresenceFrame {
            v: 1,
            device_id: secret_ant.into(),
            online: true,
            meta: Some(PresenceMeta {
                device_name: secret_bearer.into(),
                app_version: secret_ghp.into(),
            }),
        };
        let presence_wire = serde_json::to_string(&presence_metadata(&presence)).unwrap();
        assert!(!presence_wire.contains(secret_ant));
        assert!(!presence_wire.contains(secret_bearer));
        assert!(!presence_wire.contains(secret_ghp));
    }

    #[test]
    fn non_peer_app_metadata_is_ignored() {
        let frame = AppFrame {
            v: 1,
            target_device_id: None,
            from_device_id: None,
            from_client_id: Some("client-1".into()),
            payload: json!({"kind": "cmd", "text": "must not enter logs"}),
        };
        assert_eq!(peer_app_metadata(&frame), None);
    }

    #[test]
    fn diag_flag_requires_explicit_opt_in() {
        assert!(!diag_enabled_for(None));
        assert!(!diag_enabled_for(Some(OsStr::new("0"))));
        assert!(diag_enabled_for(Some(OsStr::new("1"))));
    }
}
