//! 回合边界受控交接摘要（仅用户可见内容 + `ScrubLevel::Strict` + 8 KiB 上限）。
//!
//! 切换运行时或跨 provider 新建会话时，仅把 `Role::User` 与 `Role::Assistant` 的
//! 可见正文经严格脱敏与 UTF-8 字符边界截断后作为交接上下文；系统提示、工具输出、
//! 隐藏 `reasoning`、`tool_calls` 与 `images` 一律剥除。

use crate::llm::scrub::{scrub_text, ScrubLevel, ScrubResult};
use crate::llm::types::Role;
use std::borrow::Cow;

/// 交接摘要的硬 UTF-8 字节上限（8 KiB）。
pub const HANDOFF_SUMMARY_MAX_BYTES: usize = 8192;

/// 经过严格脱敏与长度封顶后的可见交接摘要（`Debug` 脱敏，绝不打印正文）。
#[derive(Clone, PartialEq, Eq)]
pub struct HandoffSummary {
    pub text: String,
    pub message_count: usize,
    pub redactions: usize,
    pub truncated: bool,
}

impl std::fmt::Debug for HandoffSummary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HandoffSummary")
            .field("text", &"<redacted>")
            .field("text_len", &self.text.len())
            .field("message_count", &self.message_count)
            .field("redactions", &self.redactions)
            .field("truncated", &self.truncated)
            .finish()
    }
}

fn count_redactions(result: &ScrubResult) -> usize {
    result.redactions.iter().map(|r| r.count).sum()
}

/// 在 UTF-8 字符边界上保留字符串尾部，确保返回字节长度不超过 `max_bytes`。
fn truncate_utf8_tail(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut start = text.len() - max_bytes;
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

fn scrub_wire_text(trimmed: &str) -> (String, usize) {
    // 第一遍：整段 Strict 脱敏，优先覆盖跨行 PEM 私钥块与全部常规密钥/PII。
    let full = scrub_text(trimmed, ScrubLevel::Strict);
    let mut total_redactions = count_redactions(&full);

    // 第二遍：针对带 `User: ` / `Assistant: ` 前缀的逐行正文补扫一次，
    // 防止角色前缀破坏 `ENV_VAR_SECRET_RE` 的行首 `^` 锚定。
    let mut rebuilt = Vec::new();
    let mut changed = false;
    for line in full.text.split('\n') {
        let prefixed = line
            .strip_prefix("User: ")
            .map(|body| ("User: ", body))
            .or_else(|| {
                line.strip_prefix("Assistant: ")
                    .map(|body| ("Assistant: ", body))
            });
        if let Some((prefix, body)) = prefixed {
            let line_scrub = scrub_text(body, ScrubLevel::Strict);
            let line_redactions = count_redactions(&line_scrub);
            if line_redactions > 0 {
                total_redactions += line_redactions;
                changed = true;
                rebuilt.push(format!("{prefix}{}", line_scrub.text));
                continue;
            }
        }
        rebuilt.push(line.to_string());
    }

    if changed {
        (rebuilt.join("\n"), total_redactions)
    } else {
        (full.text, total_redactions)
    }
}

/// 从会话历史构建受控交接摘要：仅保留非空可见 `User` / `Assistant` 文本，
/// 优先保留最近轮次并强制经过 `ScrubLevel::Strict` 脱敏与 8 KiB UTF-8 边界封顶。
pub fn build_guarded_handoff_summary<'a>(
    messages: impl DoubleEndedIterator<Item = (&'a Role, &'a str)>,
) -> Option<HandoffSummary> {
    let mut kept_rev: Vec<String> = Vec::new();
    let mut used_bytes: usize = 0;
    let mut total_redactions: usize = 0;
    let mut truncated = false;

    for (role, content) in messages.rev() {
        let prefix = match role {
            Role::User => "User: ",
            Role::Assistant => "Assistant: ",
            Role::System | Role::Tool => continue,
        };

        // 桌面渲染也会移除助手正文中漏网的内联 reasoning 块。
        let visible = if *role == Role::Assistant && content.contains("<think>") {
            Cow::Owned(crate::llm::think_strip::strip_think_blocks(content))
        } else {
            Cow::Borrowed(content)
        };
        let trimmed = visible.trim();
        if trimmed.is_empty() {
            continue;
        }

        // 先对原始可见正文执行 Strict 脱敏，再拼角色标签，确保行首环境变量类密钥完整命中。
        let scrubbed = scrub_text(trimmed, ScrubLevel::Strict);
        let entry_redactions = count_redactions(&scrubbed);
        let body = scrubbed.text.trim();
        if body.is_empty() {
            continue;
        }

        let formatted = format!("{prefix}{body}");
        let sep = usize::from(!kept_rev.is_empty());
        let entry_len = formatted.len();
        if used_bytes + sep + entry_len <= HANDOFF_SUMMARY_MAX_BYTES {
            used_bytes += sep + entry_len;
            kept_rev.push(formatted);
            total_redactions += entry_redactions;
        } else if kept_rev.is_empty() {
            // 单条最新可见消息自身超过 8 KiB：保留角色前缀 + UTF-8 字符边界安全尾部。
            let body_budget = HANDOFF_SUMMARY_MAX_BYTES.saturating_sub(prefix.len());
            let tail = truncate_utf8_tail(body, body_budget).trim_start();
            kept_rev.push(format!("{prefix}{tail}"));
            total_redactions += entry_redactions;
            truncated = true;
            break;
        } else {
            // 仅保留连续的最近轮次后缀，不跳过超长轮次拼接更早的过期上下文。
            truncated = true;
            break;
        }
    }

    if kept_rev.is_empty() {
        return None;
    }

    let message_count = kept_rev.len();
    kept_rev.reverse();
    let joined = kept_rev.join("\n");

    // 纵深防御：拼接后再执行一次整段 Strict 脱敏，防止跨轮次边界拼接残留敏感片段。
    let final_scrub = scrub_text(&joined, ScrubLevel::Strict);
    total_redactions += count_redactions(&final_scrub);

    let mut text = final_scrub.text;
    if text.len() > HANDOFF_SUMMARY_MAX_BYTES {
        text = truncate_utf8_tail(&text, HANDOFF_SUMMARY_MAX_BYTES)
            .trim()
            .to_string();
        truncated = true;
    }

    if text.trim().is_empty() {
        return None;
    }

    Some(HandoffSummary {
        text,
        message_count,
        redactions: total_redactions,
        truncated,
    })
}

/// 对入站 wire 的 `handoff_summary` 字符串执行服务端纵深防御：
/// 始终重新运行 `ScrubLevel::Strict` 脱敏并截断至 `HANDOFF_SUMMARY_MAX_BYTES`，
/// 脱敏后为空或仅含空白时返回 `None`。
pub fn guard_handoff_summary_text(raw: &str) -> Option<HandoffSummary> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    let (scrubbed_text, redactions) = scrub_wire_text(trimmed);
    let scrubbed_trimmed = scrubbed_text.trim();
    if scrubbed_trimmed.is_empty() {
        return None;
    }

    let (text, truncated) = if scrubbed_trimmed.len() > HANDOFF_SUMMARY_MAX_BYTES {
        (
            truncate_utf8_tail(scrubbed_trimmed, HANDOFF_SUMMARY_MAX_BYTES)
                .trim()
                .to_string(),
            true,
        )
    } else {
        (scrubbed_trimmed.to_string(), false)
    };

    if text.is_empty() {
        return None;
    }

    let message_count = text.lines().filter(|line| !line.trim().is_empty()).count();

    Some(HandoffSummary {
        text,
        message_count,
        redactions,
        truncated,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::types::{ImageAttachment, Message, ToolCall, ToolCallStatus};
    use serde_json::json;

    fn make_message(role: Role, content: &str) -> Message {
        Message {
            turn_identity: None,
            id: "m_test".to_string(),
            role,
            content: content.to_string(),
            reasoning: None,
            tool_calls: None,
            tool_call_id: None,
            images: Vec::new(),
            created_at: 0,
        }
    }

    fn summarize(messages: &[Message]) -> Option<HandoffSummary> {
        build_guarded_handoff_summary(messages.iter().map(|m| (&m.role, m.content.as_str())))
    }

    #[test]
    fn handoff_summary_strips_reasoning_tool_outputs_and_scrubs_secrets_with_8kib_cap() {
        let secret_key = "sk-proj-AAAABBBBCCCCDDDDEEEEFFFF11112222";
        let secret_email = "alice.secret@example.com";
        let env_secret = "DB_PASSWORD=topsecretvalue999";

        let mut user_msg = make_message(
            Role::User,
            &format!("请帮我排查配置，旧 key 是 {secret_key}\n{env_secret}"),
        );
        user_msg.images.push(ImageAttachment {
            mime: "image/png".to_string(),
            data_base64: "IMAGE_BASE64_SHOULD_NOT_APPEAR".to_string(),
        });

        let mut assistant_msg = make_message(
            Role::Assistant,
            &format!("已记录问题，并检查联系人 {secret_email}。"),
        );
        assistant_msg.reasoning = Some("HIDDEN_REASONING_CHAIN_DO_NOT_LEAK".to_string());
        assistant_msg.tool_calls = Some(vec![ToolCall {
            id: "tc_1".to_string(),
            name: "run_shell".to_string(),
            args: json!({"command": "cat /etc/hosts"}),
            status: ToolCallStatus::Done,
            output: Some("TOOL_CALL_OUTPUT_DO_NOT_LEAK".to_string()),
            output_full: Some("TOOL_CALL_FULL_OUTPUT_DO_NOT_LEAK".to_string()),
            output_truncated: Some(false),
            redactions: None,
            error: None,
            started_at: 1,
            finished_at: Some(2),
        }]);

        let mut tool_msg = make_message(Role::Tool, "RAW_ROLE_TOOL_OUTPUT_DO_NOT_LEAK");
        tool_msg.tool_call_id = Some("tc_1".to_string());

        let system_msg = make_message(Role::System, "SYSTEM_PROMPT_DO_NOT_LEAK");

        // 仅含 reasoning / 空白内容的助手消息也必须被跳过。
        let mut whitespace_assistant = make_message(Role::Assistant, "   \n\t  ");
        whitespace_assistant.reasoning = Some("EMPTY_CONTENT_REASONING_LEAK".to_string());

        let messages = vec![
            system_msg,
            user_msg,
            assistant_msg,
            tool_msg,
            whitespace_assistant,
        ];

        let summary = summarize(&messages).expect("should produce summary");
        assert!(summary.text.len() <= HANDOFF_SUMMARY_MAX_BYTES);
        assert_eq!(summary.message_count, 2);
        assert!(summary.redactions >= 3, "redactions={}", summary.redactions);
        assert!(!summary.truncated);

        assert!(!summary.text.contains("SYSTEM_PROMPT_DO_NOT_LEAK"));
        assert!(!summary.text.contains("HIDDEN_REASONING_CHAIN_DO_NOT_LEAK"));
        assert!(!summary.text.contains("EMPTY_CONTENT_REASONING_LEAK"));
        assert!(!summary.text.contains("TOOL_CALL_OUTPUT_DO_NOT_LEAK"));
        assert!(!summary.text.contains("TOOL_CALL_FULL_OUTPUT_DO_NOT_LEAK"));
        assert!(!summary.text.contains("RAW_ROLE_TOOL_OUTPUT_DO_NOT_LEAK"));
        assert!(!summary.text.contains("IMAGE_BASE64_SHOULD_NOT_APPEAR"));
        assert!(!summary.text.contains(secret_key));
        assert!(!summary.text.contains(secret_email));
        assert!(!summary.text.contains("topsecretvalue999"));
        assert!(summary.text.contains("User: "));
        assert!(summary.text.contains("Assistant: "));
        assert!(summary.text.find("User: ").unwrap() < summary.text.find("Assistant: ").unwrap());
    }

    #[test]
    fn handoff_summary_handles_multibyte_utf8_truncation_and_keeps_recent_turns() {
        // 场景 A：多轮总长超过 8 KiB（含 3 字节中文与 4 字节 emoji），优先保留最近轮次。
        let mut messages = Vec::new();
        messages.push(make_message(
            Role::User,
            &format!("OLD_STALE_TURN_MARKER {}", "中".repeat(2000)),
        ));
        messages.push(make_message(
            Role::Assistant,
            &format!("MIDDLE_TURN_MARKER {}", "🦀".repeat(1200)),
        ));
        messages.push(make_message(Role::User, "RECENT_USER_TURN_MARKER 你好世界"));
        messages.push(make_message(
            Role::Assistant,
            "RECENT_ASSISTANT_TURN_MARKER 🦀完成",
        ));

        let summary = summarize(&messages).expect("should keep recent turns");
        assert!(summary.truncated);
        assert!(summary.text.len() <= HANDOFF_SUMMARY_MAX_BYTES);
        assert!(!summary.text.contains("OLD_STALE_TURN_MARKER"));
        assert!(summary.text.contains("RECENT_USER_TURN_MARKER 你好世界"));
        assert!(summary.text.contains("RECENT_ASSISTANT_TURN_MARKER 🦀完成"));
        assert_eq!(summary.message_count, 3);
        assert!(
            summary.text.find("MIDDLE_TURN_MARKER").unwrap()
                < summary.text.find("RECENT_USER_TURN_MARKER").unwrap()
        );
        assert!(
            summary.text.find("RECENT_USER_TURN_MARKER").unwrap()
                < summary.text.find("RECENT_ASSISTANT_TURN_MARKER").unwrap()
        );

        // 场景 B：单条最新消息自身超过 8 KiB（含多字节中文与 emoji），
        // 必须在 UTF-8 字符边界安全截断且保留尾部最新上下文。
        let huge_single = format!("EARLY_PREFIX {} LATEST_TAIL_🦀", "汉".repeat(3200));
        let single_summary = summarize(&[make_message(Role::User, &huge_single)])
            .expect("oversized single turn should still produce summary");
        assert!(single_summary.truncated);
        assert_eq!(single_summary.message_count, 1);
        assert!(single_summary.text.len() <= HANDOFF_SUMMARY_MAX_BYTES);
        assert!(single_summary.text.starts_with("User: "));
        assert!(single_summary.text.contains("LATEST_TAIL_🦀"));
        assert!(!single_summary.text.contains("EARLY_PREFIX"));
    }

    #[test]
    fn guard_handoff_summary_text_rescrubs_and_caps_empty_to_none() {
        assert_eq!(guard_handoff_summary_text(""), None);
        assert_eq!(guard_handoff_summary_text("   \n\t\r  "), None);

        let raw_secret = "sk-proj-ZZZZYYYYXXXXWWWWVVVVUUUU99998888";
        let raw_text = format!(
            "User: 带有明文密钥 {raw_secret} 和邮箱 bob@example.com\nUser: API_SECRET=hidden_pw_12345"
        );
        let guarded = guard_handoff_summary_text(&raw_text).expect("should return guarded summary");
        assert!(!guarded.truncated);
        assert!(guarded.text.len() <= HANDOFF_SUMMARY_MAX_BYTES);
        assert!(guarded.redactions >= 3, "redactions={}", guarded.redactions);
        assert!(!guarded.text.contains(raw_secret));
        assert!(!guarded.text.contains("bob@example.com"));
        assert!(!guarded.text.contains("hidden_pw_12345"));

        // 超长 wire 文本（含多字节字符与头部密钥）重新脱敏并截断到 <= 8 KiB。
        let huge_wire = format!(
            "User: {raw_secret} {}\nAssistant: WIRE_TAIL_MARKER_🦀",
            "测".repeat(3500)
        );
        let capped = guard_handoff_summary_text(&huge_wire).expect("should cap oversized wire");
        assert!(capped.truncated);
        assert!(capped.text.len() <= HANDOFF_SUMMARY_MAX_BYTES);
        assert!(capped.redactions >= 1);
        assert!(!capped.text.contains(raw_secret));
        assert!(capped.text.contains("WIRE_TAIL_MARKER_🦀"));
    }

    #[test]
    fn build_handoff_summary_returns_none_when_no_visible_messages() {
        assert_eq!(summarize(&[]), None);
        let non_visible = vec![
            make_message(Role::System, "system only"),
            make_message(Role::Tool, "tool only"),
            make_message(Role::User, "   \n "),
            make_message(Role::Assistant, "\t"),
        ];
        assert_eq!(summarize(&non_visible), None);
    }

    #[test]
    fn handoff_removes_inline_hidden_assistant_reasoning() {
        let visible = [
            make_message(Role::User, "用户写的 <think>标签</think>"),
            make_message(
                Role::Assistant,
                "可见<think>隐藏解释</think>正文<think>未闭合思考",
            ),
        ];
        let summary = summarize(&visible).unwrap();
        assert_eq!(
            summary.text,
            "User: 用户写的 <think>标签</think>\nAssistant: 可见正文"
        );
    }

    #[test]
    fn handoff_summary_debug_redacts_text() {
        let summary = HandoffSummary {
            text: "SENSITIVE_HANDOFF_BODY_DO_NOT_PRINT".to_string(),
            message_count: 2,
            redactions: 1,
            truncated: false,
        };
        let dbg = format!("{summary:?}");
        assert!(!dbg.contains("SENSITIVE_HANDOFF_BODY_DO_NOT_PRINT"));
        assert!(dbg.contains("<redacted>"));
        assert!(dbg.contains("text_len"));
    }
}
