use std::collections::BTreeMap;

use serde_json::json;

use super::*;
use crate::chat_runtime::codex_protocol::RequestId;

#[test]
fn native_interaction_responses_encode_exact_v0169_wire_shapes_and_redact_debug() {
    let cmd = NativeInteractionRequest {
        id: RequestId::Int(1),
        thread_id: "thr-1".into(),
        turn_id: Some("turn-1".into()),
        item_id: Some("item-cmd".into()),
        kind: NativeInteractionKind::CommandExecutionApproval {
            approval_kind: "command".into(),
            approval_id: Some("appr-1".into()),
            command: Some("rm -rf /secret-token-xyz".into()),
            cwd: Some("/tmp/secret-work".into()),
            reason: Some("needs shell".into()),
            additional_permissions: None,
            network_approval_context: None,
            available_decisions: vec![
                ApprovalDecision::Accept,
                ApprovalDecision::AcceptForSession,
                ApprovalDecision::Decline,
                ApprovalDecision::Cancel,
            ],
        },
    };
    assert_eq!(cmd.kind_name(), "command_execution_approval");
    assert_eq!(
        cmd.decline_response().to_wire(),
        json!({"decision": "decline"})
    );
    assert_eq!(
        cmd.cancel_response().to_wire(),
        json!({"decision": "cancel"})
    );
    assert!(NativeInteractionResponse::CommandExecution {
        decision: ApprovalDecision::AcceptForSession,
    }
    .is_session_grant());
    assert!(!cmd.decline_response().is_session_grant());
    let cmd_dbg = format!("{cmd:?}");
    assert!(!cmd_dbg.contains("secret-token-xyz"));
    assert!(!cmd_dbg.contains("secret-work"));

    let fc = NativeInteractionRequest {
        id: RequestId::Int(2),
        thread_id: "thr-1".into(),
        turn_id: Some("turn-1".into()),
        item_id: Some("item-fc".into()),
        kind: NativeInteractionKind::FileChangeApproval {
            reason: Some("patch secret-file.rs".into()),
            grant_root: Some("/Users/demo/secret-root".into()),
        },
    };
    assert_eq!(fc.kind_name(), "file_change_approval");
    assert_eq!(
        fc.decline_response().to_wire(),
        json!({"decision": "decline"})
    );
    assert_eq!(
        fc.cancel_response().to_wire(),
        json!({"decision": "cancel"})
    );
    assert!(!format!("{fc:?}").contains("secret-root"));

    let perm = NativeInteractionRequest {
        id: RequestId::Int(3),
        thread_id: "thr-1".into(),
        turn_id: Some("turn-1".into()),
        item_id: Some("item-perm".into()),
        kind: NativeInteractionKind::PermissionsApproval {
            cwd: "/Users/demo/repo".into(),
            reason: Some("write output".into()),
            permissions: json!({ "fileSystem": { "write": ["/Users/demo/repo/out"] } }),
        },
    };
    assert_eq!(perm.kind_name(), "permissions_approval");
    assert_eq!(
        perm.decline_response().to_wire(),
        json!({"permissions": {}, "scope": "turn"})
    );
    assert_eq!(
        perm.cancel_response().to_wire(),
        json!({"permissions": {}, "scope": "turn"})
    );
    let granted_session = NativeInteractionResponse::Permissions {
        permissions: json!({ "fileSystem": { "write": ["/Users/demo/repo/out"] } }),
        scope: PermissionGrantScope::Session,
    };
    assert!(granted_session.is_session_grant());
    assert!(!NativeInteractionResponse::Permissions {
        permissions: json!({}),
        scope: PermissionGrantScope::Session,
    }
    .is_session_grant());
    assert!(!format!("{perm:?}").contains("/Users/demo/repo"));
    assert!(!format!("{granted_session:?}").contains("/Users/demo/repo"));

    let ui = NativeInteractionRequest {
        id: RequestId::Int(4),
        thread_id: "thr-1".into(),
        turn_id: Some("turn-1".into()),
        item_id: Some("item-ui".into()),
        kind: NativeInteractionKind::UserInput {
            is_blocking: true,
            questions: vec![UserInputQuestion {
                id: "q1".into(),
                header: "API Key".into(),
                question: "Enter secret prompt value".into(),
                is_other: true,
                is_secret: true,
                options: vec![UserInputOption {
                    label: "OptA".into(),
                    description: "Secret desc".into(),
                }],
            }],
        },
    };
    assert_eq!(ui.kind_name(), "user_input");
    assert_eq!(ui.decline_response().to_wire(), json!({"answers": {}}));
    assert_eq!(ui.cancel_response().to_wire(), json!({"answers": {}}));
    let mut ans = BTreeMap::new();
    ans.insert("q1".to_owned(), vec!["my-secret-answer".to_owned()]);
    let ui_resp = NativeInteractionResponse::UserInput { answers: ans };
    assert_eq!(
        ui_resp.to_wire(),
        json!({"answers": {"q1": {"answers": ["my-secret-answer"]}}})
    );
    assert!(!format!("{ui:?}").contains("secret prompt"));
    assert!(!format!("{ui_resp:?}").contains("my-secret-answer"));

    let mcp = NativeInteractionRequest {
        id: RequestId::Int(5),
        thread_id: "thr-1".into(),
        turn_id: None,
        item_id: None,
        kind: NativeInteractionKind::McpElicitation {
            server_name: "github-mcp".into(),
            mode: "url".into(),
            message: Some("Authorize secret oauth".into()),
            url: Some("https://example.test/oauth?token=secret".into()),
            elicitation_id: Some("el-1".into()),
            title: None,
            description: None,
            challenge: None,
            requested_schema: None,
        },
    };
    assert_eq!(mcp.kind_name(), "mcp_elicitation");
    assert_eq!(
        mcp.decline_response().to_wire(),
        json!({"action": "decline"})
    );
    assert_eq!(mcp.cancel_response().to_wire(), json!({"action": "cancel"}));
    let mcp_accept = NativeInteractionResponse::McpElicitation {
        action: ElicitationAction::Accept,
        content: Some(json!({"token": "secret-val"})),
    };
    assert_eq!(
        mcp_accept.to_wire(),
        json!({"action": "accept", "content": {"token": "secret-val"}})
    );
    assert!(!format!("{mcp:?}").contains("example.test"));
    assert!(!format!("{mcp_accept:?}").contains("secret-val"));
}

#[test]
fn native_turn_preferences_and_method_classifier_match_defaults() {
    assert!(is_native_interaction_method(COMMAND_APPROVAL_METHOD));
    assert!(is_native_interaction_method(FILE_CHANGE_APPROVAL_METHOD));
    assert!(is_native_interaction_method(PERMISSIONS_APPROVAL_METHOD));
    assert!(is_native_interaction_method(USER_INPUT_REQUEST_METHOD));
    assert!(is_native_interaction_method(MCP_ELICITATION_REQUEST_METHOD));
    assert!(!is_native_interaction_method("item/tool/call"));

    assert!(CodexPermissionMode::ReadOnly.rank() < CodexPermissionMode::AskWorkspace.rank());
    assert!(CodexPermissionMode::AskWorkspace.rank() < CodexPermissionMode::AutoWorkspace.rank());
    assert!(CodexPermissionMode::AutoWorkspace.rank() < CodexPermissionMode::FullAccess.rank());
    assert!(CodexPermissionMode::ReadOnly.is_read_only());
    assert!(!CodexPermissionMode::AskWorkspace.is_read_only());

    let pref = NativeTurnPreferences::default();
    assert_eq!(pref.permission_mode, CodexPermissionMode::AskWorkspace);
    assert_eq!(pref.collaboration_mode, CodexCollaborationMode::Default);
    assert_eq!(pref.reasoning_effort, CodexReasoningEffort::Auto);
    assert!(!pref.allow_external_ecosystem);
    assert_eq!(CodexReasoningEffort::XHigh.as_wire(), Some("xhigh"));
    assert_eq!(CodexCollaborationMode::Plan.as_wire(), "plan");
    assert_eq!(
        ApprovalDecision::from_wire("acceptForSession"),
        Some(ApprovalDecision::AcceptForSession)
    );
    assert_eq!(ApprovalDecision::from_wire("invalid"), None);
}

#[test]
fn native_interaction_parser_handles_all_five_v0169_methods_and_rejects_malformed() {
    let cmd = NativeInteractionRequest::parse(
        COMMAND_APPROVAL_METHOD,
        &json!({
            "threadId": "thr-1",
            "turnId": "turn-1",
            "itemId": "item-cmd",
            "startedAtMs": 1700000000000_i64,
            "approvalId": "appr-1",
            "command": "cargo test",
            "cwd": "/repo",
            "reason": "run tests",
            "availableDecisions": [
                "accept",
                {"acceptWithExecpolicyAmendment": {"execpolicy_amendment": ["cargo", "test"]}},
                "acceptForSession",
                "decline",
                "cancel"
            ]
        }),
    )
    .unwrap()
    .unwrap();
    match &cmd.kind {
        NativeInteractionKind::CommandExecutionApproval {
            available_decisions,
            ..
        } => {
            assert_eq!(
                available_decisions,
                &vec![
                    ApprovalDecision::Accept,
                    ApprovalDecision::AcceptForSession,
                    ApprovalDecision::Decline,
                    ApprovalDecision::Cancel,
                ]
            );
        }
        _ => panic!("expected command approval"),
    }

    let fc = NativeInteractionRequest::parse(
        FILE_CHANGE_APPROVAL_METHOD,
        &json!({
            "threadId": "thr-1", "turnId": "turn-1", "itemId": "item-fc",
            "startedAtMs": 1700000000001_i64, "reason": "patch", "grantRoot": "/repo"
        }),
    )
    .unwrap()
    .unwrap();
    assert_eq!(fc.kind_name(), "file_change_approval");

    let perm = NativeInteractionRequest::parse(
        PERMISSIONS_APPROVAL_METHOD,
        &json!({
            "threadId": "thr-1", "turnId": "turn-1", "itemId": "item-perm",
            "cwd": "/repo", "startedAtMs": 1700000000002_i64,
            "permissions": {"fileSystem": {"write": ["/repo/out"]}}
        }),
    )
    .unwrap()
    .unwrap();
    assert_eq!(perm.kind_name(), "permissions_approval");

    let ui = NativeInteractionRequest::parse(
        USER_INPUT_REQUEST_METHOD,
        &json!({
            "threadId": "thr-1", "turnId": "turn-1", "itemId": "item-ui",
            "isBlocking": true,
            "questions": [{
                "id": "q1", "header": "Mode", "question": "Pick one",
                "isOther": true, "isSecret": false,
                "options": [{"label": "A", "description": "Option A"}]
            }]
        }),
    )
    .unwrap()
    .unwrap();
    assert_eq!(ui.kind_name(), "user_input");

    let mcp = NativeInteractionRequest::parse(
        MCP_ELICITATION_REQUEST_METHOD,
        &json!({
            "threadId": "thr-1", "turnId": null, "serverName": "gh",
            "mode": "form", "message": "Enter token",
            "requestedSchema": {"type": "object", "properties": {}}
        }),
    )
    .unwrap()
    .unwrap();
    assert_eq!(mcp.kind_name(), "mcp_elicitation");
    assert_eq!(mcp.turn_id, None);

    // 残缺字段 fail-closed；未知方法返回 Ok(None)。
    assert_eq!(
        NativeInteractionRequest::parse(COMMAND_APPROVAL_METHOD, &json!({"threadId": "t"})),
        Err(crate::chat_runtime::RuntimeError::ProtocolError)
    );
    assert_eq!(
        NativeInteractionRequest::parse(
            PERMISSIONS_APPROVAL_METHOD,
            &json!({"threadId": "t", "turnId": "u", "itemId": "i", "cwd": "/", "startedAtMs": 1, "permissions": []})
        ),
        Err(crate::chat_runtime::RuntimeError::ProtocolError)
    );
    assert_eq!(
        NativeInteractionRequest::parse(
            MCP_ELICITATION_REQUEST_METHOD,
            &json!({"threadId": "t", "serverName": "s", "mode": "url", "message": "m"})
        ),
        Err(crate::chat_runtime::RuntimeError::ProtocolError)
    );
    assert_eq!(
        NativeInteractionRequest::parse("future/unknown", &json!({})),
        Ok(None)
    );
}

#[test]
fn b1_b2_b3_command_kind_permissions_challenge_and_strict_bools_enforced() {
    use crate::chat_runtime::RuntimeError;

    // [B1] humanCommand 缺省决策集绝不包含 AcceptForSession，显式携带则拒绝；保留附加权限与网络审批上下文且 Debug 脱敏。
    let human = NativeInteractionRequest::parse(
        COMMAND_APPROVAL_METHOD,
        &json!({
            "threadId": "thr-1", "turnId": "turn-1", "itemId": "it-h",
            "startedAtMs": 1, "kind": "humanCommand", "command": "deploy"
        }),
    )
    .unwrap()
    .unwrap();
    match &human.kind {
        NativeInteractionKind::CommandExecutionApproval {
            approval_kind,
            available_decisions,
            ..
        } => {
            assert_eq!(approval_kind, "humanCommand");
            assert_eq!(
                available_decisions,
                &vec![
                    ApprovalDecision::Accept,
                    ApprovalDecision::Decline,
                    ApprovalDecision::Cancel,
                ]
            );
        }
        _ => panic!("expected command approval"),
    }
    assert_eq!(
        NativeInteractionRequest::parse(
            COMMAND_APPROVAL_METHOD,
            &json!({
                "threadId": "thr-1", "turnId": "turn-1", "itemId": "it-h2",
                "startedAtMs": 1, "kind": "humanCommand",
                "availableDecisions": ["accept", "acceptForSession", "decline"]
            }),
        ),
        Err(RuntimeError::ProtocolError)
    );

    let scoped_cmd = NativeInteractionRequest::parse(
        COMMAND_APPROVAL_METHOD,
        &json!({
            "threadId": "thr-1", "turnId": "turn-1", "itemId": "it-p",
            "startedAtMs": 1, "command": "curl https://secret.example",
            "additionalPermissions": {"fileSystem": {"write": ["/secret/out"]}, "network": {"enabled": true}},
            "networkApprovalContext": {"host": "secret.example", "protocol": "https"}
        }),
    )
    .unwrap()
    .unwrap();
    let plain_cmd = NativeInteractionRequest::parse(
        COMMAND_APPROVAL_METHOD,
        &json!({
            "threadId": "thr-1", "turnId": "turn-1", "itemId": "it-p",
            "startedAtMs": 1, "command": "curl https://secret.example"
        }),
    )
    .unwrap()
    .unwrap();
    assert_ne!(scoped_cmd, plain_cmd);
    assert!(!format!("{scoped_cmd:?}").contains("secret.example"));
    assert!(!format!("{scoped_cmd:?}").contains("/secret/out"));
    assert_eq!(
        NativeInteractionRequest::parse(
            COMMAND_APPROVAL_METHOD,
            &json!({
                "threadId": "thr-1", "turnId": "turn-1", "itemId": "it-bad-net",
                "startedAtMs": 1,
                "networkApprovalContext": {"host": "a.test", "protocol": "ftp"}
            }),
        ),
        Err(RuntimeError::ProtocolError)
    );

    // [B2] MCP openai/userVerification 保留 challenge 并区分不同 challenge，同时 Debug 脱敏。
    let v1 = NativeInteractionRequest::parse(
        MCP_ELICITATION_REQUEST_METHOD,
        &json!({
            "threadId": "thr-1", "serverName": "dev-mcp",
            "mode": "openai/userVerification", "title": "Verify",
            "description": "Confirm device", "challenge": "chal-secret-alpha"
        }),
    )
    .unwrap()
    .unwrap();
    let v2 = NativeInteractionRequest::parse(
        MCP_ELICITATION_REQUEST_METHOD,
        &json!({
            "threadId": "thr-1", "serverName": "dev-mcp",
            "mode": "openai/userVerification", "title": "Verify",
            "description": "Confirm device", "challenge": "chal-secret-beta"
        }),
    )
    .unwrap()
    .unwrap();
    assert_ne!(v1, v2);
    assert!(!format!("{v1:?}").contains("chal-secret-alpha"));

    // [B3] isSecret / isOther 仅缺省时默认 false，显式非法类型（含 null/string）必须返回 ProtocolError。
    for bad_secret in [json!("true"), json!(null), json!(1)] {
        assert_eq!(
            NativeInteractionRequest::parse(
                USER_INPUT_REQUEST_METHOD,
                &json!({
                    "threadId": "t", "turnId": "u", "itemId": "i", "isBlocking": true,
                    "questions": [{"id": "q1", "header": "H", "question": "Q", "isSecret": bad_secret}]
                }),
            ),
            Err(RuntimeError::ProtocolError)
        );
    }
    assert_eq!(
        NativeInteractionRequest::parse(
            USER_INPUT_REQUEST_METHOD,
            &json!({
                "threadId": "t", "turnId": "u", "itemId": "i", "isBlocking": true,
                "questions": [{"id": "q1", "header": "H", "question": "Q", "isOther": null}]
            }),
        ),
        Err(RuntimeError::ProtocolError)
    );

    // [B3] 权限对象非法嵌套字段与未知键必须 fail-closed（含 entries[].access/path 严格变体校验）。
    for bad_perm in [
        json!({"network": {"enabled": "true"}}),
        json!({"fileSystem": {"write": "/repo"}}),
        json!({"fileSystem": {"globScanMaxDepth": 0}}),
        json!({"unknownTop": {}}),
        json!({"fileSystem": {"entries": [{"access": "write", "path": "/repo"}]}}),
        json!({"fileSystem": {"entries": [{"access": "admin", "path": {"type": "path", "path": "/repo"}}]}}),
        json!({"fileSystem": {"entries": [{"access": "read", "path": {"type": "glob_pattern"}}]}}),
        json!({"fileSystem": {"entries": [{"access": "deny", "path": {"type": "special", "value": {"kind": "project_roots", "subpath": 42}}}]}}),
    ] {
        assert_eq!(
            NativeInteractionRequest::parse(
                PERMISSIONS_APPROVAL_METHOD,
                &json!({
                    "threadId": "t", "turnId": "u", "itemId": "i", "cwd": "/", "startedAtMs": 1,
                    "permissions": bad_perm
                }),
            ),
            Err(RuntimeError::ProtocolError)
        );
    }

    // 合法 entries 变体（path / glob_pattern / special）应通过校验。
    let valid_entries = NativeInteractionRequest::parse(
        PERMISSIONS_APPROVAL_METHOD,
        &json!({
            "threadId": "t", "turnId": "u", "itemId": "i", "cwd": "/repo", "startedAtMs": 1,
            "permissions": {
                "fileSystem": {
                    "entries": [
                        {"access": "write", "path": {"type": "path", "path": "/repo/out"}},
                        {"access": "read", "path": {"type": "glob_pattern", "pattern": "*.rs"}},
                        {"access": "deny", "path": {"type": "special", "value": {"kind": "project_roots", "subpath": ".env"}}},
                        {"access": "read", "path": {"type": "special", "value": {"kind": "root"}}}
                    ]
                }
            }
        }),
    )
    .unwrap();
    assert!(valid_entries.is_some());
}

#[test]
fn r1_b1_b2_mcp_modes_form_schema_and_command_decision_objects_enforced() {
    use crate::chat_runtime::RuntimeError;

    // [B1] 拒绝未知 MCP mode、非法标准 form schema，区分 openai/form 显式 null 与缺字段。
    assert_eq!(
        NativeInteractionRequest::parse(
            MCP_ELICITATION_REQUEST_METHOD,
            &json!({"threadId": "t", "serverName": "s", "mode": "futureUnknownMode", "message": "m"}),
        ),
        Err(RuntimeError::ProtocolError)
    );
    for bad_schema in [
        json!(42),
        json!(null),
        json!({"type": "string", "properties": {}}),
        json!({"type": "object", "properties": {}, "extra": true}),
        json!({"type": "object", "properties": {"x": {"type": "object"}}}),
        json!({"type": "object", "properties": {"x": {"type": "array"}}}),
        json!({"type": "object", "properties": {"x": {"type": "boolean", "default": 1}}}),
        json!({"type": "object", "properties": {"x": {"type": "number", "default": "1"}}}),
        json!({"type": "object", "properties": {"x": {"type": "string", "format": "uuid"}}}),
        json!({"type": "object", "properties": {"x": {"type": "string", "minLength": -1}}}),
        json!({"type": "object", "properties": {"x": {"type": "string", "enum": ["a"], "minLength": 1}}}),
        json!({"type": "object", "properties": {"x": {"type": "string", "oneOf": [{"const": "a"}]}}}),
        json!({"type": "object", "properties": {"x": {"type": "array", "items": {"type": "string"}}}}),
        json!({"type": "object", "properties": {"x": {"type": "array", "items": {"anyOf": [{"const": "a", "title": "A", "extra": 1}]}}}}),
        json!({"type": "object", "properties": {"x": {"type": "array", "items": {"type": "string", "enum": ["a"]}, "minItems": -1}}}),
        json!({"type": "object", "properties": {"x": {"type": "boolean", "extra": true}}}),
    ] {
        assert_eq!(
            NativeInteractionRequest::parse(
                MCP_ELICITATION_REQUEST_METHOD,
                &json!({"threadId": "t", "serverName": "s", "mode": "form", "message": "m", "requestedSchema": bad_schema}),
            ),
            Err(RuntimeError::ProtocolError),
            "expected ProtocolError for invalid form schema: {bad_schema}"
        );
    }
    // 全部 8 种 McpElicitationPrimitiveSchema 合法变体均应通过。
    assert!(NativeInteractionRequest::parse(
        MCP_ELICITATION_REQUEST_METHOD,
        &json!({
            "threadId": "t", "serverName": "s", "mode": "form", "message": "m",
            "requestedSchema": {
                "$schema": "https://json-schema.org/draft/2020-12/schema",
                "type": "object",
                "required": ["s", "n"],
                "properties": {
                    "s": {"type": "string", "title": "Email", "format": "email", "minLength": 3, "maxLength": 64, "default": "a@b.c"},
                    "n": {"type": "number", "minimum": 0.5, "maximum": 10, "default": 1.5},
                    "i": {"type": "integer", "minimum": 0, "default": 1},
                    "b": {"type": "boolean", "default": true},
                    "e1": {"type": "string", "enum": ["a", "b"], "default": "a"},
                    "e2": {"type": "string", "enum": ["a", "b"], "enumNames": ["A", "B"]},
                    "e3": {"type": "string", "oneOf": [{"const": "x", "title": "X"}]},
                    "a1": {"type": "array", "items": {"type": "string", "enum": ["x", "y"]}, "minItems": 1, "maxItems": 2, "default": ["x"]},
                    "a2": {"type": "array", "items": {"anyOf": [{"const": "x", "title": "X"}]}, "minItems": 0}
                }
            }
        }),
    )
    .unwrap()
    .is_some());
    assert!(NativeInteractionRequest::parse(
        MCP_ELICITATION_REQUEST_METHOD,
        &json!({"threadId": "t", "serverName": "s", "mode": "openai/form", "message": "m", "requestedSchema": null}),
    )
    .unwrap()
    .is_some());
    assert!(NativeInteractionRequest::parse(
        MCP_ELICITATION_REQUEST_METHOD,
        &json!({"threadId": "t", "serverName": "s", "mode": "openaiForm", "message": "m", "requestedSchema": null}),
    )
    .unwrap()
    .is_some());
    assert_eq!(
        NativeInteractionRequest::parse(
            MCP_ELICITATION_REQUEST_METHOD,
            &json!({"threadId": "t", "serverName": "s", "mode": "openai/form", "message": "m"}),
        ),
        Err(RuntimeError::ProtocolError)
    );

    // [B2] 命令审批对象型决策：外层禁止额外键，内层允许扩展字段且严格校验必需字段。
    let valid_amendments = NativeInteractionRequest::parse(
        COMMAND_APPROVAL_METHOD,
        &json!({
            "threadId": "t", "turnId": "u", "itemId": "i", "startedAtMs": 1,
            "availableDecisions": [
                "accept",
                {"acceptWithExecpolicyAmendment": {"execpolicy_amendment": ["cargo", "test"], "note": "ok"}},
                {"applyNetworkPolicyAmendment": {"network_policy_amendment": {"host": "api.example", "action": "allow", "extra": 1}, "meta": true}},
                "decline"
            ]
        }),
    )
    .unwrap()
    .unwrap();
    match &valid_amendments.kind {
        NativeInteractionKind::CommandExecutionApproval {
            available_decisions,
            ..
        } => assert_eq!(
            available_decisions,
            &vec![ApprovalDecision::Accept, ApprovalDecision::Decline]
        ),
        _ => panic!("expected command approval"),
    }
    for bad_dec in [
        json!({"acceptWithExecpolicyAmendment": {}}),
        json!({"acceptWithExecpolicyAmendment": {"execpolicy_amendment": [123]}}),
        json!({"acceptWithExecpolicyAmendment": {"execpolicy_amendment": ["cargo"]}, "extraOuter": 1}),
        json!({"applyNetworkPolicyAmendment": {"network_policy_amendment": {"host": "a", "action": "maybe"}}}),
        json!({"applyNetworkPolicyAmendment": {"network_policy_amendment": {"host": "a", "action": "allow"}}, "extraOuter": 1}),
        json!({"unknownDecision": {}}),
    ] {
        assert_eq!(
            NativeInteractionRequest::parse(
                COMMAND_APPROVAL_METHOD,
                &json!({
                    "threadId": "t", "turnId": "u", "itemId": "i", "startedAtMs": 1,
                    "availableDecisions": ["accept", bad_dec]
                }),
            ),
            Err(RuntimeError::ProtocolError)
        );
    }
}
