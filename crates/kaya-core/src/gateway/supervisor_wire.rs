//! Supervisor 的模型协议只开放一个动态快照工具。
use serde_json::Value;

pub(crate) const SNAPSHOT_TOOL: &str = "supervisor_snapshot";
const WIRE_SNAPSHOT_TOOL: &str = "kaya_tool__supervisor_snapshot";
const FRAME_LIMIT: usize = 64 * 1024;

fn is_snapshot_call(value: &Value) -> bool {
    value.get("name").and_then(Value::as_str) == Some(WIRE_SNAPSHOT_TOOL)
        && value.get("namespace").is_none_or(Value::is_null)
}

pub(super) fn limit_request(map: &mut serde_json::Map<String, Value>, chat: bool) {
    if let Some(tools) = map.get_mut("tools").and_then(Value::as_array_mut) {
        tools.retain(|tool| {
            tool.get("type").and_then(Value::as_str) == Some("function")
                && is_snapshot_call(if chat { &tool["function"] } else { tool })
        });
        if !tools.is_empty() {
            map.insert("tool_choice".into(), "auto".into());
        } else {
            map.remove("tool_choice");
        }
    }
    map.remove("include");
    if chat {
        if let Some(messages) = map.get_mut("messages").and_then(Value::as_array_mut) {
            for message in messages.iter_mut().filter_map(Value::as_object_mut) {
                message.remove("reasoning");
                message.remove("reasoning_content");
            }
        }
    } else if let Some(input) = map.get_mut("input").and_then(Value::as_array_mut) {
        input.retain(|item| item.get("type").and_then(Value::as_str) != Some("reasoning"));
    }
}

fn item_allowed(item: &Value) -> bool {
    match item.get("type").and_then(Value::as_str) {
        Some("message" | "reasoning") => true,
        Some("function_call") => is_snapshot_call(item),
        _ => false,
    }
}

fn response_allowed(response: &Value) -> bool {
    response.get("output").is_none_or(|output| {
        output
            .as_array()
            .is_some_and(|items| items.iter().all(item_allowed))
    })
}

pub(super) fn json_allowed(bytes: &[u8]) -> bool {
    serde_json::from_slice::<Value>(bytes)
        .is_ok_and(|value| value.is_object() && response_allowed(&value))
}

/// 只在 SSE 空行终止后交付，避免分割的工具 item 越过闭集约束。
#[derive(Default)]
pub(super) struct SupervisorStreamGuard {
    pending: Vec<u8>,
    line_has_bytes: bool,
    skip_lf_after_cr: bool,
}

impl SupervisorStreamGuard {
    pub fn push(&mut self, input: Vec<u8>) -> Result<Vec<u8>, ()> {
        let mut accepted = Vec::new();
        for byte in input {
            self.pending.push(byte);
            if self.pending.len() > FRAME_LIMIT {
                return Err(());
            }
            if byte == b'\n' {
                if std::mem::take(&mut self.skip_lf_after_cr) {
                    if self.pending.len() == 1 {
                        accepted.append(&mut self.pending);
                    }
                    continue;
                }
                if !self.line_has_bytes {
                    if !allowed_frame(&self.pending) {
                        return Err(());
                    }
                    accepted.append(&mut self.pending);
                } else {
                    self.line_has_bytes = false;
                }
                continue;
            }
            self.skip_lf_after_cr = false;
            if byte == b'\r' {
                self.skip_lf_after_cr = true;
                if !self.line_has_bytes {
                    if !allowed_frame(&self.pending) {
                        return Err(());
                    }
                    accepted.append(&mut self.pending);
                } else {
                    self.line_has_bytes = false;
                }
            } else {
                self.line_has_bytes = true;
            }
        }
        Ok(accepted)
    }

    pub fn at_boundary(&self) -> bool {
        self.pending.is_empty()
    }
}

fn allowed_frame(frame: &[u8]) -> bool {
    let Ok(frame) = std::str::from_utf8(frame) else {
        return false;
    };
    let data: Vec<_> = frame
        .split(['\r', '\n'])
        .filter_map(|line| {
            line.strip_prefix("data:")
                .map(|data| data.strip_prefix(' ').unwrap_or(data))
        })
        .collect();
    if data.is_empty() {
        return true;
    }
    let data = data.join("\n");
    data == "[DONE]"
        || serde_json::from_str::<Value>(&data).is_ok_and(|event| {
            event.is_object()
                && event.get("item").is_none_or(item_allowed)
                && event.get("response").is_none_or(response_allowed)
        })
}

pub(super) fn check_stream(
    guard: &mut Option<SupervisorStreamGuard>,
    bytes: Vec<u8>,
) -> Result<Vec<u8>, ()> {
    if let Some(guard) = guard {
        guard.push(bytes)
    } else {
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn supervisor_only_advertises_snapshot_and_never_replays_reasoning() {
        let mut request = json!({
            "tools":[{"type":"function","name":"exec_command"}, {"type":"function","name":WIRE_SNAPSHOT_TOOL}],
            "input":[{"type":"reasoning","encrypted_content":"private"}, {"type":"message","content":"facts"}],
            "include":["reasoning.encrypted_content"]
        });
        limit_request(request.as_object_mut().unwrap(), false);
        assert_eq!(
            request["tools"],
            json!([{"type":"function", "name":WIRE_SNAPSHOT_TOOL}])
        );
        assert_eq!(request["input"].as_array().unwrap().len(), 1);
        assert!(request.get("include").is_none());
    }

    #[test]
    fn supervisor_stream_rejects_forbidden_item_before_any_part_of_it_is_visible() {
        let mut guard = SupervisorStreamGuard::default();
        let prefix = b"data: {\"type\":\"response.output_item.added\",\"item\":{\"type\":\"function_call\",\"name\":\"exec_";
        assert!(guard.push(prefix.to_vec()).unwrap().is_empty());
        assert!(guard.push(b"command\"}}\r\n\r\n".to_vec()).is_err());
        assert!(!json_allowed(
            br#"{"output":[{"type":"custom_tool_call","name":"apply_patch"}]}"#
        ));
        assert!(json_allowed(
            br#"{"output":[{"type":"function_call","name":"kaya_tool__supervisor_snapshot"}]}"#
        ));
    }

    #[test]
    fn supervisor_stream_handles_cr_only_and_split_crlf_boundaries() {
        let mut guard = SupervisorStreamGuard::default();
        let allowed = b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\r";
        assert!(guard.push(allowed.to_vec()).unwrap().is_empty());
        assert!(!guard.at_boundary());
        let flushed = guard.push(b"\r".to_vec()).unwrap();
        assert_eq!(
            flushed,
            b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\r\r"
        );
        assert!(guard.at_boundary());

        let forbidden_cr = b"data: {\"type\":\"response.output_item.added\",\"item\":{\"type\":\"function_call\",\"name\":\"exec_command\"}}\r\r";
        assert!(guard.push(forbidden_cr.to_vec()).is_err());

        let mut split_guard = SupervisorStreamGuard::default();
        assert!(
            split_guard
                .push(
                    b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\r\n\r"
                        .to_vec()
                )
                .unwrap()
                .len()
                > 0
        );
        assert_eq!(split_guard.push(b"\n".to_vec()).unwrap(), b"\n");
        assert!(split_guard.at_boundary());
    }
}
