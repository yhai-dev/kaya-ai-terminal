// crates/kaya-core/src/llm/types.rs
//
// Core domain types for the LLM backend.
// These types are shared between the LLMClient trait implementors,
// the tool system, the conversation store, and the event emitter.

use serde::{Deserialize, Serialize};
use serde_json::Value;

// ─── Role ────────────────────────────────────────────────────────────────────

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    User,
    Assistant,
    Tool,
    System,
}

// ─── ToolCall ────────────────────────────────────────────────────────────────

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ToolCallStatus {
    Pending,
    /// `Running` is constructed by the TS `llmEventListener` on `tool_call_started`
    /// to drive the live UI spinner (`StatusPill`, `MessageItem` rendering).
    /// The Rust chat loop path skips it — `extract_tool_calls_from_stream`
    /// initializes `Pending`, then patches directly to `Done` / `Error`
    /// after the tool executes. The conversation-history record therefore
    /// jumps `Pending → Done|Error` in one step (no transient `Running`),
    /// which is the intentional design: the in-memory emitter + event
    /// listener drives the live UI, the persisted message is the
    /// post-execution snapshot. Dead-code lint is suppressed to keep the
    /// Rust enum in sync with the TS type — removing the variant would
    /// force a TS type update + frontend conditional removal.
    #[allow(dead_code)]
    Running,
    Done,
    Error,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub args: Value,
    pub status: ToolCallStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_full: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_truncated: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub redactions: Option<Vec<ScrubRedaction>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub started_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<i64>,
}

// ─── Scrub ─────────────────────────────────────────────────────────────────

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ScrubRedaction {
    pub category: String,
    pub count: usize,
}

// ─── Message ────────────────────────────────────────────────────────────────

/// 用户消息附带的图片(2026-10-02 粘贴图片 P1)。**永不序列化**:
/// `#[serde(skip)]` 双向跳过 —— c_*.json 落盘与反序列化都不含图
/// (R6:会话/进程结束即消失;N1:图片不进任何落盘面)。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ImageAttachment {
    pub mime: String,        // image/png | image/jpeg | image/webp | image/gif
    pub data_base64: String, // 纯 base64(不含 data: 前缀)
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Message {
    /// 本机恢复锚点。旧记录缺省None；provider转换层必须显式剥除。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_identity: Option<super::turn_lifecycle::TurnIdentity>,
    pub id: String,
    pub role: Role,
    pub content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,
    /// For `role == Tool`: the `id` of the assistant tool_call this message
    /// is responding to. **Required by the OpenAI-compatible wire protocol**
    /// (DeepSeek rejects with 400 "An assistant message with 'tool_calls'
    /// must be followed by tool messages responding to each 'tool_call_id'"
    /// if any tool response omits it). `None` for User / Assistant / System.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(skip)]
    pub images: Vec<ImageAttachment>,
    pub created_at: i64,
}

/// 用户消息 id 生成(2026-10-04,P2-② [host] 判定收敛):host 自动回合
/// (桌面 `ChatArgs.host_turn` / IM 进程内合成消息)提交的用户消息分配
/// 结构性 `host-` 前缀 id，普通用户消息维持 `m_` 前缀，不凭正文判断来源。
pub fn new_user_message_id(host_turn: bool) -> String {
    if host_turn {
        format!("host-{}", uuid::Uuid::new_v4().simple())
    } else {
        format!("m_{}", uuid::Uuid::new_v4().simple())
    }
}

// ─── ToolDefinition ────────────────────────────────────────────────────────

/// JSON Schema description of a tool's parameters, sent to the LLM.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub parameters: Value, // JSON Schema object
}

// ─── StreamEvent ───────────────────────────────────────────────────────────

/// Events streamed from LLMClient::stream_chat.
/// Each variant corresponds to one logical streaming unit.
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StreamEvent {
    TextDelta {
        message_id: String,
        delta: String,
    },
    ReasoningDelta {
        message_id: String,
        delta: String,
    },
    ToolCall {
        message_id: String,
        tool_call_id: String,
        name: String,
        args: Value,
    },
    Finish {
        message_id: String,
        finish_reason: FinishReason,
        usage: Option<Usage>,
    },
}

// ─── FinishReason ──────────────────────────────────────────────────────────

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FinishReason {
    Stop,
    ToolCalls,
    Length,
    Aborted,
    Error,
}

// ─── Usage ─────────────────────────────────────────────────────────────────

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Usage {
    pub prompt_tokens: Option<u32>,
    pub completion_tokens: Option<u32>,
    pub total_tokens: Option<u32>,
}

// ─── Tests ─────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn message_roundtrip() {
        let msg = Message {
            turn_identity: None,
            id: "m1".into(),
            role: Role::Assistant,
            content: "hello".into(),
            reasoning: Some("thinking...".into()),
            tool_calls: Some(vec![ToolCall {
                id: "tc1".into(),
                name: "run_shell".into(),
                args: json!({"command": "ls"}),
                status: ToolCallStatus::Running,
                output: None,
                output_full: None,
                output_truncated: None,
                redactions: None,
                error: None,
                started_at: 0,
                finished_at: None,
            }]),
            tool_call_id: None,
            images: vec![],
            created_at: 0,
        };
        let s = serde_json::to_string(&msg).unwrap();
        let back: Message = serde_json::from_str(&s).unwrap();
        assert_eq!(back.content, "hello");
        assert_eq!(back.tool_calls.as_ref().unwrap()[0].name, "run_shell");
    }

    #[test]
    fn stream_event_tagged() {
        let ev = StreamEvent::TextDelta {
            message_id: "m1".into(),
            delta: "hi".into(),
        };
        let s = serde_json::to_string(&ev).unwrap();
        assert!(s.contains("\"type\":\"text_delta\""));
        let back: StreamEvent = serde_json::from_str(&s).unwrap();
        match back {
            StreamEvent::TextDelta { delta, .. } => assert_eq!(delta, "hi"),
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn finish_reason_serde() {
        for reason in [
            FinishReason::Stop,
            FinishReason::ToolCalls,
            FinishReason::Length,
            FinishReason::Aborted,
            FinishReason::Error,
        ] {
            let s = serde_json::to_string(&reason).unwrap();
            let back: FinishReason = serde_json::from_str(&s).unwrap();
            assert_eq!(back, reason);
        }
    }

    #[test]
    fn message_images_never_serialize() {
        let msg = Message {
            turn_identity: None,
            id: "m_img".into(),
            role: Role::User,
            content: "看图".into(),
            reasoning: None,
            tool_calls: None,
            tool_call_id: None,
            images: vec![ImageAttachment {
                mime: "image/png".into(),
                data_base64: "QUJD".into(),
            }],
            created_at: 0,
        };
        let s = serde_json::to_string(&msg).unwrap();
        assert!(!s.contains("images"), "图片字段永不落盘:{s}");
        assert!(!s.contains("QUJD"));
        // 反序列化容忍历史遗留的 images 键(若有)并丢弃
        let legacy = r#"{"id":"m1","role":"user","content":"hi","images":[{"mime":"image/png","data_base64":"QUJD"}],"created_at":0}"#;
        let back: Message = serde_json::from_str(legacy).unwrap();
        assert!(back.images.is_empty());
    }

    #[test]
    fn user_message_id_marks_host_turns() {
        let host = new_user_message_id(true);
        let normal = new_user_message_id(false);
        assert!(host.starts_with("host-"), "{host}");
        assert!(normal.starts_with("m_"), "{normal}");
        assert!(host.len() > "host-".len() && normal.len() > "m_".len());
        assert_ne!(host, normal);
    }

    #[test]
    fn tool_definition_roundtrip() {
        let td = ToolDefinition {
            name: "run_shell".into(),
            description: "run a shell command".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "command": {"type": "string"}
                },
                "required": ["command"]
            }),
        };
        let s = serde_json::to_string(&td).unwrap();
        let back: ToolDefinition = serde_json::from_str(&s).unwrap();
        assert_eq!(back.name, "run_shell");
    }
}
