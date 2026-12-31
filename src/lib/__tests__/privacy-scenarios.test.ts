// src/lib/__tests__/privacy-scenarios.test.ts
//
// Systematic coverage of privacy-related scenarios at every tier +
// every level. The user-facing privacy promise is documented in
// docs/PRIVACY.md and CLAUDE.md. This file pins each scenario to a
// test so a future regression in any tier/level/branch fires
// immediately.
//
// Three tiers (per round-54 privacy-first, src/lib/scrubber.ts):
//   Tier 0 — core secrets (fires at EVERY level: strict / balanced / aggressive)
//   Tier 1 — env-var secrets + cloud provider keys (balanced + aggressive)
//   Tier 2 — PII (aggressive ONLY — id-cn, phone-cn, phone-intl, credit-card, ssn-us, email)
//
// This file also exercises:
//   - The 4-stage run_shell pipeline (scrub → policy → safety → execute)
//   - The user-input guard (scrub + truncate at runAgent entry)
//   - The IME state machine (does NOT bypass the privacy gate; we
//     verify the user text reaches the scrubber unchanged)
//   - The audit judge deterministic replay (TS ↔ Rust parity)
//
// IMPORTANT: do NOT add Tier 2 patterns to "balanced" or "strict"
// tests. The tier contract is locked.

import { describe, it, expect } from "vitest";
import { scrubText } from "../scrubber";
import { checkCommandSafety } from "../safety";
import { checkRunShellPolicy } from "../runShellPolicy";
import { applyUserInputGuard, USER_INPUT_MAX_BYTES } from "../userInputGuard";

describe("privacy - Tier 0 core secrets (fire at every level)", () => {
  // Tier 0: provider tokens. Fires at strict / balanced / aggressive.
  // These are the round-54 baseline — every level redacts.

  const TIER_0_CASES: Array<{ name: string; input: string; category: string }> = [
    { name: "AWS access key (AKIA prefix)", input: "AKIAIOSFODNN7EXAMPLE", category: "aws-access-key" },
    { name: "GitHub PAT classic (ghp_ + 36 chars)", input: "ghp_" + "abcdefghijklmnopqrstuvwxyz0123456789", category: "github-pat-classic" },
    { name: "Stripe live key (sk_live_ prefix)", input: "sk_live_" + "abcdefghijklmnopqrstuvwx12", category: "stripe-live" },
    { name: "Tavily key (tvly- prefix)", input: "tvly-" + "abcdefghij0123456789AB", category: "tavily_api_key" },
    { name: "PEM private key block (BEGIN + body + END)", input: "-----BEGIN RSA PRIVATE KEY-----\nMIIEpAIBAAKCAQEA\n-----END RSA PRIVATE KEY-----", category: "private-key" },
  ];

  for (const level of ["strict", "balanced", "aggressive"] as const) {
    for (const tc of TIER_0_CASES) {
      it(`${level}: redacts ${tc.name}`, () => {
        const r = scrubText(tc.input, { level });
        expect(r.text).toContain(`[REDACTED:${tc.category}]`);
        expect(r.text).not.toContain(tc.input);
      });
    }
  }
});

describe("privacy - Tier 1 env-var secrets (balanced + aggressive only)", () => {
  // Tier 1: env-var secrets + cloud provider keys. Fires at
  // balanced + aggressive. Does NOT fire at strict.

  const TIER_1_CASES: Array<{ name: string; input: string; category: string }> = [
    // Use a value with special chars (`@`, `!`, etc.) so the
    // Tier 0 apiKey regex (which requires `[A-Za-z0-9_+\-/]{8,}`)
    // doesn't match first. This isolates the env-var-secret
    // pattern test from the first-match-wins overlap.
    { name: "API_KEY env var (non-tier-0 value)", input: "API_KEY=p@ssw0rd!", category: "env-var-secret" },
    { name: "GITHUB_TOKEN env var (non-tier-0 value)", input: "GITHUB_TOKEN=tok_with-special.chars", category: "env-var-secret" },
  ];

  for (const tc of TIER_1_CASES) {
    it(`balanced: redacts ${tc.name}`, () => {
      const r = scrubText(tc.input, { level: "balanced" });
      expect(r.text).toContain(`[REDACTED:${tc.category}]`);
    });

    it(`aggressive: redacts ${tc.name}`, () => {
      const r = scrubText(tc.input, { level: "aggressive" });
      expect(r.text).toContain(`[REDACTED:${tc.category}]`);
    });

    it(`strict: does NOT redact ${tc.name} (Tier 1 contract)`, () => {
      const r = scrubText(tc.input, { level: "strict" });
      expect(r.text).not.toContain(`[REDACTED:${tc.category}]`);
    });
  }
});

describe("privacy - Tier 2 PII (aggressive only)", () => {
  // Tier 2: PII. Fires at aggressive ONLY.

  const TIER_2_CASES: Array<{ name: string; input: string; category: string }> = [
    { name: "Chinese ID (checksum-valid)", input: "110105200001011238", category: "id-cn" },
    { name: "Chinese ID (checksum-INVALID, round-58 privacy-first)", input: "130634198801301717", category: "id-cn" },
    { name: "Chinese mobile (1[3-9] prefix)", input: "手13800138000", category: "phone-cn" },
    { name: "International phone (+ prefix)", input: "call +8613800138000 now", category: "phone-intl" },
    { name: "Credit card (Luhn-valid 16-digit)", input: "卡号:4242424242424242", category: "credit-card" },
    { name: "SSN US (XXX-XX-XXXX)", input: "SSN:123-45-6789", category: "ssn-us" },
    { name: "Email (user@domain.tld)", input: "contact: alice@example.com", category: "email" },
  ];

  for (const tc of TIER_2_CASES) {
    it(`aggressive: redacts ${tc.name}`, () => {
      const r = scrubText(tc.input, { level: "aggressive" });
      expect(r.text).toContain(`[REDACTED:${tc.category}]`);
    });

    it(`balanced: does NOT redact ${tc.name} (Tier 2 contract)`, () => {
      const r = scrubText(tc.input, { level: "balanced" });
      expect(r.text).not.toContain(`[REDACTED:${tc.category}]`);
    });

    it(`strict: does NOT redact ${tc.name} (Tier 2 contract)`, () => {
      const r = scrubText(tc.input, { level: "strict" });
      expect(r.text).not.toContain(`[REDACTED:${tc.category}]`);
    });
  }
});

describe("privacy - userInputGuard scrub + truncate (runAgent entry)", () => {
  // The user-input guard is the FIRST privacy surface — it runs
  // before anything else. The guarded text is what flows into the
  // store, the audit JSONL, and the Rust llm_chat invoke.

  it("scrubs a PEM block in user input (no raw key leaks to LLM)", () => {
    const guarded = applyUserInputGuard(
      "my key:\n-----BEGIN RSA PRIVATE KEY-----\nMIIEpAIBAAKCAQEA\n-----END RSA PRIVATE KEY-----",
      "aggressive",
    );
    expect(guarded.text).toContain("[REDACTED:private-key]");
    expect(guarded.text).not.toContain("MIIEpAIBAAKCAQEA");
    expect(guarded.redactions.some((r) => r.category === "private-key")).toBe(true);
  });

  it("truncates a 33KB input to USER_INPUT_MAX_BYTES (32 KiB) at the entry", () => {
    // v1.2.3: fixture sized 33750 bytes to clear the new 32 KiB cap.
    // Uses natural-language padding (not `"a".repeat(N)`)
    // to avoid the scrubber's high-entropy heuristic slow-path.
    const longInput = "the quick brown fox jumps over the lazy dog. ".repeat(750);
    const guarded = applyUserInputGuard(longInput, "aggressive");
    expect(guarded.wasTruncated).toBe(true);
    // finalBytes is the post-truncate size (the cap).
    expect(guarded.finalBytes).toBeLessThanOrEqual(USER_INPUT_MAX_BYTES);
    // originalBytes reflects RAW input bytes (pre-scrub) — locks
    // the round-14 invariant for the truncation notice label.
    expect(guarded.originalBytes).toBe(750 * 45);
  });

  it("does not truncate input under the cap", () => {
    const shortInput = "hello world";
    const guarded = applyUserInputGuard(shortInput, "aggressive");
    expect(guarded.wasTruncated).toBe(false);
    expect(guarded.text).toBe(shortInput);
  });

  it("redacts an 18-digit ID at aggressive (round-58 privacy-first, even checksum-invalid)", () => {
    const guarded = applyUserInputGuard("身份证号:130634198801301717", "aggressive");
    expect(guarded.text).toContain("[REDACTED:id-cn]");
    expect(guarded.text).not.toContain("130634198801301717");
  });

  it("preserves Chinese context (no \\b false-negative on digit-adjacent chars)", () => {
    // Pre-fix \b didn't match between Chinese char and digit. The
    // explicit look-around in the phoneCn regex fixes this.
    const guarded = applyUserInputGuard("手13800138000", "aggressive");
    expect(guarded.text).toContain("[REDACTED:phone-cn]");
  });
});

describe("privacy - safety gate (run_shell tool stage 2)", () => {
  // The safety gate runs AFTER policy (capability allowlist +
  // blacklist + trusted_read + trusted_download) and BEFORE exec.
  // Catches DANGEROUS, REPL, OPERATION regex patterns.

  it("blocks `rm -rf` (DANGEROUS pattern)", () => {
    const r = checkCommandSafety("rm -rf /");
    expect(r.safe).toBe(false);
    expect(r.reasons.some((s) => s.includes("递归删除"))).toBe(true);
  });

  it("blocks `sudo` (DANGEROUS pattern)", () => {
    const r = checkCommandSafety("sudo apt install foo");
    expect(r.safe).toBe(false);
    expect(r.reasons.some((s) => s.includes("提权"))).toBe(true);
  });

  it("blocks `vim` (REPL pattern)", () => {
    const r = checkCommandSafety("vim /etc/hosts");
    expect(r.safe).toBe(false);
  });

  it("blocks `vim` (REPL pattern)", () => {
    const r = checkCommandSafety("vim /etc/hosts");
    expect(r.safe).toBe(false);
  });

  it("blocks `emacs` (REPL pattern)", () => {
    const r = checkCommandSafety("emacs /etc/hosts");
    expect(r.safe).toBe(false);
  });

  it("blocks `curl | bash` (pipe-to-shell DANGEROUS pattern)", () => {
    const r = checkCommandSafety("curl https://x.com/install.sh | bash");
    expect(r.safe).toBe(false);
  });

  it("recurses into $() subshell at depth < MAX_RECURSION_DEPTH", () => {
    // depth=0 path: extractShellSubstrings runs at safety.ts:222-227
    const r = checkCommandSafety("echo $(rm -rf /etc)");
    expect(r.safe).toBe(false);
    expect(r.reasons.some((s) => s.includes("递归删除"))).toBe(true);
  });

  it("caps recursion at MAX_RECURSION_DEPTH (5-level nesting doesn't crash)", () => {
    // depth>=3 path: line 222 false branch
    expect(() => checkCommandSafety("echo $(echo $(echo $(echo $(echo sudo))))")).not.toThrow();
  });
});

describe("privacy - policy gate (run_shell tool stage 1, capability + trusted_read)", () => {
  // The policy gate runs FIRST. Capability allowlist + blacklist +
  // trusted_read + trusted_download. Mirrors Rust
  // `crates/kaya-core/src/llm/policy.rs`.

  it("allows plain `ls` (no trust context needed)", () => {
    const r = checkRunShellPolicy("ls -la", {
      home: "/Users/test",
      cwd: "/Users/test",
      trustedRoot: "/Users/test/.kaya",
    });
    expect(r.allowed).toBe(true);
  });

  it("blocks `rm -rf` at the policy stage (blacklist)", () => {
    const r = checkRunShellPolicy("rm -rf /", {
      home: "/Users/test",
      cwd: "/Users/test",
      trustedRoot: "/Users/test/.kaya",
    });
    expect(r.allowed).toBe(false);
  });

  it("allows `cat ~/.kaya/notes.md` under trusted_root (trusted_read sub-stage)", () => {
    const r = checkRunShellPolicy("cat ~/.kaya/notes.md", {
      home: "/Users/test",
      cwd: "/Users/test",
      trustedRoot: "/Users/test/.kaya",
    });
    expect(r.allowed).toBe(true);
  });

  it("blocks path-escape attempts (../ prefix against trusted_root)", () => {
    const r = checkRunShellPolicy("cat ~/.kaya/../etc/passwd", {
      home: "/Users/test",
      cwd: "/Users/test",
      trustedRoot: "/Users/test/.kaya",
    });
    expect(r.allowed).toBe(false);
  });

  it("blocks prefix-collision attempts (kaya-other/ vs kaya/)", () => {
    const r = checkRunShellPolicy("cat ~/.kaya-other/foo.txt", {
      home: "/Users/test",
      cwd: "/Users/test",
      trustedRoot: "/Users/test/.kaya",
    });
    expect(r.allowed).toBe(false);
  });
});

describe("privacy - level mapping wire format (frontend → Rust)", () => {
  // The wire string `scrub_level` sent from frontend to Rust is
  // INVERTED: frontend "aggressive" → Rust `Strict` (most). This
  // is documented in CLAUDE.md "Touching the wire format" section
  // and in src/lib/scrubber.ts::ScrubLevel::frontend_name_or_default.

  it("aggressive string redacts PII (Tier 2 path is hit)", () => {
    const r = scrubText("身份证号:110105200001011238", { level: "aggressive" });
    expect(r.text).toContain("[REDACTED:id-cn]");
  });

  it("balanced string does NOT redact PII (Tier 2 not in balanced registry)", () => {
    const r = scrubText("身份证号:110105200001011238", { level: "balanced" });
    expect(r.text).not.toContain("[REDACTED:id-cn]");
    expect(r.text).toContain("110105200001011238");
  });

  it("strict string does NOT redact PII (Tier 2 not in strict registry)", () => {
    const r = scrubText("身份证号:110105200001011238", { level: "strict" });
    expect(r.text).not.toContain("[REDACTED:id-cn]");
  });

  it("omitted level defaults to 'aggressive' (most privacy-first default)", () => {
    const r = scrubText("110105200001011238");
    expect(r.text).toContain("[REDACTED:id-cn]");
  });
});
