//! User input guard — scrub secrets, truncate to USER_INPUT_MAX_BYTES.
//!
//! Mirrors the JS `userInputGuard.ts` (see spec
//! `2026-06-18-user-input-truncation-and-scrub-design.md`):
//! 1. scrub secret spans (full registry, Strict level)
//! 2. truncate to USER_INPUT_MAX_BYTES at a UTF-8 boundary (with room
//!    for the trailing `…`)
//! 3. return both the guarded text and the original raw byte count
//!    (so the UI badge can say "原 5.0 KiB" even if scrub shrank the string)
//!
//! v3.0.7 安全审计(CLI 弱 guard 修复):本模块此前自带一套只覆盖
//! 「PEM 块 + 裸 sk- key」两类的本地弱 scrub(`ghp_` token、AWS key、
//! 未闭合 PEM 等一律原样通过,且有钉死该行为的测试),而 REPL 会把
//! 弱 guard 后的文本落 readline history(`~/.kaya/` 明文落盘)。
//! 现改为薄壳:直接委托
//! `kaya_core::llm::user_input_guard::apply_user_input_guard`
//! (全量 registry,**Strict 档**)—— 与桌面 `llm_chat` 输入侧口径
//! 一致(输入侧 threat model,与用户可选的输出 scrub 档位无关)。
//! 未闭合 PEM 由 scrub.rs 的 `scrub_truncated_pem` 在全量管线内兜底,
//! 本路径自动覆盖。

use kaya_core::llm::scrub::ScrubLevel;
use kaya_core::llm::types::ScrubRedaction;

pub const USER_INPUT_MAX_BYTES: usize = kaya_core::llm::user_input_guard::USER_INPUT_MAX_BYTES; // 32768

#[derive(Debug, Clone)]
pub struct GuardOutput {
    pub text: String,
    pub original_bytes: usize,
    /// 按类别聚合的脱敏计数(全量 scrub 的输出形状;不再携带逐 span
    /// 的 start/end —— 调用方只用计数渲染提示)。
    pub redactions: Vec<ScrubRedaction>,
    pub truncated: bool,
}

impl GuardOutput {
    /// 脱敏条数合计(跨类别求和),供 REPL / run 的提示文案使用。
    pub fn redaction_count(&self) -> usize {
        self.redactions.iter().map(|r| r.count).sum()
    }
}

/// 用户输入一律 Strict 档(对齐桌面 `llm_chat`,见
/// `src-tauri/src/llm_commands.rs`:「输入侧 threat model,与用户可选
/// 的输出 scrub 档位无关」)。CLI config 的 `llm.scrub_level` 只影响
/// 工具输出侧,不再能降级用户输入。
pub fn guard(input: &str) -> GuardOutput {
    let guarded =
        kaya_core::llm::user_input_guard::apply_user_input_guard(input, ScrubLevel::Strict);
    GuardOutput {
        text: guarded.text,
        original_bytes: guarded.original_bytes,
        redactions: guarded.redactions,
        truncated: guarded.was_truncated,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_keeps_valid_utf8() {
        // Each `é` is 2 bytes in UTF-8. The full guard truncates at a
        // char boundary and never splits a multi-byte sequence.
        let s = "é".repeat(20000);
        let out = guard(&s);
        assert!(out.truncated);
        assert!(out.text.len() <= USER_INPUT_MAX_BYTES);
        assert!(out.text.chars().all(|c| c == 'é'));
    }

    /// v3.0.7 语义反转(原 `scrub_subset_pins_covered_patterns`):CLI
    /// 输入 guard 不再是「PEM + sk- 两类」的弱子集,而是全量 registry
    /// 的 Strict 档。GitHub token 等此前被钉死「原样通过」的形态现在
    /// 必须被 redact —— 弱 guard 文本会落 readline history 明文。
    #[test]
    fn full_registry_strict_covers_github_token_and_sk_key() {
        let pem = "-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAK...\n-----END RSA PRIVATE KEY-----";
        let out = guard(pem);
        assert_eq!(out.text, "[REDACTED:private-key]");

        let api = "key is sk-abcdefghijklmnopqrstuvwxyz123456";
        let out = guard(api);
        assert!(out.text.contains("[REDACTED:"), "got: {}", out.text);
        assert!(!out.text.contains("sk-abcdefghijklmnopqrstuvwxyz"));

        // 反转点:ghp_ 此前原样通过(弱 guard 只认 sk-),现在必须 redact。
        let github_token = "ghp_abcdefghijklmnopqrstuvwxyz0123456789";
        let out = guard(github_token);
        assert!(
            !out.text.contains("ghp_abcdefghijkl"),
            "github token must be redacted by the full-registry guard: {}",
            out.text
        );
        assert!(!out.redactions.is_empty());
    }

    /// 未闭合 PEM(截断/粘贴一半的私钥)由 scrub.rs 的
    /// `scrub_truncated_pem` 兜底 —— 复用全量 guard 后本路径自动覆盖。
    #[test]
    fn truncated_pem_without_end_marker_is_redacted() {
        let input = "-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAKCaq";
        let out = guard(input);
        assert!(
            !out.text.contains("MIIEow"),
            "truncated PEM body must not survive: {}",
            out.text
        );
    }
}
