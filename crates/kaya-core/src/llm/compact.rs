//! /compact 会话压缩(2026-10-02):用户主动把当前会话的 LLM 上下文压缩为
//! 一份摘要,替代完整历史。本模块是纯函数核心:压缩提示词(zh/en)、
//! 摘要请求 payload 构造(只含 user/assistant 行,超预算从头部丢整行保尾)、
//! 摘要入库消息构造。历史替换在 `conversation.rs::apply_compaction`
//! (持有 store 锁与 persist 通道),命令壳在 src-tauri/compact_tauri.rs。

use crate::llm::locale::Locale;
use crate::llm::types::{Message, Role};

pub(crate) const SUMMARY_ID_PREFIX: &str = "m_compact_";

/// 压缩提示词(中文):输出即摘要正文(要点列表),不要前言/解释。
/// 与 EXTRACT_PROMPT 同一纪律:显式禁止记录凭据内容。
pub const COMPACT_PROMPT_ZH: &str = "你是会话压缩器。把给定的对话记录([user]/[assistant] 行)压缩为一份结构化摘要——它是后续对话能看到的唯一历史。\n\
必须覆盖:用户目标、已做的决定与结论、当前进展/状态、未完成事项、关键事实(路径、配置、约定、实体名)。\n\
用要点列表直接输出摘要正文,不要前言、解释或代码围栏;不超过 1500 字。\n\
不记录任何密钥、密码、令牌、证书等凭据内容。";

/// 压缩提示词(英文),与 `COMPACT_PROMPT_ZH` 同构。
pub const COMPACT_PROMPT_EN: &str = "You are a conversation compactor. Compress the given transcript ([user]/[assistant] lines) into a structured summary — it will be the ONLY history visible to future turns.\n\
Must cover: the user's goals, decisions and conclusions made, current progress/status, unfinished items, key facts (paths, configs, conventions, entity names).\n\
Output the summary body directly as a bullet list, with no preamble, explanation, or code fences; at most 1500 words.\n\
Never record secrets, passwords, tokens, or certificates.";

/// 摘要请求 payload 的字节上限:96KiB ≈ 3 万汉字,远在全部内置/BYOK 模型
/// 上下文窗口内(与 conversation.rs COMPACTION_BUDGET_BYTES 同量级)。
pub const COMPACT_MAX_INPUT_BYTES: usize = 96 * 1024;

/// 摘要输出累计字节上限(防模型异常输出无限累积;32KiB 对 ≤1500 字的摘要
/// 留有巨大余量)。
pub const COMPACT_MAX_OUTPUT_BYTES: usize = 32 * 1024;

/// 单条消息的压缩行:`[user]\n内容` / `[assistant]\n内容`。
/// 不在摘要请求中包含系统提示或工具消息。
fn compact_row(m: &Message) -> Option<String> {
    let tag = match m.role {
        Role::User => "[user]",
        Role::Assistant => "[assistant]",
        _ => return None,
    };
    Some(format!("{tag}\n{}", m.content))
}

/// 会话消息 → 摘要请求的 user payload:只保留 user/assistant 行,
/// 按序拼接，超过 `COMPACT_MAX_INPUT_BYTES` 时从头部丢整行，保留最近上下文。
/// 无 user/assistant 消息时返回空串(命令层据此拒绝压缩)。
pub fn build_compact_payload(messages: &[Message]) -> String {
    let rows: Vec<String> = messages.iter().filter_map(compact_row).collect();
    let mut kept: Vec<String> = Vec::new();
    let mut budget = COMPACT_MAX_INPUT_BYTES;
    // 从尾往前装预算,再翻回时间升序:超限丢旧不丢新。
    for row in rows.iter().rev() {
        // 分隔符 "\n\n" 每行一份;首行多算 2 字节无碍(软上限)。
        let cost = row.len() + 2;
        if cost > budget && !kept.is_empty() {
            break;
        }
        budget = budget.saturating_sub(cost);
        kept.push(row.clone());
    }
    kept.reverse();
    kept.join("\n\n")
}

/// 摘要入库消息:role User(与主流 /compact 实现同形态 —— 模型把它当
/// 「用户给的前情提要」)。zh/en 框架文案标记压缩来源。id 前缀
/// `m_compact_` 明确区分摘要和 host 合成消息。
pub fn summary_message(summary: &str, locale: Locale) -> Message {
    let framed = match locale {
        Locale::En => format!(
            "[Context compacted via /compact] The earlier conversation was compressed into the summary below; continue based on it:\n\n{summary}"
        ),
        Locale::ZhCn => format!(
            "【上下文已压缩 /compact】此前对话压缩为以下摘要,后续对话基于摘要继续:\n\n{summary}"
        ),
    };
    Message {
        turn_identity: None,
        images: vec![],
        id: format!("{SUMMARY_ID_PREFIX}{}", uuid::Uuid::new_v4().simple()),
        role: Role::User,
        content: framed,
        reasoning: None,
        tool_calls: None,
        tool_call_id: None,
        created_at: chrono::Utc::now().timestamp_millis(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(id: &str, role: Role, content: &str) -> Message {
        Message {
            turn_identity: None,
            images: vec![],
            id: id.to_string(),
            role,
            content: content.to_string(),
            reasoning: None,
            tool_calls: None,
            tool_call_id: None,
            created_at: 0,
        }
    }

    #[test]
    fn payload_keeps_user_and_assistant_only_in_order() {
        let msgs = vec![
            msg("s0", Role::System, "sys"),
            msg("u1", Role::User, "问题一"),
            msg("t1", Role::Tool, "tool output"),
            msg("a1", Role::Assistant, "回答一"),
            msg("u2", Role::User, "问题二"),
        ];
        let payload = build_compact_payload(&msgs);
        assert!(!payload.contains("sys"));
        assert!(!payload.contains("tool output"));
        let u1 = payload.find("问题一").unwrap();
        let a1 = payload.find("回答一").unwrap();
        let u2 = payload.find("问题二").unwrap();
        assert!(u1 < a1 && a1 < u2, "必须保持时间升序: {payload}");
        assert!(payload.starts_with("[user]"));
    }

    #[test]
    fn payload_empty_when_no_user_or_assistant() {
        let msgs = vec![msg("s0", Role::System, "sys"), msg("t1", Role::Tool, "out")];
        assert_eq!(build_compact_payload(&msgs), "");
    }

    #[test]
    fn payload_over_budget_drops_oldest_rows() {
        // 每行约 1KB,200 行 ≈ 200KB > 96KiB → 从头部丢,尾部(最新)必留。
        let big = "字".repeat(330); // ≈ 1KB/行
        let msgs: Vec<Message> = (0..200)
            .map(|i| msg(&format!("u{i}"), Role::User, &format!("{big}{i}")))
            .collect();
        let payload = build_compact_payload(&msgs);
        assert!(payload.len() <= COMPACT_MAX_INPUT_BYTES + 2048);
        assert!(
            payload.contains("199"),
            "最新一行必须保留,尾部:…{}",
            &payload[payload.len().saturating_sub(40)..]
        );
        // 丢的是头部:msg 0 的内容是 big+"0",只有它的行尾是「字0\n」。
        assert!(!payload.contains(&format!("{big}0\n")), "最旧行应被丢弃");
        assert!(payload.starts_with("[user]\n"));
    }

    #[test]
    fn summary_message_frames_by_locale() {
        let zh = summary_message("要点甲", Locale::ZhCn);
        assert_eq!(zh.role, Role::User);
        assert!(zh.content.starts_with("【上下文已压缩 /compact】"));
        assert!(zh.content.contains("要点甲"));
        let en = summary_message("point A", Locale::En);
        assert!(en.content.starts_with("[Context compacted via /compact]"));
        assert!(en.content.contains("point A"));
        // 摘要不使用 host 前缀或 host 显示样式。
        assert!(!en.content.starts_with("[host]"));
        assert!(!zh.id.starts_with("interaction-host-"));
        assert!(!zh.id.starts_with("host-"));
    }
}
