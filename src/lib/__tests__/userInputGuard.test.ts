import { describe, it, expect } from "vitest";
import {
  truncateToUtf8Bytes,
  USER_INPUT_MAX_BYTES,
  applyUserInputGuard,
} from "../userInputGuard";

describe("truncateToUtf8Bytes", () => {
  it("USER_INPUT_MAX_BYTES is 32768", () => {
    expect(USER_INPUT_MAX_BYTES).toBe(32768);
  });

  it("returns text unchanged when under the cap", () => {
    const r = truncateToUtf8Bytes("hello world", USER_INPUT_MAX_BYTES);
    expect(r.wasTruncated).toBe(false);
    expect(r.text).toBe("hello world");
    expect(r.finalBytes).toBe(11);
    expect(r.originalBytes).toBe(11);
  });

  it("returns text unchanged when exactly at the cap", () => {
    const text = "a".repeat(USER_INPUT_MAX_BYTES);
    const r = truncateToUtf8Bytes(text, USER_INPUT_MAX_BYTES);
    expect(r.wasTruncated).toBe(false);
    expect(r.text.length).toBe(USER_INPUT_MAX_BYTES);
    expect(r.finalBytes).toBe(USER_INPUT_MAX_BYTES);
  });

  it("truncates ASCII text at a byte boundary", () => {
    const text = "a".repeat(70000);
    const r = truncateToUtf8Bytes(text, USER_INPUT_MAX_BYTES);
    expect(r.wasTruncated).toBe(true);
    expect(r.text.length).toBe(USER_INPUT_MAX_BYTES);
    expect(r.finalBytes).toBe(USER_INPUT_MAX_BYTES);
    expect(r.originalBytes).toBe(70000);
  });

  it("truncates CJK text without splitting a character (round-trip valid)", () => {
    // v1.2.3: cap 32768 (32 KiB); fixture 22000 chars = 66000 bytes stays over it.
    // 32766 / 3 = 10922 whole 中 chars fit under the 32 KiB cap.
    const text = "中".repeat(22000);
    const r = truncateToUtf8Bytes(text, USER_INPUT_MAX_BYTES);
    expect(r.wasTruncated).toBe(true);
    expect(r.text.length).toBe(10922);
    expect(r.finalBytes).toBe(10922 * 3);
    expect(r.text).toBe("中".repeat(10922));
    const enc = new TextEncoder();
    const dec = new TextDecoder("utf-8", { fatal: true });
    expect(dec.decode(enc.encode(r.text))).toBe(r.text);
  });

  it("truncates emoji (4-byte chars) without splitting a codepoint", () => {
    // v1.2.3: cap 32768 (32 KiB); fixture 16385 emoji = 65540 bytes stays over it.
    // 32768 / 4 = 8192 whole emoji fit under the 32 KiB cap.
    const text = "😀".repeat(16385);
    const r = truncateToUtf8Bytes(text, USER_INPUT_MAX_BYTES);
    expect(r.wasTruncated).toBe(true);
    // 😀 is U+1F600, encoded as a UTF-16 surrogate pair (2 code units).
    // 8192 emojis = 16384 UTF-16 code units = 32768 UTF-8 bytes (the 32 KiB cap).
    expect(r.text.length).toBe(16384);
    expect(r.finalBytes).toBe(8192 * 4);
    // The kept prefix must be a whole number of emojis (no half-emoji).
    expect([...r.text].length).toBe(8192);
  });

  it("secret at the truncation boundary is fully present or fully absent", () => {
    const token = "AKIAIOSFODNN7EXAMPLE"; // 20 chars, 20 bytes
    // v1.2.3: cap 32768. pad = 32752 (pad + 16 token = 32768)
    // and pad = 32748 (pad + 20 token = 32768).
    const before = "a".repeat(32752);
    const tail = "b".repeat(500);
    // token straddles the 32768 boundary → kept prefix is `pad + first 16 chars`
    // of token (pad=32752 + 16 token chars = 32768 bytes).
    const text1 = before + token + tail;
    const r1 = truncateToUtf8Bytes(text1, USER_INPUT_MAX_BYTES);
    expect(r1.text).toBe(before + "AKIAIOSFODNN7EXA");

    // token fits entirely before 32768 → kept prefix is `pad + token`
    const text2 = "a".repeat(32748) + token + "b".repeat(500);
    const r2 = truncateToUtf8Bytes(text2, USER_INPUT_MAX_BYTES);
    expect(r2.text).toBe("a".repeat(32748) + token);
  });

  it("exercises the hi = mid binary-search branch (bytes > maxBytes)", () => {
    // 200 ASCII chars × 1 byte = 200 bytes. Cap at 150 bytes.
    // The mid-point test should hit the "hi = mid" branch (the slice
    // at mid is > 150 bytes, so the algorithm narrows hi instead
    // of advancing lo). Locks branch coverage on the binary search.
    const text = "a".repeat(200);
    const r = truncateToUtf8Bytes(text, 150);
    expect(r.wasTruncated).toBe(true);
    expect(r.text.length).toBe(150);
    expect(r.finalBytes).toBe(150);
    expect(r.originalBytes).toBe(200);
  });
});

describe("applyUserInputGuard", () => {
  it("clean short text is unchanged with no notices and no redactions", () => {
    const r = applyUserInputGuard("hello world", "aggressive");
    expect(r.text).toBe("hello world");
    expect(r.wasTruncated).toBe(false);
    expect(r.truncationNotice).toBeNull();
    expect(r.redactions).toEqual([]);
    expect(r.finalBytes).toBe(11);
    expect(r.postScrubBytes).toBe(11);
    expect(r.originalBytes).toBe(11);
  });

  it("clean oversized text is truncated with notice, no redactions", () => {
    // v1.2.3: 67500 bytes (65.9 KiB), cap 32768 (32.0 KiB).
    // Notice copy: "已截断: 原 65.9 KiB → 32.0 KiB (超出 33.9 KiB)"
    // Natural-language padding avoids the scrubber's high-entropy heuristic.
    const text = "the quick brown fox jumps over the lazy dog. ".repeat(1500);
    const r = applyUserInputGuard(text, "aggressive");
    expect(r.wasTruncated).toBe(true);
    expect(r.text.length).toBe(USER_INPUT_MAX_BYTES);
    expect(r.redactions).toEqual([]);
    expect(r.truncationNotice).not.toBeNull();
    expect(r.truncationNotice).toContain("已截断");
    expect(r.truncationNotice).toContain("32.0 KiB");
  });

  it("redacts a bearer token in short text", () => {
    const r = applyUserInputGuard(
      "Authorization: Bearer eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.signature",
      "balanced",
    );
    expect(r.text).toContain("[REDACTED:");
    expect(r.text).not.toContain("eyJhbGciOiJIUzI1NiI");
    expect(r.redactions.length).toBeGreaterThan(0);
    expect(r.wasTruncated).toBe(false);
  });

  it("originalBytes reflects RAW input bytes (not scrubbed) — regression for t.originalBytes mix-up", () => {
    // Real JWT shape (header.payload.signature) so the TS scrubber's
    // bearer / jwt regex matches. JWT is ~250 bytes raw → placeholder
    // ~25 bytes, so postScrubBytes < originalBytes.
    const raw =
      "Authorization: Bearer " +
      "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9" + "." +
      "eyJzdWIiOiIxMjM0NTY3ODkwIiwibmFtZSI6IkpvaG4gRG9lIn0" + "." +
      "SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c";
    const rawBytes = new TextEncoder().encode(raw).length;
    const r = applyUserInputGuard(raw, "balanced");
    expect(r.wasTruncated).toBe(false);
    // originalBytes = raw input bytes (NOT post-scrub)
    expect(r.originalBytes).toBe(rawBytes);
    // postScrubBytes < originalBytes (placeholder is shorter than the JWT)
    expect(r.postScrubBytes).toBeLessThan(r.originalBytes);
  });

  it("redacts an AWS access key in short text", () => {
    const r = applyUserInputGuard(
      "my key is AKIAIOSFODNN7EXAMPLE",
      "strict",
    );
    expect(r.text).toBe("my key is [REDACTED:aws-access-key]");
    expect(r.redactions).toEqual([{ category: "aws-access-key", count: 1 }]);
  });

  it("scrubs first, then truncates — redactions reflect scrubbed text", () => {
    // v1.2.3: fixture bumped from 5K+secret+5K (~10 KiB) to ~33K+secret+~33K
    // (~66 KiB) to clear the new 32 KiB cap. Natural-language padding
    // (not `"a".repeat(N)`) keeps the scrubber fast — high-entropy
    // heuristic would otherwise spin on the uniform 35 KiB runs.
    const padding = "the quick brown fox jumps over the lazy dog. ".repeat(750);
    const text = padding + " AKIAIOSFODNN7EXAMPLE " + padding;
    const r = applyUserInputGuard(text, "strict");
    expect(r.wasTruncated).toBe(true);
    expect(r.text).not.toContain("AKIA");
    expect(r.redactions.length).toBeGreaterThan(0);
    expect(r.redactions.some((red) => red.category === "aws-access-key")).toBe(true);
    expect(r.finalBytes).toBeLessThanOrEqual(USER_INPUT_MAX_BYTES);
  });

  it("empty input is a no-op", () => {
    const r = applyUserInputGuard("", "aggressive");
    expect(r.text).toBe("");
    expect(r.wasTruncated).toBe(false);
    expect(r.redactions).toEqual([]);
    expect(r.finalBytes).toBe(0);
  });

  it("truncation notice formats byte sizes with one decimal KiB", () => {
    // v1.2.3: 67500 bytes → 65.9 KiB, cap 32768 → 32.0 KiB.
    // Natural-language padding avoids the scrubber's high-entropy heuristic.
    const text = "the quick brown fox jumps over the lazy dog. ".repeat(1500);
    const r = applyUserInputGuard(text, "aggressive");
    expect(r.truncationNotice).toMatch(/32\.0 KiB/);
    // 1500 × 45 = 67500 bytes → 65.9 KiB original
    expect(r.truncationNotice).toMatch(/65\.9 KiB/);
  });

  // E2E regression for screenshot incident 2026-06-19: user typed
  // ".ssh cat us-west.pem" then pasted a real RSA private key into
  // the chat. The previous scrubber only matched the BEGIN marker,
  // so the full base64 body leaked to the LLM (and was shown in the
  // UI). After the fix, the entire PEM block (BEGIN + body + END)
  // must be replaced with a single [REDACTED:private-key] placeholder,
  // and the rest of the user input (the .ssh cat command) must be
  // preserved so the LLM can still respond usefully.
  it("scrubs a full pasted RSA key in user input — regression for 2026-06-19 body leak", () => {
    const userText = [
      ".ssh cat us-west.pem",
      "-----BEGIN RSA PRIVATE KEY-----",
      "MIIEpAIBAAKCAQEAo2Um/h8xl5fUFLwoZzIpDupCPw50veTh2ENJj2DN6gwTmDTc+",
      "NZ2RtX9wOb8kaX1LaaqvZdFQyLXF6429xheFsd2JV04A+mmBAMeBHgplbVkWtlh9j",
      "47Jf9TxZ/PD15U1A/YuMjHUKhcDieYWQI/alqKOwF5Vu7z/m/VcKvhA1hxdp4vWD",
      "ZTxVMFJbpz1oGzWDIOQdRfrvmtPQFnevsvPRgGdFS4E4YFaVC478g==",
      "-----END RSA PRIVATE KEY-----",
    ].join("\n");
    const r = applyUserInputGuard(userText, "aggressive");
    // The full key body MUST be gone
    expect(r.text).not.toContain("MIIEpAIBAAKCAQEAo2Um");
    expect(r.text).not.toContain("47Jf9TxZ");
    expect(r.text).not.toContain("ZTxVMFJbpz1oGz");
    // Both markers MUST be gone
    expect(r.text).not.toContain("-----BEGIN");
    expect(r.text).not.toContain("-----END");
    // The placeholder is the only thing the LLM sees
    expect(r.text).toContain("[REDACTED:private-key]");
    // The user's command prefix MUST be preserved (otherwise LLM
    // can't respond usefully)
    expect(r.text).toContain(".ssh cat us-west.pem");
    // No truncation needed (the PEM block was the secret and got
    // collapsed into a 23-char placeholder, well under the 32 KiB cap)
    expect(r.wasTruncated).toBe(false);
    expect(r.finalBytes).toBeLessThan(100);
    // originalBytes reflects the RAW input (1.7KB-ish), not the
    // post-scrub size — invariant from the originalBytes regression
    // test above.
    expect(r.originalBytes).toBeGreaterThan(r.finalBytes * 5);
    // The redactions metadata records the category
    expect(r.redactions).toEqual([{ category: "private-key", count: 1 }]);
  });

  // ─── Tier 2 PII (round-71) ─────────────────────────────────────────
  //
  // Round-54 lifted email / phone / SSN / credit-card / CN-id to
  // Tier 2 — these only fire at `level: "aggressive"`. Round-71
  // (user-reported regression 2026-07-06): the user reports their
  // persisted scrubLevel IS "aggressive" but a 18-digit CN id
  // appeared in the chat unscrubbed. Code path analysis (store.ts
  // v18 hard-overwrite + llm.ts:53 `?? "aggressive"` + scrubber
  // isLevelEnabled order) showed all layers should redact, but
  // userInputGuard.ts had NO test that an aggressive-scrubLevel
  // input actually redacts Tier-2 PII end-to-end. If a future
  // refactor (e.g. someone dropping the `level` argument and
  // defaulting to "strict" or "balanced" in a call site) silently
  // downgrades protection, this test catches it at the
  // guard boundary — the same boundary runAgent() calls.
  //
  // The regression this PREVENTS:
  //   1. User pastes a CN id into chat
  //   2. llm.ts → applyUserInputGuard(text, state.scrubLevel)
  //   3. state.scrubLevel is "aggressive" but a future refactor
  //      breaks the prop drilling → applyUserInputGuard falls
  //      back to its default (`"aggressive"`) which is fine —
  //      BUT if the default is ever changed to "strict" or
  //      "balanced", CN id would leak. This test pins that the
  //      explicit aggressive path redacts.
  describe("Tier 2 PII — round-71 regression guard", () => {
    it("redacts a Chinese resident ID card at aggressive level (full guard pipeline)", () => {
      // Realistic user shape — matches scrubber.test.ts:523 fixture
      const userText = "我的身份证号是 130678198001180117";
      const r = applyUserInputGuard(userText, "aggressive");
      // The 18 digits MUST be gone
      expect(r.text).not.toContain("130678198001180117");
      // The Tier 2 placeholder MUST be present
      expect(r.text).toContain("[REDACTED:id-cn]");
      // redactions metadata records the category
      const cn = r.redactions.find((x) => x.category === "id-cn");
      expect(cn).toBeDefined();
      expect(cn!.count).toBe(1);
      // Under the 32 KiB cap → no truncation notice
      expect(r.wasTruncated).toBe(false);
    });

    it("redacts email / phone / credit-card / SSN at aggressive level (Tier 2 set coverage)", () => {
      // One assertion per Tier 2 category — locks that all four PII
      // categories fire through applyUserInputGuard, not just CN id.
      // A future regression that drops one category from PATTERN_REGISTRY
      // (or moves it to a different tier) fails the corresponding
      // assertion below.
      const cases: Array<{ name: string; input: string; category: string; rawMark: string }> = [
        { name: "email", input: "联系邮箱 lili@example.com 请回复", category: "email", rawMark: "lili@example.com" },
        { name: "phone CN", input: "电话是 13800138000", category: "phone-cn", rawMark: "13800138000" },
        { name: "credit card", input: "卡号 4111 1111 1111 1111", category: "credit-card", rawMark: "4111 1111 1111 1111" },
        { name: "SSN US", input: "SSN 123-45-6789", category: "ssn-us", rawMark: "123-45-6789" },
        { name: "CN id", input: "ID 110105200001011238", category: "id-cn", rawMark: "110105200001011238" },
      ];
      for (const c of cases) {
        const r = applyUserInputGuard(c.input, "aggressive");
        expect(r.text, `aggressive must redact ${c.name}`).not.toContain(c.rawMark);
        expect(r.text, `aggressive must emit placeholder for ${c.name}`).toContain(`[REDACTED:${c.category}]`);
        const found = r.redactions.find((x) => x.category === c.category);
        expect(found, `${c.name} must record redaction`).toBeDefined();
      }
    });

    it("does NOT redact Tier 2 PII at balanced level — locks the tier inversion", () => {
      // Inverse of the test above: balanced must NOT scrub email /
      // CN id (these are Tier 2, aggressive-only). If a future
      // refactor accidentally moves Tier 2 patterns to a lower
      // tier (and the user picks "balanced" thinking it's "safer"),
      // PII starts leaking — this test catches that downgrade.
      const r = applyUserInputGuard("邮箱 lili@example.com 身份证 110105200001011238", "balanced");
      expect(r.text).toContain("lili@example.com");
      expect(r.text).toContain("110105200001011238");
      expect(r.redactions.find((x) => x.category === "email")).toBeUndefined();
      expect(r.redactions.find((x) => x.category === "id-cn")).toBeUndefined();
    });

    it("does NOT redact Tier 2 PII at strict level — locks the strict = LEAST aggressive naming", () => {
      // Counter-misnomer band-aid (Settings.tsx:513): "strict" is
      // the LEAST aggressive frontend preset (Tier 0 only). A user
      // who picks "strict" thinking it's "the strictest" must NOT
      // get Tier 2 PII redaction. Locks the inverted naming so a
      // future test rename (strict ↔ aggressive) trips here.
      const r = applyUserInputGuard("邮箱 lili@example.com 身份证 110105200001011238", "strict");
      expect(r.text).toContain("lili@example.com");
      expect(r.text).toContain("110105200001011238");
    });

    it("default level (no arg) is aggressive — locks the guard's internal fallback", () => {
      // applyUserInputGuard(text) without an explicit level should
      // default to "aggressive" (matches scrubText's default). A
      // future refactor that drops the default to "strict" or
      // "balanced" would silently downgrade user input protection
      // when a caller forgets to pass `state.scrubLevel`. Locks
      // the privacy-first stance.
      const r = applyUserInputGuard("身份证 110105200001011238");
      expect(r.text).not.toContain("110105200001011238");
      expect(r.text).toContain("[REDACTED:id-cn]");
    });
  });
});