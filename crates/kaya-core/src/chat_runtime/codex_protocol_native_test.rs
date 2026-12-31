use serde_json::json;

use crate::chat_runtime::codex_interaction::CodexReasoningEffort;
use crate::chat_runtime::codex_protocol::*;
use crate::chat_runtime::RuntimeError;

#[test]
fn rpc_request_chainers_and_wire_helpers_encode_v0169_native_shapes() {
    let cfg = RpcRequest::config_read_for_cwd(1, RequestId::Int(1), Some("/repo"));
    assert_eq!(cfg.params, json!({"cwd": "/repo", "includeLayers": false}));
    let skills = RpcRequest::skills_extra_roots_set(1, RequestId::Int(2), &["/skills".into()]);
    assert_eq!(skills.method.as_str(), "skills/extraRoots/set");
    assert_eq!(skills.params, json!({"extraRoots": ["/skills"]}));

    let thread = RpcRequest::thread_start(
        1,
        RequestId::Int(3),
        &ThreadStartSpec {
            cwd: "/repo",
            model: "kaya/p-m",
            model_provider: "kaya_gateway",
            ephemeral: false,
            base_instructions: None,
            developer_instructions: Some("dev"),
            tools: &[],
        },
    )
    .with_native_thread_options(Some("workspace-write"), Some("on-request"), Some("user"));
    assert_eq!(thread.params["sandbox"], "workspace-write");
    assert_eq!(thread.params["approvalPolicy"], "on-request");
    assert_eq!(thread.params["approvalsReviewer"], "user");

    let resumed = RpcRequest::thread_resume(1, RequestId::Int(4), "thr-1")
        .with_native_thread_options(Some("danger-full-access"), Some("never"), Some("user"));
    assert_eq!(resumed.params["sandbox"], "danger-full-access");
    assert_eq!(resumed.params["approvalPolicy"], "never");
    assert_eq!(resumed.params["approvalsReviewer"], "user");

    let turn = RpcRequest::turn_start(
        1,
        RequestId::Int(5),
        &TurnStartSpec {
            thread_id: "thr-1",
            text: "hi",
            images: &[],
            effort: CodexReasoningEffort::High.as_wire(),
            reply_language: None,
        },
    )
    .with_native_turn_options(
        Some(json!({"type": "workspaceWrite", "networkAccess": false})),
        Some("on-request"),
        Some(json!({"mode": "plan", "settings": {"model": "kaya/p-m"}})),
    );
    assert_eq!(turn.params["effort"], "high");
    assert_eq!(turn.params["sandboxPolicy"]["type"], "workspaceWrite");
    assert_eq!(turn.params["collaborationMode"]["mode"], "plan");

    assert_eq!(
        rpc_unsupported_method_to_wire(&RequestId::Str("r-1".into())),
        json!({"id": "r-1", "error": {"code": -32601, "message": "method_not_found"}})
    );
    assert_eq!(
        rpc_result_to_wire(&RequestId::Int(7), json!({"decision": "accept"})),
        json!({"id": 7, "result": {"decision": "accept"}})
    );
}

#[test]
fn native_items_parse_all_six_activity_kinds_redact_debug_and_keep_strict_mode_closed() {
    // 严格模式仍拒绝未知未来 item.type 且不返回 CodexNativeItem；原生模式前向兼容未知类型并放宽缺省时间戳。
    let future_item = json!({
        "threadId": "thr-1",
        "turnId": "turn-1",
        "item": {"id": "it-future", "type": "futureCodexItemV2", "payload": 123}
    });
    assert_eq!(
        validate_item_started(&future_item),
        Err(RuntimeError::ProtocolError)
    );
    let (id, text, native) = validate_item_started_with_mode(&future_item, true).unwrap();
    assert_eq!(id.item_type, "futureCodexItemV2");
    assert_eq!(text, None);
    assert_eq!(native, None);

    // 非法时间戳类型即使在原生模式也必须 fail-closed。
    assert_eq!(
        validate_item_started_with_mode(
            &json!({"threadId": "t", "turnId": "u", "startedAtMs": "bad", "item": {"id": "i", "type": "plan", "text": "x"}}),
            true
        ),
        Err(RuntimeError::ProtocolError)
    );

    // 1. commandExecution
    let (_, _, cmd) = validate_item_completed_with_mode(
        &json!({
            "threadId": "thr-1", "turnId": "turn-1", "completedAtMs": 100,
            "item": {
                "id": "it-1", "type": "commandExecution",
                "command": "cat /secret/key.pem", "cwd": "/secret/repo",
                "status": "completed", "exitCode": 0,
                "aggregatedOutput": "SECRET_STDOUT", "durationMs": 42
            }
        }),
        true,
    )
    .unwrap();
    let cmd = cmd.expect("commandExecution parsed");
    assert_eq!(
        cmd,
        CodexNativeItem::CommandExecution {
            command: "cat /secret/key.pem".into(),
            cwd: "/secret/repo".into(),
            status: "completed".into(),
            exit_code: Some(0),
            aggregated_output: Some("SECRET_STDOUT".into()),
            duration_ms: Some(42),
        }
    );
    let cmd_dbg = format!("{cmd:?}");
    assert!(!cmd_dbg.contains("key.pem"));
    assert!(!cmd_dbg.contains("/secret/repo"));
    assert!(!cmd_dbg.contains("SECRET_STDOUT"));

    // 2. fileChange
    let (_, _, fc) = validate_item_completed_with_mode(
        &json!({
            "threadId": "thr-1", "turnId": "turn-1", "completedAtMs": 101,
            "item": {
                "id": "it-2", "type": "fileChange", "status": "completed",
                "changes": [{"path": "/secret/a.rs", "diff": "+x", "kind": {"type": "update"}}]
            }
        }),
        true,
    )
    .unwrap();
    let fc = fc.expect("fileChange parsed");
    assert!(!format!("{fc:?}").contains("/secret/a.rs"));

    // 3. mcpToolCall
    let (_, _, mcp) = validate_item_completed_with_mode(
        &json!({
            "threadId": "thr-1", "turnId": "turn-1", "completedAtMs": 102,
            "item": {
                "id": "it-3", "type": "mcpToolCall", "server": "gh", "tool": "search",
                "status": "failed", "durationMs": 15, "error": {"message": "secret-token-err"}
            }
        }),
        true,
    )
    .unwrap();
    let mcp = mcp.expect("mcpToolCall parsed");
    assert!(!format!("{mcp:?}").contains("secret-token-err"));

    // 4. webSearch
    let (_, _, ws) = validate_item_started_with_mode(
        &json!({
            "threadId": "thr-1", "turnId": "turn-1", "startedAtMs": 103,
            "item": {"id": "it-4", "type": "webSearch", "query": "secret search query"}
        }),
        true,
    )
    .unwrap();
    let ws = ws.expect("webSearch parsed");
    assert!(!format!("{ws:?}").contains("secret search query"));

    // 5. collabAgentToolCall
    let (_, _, collab) = validate_item_completed_with_mode(
        &json!({
            "threadId": "thr-1", "turnId": "turn-1", "completedAtMs": 104,
            "item": {
                "id": "it-5", "type": "collabAgentToolCall", "tool": "spawnAgent",
                "status": "completed", "receiverThreadIds": ["sub-1", "sub-2"], "model": "gpt-5"
            }
        }),
        true,
    )
    .unwrap();
    assert_eq!(
        collab,
        Some(CodexNativeItem::CollabAgentToolCall {
            tool: "spawnAgent".into(),
            status: "completed".into(),
            receiver_count: 2,
            model: Some("gpt-5".into()),
        })
    );

    // 6. plan
    let (_, _, plan) = validate_item_completed_with_mode(
        &json!({
            "threadId": "thr-1", "turnId": "turn-1", "completedAtMs": 105,
            "item": {"id": "it-6", "type": "plan", "text": "secret step 1"}
        }),
        true,
    )
    .unwrap();
    let plan = plan.expect("plan parsed");
    assert!(!format!("{plan:?}").contains("secret step 1"));

    // 已知活动项缺必需字段或类型非法必须返回 ProtocolError。
    for bad in [
        json!({"id": "b1", "type": "commandExecution", "command": 1, "cwd": "/", "status": "ok"}),
        json!({"id": "b2", "type": "fileChange", "status": "ok", "changes": [{"diff": "+x"}]}),
        json!({"id": "b3", "type": "mcpToolCall", "server": "s", "tool": "t", "status": "failed", "error": "oops"}),
        json!({"id": "b4", "type": "collabAgentToolCall", "tool": "wait", "status": "ok", "receiverThreadIds": [1]}),
        json!({"id": "b5", "type": "plan"}),
    ] {
        assert_eq!(
            validate_item_completed_with_mode(
                &json!({"threadId": "t", "turnId": "u", "completedAtMs": 1, "item": bad}),
                true
            ),
            Err(RuntimeError::ProtocolError)
        );
    }

    // 原生输出增量通知严格校验并脱敏封装。
    let (tid, item_id, delta) = validate_native_output_delta(&json!({
        "threadId": "thr-1", "turnId": "turn-1", "itemId": "it-1", "delta": "secret-line\n"
    }))
    .unwrap();
    assert_eq!(tid.thread_id, "thr-1");
    assert_eq!(item_id, "it-1");
    assert!(!format!("{delta:?}").contains("secret-line"));
    assert_eq!(
        validate_native_output_delta(&json!({"threadId": "t", "turnId": "u", "itemId": "i"})),
        Err(RuntimeError::ProtocolError)
    );
}
