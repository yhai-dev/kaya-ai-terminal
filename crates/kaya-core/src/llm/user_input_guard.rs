// crates/kaya-core/src/llm/user_input_guard.rs
//
// Round-14 backend defense for the user-input scrub+truncate pipeline.
//
// The frontend (`src/lib/userInputGuard.ts`) runs the same pipeline at
// `runAgent` entry: scrub secrets → truncate to 32768 UTF-8 bytes
// (v1.2.3: 4096 → 65536 → 32768). But
// the Rust `llm_chat` Tauri command (and the CLI's `chat_driver::run_one_turn`)
// had no equivalent — a direct `invoke("llm_chat", { user_text: "..." })`
// from devtools (or any future extension / RPC consumer / test harness)
// bypassed the JS guard and persisted raw user_text into:
//   - the conversation JSON file at
//     `~/.kaya/conversations/c_<id>.json`
//   - the LLM context sent to the provider on every subsequent turn
//   - the debug capture `turn-N.json` written by Rust
//
// Defense-in-depth: re-run the same pipeline on the backend so any
// caller — JS client, devtools, future extension, raw IPC — gets the
// same scrub+truncate treatment. The frontend still runs the same
// pipeline first (it's the only path that can render the redaction
// badge / truncation notice to the user); the backend guard is the
// backstop.

use crate::llm::scrub::{scrub_text, ScrubLevel};
use crate::llm::types::ScrubRedaction;

/// 32 KiB hard cap on user input to the LLM (v1.2.3: 4096 → 65536 →
/// 32768). Matches the frontend `USER_INPUT_MAX_BYTES` constant
/// — keep them in lockstep.
pub const USER_INPUT_MAX_BYTES: usize = 32768;

#[derive(Debug, Clone)]
pub struct GuardedUserInput {
    pub text: String,
    pub was_truncated: bool,
    pub final_bytes: usize,
    pub post_scrub_bytes: usize,
    /// **Raw** input byte count (pre-scrub, pre-truncate). The
    /// "原 N KiB" notice the user sees should reflect this, not
    /// `post_scrub_bytes` (a PEM body shrinks dramatically after
    /// scrub — using post-scrub would lie to the user about how
    /// much they pasted).
    pub original_bytes: usize,
    pub truncation_notice: Option<String>,
    pub redactions: Vec<ScrubRedaction>,
}

/// Apply the same scrub+truncate pipeline as
/// `src/lib/userInputGuard.ts::applyUserInputGuard`. Returns the
/// guarded text plus the metadata the frontend needs to render the
/// truncation notice and the redaction badge.
///
/// Order matters and matches the frontend:
///   1. `original_bytes = text.len()` — pre-scrub, raw UTF-8 bytes.
///   2. Scrub FIRST (`scrub_text`) so a truncate can never land in
///      the middle of a secret.
///   3. Truncate to `USER_INPUT_MAX_BYTES` UTF-8 bytes. Code-point
///      aware so emoji / surrogate pairs stay intact.
pub fn apply_user_input_guard(text: &str, level: ScrubLevel) -> GuardedUserInput {
    let original_bytes = text.len();

    // Step 1: scrub. Redacted text replaces secret spans with
    // `[REDACTED:<category>]` placeholders. Placeholders are
    // shorter than secrets, so post-scrub bytes ≤ original bytes.
    let scrubbed = scrub_text(text, level);
    let post_scrub_bytes = scrubbed.text.len();

    // Step 2: truncate (no-op if already under cap). Code-point
    // aware — emoji (surrogate pairs in UTF-16 / multi-byte UTF-8
    // sequences) must not be split. `truncate_to_utf8_bytes` walks
    // `char_indices()` so we slice on a char boundary, not a raw
    // byte boundary.
    let truncated = truncate_to_utf8_bytes(&scrubbed.text, USER_INPUT_MAX_BYTES);

    let truncation_notice = if truncated.was_truncated {
        let formatted_orig = format_ki_b(original_bytes);
        let formatted_final = format_ki_b(truncated.final_bytes);
        let diff = format_ki_b(original_bytes - truncated.final_bytes);
        Some(format!(
            "已截断: 原 {formatted_orig} → {formatted_final} (超出 {diff})"
        ))
    } else {
        None
    };

    GuardedUserInput {
        text: truncated.text,
        was_truncated: truncated.was_truncated,
        final_bytes: truncated.final_bytes,
        post_scrub_bytes,
        original_bytes,
        truncation_notice,
        redactions: scrubbed.redactions,
    }
}

#[derive(Debug, Clone)]
struct TruncateResult {
    text: String,
    was_truncated: bool,
    final_bytes: usize,
}

/// Truncate `text` to at most `max_bytes` UTF-8 bytes. Walks
/// `char_indices()` so the cut lands on a character boundary
/// (never splits a surrogate pair / multi-byte UTF-8 sequence).
///
/// Binary-search is unnecessary here — `text.len()` is at most
/// `USER_INPUT_MAX_BYTES = 32768`, a linear `char_indices` walk is
/// ~µs and the alloc cost is one final `String::truncate` on the
/// matched byte index. Mirrors the frontend's `truncateToUtf8Bytes`
/// semantics but simpler — the frontend used binary-search because
/// JS strings are UTF-16 code units and the cost model is different.
fn truncate_to_utf8_bytes(text: &str, max_bytes: usize) -> TruncateResult {
    let original_bytes = text.len();
    if original_bytes <= max_bytes {
        return TruncateResult {
            text: text.to_string(),
            was_truncated: false,
            final_bytes: original_bytes,
        };
    }

    // Walk chars until cumulative byte length exceeds max_bytes.
    // `char_indices` yields (byte_offset, char) — `text.len()` of
    // the prefix up to (but not including) the byte at the
    // returned offset is exactly the cumulative byte length.
    let mut last_valid_byte = 0usize;
    for (byte_idx, _) in text.char_indices() {
        if byte_idx > max_bytes {
            break;
        }
        last_valid_byte = byte_idx;
    }

    let truncated_text = text[..last_valid_byte].to_string();
    let final_bytes = truncated_text.len();
    TruncateResult {
        text: truncated_text,
        was_truncated: true,
        final_bytes,
    }
}

fn format_ki_b(bytes: usize) -> String {
    let kb = bytes as f64 / 1024.0;
    format!("{kb:.1} KiB")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::scrub::ScrubLevel;

    #[test]
    fn short_input_passes_through_unchanged() {
        let g = apply_user_input_guard("hello world", ScrubLevel::Strict);
        assert_eq!(g.text, "hello world");
        assert!(!g.was_truncated);
        assert!(g.redactions.is_empty());
        assert_eq!(g.original_bytes, 11);
        assert_eq!(g.final_bytes, 11);
    }

    /// Round-14 fix: a direct IPC call with a PEM private key must
    /// be redacted BEFORE reaching the conversation store, the LLM
    /// context, and the debug JSONL. Mirrors the round-7
    /// full-PEM-block regression test in `scrub.rs` but at the
    /// user-input entry point instead of the run_shell output scrub.
    ///
    /// Round-16: placeholder format unified to `[REDACTED:<category>]`
    /// matching the TS scrubber. Pre-round-16 the Rust format was
    /// `[<category>]` (e.g. `[ssh_key]`); round-14's backend
    /// user-input guard exposed the format divergence between
    /// run_shell output (Rust `[<category>]`) and user-input (TS
    /// `[REDACTED:<category>]`). After round-16, both surfaces
    /// produce `[REDACTED:<category>]` so the conversation JSON +
    /// debug JSONL match what the user sees in the UI.
    #[test]
    fn pem_private_key_redacted_at_user_input() {
        let key = "-----BEGIN RSA PRIVATE KEY-----\nMIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEAxxx\n-----END RSA PRIVATE KEY-----";
        let g = apply_user_input_guard(key, ScrubLevel::Strict);
        // PEM block must NOT survive (round-7 whole-block match
        // includes BEGIN + body + END as one unit).
        assert!(
            !g.text.contains("BEGIN RSA PRIVATE KEY"),
            "PEM begin marker should be redacted; got: {}",
            g.text
        );
        assert!(
            !g.text
                .contains("MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEAxxx"),
            "PEM body should be redacted; got: {}",
            g.text
        );
        assert!(
            g.text.contains("[REDACTED:private-key]"),
            "placeholder should use round-19 [REDACTED:<category>] format (kebab-case, matches TS scrubber); got: {}",
            g.text
        );
        assert!(!g.redactions.is_empty());
    }

    /// v1.2.3 cap raise tripwire: input BETWEEN the old 4 KiB cap and
    /// the new 32 KiB cap (v1.2.3: 4096 → 65536 → 32768) must NOT be
    /// truncated. Locks the raised cap so a future PR that silently
    /// reverts it (e.g. back to 4096) can't slip past: the old cap
    /// would truncate → was_truncated=true → assertion fails.
    ///
    /// Note: don't use `"x".repeat(...)` — long runs of the same
    /// ASCII char trigger the high-entropy pattern in `scrub_text`
    /// and get replaced with `[high_entropy_token]`, which would
    /// shrink the input below the cap before truncate ever runs.
    /// Use natural-language text instead.
    #[test]
    fn input_between_old_and_new_cap_is_not_truncated() {
        // 5000 bytes — fits in the new 32 KiB cap, exceeds the old 4 KiB cap.
        let big = "the quick brown fox jumps over the lazy dog. ".repeat(111);
        assert_eq!(big.len(), 4995);
        assert!(
            big.len() > 4096,
            "fixture must exceed the pre-v1.2.3 4096 cap for TDD tripwire"
        );
        assert!(
            big.len() < USER_INPUT_MAX_BYTES,
            "fixture must fit in the v1.2.3 32768 cap; fixture={} cap={}",
            big.len(),
            USER_INPUT_MAX_BYTES
        );
        let g = apply_user_input_guard(&big, ScrubLevel::Strict);
        assert!(
            !g.was_truncated,
            "input ({} bytes) ≤ 32768 should NOT be truncated; final={}",
            g.original_bytes, g.final_bytes
        );
        assert_eq!(g.original_bytes, big.len());
        assert!(g.truncation_notice.is_none());
    }

    /// Round-14 fix: emoji must NOT be split by truncation. UTF-8
    /// encodes emoji as 4 bytes; cutting at a raw byte offset would
    /// produce invalid UTF-8 at the end of the output. The frontend
    /// test (`userInputGuard.test.ts::truncateToUtf8Bytes_does_not_split_surrogate_pair`)
    /// locks the same invariant there; this is the backend mirror.
    ///
    /// v1.2.3: bumped the fixture from 2000 emojis (8003 bytes, over
    /// the pre-v1.2.3 4096 cap) to 8193 emojis + "END" = 32775 bytes
    /// (> 32768 cap).
    #[test]
    fn truncate_does_not_split_emoji() {
        let emoji = "🦀"; // 4 bytes UTF-8
        let input: String = emoji.repeat(8193) + "END"; // 32775 bytes > 32768 cap
        let g = apply_user_input_guard(&input, ScrubLevel::Strict);
        assert!(g.was_truncated);
        assert!(g.final_bytes <= USER_INPUT_MAX_BYTES);
        // Verify the truncated text is valid UTF-8 (always true for
        // &str in Rust, but verify the count makes sense).
        let emoji_count = g.text.chars().filter(|c| *c == '🦀').count();
        // Every emoji is exactly 4 bytes; final_bytes must be
        // divisible by 4 if no "END" leaked through.
        if !g.text.ends_with("END") {
            assert_eq!(
                g.final_bytes % 4,
                0,
                "truncated text ends mid-emoji: byte count {} not multiple of 4",
                g.final_bytes
            );
        }
        assert!(emoji_count <= 8193);
    }

    /// Round-14 fix: `original_bytes` reflects RAW input bytes, not
    /// post-scrub. Without this, the truncation notice would say
    /// "原 4.9 KiB" for a 5 KiB paste that contained a 0.1 KiB secret.
    ///
    /// v1.2.3: padding bumped from 4096 to `USER_INPUT_MAX_BYTES` so
    /// the test stays within the new 32 KiB cap without triggering
    /// truncation; the secret stays intact and the original-vs-scrub
    /// byte comparison remains the test's invariant.
    #[test]
    fn original_bytes_reflects_raw_input_bytes() {
        let secret = "sk-ant-api03-xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx";
        let padding = "a".repeat(USER_INPUT_MAX_BYTES);
        let input = format!("{secret}\n{padding}");
        let g = apply_user_input_guard(&input, ScrubLevel::Strict);
        assert_eq!(g.original_bytes, input.len());
        // post_scrub_bytes should be smaller because the secret was
        // replaced with a placeholder.
        assert!(g.post_scrub_bytes < g.original_bytes);
    }

    /// Round-14 fix: empty / whitespace-only input doesn't crash.
    #[test]
    fn empty_input_handled() {
        let g = apply_user_input_guard("", ScrubLevel::Strict);
        assert_eq!(g.text, "");
        assert!(!g.was_truncated);
        assert_eq!(g.original_bytes, 0);
        assert_eq!(g.final_bytes, 0);
        assert!(g.redactions.is_empty());
        assert!(g.truncation_notice.is_none());
    }

    // ─── Round-71 (2026-07-06, P0) ────────────────────────────────────────
    //
    // User-reported regression: a CN id pasted in chat appeared
    // unscrubbed even though Settings scrubLevel was "aggressive".
    // Round-71 hardens the user-input pipeline by removing the
    // dependency on a runtime-configurable level — the backstop
    // guard in `llm_commands.rs::llm_chat` now hardcodes
    // `ScrubLevel::Strict` regardless of what the frontend sends.
    //
    // These tests lock the backend contract: `apply_user_input_guard`
    // at `Strict` MUST redact Tier 2 PII (CN id / email / phone /
    // credit-card / SSN). If a future refactor downgrades the
    // backend backstop to Balanced/Minimal (e.g. "to match what the
    // user asked for"), every assertion below fires.
    //
    // Note: frontend "aggressive" preset maps to Rust `Strict`
    // (see `scrub::frontend_name_to_scrub_level`). The backend
    // backstop using `Strict` is the Rust equivalent of the
    // frontend "aggressive" — both surfaces MUST redact Tier 2.
    mod round71_pii_hardcoded_strict {
        use super::*;

        #[test]
        fn cn_id_redacted_at_strict() {
            let g = apply_user_input_guard("我的身份证号是 130678198001180117", ScrubLevel::Strict);
            assert!(
                !g.text.contains("130678198001180117"),
                "raw CN id leaked: {}",
                g.text
            );
            assert!(
                g.text.contains("[REDACTED:id-cn]"),
                "placeholder missing: {}",
                g.text
            );
            assert!(
                g.redactions.iter().any(|r| r.category == "id-cn"),
                "redactions metadata missing id-cn: {:?}",
                g.redactions
            );
        }

        #[test]
        fn email_redacted_at_strict() {
            let g = apply_user_input_guard("邮箱 lili@example.com", ScrubLevel::Strict);
            assert!(!g.text.contains("lili@example.com"));
            assert!(g.text.contains("[REDACTED:email]"));
        }

        #[test]
        fn phone_cn_redacted_at_strict() {
            let g = apply_user_input_guard("电话 13800138000", ScrubLevel::Strict);
            assert!(!g.text.contains("13800138000"));
            assert!(g.text.contains("[REDACTED:phone-cn]"));
        }

        #[test]
        fn ssn_us_redacted_at_strict() {
            let g = apply_user_input_guard("SSN 123-45-6789", ScrubLevel::Strict);
            assert!(!g.text.contains("123-45-6789"));
            assert!(g.text.contains("[REDACTED:ssn-us]"));
        }

        #[test]
        fn credit_card_redacted_at_strict() {
            // Luhn-valid Visa test number — must pass Luhn gate to be redacted.
            let g = apply_user_input_guard("卡号 4111 1111 1111 1111", ScrubLevel::Strict);
            assert!(!g.text.contains("4111 1111 1111 1111"));
            assert!(g.text.contains("[REDACTED:credit-card]"));
        }

        /// Backend backstop contract: regardless of frontend options.scrub_level,
        /// the IPC handler must scrub at Strict. This test exercises the
        /// guard function (which is what the handler calls) — the handler
        /// itself uses a hardcoded `ScrubLevel::Strict` literal that can't
        /// be exercised without mocking `AppHandle`. The guard-level test
        /// locks the equivalent behavior: Strict scrubs everything Tier 2.
        #[test]
        fn backend_backstop_scrubs_at_strict() {
            // Simulate the handler's hardcoded-Stric call path.
            let frontend_says_balanced = "balanced"; // what `args.options.scrub_level` was
                                                     // The actual call uses the HARDCODED Strict — verify that
                                                     // path redacts Tier 2 PII even when the frontend claimed
                                                     // "balanced". The handler-side hardcode is locked separately
                                                     // by code review of `llm_commands.rs::llm_chat` step 1.
            let _ = frontend_says_balanced; // suppress unused warning
            let g = apply_user_input_guard(
                "身份证 110105200001011238",
                ScrubLevel::Strict, // ← this is the hardcode
            );
            assert!(!g.text.contains("110105200001011238"));
            assert!(g.text.contains("[REDACTED:id-cn]"));
        }
    }
}
