//! Rust↔TS mirror parity locks for the id-cn / entropy-string boundary
//! (review round-2, 2026-07-20). Each case's expected output is the
//! byte-identical string the TS mirror (`src/lib/scrubber.ts`) produces
//! on the same input at `aggressive` — the matching TS locks live in
//! `src/lib/__tests__/scrubber.test.ts` ("round-2 mirror parity"
//! block). Pre-fix, the Rust live gate ran `scrub_high_entropy` inside
//! tier0 (BEFORE tier2 PII), so 20+ char runs embedding an ID were
//! `entropy-string` here but `id-cn` in TS — audit-judge category drift
//! on every recorded session, and the X-glue shapes diverged on span.
//! Post-fix entropy runs LAST at every level (see `scrub_text`), and
//! both sides agree on all shapes below.

use kaya_core::llm::scrub::{scrub_text, ScrubLevel};

#[test]
fn strict_x_glue_shapes_match_ts_mirror() {
    // X-checksum shapes around the 20-char entropy threshold.
    let cases = [
        // 19 digits + X = 20 chars: pre-fix Rust said entropy-string;
        // both sides now redact the WHOLE span as id-cn.
        ("x 1234567890123456789X y", "x [REDACTED:id-cn] y"),
        // 18 digits + X: whole span incl. X.
        ("x 123456789012345678X y", "x [REDACTED:id-cn] y"),
        ("x 12345678901234567X y", "x [REDACTED:id-cn] y"),
        // X followed by a digit: both sides leave `X<digit>` (the
        // extension refuses X-then-digit; consistent on both sides —
        // parity is the contract here, not this edge shape).
        ("x 123456789012345678X9 y", "x [REDACTED:id-cn]X9 y"),
        ("x 12345678901234567X89 y", "x [REDACTED:id-cn]X89 y"),
        // mid-word: letters around the span are preserved on both
        // sides (pre-fix Rust entropy swallowed `abc`/`def` too).
        ("abc12345678901234567Xdef", "abc[REDACTED:id-cn]def"),
    ];
    for (input, expected) in cases {
        let r = scrub_text(input, ScrubLevel::Strict);
        assert_eq!(r.text, expected, "mirror parity broken for {input:?}");
        assert!(
            r.redactions.iter().any(|x| x.category == "id-cn"),
            "category must be id-cn for {input:?}; got {:?}",
            r.redactions
        );
    }
}

#[test]
fn strict_standalone_and_multi_match_ts_mirror() {
    // 19-digit standalone (the round-72 incident shape).
    let r = scrub_text("x 1234567890123456789 y", ScrubLevel::Strict);
    assert_eq!(r.text, "x [REDACTED:id-cn] y");

    // Two labeled IDs: pre-fix Rust entropy swallowed the `id1=` /
    // `id2=` labels (24-char run); TS kept them. Now parity.
    let r = scrub_text(
        "id1=1306781980001801177 id2=1306781980001801177",
        ScrubLevel::Strict,
    );
    assert_eq!(r.text, "id1=[REDACTED:id-cn] id2=[REDACTED:id-cn]");
    // count is DISTINCT-VALUE count: `scrub_cn_id` dedups identical
    // matches (both spans ARE redacted — see the text assert above),
    // so two identical IDs count as 1. Pre-existing semantics
    // (mirrors `scrub_credit_card`), not part of the parity contract.
    assert_eq!(
        r.redactions
            .iter()
            .find(|x| x.category == "id-cn")
            .map(|x| x.count),
        Some(1),
    );
}

#[test]
fn entropy_still_catches_at_every_level() {
    // The move must not DROP entropy coverage: pure 24-char alnum
    // (no PII shape) still redacts as entropy-string at Strict…
    let r = scrub_text("x abcdefghijklmnopqrstuvwx y", ScrubLevel::Strict);
    assert_eq!(r.text, "x [REDACTED:entropy-string] y");
    // …and a 20-digit run still redacts at Minimal (entropy runs at
    // EVERY level — the move preserved the all-levels guarantee).
    let r = scrub_text("x 12345678901234567890 y", ScrubLevel::Minimal);
    assert_eq!(r.text, "x [REDACTED:entropy-string] y");
}

#[test]
fn entropy_underscore_dash_shapes_match_ts_mirror() {
    // 2026-10-08(P2):entropy 字符类扩到 `_`/`-` 后的 parity 锁定 —
    // 两侧同输入必须同输出(TS 锁在 scrubber.test.ts 的
    // "P2: entropy char class widened to _ and -" 块)。
    let r = scrub_text(
        "token Xk29_ab-78QwertyZz-1234567890 end",
        ScrubLevel::Strict,
    );
    assert_eq!(r.text, "token [REDACTED:entropy-string] end");
    // canonical UUID:两侧都不吞。
    let r = scrub_text(
        "task 550e8400-e29b-41d4-a716-446655440000 done",
        ScrubLevel::Strict,
    );
    assert_eq!(r.text, "task 550e8400-e29b-41d4-a716-446655440000 done");
}
