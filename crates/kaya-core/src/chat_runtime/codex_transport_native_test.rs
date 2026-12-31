use std::collections::HashSet;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::RwLock;
use serde_json::{json, Value};
use tokio::io::{duplex, AsyncReadExt, AsyncWriteExt, DuplexStream};

use super::*;
use crate::chat_runtime::codex_interaction::COMMAND_APPROVAL_METHOD;
use crate::chat_runtime::codex_protocol::{
    CodexNativeItem, CodexOutputDeltaKind, RequestId, RpcResponse, ToolCallResult,
    COMMAND_EXECUTION_OUTPUT_DELTA_METHOD, FILE_CHANGE_OUTPUT_DELTA_METHOD, PLAN_DELTA_METHOD,
};

async fn send_frame(stream: &mut DuplexStream, value: &Value) {
    let mut bytes = serde_json::to_vec(value).unwrap();
    bytes.push(b'\n');
    stream.write_all(&bytes).await.unwrap();
    stream.flush().await.unwrap();
}

async fn recv_frame(stream: &mut DuplexStream) -> Value {
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let n = stream.read(&mut byte).await.unwrap();
            assert!(n > 0, "unexpected EOF while waiting for client frame");
            if byte[0] == b'\n' {
                break;
            }
            buf.push(byte[0]);
        }
    })
    .await
    .expect("timed out waiting for frame");
    serde_json::from_slice(&buf).unwrap()
}

fn new_pair() -> (CodexRpcClient, CodexRpcEvents, DuplexStream) {
    let (client_io, server_io) = duplex(64 * 1024);
    let mut allowed = HashSet::new();
    allowed.insert("kaya_tool__probe_env".to_string());
    let (client, events) = connect_stdio(
        client_io,
        7,
        Arc::new(RwLock::new(allowed)),
        Arc::new(AtomicBool::new(false)),
    );
    (client, events, server_io)
}

#[tokio::test]
async fn strict_mode_keeps_unknown_notifications_items_deltas_and_native_approvals_closed() {
    // 1. 严格模式下原生输出增量与未知通知直接终止连接。
    let (client, mut events, mut srv) = new_pair();
    send_frame(
        &mut srv,
        &json!({
            "method": COMMAND_EXECUTION_OUTPUT_DELTA_METHOD,
            "params": {"threadId": "t", "turnId": "u", "itemId": "i", "delta": "hi"}
        }),
    )
    .await;
    assert_eq!(events.next().await, Err(RuntimeError::ProtocolError));
    let _ = client.shutdown().await;

    // 2. 严格模式下携带合法 startedAtMs 的未知 item.type 仍返回 ProtocolError。
    let (client, mut events, mut srv) = new_pair();
    send_frame(
        &mut srv,
        &json!({
            "method": "item/started",
            "params": {
                "threadId": "t", "turnId": "u", "startedAtMs": 100,
                "item": {"id": "it-1", "type": "futureItemV2"}
            }
        }),
    )
    .await;
    assert_eq!(events.next().await, Err(RuntimeError::ProtocolError));
    let _ = client.shutdown().await;

    // 3. 严格模式下原生审批请求被拒并投影 RequestDenied，且回复 JSON-RPC error。
    let (client, mut events, mut srv) = new_pair();
    send_frame(
        &mut srv,
        &json!({
            "id": 99,
            "method": COMMAND_APPROVAL_METHOD,
            "params": {"threadId": "t", "turnId": "u", "itemId": "i", "startedAtMs": 1}
        }),
    )
    .await;
    let err_frame = recv_frame(&mut srv).await;
    assert_eq!(err_frame["id"], 99);
    assert_eq!(err_frame["error"]["code"], -32601);
    assert_eq!(
        events.next().await,
        Ok(CodexRpcEvent::RequestDenied {
            code: RuntimeError::ProtocolError
        })
    );
    let _ = client.shutdown().await;
}

#[tokio::test]
async fn native_mode_supports_forward_compat_deltas_items_and_isolated_server_request_responses() {
    let (client, mut events, mut srv) = new_pair();
    client.set_native_protocol(true);

    // 1. 未知未来通知（含无 params）静默忽略不断连。
    send_frame(&mut srv, &json!({"method": "future/telemetry/ping"})).await;
    send_frame(
        &mut srv,
        &json!({"method": "future/something", "params": {"v": 2}}),
    )
    .await;

    // 2. 未知未来 ServerRequest 回复 -32601 method_not_found，不断连且不发 RequestDenied。
    send_frame(
        &mut srv,
        &json!({"id": "fut-1", "method": "future/request", "params": {}}),
    )
    .await;
    let unsup = recv_frame(&mut srv).await;
    assert_eq!(
        unsup,
        json!({"id": "fut-1", "error": {"code": -32601, "message": "method_not_found"}})
    );

    // 3. shell 方法前缀即使在原生模式下也必须被拒绝并投影 RequestDenied。
    send_frame(
        &mut srv,
        &json!({"id": "sh-1", "method": "command/exec", "params": {}}),
    )
    .await;
    let denied = recv_frame(&mut srv).await;
    assert_eq!(denied["error"]["message"], "shell_denied");
    assert_eq!(
        events.next().await,
        Ok(CodexRpcEvent::RequestDenied {
            code: RuntimeError::ShellDenied
        })
    );

    // 4. 合法原生交互请求进入独立 server_requests 表：respond_tool_call 必须失败，respond_server_request 仅允许单次应答。
    send_frame(
        &mut srv,
        &json!({
            "id": 42,
            "method": COMMAND_APPROVAL_METHOD,
            "params": {
                "threadId": "thr-1", "turnId": "turn-1", "itemId": "it-1",
                "startedAtMs": 100, "command": "cargo test"
            }
        }),
    )
    .await;
    let ev = events.next().await.unwrap();
    let req = match ev {
        CodexRpcEvent::NativeInteractionRequest(r) => r,
        other => panic!("expected NativeInteractionRequest, got {other:?}"),
    };
    assert_eq!(req.id, RequestId::Int(42));
    assert_eq!(
        client
            .respond_tool_call(RpcResponse::tool_call(
                7,
                RequestId::Int(42),
                ToolCallResult::text(true, "x"),
            ))
            .await,
        Err(RuntimeError::ProtocolError)
    );
    assert_eq!(
        client
            .respond_server_request(999, RequestId::Int(42), json!({"decision": "accept"}))
            .await,
        Err(RuntimeError::ProtocolError)
    );
    client
        .respond_server_request(7, RequestId::Int(42), json!({"decision": "accept"}))
        .await
        .unwrap();
    let wire_resp = recv_frame(&mut srv).await;
    assert_eq!(
        wire_resp,
        json!({"id": 42, "result": {"decision": "accept"}})
    );
    assert_eq!(
        client
            .respond_server_request(7, RequestId::Int(42), json!({"decision": "decline"}))
            .await,
        Err(RuntimeError::ProtocolError)
    );

    // 5. 原生 item/started、item/completed、3 类输出增量与未知 item.type 正常投影。
    send_frame(
        &mut srv,
        &json!({
            "method": "item/started",
            "params": {
                "threadId": "thr-1", "turnId": "turn-1", "startedAtMs": 101,
                "item": {"id": "c1", "type": "commandExecution", "command": "ls", "cwd": "/repo", "status": "inProgress"}
            }
        }),
    )
    .await;
    assert!(matches!(
        events.next().await.unwrap(),
        CodexRpcEvent::NativeItemStarted {
            native: CodexNativeItem::CommandExecution { .. },
            ..
        }
    ));

    for (method, expected_kind) in [
        (
            COMMAND_EXECUTION_OUTPUT_DELTA_METHOD,
            CodexOutputDeltaKind::CommandExecution,
        ),
        (
            FILE_CHANGE_OUTPUT_DELTA_METHOD,
            CodexOutputDeltaKind::FileChange,
        ),
        (PLAN_DELTA_METHOD, CodexOutputDeltaKind::Plan),
    ] {
        send_frame(
            &mut srv,
            &json!({
                "method": method,
                "params": {"threadId": "thr-1", "turnId": "turn-1", "itemId": "c1", "delta": "out"}
            }),
        )
        .await;
        match events.next().await.unwrap() {
            CodexRpcEvent::NativeOutputDelta { kind, delta, .. } => {
                assert_eq!(kind, expected_kind);
                assert_eq!(delta.0, "out");
            }
            other => panic!("expected NativeOutputDelta, got {other:?}"),
        }
    }

    send_frame(
        &mut srv,
        &json!({
            "method": "item/started",
            "params": {
                "threadId": "thr-1", "turnId": "turn-1",
                "item": {"id": "f1", "type": "futureNewKind"}
            }
        }),
    )
    .await;
    assert!(matches!(
        events.next().await.unwrap(),
        CodexRpcEvent::ItemStarted { item, .. } if item.item_type == "futureNewKind"
    ));

    // 6. 跨表复用相同入站 RequestId（tool_calls 撞 server_requests）必须 fail-closed。
    send_frame(
        &mut srv,
        &json!({
            "id": 42,
            "method": "item/tool/call",
            "params": {
                "callId": "call-1", "threadId": "thr-1", "turnId": "turn-1",
                "tool": "kaya_tool__probe_env", "arguments": {}
            }
        }),
    )
    .await;
    assert_eq!(events.next().await, Err(RuntimeError::ProtocolError));
    let _ = client.shutdown().await;
}

#[tokio::test]
async fn r1_b1_duplicate_id_for_unsupported_or_denied_while_native_approval_awaiting_fails_closed()
{
    for (case_name, dup_req) in [
        (
            "unsupported_method",
            json!({"id": 42, "method": "future/unknown", "params": {}}),
        ),
        (
            "denied_shell_method",
            json!({"id": 42, "method": "command/exec", "params": {}}),
        ),
        (
            "denied_unlisted_tool",
            json!({
                "id": 42,
                "method": "item/tool/call",
                "params": {
                    "callId": "call-dup", "threadId": "thr-1", "turnId": "turn-1",
                    "tool": "kaya_tool__forbidden", "arguments": {}
                }
            }),
        ),
    ] {
        let (client, mut events, mut srv) = new_pair();
        client.set_native_protocol(true);

        // 先送入一条原生审批请求并保持 Awaiting（不调用 respond_server_request）。
        send_frame(
            &mut srv,
            &json!({
                "id": 42,
                "method": COMMAND_APPROVAL_METHOD,
                "params": {
                    "threadId": "thr-1", "turnId": "turn-1", "itemId": "it-1",
                    "startedAtMs": 100, "command": "cargo test"
                }
            }),
        )
        .await;
        assert!(
            matches!(
                events.next().await,
                Ok(CodexRpcEvent::NativeInteractionRequest(_))
            ),
            "{case_name}: expected initial NativeInteractionRequest"
        );

        // 在途期间复用相同 ID 发送未知或被拒请求：必须直接 ProtocolError 关闭连接且不写冲突错误帧。
        send_frame(&mut srv, &dup_req).await;
        assert_eq!(
            events.next().await,
            Err(RuntimeError::ProtocolError),
            "{case_name}: duplicate id must fail closed with ProtocolError"
        );
        // 连接已终止，禁止向对端写出任何冲突应答帧（read 必须直接 EOF）。
        let mut buf = [0u8; 64];
        let n = tokio::time::timeout(Duration::from_secs(2), srv.read(&mut buf))
            .await
            .expect("peer read timeout")
            .unwrap();
        assert_eq!(
            n, 0,
            "{case_name}: must not write conflicting response frame for duplicate in-flight id"
        );
        // 原审批槽位随连接终止关闭，后续应答也必须失败。
        assert_eq!(
            client
                .respond_server_request(7, RequestId::Int(42), json!({"decision": "accept"}))
                .await,
            Err(RuntimeError::ProtocolError),
            "{case_name}: respond_server_request after close must fail"
        );
        let _ = client.shutdown().await;
    }
}

#[tokio::test]
async fn r1_b1_queued_server_request_reply_is_not_evicted_before_write_completes() {
    let (client, mut events, mut srv) = new_pair();
    client.set_native_protocol(true);

    // 1. 填满全部 64 个原生审批槽位（全部 Awaiting）。
    for id in 1..=(TOOL_CALL_TRACK_MAX as i64) {
        send_frame(
            &mut srv,
            &json!({
                "id": id,
                "method": COMMAND_APPROVAL_METHOD,
                "params": {
                    "threadId": "thr-1", "turnId": "turn-1", "itemId": format!("it-{id}"),
                    "startedAtMs": 100 + id, "command": "cargo test"
                }
            }),
        )
        .await;
        assert!(matches!(
            events.next().await,
            Ok(CodexRpcEvent::NativeInteractionRequest(r)) if r.id == RequestId::Int(id)
        ));
    }

    // 2. 应答 id=1：respond_server_request 同步入队，connection_task 尚未写出前必须处于 Queued。
    client
        .respond_server_request(7, RequestId::Int(1), json!({"decision": "accept"}))
        .await
        .unwrap();
    assert_eq!(
        client.inner.lock().server_requests.get(&RequestId::Int(1)),
        Some(&ToolCallSlot::Queued),
        "reply must stay Queued until write_frame completes"
    );
    // 重复应答 Queued 槽位也必须被拒绝。
    assert_eq!(
        client
            .respond_server_request(7, RequestId::Int(1), json!({"decision": "decline"}))
            .await,
        Err(RuntimeError::ProtocolError)
    );

    // 3. 在 id=1 仍为 Queued（尚未写出）时同步调用 dispatch：
    //    (a) 第 65 个原生请求不能淘汰 Queued 槽位，必须返回 ProtocolError；
    //    (b) 复用 id=1 的未知请求与拒绝请求必须被查重拦截且向 writer 写出 0 字节。
    let (evt_tx, _evt_rx) = tokio::sync::mpsc::channel(8);
    let evt_bytes = AtomicUsize::new(0);
    let mut spy_writer: Vec<u8> = Vec::new();
    let req65 = json!({
        "id": 65,
        "method": COMMAND_APPROVAL_METHOD,
        "params": {
            "threadId": "thr-1", "turnId": "turn-1", "itemId": "it-65",
            "startedAtMs": 200, "command": "cargo test"
        }
    });
    assert_eq!(
        dispatch(
            req65,
            64,
            &mut spy_writer,
            &client.inner,
            &evt_tx,
            &evt_bytes,
            &client.allowed_wire_tools,
            &client.emit_reasoning_deltas,
            &client.native_protocol,
        )
        .await,
        Err(RuntimeError::ProtocolError),
        "65th inbound request must fail closed while slot 1 is still Queued"
    );
    assert!(spy_writer.is_empty());

    for dup in [
        json!({"id": 1, "method": "future/unknown", "params": {}}),
        json!({"id": 1, "method": "command/exec", "params": {}}),
    ] {
        assert_eq!(
            dispatch(
                dup,
                32,
                &mut spy_writer,
                &client.inner,
                &evt_tx,
                &evt_bytes,
                &client.allowed_wire_tools,
                &client.emit_reasoning_deltas,
                &client.native_protocol,
            )
            .await,
            Err(RuntimeError::ProtocolError),
            "duplicate id=1 while Queued must fail closed without writing conflicting error"
        );
        assert!(
            spy_writer.is_empty(),
            "zero bytes may be written for conflicting duplicate id=1"
        );
    }

    // 4. 放行后台任务完成 write_frame：对端收到 id=1 的应答后槽位转为 Responded，此时第 65 个请求才可淘汰并成功入槽。
    let written = recv_frame(&mut srv).await;
    assert_eq!(written, json!({"id": 1, "result": {"decision": "accept"}}));
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if client.inner.lock().server_requests.get(&RequestId::Int(1))
                == Some(&ToolCallSlot::Responded)
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("slot 1 must transition to Responded after write_frame");

    send_frame(
        &mut srv,
        &json!({
            "id": 65,
            "method": COMMAND_APPROVAL_METHOD,
            "params": {
                "threadId": "thr-1", "turnId": "turn-1", "itemId": "it-65",
                "startedAtMs": 201, "command": "cargo test"
            }
        }),
    )
    .await;
    assert!(matches!(
        events.next().await,
        Ok(CodexRpcEvent::NativeInteractionRequest(r)) if r.id == RequestId::Int(65)
    ));

    // 5. 此时 2..=65 共 64 个槽位全部在途（无 Responded），再送入第 65 个在途请求必须以 ProtocolError 关闭连接。
    send_frame(
        &mut srv,
        &json!({
            "id": 66,
            "method": COMMAND_APPROVAL_METHOD,
            "params": {
                "threadId": "thr-1", "turnId": "turn-1", "itemId": "it-66",
                "startedAtMs": 202, "command": "cargo test"
            }
        }),
    )
    .await;
    assert_eq!(events.next().await, Err(RuntimeError::ProtocolError));
    let _ = client.shutdown().await;
}
