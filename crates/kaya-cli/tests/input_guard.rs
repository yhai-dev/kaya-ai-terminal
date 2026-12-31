use kaya_cli::input_guard::{guard, USER_INPUT_MAX_BYTES}; // v1.2.3: 4096 → 65536 → 32768

#[test]
fn returns_input_unchanged_when_under_limit_and_no_secrets() {
    let out = guard("hello world");
    assert_eq!(out.text, "hello world");
    assert_eq!(out.original_bytes, b"hello world".len());
    assert!(out.redactions.is_empty());
    assert!(!out.truncated);
}

#[test]
fn scrubs_pem_private_key_block_in_full() {
    let input =
        "-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAKCAQEA...\n-----END RSA PRIVATE KEY-----\n";
    let out = guard(input);
    assert!(out.text.contains("[REDACTED:private-key]"));
    assert!(!out.text.contains("MIIEowIBAAKCAQEA"));
    let pem = out
        .redactions
        .iter()
        .find(|r| r.category == "private-key")
        .expect("private-key redaction");
    assert_eq!(pem.count, 1);
}

#[test]
fn scrubs_multiple_pem_blocks_as_aggregated_count() {
    // v3.0.7(弱 guard 修复):guard 委托全量 `apply_user_input_guard`,
    // redactions 按类别聚合(ScrubRedaction { category, count })——
    // 两个 PEM 块 = 一条 category="private-key"、count=2,不再是
    // 逐 span 两条记录。
    let input = "first\n-----BEGIN EC PRIVATE KEY-----\nQUJD\n-----END EC PRIVATE KEY-----\nmiddle\n-----BEGIN RSA PRIVATE KEY-----\nREVG\n-----END RSA PRIVATE KEY-----\nlast";
    let out = guard(input);
    let pem = out
        .redactions
        .iter()
        .find(|r| r.category == "private-key")
        .expect("private-key redaction");
    assert_eq!(pem.count, 2);
    assert!(!out.text.contains("QUJD"));
    assert!(!out.text.contains("REVG"));
}

#[test]
fn scrubs_lowercase_private_key_pem_block() {
    // Round-7 (2026-06-23): the canonical
    // `crates/kaya-core/src/llm/scrub.rs::SSH_KEY_RE` alternation
    // includes the lowercase "private key" TYPE branch. The CLI input
    // guard delegates to the same full-registry scrubber (v3.0.7), so
    // this case is covered by construction — the test stays as a
    // regression lock against future refactors that re-introduce a
    // partial local regex set.
    let input = "-----BEGIN private key PRIVATE KEY-----\nMIIEvAIBADANBgkqhkiG9w0BAQEFAASCBKYwggSiAgEAAoIBAQ\nEXAMPLEBODYEXAMPLEBODYEXAMPLEBODYEXAMPLEBODYEXAMPLEBODY\n-----END private key PRIVATE KEY-----\n";
    let out = guard(input);
    assert!(
        out.text.contains("[REDACTED:private-key]"),
        "got: {:?}",
        out.text
    );
    assert!(!out
        .text
        .contains("MIIEvAIBADANBgkqhkiG9w0BAQEFAASCBKYwggSiAgEAAoIBAQ"));
    assert!(!out
        .text
        .contains("EXAMPLEBODYEXAMPLEBODYEXAMPLEBODYEXAMPLEBODY"));
}

#[test]
fn does_not_match_public_key_block() {
    let input = "-----BEGIN PUBLIC KEY-----\nMIIBIjANBgkqhkiG...\n-----END PUBLIC KEY-----\n";
    let out = guard(input);
    assert!(out.redactions.is_empty());
    assert!(out.text.contains("MIIBIjANBgkqhkiG"));
}

/// v3.0.7 语义反转:CLI 输入 guard 改为全量 registry Strict 档(此前
/// 本地弱 scrub 只认 PEM + sk-,并有测试钉死 ghp_ 原样通过)。弱
/// guard 的文本会落 readline history 明文,GitHub token 必须 redact。
#[test]
fn github_token_is_redacted_full_registry() {
    let out = guard("token: ghp_abcdefghijklmnopqrstuvwxyz0123456789");
    assert!(
        !out.text.contains("ghp_abcdefghijklmnopqrstuvwxyz"),
        "github token must be redacted: {}",
        out.text
    );
    assert!(!out.redactions.is_empty());
}

/// 未闭合 PEM(截断/粘贴一半的私钥)由 scrub.rs 的
/// `scrub_truncated_pem` 兜底 —— 委托全量 guard 后自动覆盖。
#[test]
fn truncated_pem_without_end_marker_is_redacted() {
    let out = guard("-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAKCaq");
    assert!(
        !out.text.contains("MIIEow"),
        "truncated PEM body must not survive: {}",
        out.text
    );
}

#[test]
fn truncates_at_utf8_byte_boundary() {
    let input: String = "a".repeat(USER_INPUT_MAX_BYTES + 100);
    let out = guard(&input);
    assert!(out.truncated);
    assert!(out.text.len() <= USER_INPUT_MAX_BYTES);
}

#[test]
fn original_bytes_reflects_raw_input_not_post_scrub() {
    // v3.0.7:全量 Strict guard 的裸 sk- 形态要求 32+ 字符(16 位的
    // 旧弱 guard 阈值不再命中),测试 key 相应加长。
    let input = format!(
        "{}sk-abcdefghijklmnopqrstuvwxyz123456{}\n",
        "x".repeat(100),
        "y".repeat(100)
    );
    let out = guard(&input);
    assert_eq!(out.original_bytes, input.len());
    assert!(out.text.contains("[REDACTED:"));
}

#[test]
fn does_not_split_emoji_surrogate_pair() {
    // 😃 is U+1F603 — outside the BMP, encoded as a 4-byte UTF-8 sequence.
    // Truncation must not split it. Note: this is UTF-8 (not UTF-16), so
    // surrogate pairs only exist when transcoded; the check is really
    // "truncation must not split a multi-byte char". A lone high surrogate
    // wouldn't appear in valid UTF-8 from Rust.
    //
    // v1.2.3: fixture bumped from 1500 emoji (6000 bytes, over the
    // pre-v1.2.3 4096 cap) to 8193 emoji (32772 bytes > 32768).
    let input: String = std::iter::repeat_n("😃", 8193).collect();
    let out = guard(&input);
    if let Some(last) = out.text.chars().last() {
        assert!(
            last == '😃' || out.text.ends_with('…'),
            "truncation must not split a multi-byte char"
        );
    }
}
