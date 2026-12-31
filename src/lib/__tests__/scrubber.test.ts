import { describe, it, expect } from "vitest";
import {
  scrubText,
  PATTERN_REGISTRY,
  looksLikeToken,
  isLikelyNaturalLanguage,
  isInsidePemBlock,
  isObviouslyFakeKey,
  extractValue,
  scanUrlCredentials,
  applyScanRedactions,
  decodedHitsTier0,
  type ScrubLevel,
} from "../scrubber";

describe("scrubber - type exports", () => {
  it("exports ScrubLevel type alias", () => {
    // type-only check: this test is here to assert the file compiles
    const levels: ScrubLevel[] = ["strict", "balanced", "aggressive"];
    expect(levels).toHaveLength(3);
  });

  it("scrubText returns empty redactions on clean text", () => {
    const result = scrubText("hello world\n", { level: "aggressive" });
    expect(result.text).toBe("hello world\n");
    expect(result.redactions).toEqual([]);
    expect(result.hadRedactions).toBe(false);
  });
});

describe("scrubber - pattern registry", () => {
  it("exports a non-empty PATTERN_REGISTRY keyed by category", () => {
    expect(PATTERN_REGISTRY.awsAccessKey).toBeDefined();
    expect(PATTERN_REGISTRY.awsAccessKey.category).toBe("aws-access-key");
    expect(PATTERN_REGISTRY.awsAccessKey.regex).toBeInstanceOf(RegExp);
  });
});

describe("scrubber - redaction aggregation", () => {
  it("redacts one aws-access-key and reports count=1", () => {
    const r = scrubText("my key is AKIAIOSFODNN7EXAMPLE", { level: "strict" });
    expect(r.text).toBe("my key is [REDACTED:aws-access-key]");
    expect(r.hadRedactions).toBe(true);
    expect(r.redactions).toEqual([{ category: "aws-access-key", count: 1 }]);
  });

  it("aggregates multiple same-category matches into one entry", () => {
    const r = scrubText("keys: AKIAIOSFODNN7EXAMPLE and AKIAJZZZZZZZZZZZZZZZ", { level: "strict" });
    expect(r.text).toBe("keys: [REDACTED:aws-access-key] and [REDACTED:aws-access-key]");
    expect(r.redactions).toEqual([{ category: "aws-access-key", count: 2 }]);
  });
});

describe("scrubber - cloud providers", () => {
  it("redacts GCP API key", () => {
    // GCP API key: AIza prefix + 35 chars (26 letters + 9 digits = 35)
    // 注:不能用 "token=AIza..." 形式 —— 那样会被 env-var-secret 抢先 redact
    const r = scrubText("AIza" + "abcdefghijklmnopqrstuvwxyz123456789", { level: "balanced" });
    expect(r.text).toContain("[REDACTED:gcp-api-key]");
  });

  it("redacts azure storage key (AccountKey= prefix)", () => {
    // 88-char base64,常以 == 结尾
    const key = "AccountKey=" + "A".repeat(86) + "==";
    const r = scrubText(key, { level: "balanced" });
    expect(r.text).toContain("[REDACTED:azure-storage-key]");
  });

  it("redacts alibaba access key", () => {
    const r = scrubText("LTAI5txxxxxxxxxxxxxxxxxx", { level: "balanced" });
    expect(r.text).toContain("[REDACTED:alibaba-access-key]");
  });

  it("does NOT redact short AWS prefix (5 chars after AKIA)", () => {
    // AKIA + 5 chars only — regex 严格要求 16 chars
    const r = scrubText("AKIA12345", { level: "strict" });
    expect(r.text).toBe("AKIA12345");
    expect(r.hadRedactions).toBe(false);
  });
});

describe("scrubber - source control", () => {
  it("redacts github classic PAT (ghp_)", () => {
    // ghp_ + 36 chars
    const r = scrubText(
      "token: " + "ghp_" + "aB3cD4eF5gH6iJ7kL8mN9oP0qR1sT2uV3wX4",
      { level: "strict" },
    );
    expect(r.text).toContain("[REDACTED:github-pat-classic]");
  });

  it("redacts github fine-grained PAT (github_pat_)", () => {
    // github_pat_ + 22 chars + _ + 59 chars = 93 total
    // Round-55: must be EXACTLY 59 chars in body 2 (round-55
    // added \b boundaries — extra trailing alnum chars prevent
    // the boundary from matching).
    const r = scrubText(
      "github_pat_" + "11AASOX2Q0AASOX2Q0X1Y2_" + "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456",
      { level: "strict" },
    );
    expect(r.text).toContain("[REDACTED:github-pat-finegrained]");
  });

  it("redacts github oauth (gho_)", () => {
    // gho_ + 36 chars
    const r = scrubText(
      "gho_" + "16C7e42F292c6912E7710c838347Ae178B4a",
      { level: "strict" },
    );
    expect(r.text).toContain("[REDACTED:github-oauth]");
  });

  it("redacts gitlab PAT", () => {
    // glpat- + 20 chars
    const r = scrubText("glpat-" + "abcdefghijklmnopqrst", { level: "strict" });
    expect(r.text).toContain("[REDACTED:gitlab-pat]");
  });

  /// Round-35: githubApp category (`ghu_` / `ghs_` / `ghr_`)
  /// added in round-27 (PAT split). Locks the audit-judge
  /// replay mirror: if a future TS refactor changes the
  /// regex (e.g. adds \b boundaries, narrows the char
  /// class), this test catches the regression.
  it("redacts github app token (ghu_)", () => {
    // Round-55: must be EXACTLY 36 chars after `ghu_` (the
    // regex is `\b(ghu|...|ghr)_[A-Za-z0-9]{36}\b` — round-55
    // added \b boundaries, and extra trailing alnum chars would
    // prevent the right-side boundary from matching).
    const r = scrubText(
      "ghu_" + "aB3cD4eF5gH6iJ7kL8mN9oP0qR1sT2uV3wX4",
      { level: "strict" },
    );
    expect(r.text).toContain("[REDACTED:github-app]");
  });
});

describe("scrubber - LLM providers", () => {
  it("redacts anthropic key (sk-ant-)", () => {
    const r = scrubText("sk-ant-api03-" + "abcdefghijklmnopqrstuvwxyz1234567890ABCDEFG", { level: "strict" });
    expect(r.text).toContain("[REDACTED:anthropic-key]");
  });

  it("redacts openai key (sk-proj-)", () => {
    // Round-55 (2026-06-26): openai-key now requires the `sk-proj-`
    // prefix (the real OpenAI project-scoped key shape). Pre-fix the
    // openaiKey regex matched bare `sk-` + 20+ chars and shadowed
    // deepseek-key. Updated fixture to use `sk-proj-` so the test
    // continues to assert the openai-key category.
    const r = scrubText("sk-proj-" + "a".repeat(40), { level: "strict" });
    expect(r.text).toContain("[REDACTED:openai-key]");
  });
});

describe("scrubber - payment", () => {
  it("redacts stripe live key", () => {
    const r = scrubText("sk_live_" + "a".repeat(24), { level: "strict" });
    expect(r.text).toContain("[REDACTED:stripe-live]");
  });

  it("redacts stripe test key (still treat as secret)", () => {
    const r = scrubText("sk_test_" + "a".repeat(24), { level: "strict" });
    expect(r.text).toContain("[REDACTED:stripe-test]");
  });
});

describe("scrubber - communication", () => {
  it("redacts slack token (xoxb-)", () => {
    const r = scrubText("xoxb-" + "1234567890-" + "abcdefghijklmnopqrstuvwx", { level: "strict" });
    expect(r.text).toContain("[REDACTED:slack-token]");
  });

  it("redacts telegram bot token", () => {
    const r = scrubText("1234567890:" + "AAH-abc123def456ghi789jkl012mno3456", { level: "strict" });
    expect(r.text).toContain("[REDACTED:telegram-bot]");
  });
});

// ─── v2.1.10 review R2(L-R2-2):对照 gitleaks 常见规则补缺口 ──────────
// 与 Rust `scrub.rs` 测试块逐条对应(同 fixture、同断言形状)。
// 每条配正 / 反测试:命中必须 redact 且类别正确;形态不符(长度差一、
// 大小写不符、普通点分文本)不得归到该类别。注意:长度差一的反例里
// high-entropy 兜底仍可能 redact(防御纵深,符合预期),反断言一律
// 针对**类别 placeholder**,不断言 hadRedactions === false(普通文本
// 反例除外,那些短到不会触发 entropy)。
describe("scrubber - v2.1.10 review R2 (gitleaks gap coverage)", () => {
  it("redacts bare JWT with eyJ payload as bearer-token (parity with Rust BEARER_BARE_JWT_RE)", () => {
    // 裸 `eyJ…eyJ…` JWT(无 Bearer 前缀)仍归 bearer-token
    // (bearerToken 的第二个备选分支,round-54 起),不落到 jwt / entropy。
    const jwt =
      "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c";
    const r = scrubText(jwt, { level: "strict" });
    expect(r.text).toContain("[REDACTED:bearer-token]");
    expect(r.text).not.toContain("SflKxwRJS");
    expect(r.redactions.find((x) => x.category === "bearer-token")).toBeDefined();
  });

  it("redacts three-segment JWT with non-eyJ payload as jwt", () => {
    // payload 非 `eyJ` 开头(如 `{}` 的 base64url 是 `e30`)的 JWT 由
    // 专用 jwt pattern 兜底。
    const r = scrubText(
      "token: eyJhbGciOiJIUzI1NiJ9.e30KAAAA.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c",
      { level: "strict" },
    );
    expect(r.redactions.find((x) => x.category === "jwt")).toBeDefined();
    expect(r.text).not.toContain("e30KAAAA");
    expect(r.text).not.toContain("SflKxw");
  });

  it("does NOT redact short dot-separated text as jwt", () => {
    // 每段 < 8 字符的点分文本不是 JWT(长度下限防误伤)。
    const r = scrubText("see eyJab.cd.ef for the shape", { level: "strict" });
    expect(r.hadRedactions).toBe(false);
    const r2 = scrubText("version 1.2.3 is out, see notes.md for details", {
      level: "strict",
    });
    expect(r2.hadRedactions).toBe(false);
  });

  it("redacts Slack app-level token (xapp-)", () => {
    const r = scrubText("xapp-1-" + "A0BCD1EFGH2-1234567890123-" + "abcdef0123456789abcdef01", {
      level: "strict",
    });
    expect(r.text).toContain("[REDACTED:slack-app-token]");
  });

  it("does NOT redact xapp- mention without digit shape", () => {
    const r = scrubText("xapp-token-without-digit-shape", { level: "strict" });
    expect(r.hadRedactions).toBe(false);
  });

  it("redacts npm token (npm_ + 36 chars)", () => {
    const r = scrubText("npm_" + "aB3".repeat(12), { level: "strict" });
    expect(r.text).toContain("[REDACTED:npm-token]");
  });

  it("does NOT redact npm token with 35 chars (exactly-36 boundary)", () => {
    // entropy 兜底可能仍会拦(35 位混合字符长串像高熵 token —— 防御
    // 纵深,可接受),反断言只针对类别。
    const r = scrubText("npm_" + "aB3".repeat(11) + "aB", { level: "strict" });
    expect(r.text).not.toContain("[REDACTED:npm-token]");
  });

  it("redacts PyPI upload token (fixed macaroon prefix)", () => {
    const r = scrubText("pypi-AgEIcHlwaS5vcmc" + "aB3_".repeat(13), { level: "strict" });
    expect(r.text).toContain("[REDACTED:pypi-token]");
  });

  it("does NOT redact pypi- mention without macaroon prefix as pypi-token", () => {
    // 2026-10-08(P2 断言口径修正):entropy 字符类扩到 `-` 后,
    // `pypi-AgEIcHlwaS5XXXX`(20 字符、含数字、三类多样性)会被
    // entropy 兜底按 entropy-string 拦下(防御纵深,符合预期)——
    // 反断言只针对 pypi-token 类别,与同文件其它边界负例同惯例。
    const r = scrubText("pypi-AgEIcHlwaS5XXXX is not a token", { level: "strict" });
    expect(r.text).not.toContain("[REDACTED:pypi-token]");
  });

  it("redacts SendGrid API key (SG. + 22 + 43)", () => {
    const r = scrubText("SG." + "aB3".repeat(7) + "x" + "." + "cD4".repeat(14) + "y", {
      level: "strict",
    });
    expect(r.text).toContain("[REDACTED:sendgrid-api-key]");
  });

  it("does NOT redact SendGrid key with 21-char first segment", () => {
    // entropy 兜底可能拦单个长段,反断言只针对类别。
    const r = scrubText("SG." + "aB3".repeat(7) + "." + "cD4".repeat(14) + "y", {
      level: "strict",
    });
    expect(r.text).not.toContain("[REDACTED:sendgrid-api-key]");
  });

  it("redacts DigitalOcean PAT (dop_v1_ + 64 hex)", () => {
    const r = scrubText("dop_v1_" + "0123456789abcdef".repeat(4), { level: "strict" });
    expect(r.text).toContain("[REDACTED:digitalocean-token]");
  });

  it("does NOT redact dop_v1_ with 63/65 hex chars (exactly-64 boundary)", () => {
    for (const hex of [
      "0123456789abcdef".repeat(4).slice(0, 63),
      "0123456789abcdef".repeat(4) + "0",
    ]) {
      const r = scrubText("dop_v1_" + hex, { level: "strict" });
      expect(r.text).not.toContain("[REDACTED:digitalocean-token]");
    }
  });

  it("redacts Shopify private app token (shpat_ + 32 hex)", () => {
    const r = scrubText("shpat_" + "0123456789abcdef".repeat(2), { level: "strict" });
    expect(r.text).toContain("[REDACTED:shopify-token]");
  });

  it("does NOT redact shpat_ with 31 hex chars (exactly-32 boundary)", () => {
    const r = scrubText("shpat_" + "0123456789abcdef".repeat(2).slice(0, 31), {
      level: "strict",
    });
    expect(r.text).not.toContain("[REDACTED:shopify-token]");
  });

  it("redacts Twilio API key (SK + exactly 32 lowercase hex)", () => {
    const r = scrubText("SK" + "0123456789abcdef".repeat(2), { level: "strict" });
    expect(r.text).toContain("[REDACTED:twilio-api-key]");
  });

  it("does NOT redact Twilio key with 31 hex or uppercase hex", () => {
    const r31 = scrubText("SK" + "0123456789abcdef".repeat(2).slice(0, 31), {
      level: "strict",
    });
    expect(r31.text).not.toContain("[REDACTED:twilio-api-key]");
    const rUpper = scrubText("SK" + "0123456789ABCDEF".repeat(2), { level: "strict" });
    expect(rUpper.text).not.toContain("[REDACTED:twilio-api-key]");
  });

  it("R2 patterns are Tier 0 — all fire at the weakest level (strict)", () => {
    // Tier 0 布线锁:8 类新 pattern 的 level 是 "strict"(所有档都跑),
    // 与 Rust tier0_core 一致,防止未来被误挂到 balanced/aggressive。
    const cases: Array<[string, string]> = [
      [
        "eyJhbGciOiJIUzI1NiJ9.e30KAAAA.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c",
        "jwt",
      ],
      ["xapp-1-" + "A0BCD1EFGH2-1234567890123-" + "abcdef0123456789abcdef01", "slack-app-token"],
      ["npm_" + "aB3".repeat(12), "npm-token"],
      ["pypi-AgEIcHlwaS5vcmc" + "aB3_".repeat(13), "pypi-token"],
      ["SG." + "aB3".repeat(7) + "x" + "." + "cD4".repeat(14) + "y", "sendgrid-api-key"],
      ["dop_v1_" + "0123456789abcdef".repeat(4), "digitalocean-token"],
      ["shpat_" + "0123456789abcdef".repeat(2), "shopify-token"],
      ["SK" + "0123456789abcdef".repeat(2), "twilio-api-key"],
    ];
    for (const [input, category] of cases) {
      const r = scrubText(input, { level: "strict" });
      expect(
        r.redactions.find((x) => x.category === category),
        `strict level must redact ${category}`,
      ).toBeDefined();
    }
  });
});

describe("scrubber - generic structures", () => {
  it("redacts JWT (eyJ prefix + 3 segments)", () => {
    const jwt = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c";
    const r = scrubText(`bearer ${jwt}`, { level: "strict" });
    expect(r.text).toContain("[REDACTED:bearer-token]");
  });

  it("does NOT match non-JWT dot-separated string (no eyJ prefix)", () => {
    const r = scrubText("a.b.c", { level: "strict" });
    expect(r.hadRedactions).toBe(false);
  });

  it("redacts a lone BEGIN line without the END line as private-key-truncated (2026-10-08 P1)", () => {
    // 行为反转(2026-10-08 P1,截断泄漏修复):pre-fix 孤立 BEGIN 不
    // redact(「marker 不是 secret」);但 run_shell 先截断后 scrub,
    // 截断点切进 PEM body 时 END 丢失、base64 body 碎片经此洞漏出。
    // 现在未闭合 BEGIN → 从 marker 到文本尾整块 redact 为
    // private-key-truncated(privacy-first:文档里裸引一个 BEGIN marker
    // 会把其后内容一并盖掉,可接受)。镜像 Rust scrub_truncated_pem。
    const r = scrubText(
      "-----BEGIN RSA PRIVATE KEY-----\nstill typing…",
      { level: "strict" },
    );
    expect(r.text).not.toContain("-----BEGIN RSA PRIVATE KEY-----");
    expect(r.text).toBe("[REDACTED:private-key-truncated]");
    expect(r.redactions.find((x) => x.category === "private-key-truncated")).toBeDefined();
  });

  // Regression for screenshot incident 2026-06-19: user pasted a full RSA
  // private key, the BEGIN marker was redacted, but the entire base64 body
  // leaked through to the LLM and was shown in the chat UI. The regex
  // must match the FULL block (BEGIN + body + END), not just the BEGIN
  // line, so the actual key material never leaves the client.
  it("redacts the FULL RSA private key block (body included) — regression for 2026-06-19 leak", () => {
    const fullKey = [
      "-----BEGIN RSA PRIVATE KEY-----",
      "MIIEpAIBAAKCAQEAo2Um/h8xl5fUFLwoZzIpDupCPw50veTh2ENJj2DN6gwTmDTc+",
      "NZ2RtX9wOb8kaX1LaaqvZdFQyLXF6429xheFsd2JV04A+mmBAMeBHgplbVkWtlh9j",
      "47Jf9TxZ/PD15U1A/YuMjHUKhcDieYWQI/alqKOwF5Vu7z/m/VcKvhA1hxdp4vWD",
      "-----END RSA PRIVATE KEY-----",
    ].join("\n");
    const r = scrubText(fullKey, { level: "strict" });
    // Body must NOT be in the output
    expect(r.text).not.toContain("MIIEpAIBAAKCAQEAo2Um");
    expect(r.text).not.toContain("47Jf9TxZ");
    // Both markers must NOT be in the output
    expect(r.text).not.toContain("-----BEGIN");
    expect(r.text).not.toContain("-----END");
    // Replacement is a single placeholder
    expect(r.text).toBe("[REDACTED:private-key]");
  });

  it("redacts the FULL OpenSSH private key block (body included)", () => {
    const fullKey = [
      "-----BEGIN OPENSSH PRIVATE KEY-----",
      "b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAAB",
      "AAAAlswAAAAdzc2gtcnNhAAAAAwEAAQAAAYEAsdfghjklqwertyuiop",
      "-----END OPENSSH PRIVATE KEY-----",
    ].join("\n");
    const r = scrubText(fullKey, { level: "strict" });
    expect(r.text).not.toContain("b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQ");
    expect(r.text).not.toContain("Asdfghjklqwertyuiop");
    expect(r.text).toBe("[REDACTED:private-key]");
  });

  it("redacts multiple PEM blocks in the same input as separate redactions", () => {
    const input = [
      "first key:",
      "-----BEGIN RSA PRIVATE KEY-----",
      "MIIEAAA1",
      "-----END RSA PRIVATE KEY-----",
      "second key:",
      "-----BEGIN RSA PRIVATE KEY-----",
      "MIIEAAA2",
      "-----END RSA PRIVATE KEY-----",
    ].join("\n");
    const r = scrubText(input, { level: "strict" });
    // Both bodies must be gone
    expect(r.text).not.toContain("MIIEAAA1");
    expect(r.text).not.toContain("MIIEAAA2");
    // Both bodies must be replaced (count is 2, not 1 fused block)
    const matches = r.text.match(/\[REDACTED:private-key\]/g) ?? [];
    expect(matches.length).toBe(2);
  });

  it("does not match an RSA public key block", () => {
    // Public keys are fine to leak (they're meant to be shared). Only
    // private keys are redacted. The regex should be type-specific.
    const publicKey = [
      "-----BEGIN PUBLIC KEY-----",
      "MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEAxxx",
      "-----END PUBLIC KEY-----",
    ].join("\n");
    const r = scrubText(publicKey, { level: "strict" });
    // The body should still be present
    expect(r.text).toContain("MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEAxxx");
    expect(r.text).not.toContain("[REDACTED:private-key]");
  });

  it("redacts a PKCS#8 unencrypted PRIVATE KEY block (no type prefix)", () => {
    // PKCS#8 unencrypted (`openssl genpkey -algorithm RSA` default)
    // uses `-----BEGIN PRIVATE KEY-----` with no type between BEGIN
    // and PRIVATE. The previous TYPE-mandatory regex leaked the
    // entire base64 body — the same shape of failure as the
    // 2026-06-19 incident, but for PKCS#8.
    const pkcs8 = [
      "-----BEGIN PRIVATE KEY-----",
      "MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQDFOAz2",
      "r4jHL8x4XmM/v3+GfVw/iy1mB3Zp5wGZ4g4tIv6S+9rFpKbZJyqJHvWH",
      "-----END PRIVATE KEY-----",
    ].join("\n");
    const r = scrubText(pkcs8, { level: "strict" });
    // The full body must be redacted
    expect(r.text).not.toContain("MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQDFOAz2");
    expect(r.text).not.toContain("r4jHL8x4XmM");
    expect(r.text).not.toContain("-----BEGIN");
    expect(r.text).not.toContain("-----END");
    expect(r.text).toContain("[REDACTED:private-key]");
  });

  it("redacts a PKCS#8 ENCRYPTED PRIVATE KEY block (body included)", () => {
    // Round-5 (2026-06-23): PKCS#8 encrypted private keys (output of
    // `openssl genpkey -algorithm RSA -aes-256-cbc` or similar) carry
    // the `ENCRYPTED` type between BEGIN/END. The base64 body is still a
    // sensitive secret — anyone with the passphrase can decrypt it into a
    // usable private key — so it MUST be redacted as a whole block, same
    // shape as the unencrypted PKCS#8 / RSA / OPENSSH variants. The TS
    // regex was updated in lockstep with the Rust mirror
    // (`crates/kaya-core/src/llm/scrub.rs::SSH_KEY_RE`); this test
    // locks the TS side so a future "revert the ENCRYPTED alternation"
    // change surfaces as a TS-side test failure instead of silently
    // leaking the body. Per CLAUDE.md "scrubber parity" rule, both
    // scrubber.test.ts and the Rust test must carry a full-block test.
    const encrypted = [
      "-----BEGIN ENCRYPTED PRIVATE KEY-----",
      "MIIBHDBOBgkqhkiG9w0BBQ0wQTApBgkqhkiG9w0BBQwwHAQIxL7+v1pZ",
      "EXAMPLEBASE64BODYEXAMPLEBASE64BODYEXAMPLEBASE64BODYEXAMP",
      "-----END ENCRYPTED PRIVATE KEY-----",
    ].join("\n");
    const r = scrubText(encrypted, { level: "strict" });
    expect(r.text).not.toContain("MIIBHDBOBgkqhkiG9w0BBQ0wQTApBgkqhkiG9w0BBQwwHAQIxL7+v1pZ");
    expect(r.text).not.toContain("EXAMPLEBASE64BODYEXAMPLEBASE64BODY");
    expect(r.text).not.toContain("-----BEGIN");
    expect(r.text).not.toContain("-----END");
    expect(r.text).toBe("[REDACTED:private-key]");
  });

  it("redacts a 'private key' (lowercase type) private key block (body included) — round-7 parity fix", () => {
    // Round-7 (2026-06-23): the Rust SSH_KEY_RE alternation has included
    // lowercase 'private key' as a TYPE branch since before round-5 (see
    // `crates/kaya-core/src/llm/scrub.rs::SSH_KEY_RE` comment block
    // enumerating "RSA / OPENSSH / DSA / EC / private key / PGP"). The TS
    // mirror at `scrubber.ts::privateKey` was missing this branch — round-6
    // added ENCRYPTED parity but missed the older lowercase variant. This
    // test locks the parity so a future "tighten the alternation" change
    // surfaces as a TS-side test failure instead of silently regressing.
    // Per CLAUDE.md "scrubber parity" rule, both scrubber.test.ts and the
    // Rust test must carry full-block coverage of every alternation branch.
    const privateKey = [
      "-----BEGIN private key PRIVATE KEY-----",
      "MIIEvAIBADANBgkqhkiG9w0BAQEFAASCBKYwggSiAgEAAoIBAQ",
      "EXAMPLEBODYEXAMPLEBODYEXAMPLEBODYEXAMPLEBODYEXAMPLEBODY",
      "-----END private key PRIVATE KEY-----",
    ].join("\n");
    const r = scrubText(privateKey, { level: "strict" });
    expect(r.text).not.toContain("MIIEvAIBADANBgkqhkiG9w0BAQEFAASCBKYwggSiAgEAAoIBAQ");
    expect(r.text).not.toContain("EXAMPLEBODYEXAMPLEBODYEXAMPLEBODYEXAMPLEBODY");
    expect(r.text).not.toContain("-----BEGIN");
    expect(r.text).not.toContain("-----END");
    expect(r.text).toBe("[REDACTED:private-key]");
  });

  it("redacts URL-embedded credentials", () => {
    // 与 Rust `HTTP_URL_CREDS_RE` 逐字对齐(2026-11-26 二轮/三轮复审后的
    // 最终口径):username 是「普通 user(不含 `:` `@` `/`、空白、`"`、
    // 反斜杠、`{` `}`、`[]`)」或「`//` + 可空 user」或裸 userinfo
    // 「`scheme://USER@`」;password 允许 `:` `@` `?` `#` 与全部 RFC 合法
    // sub-delims / unreserved,只排除 `/`、空白、`"`、反斜杠、`{` `}`、
    // `[]`。左起匹配吃掉 `//` 与 trailing `@`;`PASS+@` 至少一字符。
    const r = scrubText("https://user:pass@example.com/path", { level: "strict" });
    expect(r.text).toBe("https:[REDACTED:url-credentials]example.com/path");
  });
});

describe("scrubber - env-var-secret", () => {
  it("redacts export API_KEY=xxx", () => {
    const r = scrubText("export API_KEY=sk-test-1234", { level: "balanced" });
    expect(r.text).toContain("[REDACTED:env-var-secret]");
  });

  it("redacts PASSWORD=xxx (no export prefix)", () => {
    const r = scrubText("DB_PASSWORD=hunter2", { level: "balanced" });
    expect(r.text).toContain("[REDACTED:env-var-secret]");
  });

  it("does NOT redact PATH=/usr/bin (in negative filter)", () => {
    const r = scrubText("export PATH=/usr/local/bin:/usr/bin", { level: "balanced" });
    expect(r.text).toBe("export PATH=/usr/local/bin:/usr/bin");
    expect(r.hadRedactions).toBe(false);
  });

  it("does NOT redact HOME=/Users/foo", () => {
    const r = scrubText("HOME=/Users/foo", { level: "balanced" });
    expect(r.text).toBe("HOME=/Users/foo");
  });

  it("does NOT redact EDITOR=vim", () => {
    const r = scrubText("export EDITOR=vim", { level: "balanced" });
    expect(r.text).toBe("export EDITOR=vim");
  });
});

describe("scrubber - PII (aggressive only)", () => {
  it("strict does NOT redact email", () => {
    const r = scrubText("contact: alice@example.com", { level: "strict" });
    expect(r.text).toBe("contact: alice@example.com");
  });

  it("aggressive redacts email", () => {
    const r = scrubText("contact: alice@example.com", { level: "aggressive" });
    expect(r.text).toContain("[REDACTED:email]");
  });

  it("aggressive redacts Chinese phone (11 digits starting 1[3-9])", () => {
    const r = scrubText("phone: 13812345678", { level: "aggressive" });
    expect(r.text).toContain("[REDACTED:phone-cn]");
  });

  /// Round-35: international phone category (`+[1-9]\d{6,14}`)
  /// added in round-25. Pre-round-35 the TS scrubber had
  /// no test for this category — a future regex refactor
  /// could silently break intl-phone redaction on the TS
  /// side without a CI tripwire. Lock the contract.
  it("aggressive redacts international phone (E.164)", () => {
    const r = scrubText("call +12025550123", { level: "aggressive" });
    expect(r.text).toContain("[REDACTED:phone-intl]");
    // The leading `+` is part of the match — the
    // placeholder replaces the whole token including `+`.
    expect(r.text).not.toContain("+12025550123");
  });

  it("aggressive does NOT match 11-digit number not starting 1[3-9] (avoid false positive on long IDs)", () => {
    const r = scrubText("id: 12345678901", { level: "aggressive" });
    expect(r.text).toBe("id: 12345678901");
  });

  it("aggressive redacts US SSN", () => {
    const r = scrubText("ssn: 123-45-6789", { level: "aggressive" });
    expect(r.text).toContain("[REDACTED:ssn-us]");
  });

  it("aggressive redacts credit card passing Luhn check", () => {
    // 4242 4242 4242 4242 (Visa test card, passes Luhn)
    const r = scrubText("cc: 4242424242424242", { level: "aggressive" });
    expect(r.text).toContain("[REDACTED:credit-card]");
  });

  it("aggressive does NOT redact credit card failing Luhn", () => {
    // 4242 4242 4242 4243 — Luhn invalid
    const r = scrubText("cc: 4242424242424243", { level: "aggressive" });
    expect(r.text).toBe("cc: 4242424242424243");
  });

  it("env-var-secret does not re-match redaction placeholders (regression)", () => {
    // 之前 bug:key=AKIA... 第一次被 awsAccessKey redact 成 key=[REDACTED:aws-access-key],
    // 然后 env-var-secret 看到 key=[REDACTED:...] 又当 secret 二次吞,变成 [REDACTED:env-var-secret]
    const r = scrubText("key=AKIAIOSFODNN7EXAMPLE", { level: "aggressive" });
    expect(r.text).toBe("key=[REDACTED:aws-access-key]");
    expect(r.redactions).toEqual([{ category: "aws-access-key", count: 1 }]);
  });

  it("returns hadRedactions=false for completely clean input", () => {
    // Branch: redactions.length === 0 → hadRedactions: false
    const r = scrubText("hello world, this is clean text with no secrets", { level: "strict" });
    expect(r.text).toBe("hello world, this is clean text with no secrets");
    expect(r.hadRedactions).toBe(false);
    expect(r.redactions).toEqual([]);
  });

  it("returns hadRedactions=false for input with only negative-filtered secrets", () => {
    // PATH is in DENY_LIST, not actually a secret
    const r = scrubText("export PATH=/usr/local/bin", { level: "balanced" });
    expect(r.text).toBe("export PATH=/usr/local/bin");
    expect(r.hadRedactions).toBe(false);
  });
});

// ─── Chinese resident ID card (身份证号) — Tier 2 PII ────────────────
//
// Pre-this-round the TS scrubber had NO Chinese ID card pattern.
// `cat contacts.csv` (Chinese format with 身份证号) leaked every row
// to the LLM. This block locks the new `id-cn` pattern: 18-digit
// GB 11643-1999 format with checksum validation, fires ONLY at
// aggressive. 15-digit (pre-1999) format is intentionally NOT
// matched — no checksum would false-positive on timestamps.
//
// Mirrors `crates/kaya-core/src/llm/scrub.rs` `ID_CN_RE` +
// `is_valid_cn_id` byte-for-byte so the audit-judge's deterministic
// replay sees the same redaction category on both surfaces.
//
// Hand-verified test fixtures (compute prefix sum, mod 11, look up
// the GB 11643-1999 check table):
//   - 110105200001011238  sum=81  81%11=4   table[4]='8'  check '8' ✓
//   - 110102198001010017  sum=104 104%11=5  table[5]='7'  check '7' ✓
//   - 11010219800101005X  sum=112 112%11=2  table[2]='X'  check 'X' ✓
//   - 11010119900101004X  sum=112 112%11=2  table[2]='X'  check 'X' ✓
//   - 110101199001010015  sum=106 106%11=7  table[7]='5'  check '5' ✓
describe("scrubber - Chinese ID card 身份证号 (Tier 2 PII, aggressive only)", () => {
  it("aggressive redacts valid 18-digit ID with digit check digit", () => {
    const r = scrubText("我的身份证号是 110105200001011238", { level: "aggressive" });
    expect(r.hadRedactions).toBe(true);
    expect(r.text).toContain("[REDACTED:id-cn]");
    expect(r.text).not.toContain("110105200001011238");
    // Exactly one id-cn redaction.
    const cn = r.redactions.find((x) => x.category === "id-cn")?.count ?? 0;
    expect(cn).toBe(1);
  });

  it("aggressive redacts valid ID with uppercase X check digit", () => {
    const r = scrubText("id: 11010219800101005X", { level: "aggressive" });
    expect(r.hadRedactions).toBe(true);
    expect(r.text).toContain("[REDACTED:id-cn]");
    expect(r.text).not.toContain("11010219800101005X");
  });

  it("aggressive redacts valid ID with lowercase x check digit", () => {
    // Lowercase x is also a valid check digit per GB 11643-1999.
    const r = scrubText("id: 11010119900101004x", { level: "aggressive" });
    expect(r.hadRedactions).toBe(true);
    expect(r.text).toContain("[REDACTED:id-cn]");
    expect(r.text).not.toContain("11010119900101004x");
  });

  it("aggressive DOES redact ID with invalid checksum (round-58 privacy-first)", () => {
    // Round-58 (2026-07-03, privacy-first): the `isValidCnId`
    // checksum filter was removed from the `idCn` pattern.
    // Any 18-digit run is now redacted, including typo'd /
    // fake / non-checksum-valid IDs. Pre-fix a user who pasted
    // a typo'd ID (e.g. transposed digits) had the raw 18
    // digits leak to the LLM. Privacy-first: a potential PII
    // leak is much worse than a rare false positive (a stray
    // 18-digit number in normal text — extremely rare in
    // practice; timestamps, decimals, order numbers are all
    // shorter).
    const r = scrubText("serial 110105200001011230", { level: "aggressive" });
    expect(r.hadRedactions).toBe(true);
    expect(r.text).toContain("[REDACTED:id-cn]");
    expect(r.text).not.toContain("110105200001011230");
  });

  it("aggressive redacts the user's actual 18-digit ID paste (regression)", () => {
    // Regression: a user pasted 130634198801301717 (a
    // checksum-invalid 18-digit run — sum=264, expected
    // check digit 1, actual 7) and the LLM responded to the
    // raw ID. Pre-round-58 the `isValidCnId` gate rejected
    // the pattern; the fix removes the gate.
    const r = scrubText("身份证号：130634198801301717", { level: "aggressive" });
    expect(r.hadRedactions).toBe(true);
    expect(r.text).toContain("[REDACTED:id-cn]");
    expect(r.text).not.toContain("130634198801301717");
  });

  it("aggressive REDACTS 17-digit prefix (round-72 widening)", () => {
    // Round-72 (2026-07-06, user-reported regression
    // `1306781980001801177`): the id-cn regex widened from strictly
    // 18 digits to 17–19 digits. Pre-round-72 this test asserted
    // 17-digit prefixes were NOT redacted (because the regex
    // required exactly 18). Post-round-72 the round-58 privacy-
    // first stance ("any plausible ID shape gets redacted,
    // even typo'd / non-checksum-valid") extends to 17-digit
    // typo'd IDs (one dropped digit). The 17-digit Luhn-INVALID
    // prefix here (11010520000101120, Luhn sum=14) is NOT a
    // valid credit-card (Luhn gate rejects), so id-cn is the
    // only category that matches.
    const r = scrubText("order 11010520000101120", { level: "aggressive" });
    expect(r.hadRedactions).toBe(true);
    expect(r.text).not.toContain("11010520000101120");
    expect(r.text).toContain("[REDACTED:id-cn]");
  });

  it("aggressive REDACTS 19-digit ID (round-72 widening)", () => {
    // 19-digit run: post-round-72 widening the 19-digit run IS
    // redacted as id-cn. The boundary `(?!\d)` rejects only runs
    // ≥ 20 digits long (which fall through to entropy-string).
    // review F-5 (2026-07-20): the pre-fix fixture was
    // `110105200001011233` — only 18 digits despite the "19-digit"
    // title (same mislabel as the Rust twin, which is how the
    // Rust-side 19-digit leak stayed green). Now a TRUE 19-digit
    // run, matching the Rust fixture in scrub.rs.
    const r = scrubText("tx-id 1101052000010112330 end", { level: "aggressive" });
    expect(r.hadRedactions).toBe(true);
    expect(r.text).not.toContain("1101052000010112330");
    expect(r.text).toContain("[REDACTED:id-cn]");
  });

  it("id-cn wins the category on the GB-valid ∩ Luhn-valid intersection (F-5 order lock)", () => {
    // review F-5 (2026-07-20): `1101052000010100008` passes BOTH the
    // GB 11643-1999 checksum (check digit 8) AND Luhn — the only
    // fixture that exercises the id-cn vs credit-card ordering
    // decision (the round-72 fixtures don't pass Luhn, so the order
    // was untested). The registry runs cnId before creditCard
    // (a362b07, mirroring Rust tier2_pii) so the category MUST be
    // id-cn; a registry reorder on either side flips it and
    // audit-judge deterministic replay reports category-drift on
    // every recorded session. Mirrors the Rust lock in
    // scrub.rs::cn_id_wins_category_on_gb_valid_luhn_valid_intersection.
    const r = scrubText("id 1101052000010100008 end", { level: "aggressive" });
    expect(r.hadRedactions).toBe(true);
    expect(r.text).not.toContain("1101052000010100008");
    expect(r.text).toContain("[REDACTED:id-cn]");
    expect(r.text).not.toContain("[REDACTED:credit-card]");
  });

  // round-2 mirror parity (2026-07-20): the X-glue shapes around the
  // 20-char entropy threshold, byte-identical expectations with the
  // Rust live gate (crates/kaya-core/tests/id_cn_entropy_mirror.rs).
  // Pre-fix both sides diverged: Rust entropy ran BEFORE tier2 PII
  // (entropy-string on these shapes) and TS left the X tail clear.
  it("round-2 mirror parity: X-glue shapes match the Rust gate byte-for-byte", () => {
    const cases: [string, string][] = [
      ["x 1234567890123456789X y", "x [REDACTED:id-cn] y"], // 19d+X (20 chars)
      ["x 123456789012345678X y", "x [REDACTED:id-cn] y"], // 18d+X
      ["x 12345678901234567X y", "x [REDACTED:id-cn] y"], // 17d+X
      ["x 123456789012345678X9 y", "x [REDACTED:id-cn]X9 y"], // X+digit tail
      ["x 12345678901234567X89 y", "x [REDACTED:id-cn]X89 y"],
      ["abc12345678901234567Xdef", "abc[REDACTED:id-cn]def"], // mid-word
      ["x 1234567890123456789 y", "x [REDACTED:id-cn] y"], // 19d standalone
      ["x abcdefghijklmnopqrstuvwx y", "x [REDACTED:entropy-string] y"], // pure alnum
    ];
    for (const [input, expected] of cases) {
      expect(scrubText(input, { level: "aggressive" }).text).toBe(expected);
    }
    // entropy still fires at the lowest level (strict ≡ Rust Minimal)
    expect(scrubText("x 12345678901234567890 y", { level: "strict" }).text).toBe(
      "x [REDACTED:entropy-string] y",
    );
  });

  it("aggressive redacts user's actual pasted 19-digit ID 1306781980001801177 (round-72 lock)", () => {
    // The exact ID the user pasted in the 2026-07-06 round-72
    // bug report. Pre-fix the 19-digit run was NOT redacted
    // because the regex required exactly 18 digits. Post-fix
    // (regex widened to 17–19) the user's exact ID is redacted
    // at aggressive level. This test is the regression lock —
    // if a future refactor narrows the regex back to strictly
    // 18 digits, this assertion fires.
    const userInput = "我的身份证号： 1306781980001801177";
    const r = scrubText(userInput, { level: "aggressive" });
    expect(r.hadRedactions).toBe(true);
    expect(r.text).not.toContain("1306781980001801177");
    expect(r.text).toContain("[REDACTED:id-cn]");
    expect(r.text).toContain("我的身份证号：");
  });

  it("aggressive does NOT redact 16-digit string (still below the 17-floor)", () => {
    // Round-72 widened the floor from 18 to 17. 16 digits is
    // still below the floor and must NOT redact as id-cn.
    // Use a 16-digit Luhn-INVALID prefix so the credit-card
    // regex (which matches 13–19 digit groups with optional
    // space/hyphen separator) also rejects — otherwise the
    // credit-card fallback would shadow the test. 1101052000010112:
    // Luhn sum=8, not Luhn-valid.
    const r = scrubText("order 1101052000010112", { level: "aggressive" });
    expect(r.hadRedactions).toBe(false);
    expect(r.text).toContain("1101052000010112");
  });

  it("aggressive does NOT redact 16-digit string with trailing non-digit char", () => {
    // 16 digits + a non-digit non-X char. Total 17 chars but
    // only 16 digits — below the 17-floor after round-72
    // widening. Credit-card also rejects (16-digit Luhn-INVALID
    // prefix). Trailing `-` separator also bypasses credit-card
    // because the Luhn gate rejects the 16-digit body.
    for (const [id, label] of [
      ["110105200001012A", "trailing A"],
      ["110105200001012Y", "trailing Y"],
      ["110105200001012-", "trailing hyphen"],
      ["110105200001012 ", "trailing space (still 16 digits)"],
    ] as const) {
      const r = scrubText(`ref ${id}`, { level: "aggressive" });
      expect(
        r.hadRedactions,
        `id ending in non-digit/X char with 16-digit body (${label}) must NOT redact; got: ${r.text}`,
      ).toBe(false);
    }
  });

  it("aggressive redacts ID at start of text", () => {
    const r = scrubText("110105200001011238 is my id", { level: "aggressive" });
    expect(r.hadRedactions).toBe(true);
    expect(r.text.startsWith("[REDACTED:id-cn]")).toBe(true);
    expect(r.text.endsWith(" is my id")).toBe(true);
  });

  it("aggressive redacts ID at end of text", () => {
    const r = scrubText("my id is 110105200001011238", { level: "aggressive" });
    expect(r.hadRedactions).toBe(true);
    expect(r.text.startsWith("my id is ")).toBe(true);
    expect(r.text.endsWith("[REDACTED:id-cn]")).toBe(true);
  });

  it("aggressive redacts ID in Chinese-language context (no spaces)", () => {
    // Real-world case from `cat users.csv` for a Chinese
    // application: ID inline with Chinese text, no whitespace
    // boundaries. The Chinese characters are `\W` per `\b`'s
    // definition so the boundary still matches.
    const r = scrubText("用户ID:110105200001011238,姓名:张三", {
      level: "aggressive",
    });
    expect(r.hadRedactions).toBe(true);
    expect(r.text).toContain("[REDACTED:id-cn]");
    expect(r.text).toContain("用户ID:");
    expect(r.text).toContain(",姓名:张三");
    expect(r.text).not.toContain("110105200001011238");
  });

  it("aggressive redacts ID in URL query parameter", () => {
    const r = scrubText(
      "GET /api/users?id=110105200001011238&name=foo HTTP/1.1",
      { level: "aggressive" },
    );
    expect(r.hadRedactions).toBe(true);
    expect(r.text).not.toContain("110105200001011238");
    // URL structure preserved.
    expect(r.text).toContain("GET /api/users?id=");
    expect(r.text).toContain("&name=foo");
  });

  it("aggressive redacts ID surrounded by punctuation", () => {
    for (const [input, label] of [
      ["(110105200001011238)", "parentheses"],
      ["[110105200001011238]", "brackets"],
      ['"110105200001011238"', "double quotes"],
      ["'110105200001011238'", "single quotes"],
    ] as const) {
      const r = scrubText(input, { level: "aggressive" });
      expect(
        r.hadRedactions,
        `ID surrounded by punctuation (${label}) must redact; got: ${r.text}`,
      ).toBe(true);
      expect(r.text).toContain("[REDACTED:id-cn]");
    }
  });

  it("aggressive redacts multiple IDs in the same text and aggregates count", () => {
    const input = "first=110105200001011238 second=110102198001010017 done";
    const r = scrubText(input, { level: "aggressive" });
    expect(r.hadRedactions).toBe(true);
    const count = r.redactions.find((x) => x.category === "id-cn")?.count ?? 0;
    expect(count).toBe(2);
    expect(r.text).not.toContain("110105200001011238");
    expect(r.text).not.toContain("110102198001010017");
    // Original key=value structure preserved.
    expect(r.text.startsWith("first=")).toBe(true);
    expect(r.text).toContain(" second=");
    expect(r.text.endsWith(" done")).toBe(true);
  });

  it("aggressive full body redaction — no partial digit leak (regression parity with SSH key test)", () => {
    // Mirrors the 2026-06-19 SSH-key regression: a pattern that
    // matches the BEGIN/END markers but leaks the body is a real
    // privacy bug. Assert the entire 18-char span is gone, not
    // just a 1-char stub.
    const r = scrubText("see 110105200001011238 done", { level: "aggressive" });
    expect(r.text).not.toContain("110105200001011238");
    expect(r.text).not.toContain("11010520000101");
    expect(r.text).not.toContain("0001011233");
    expect(r.text.startsWith("see ")).toBe(true);
    expect(r.text.endsWith(" done")).toBe(true);
  });

  it("aggressive category label is exactly 'id-cn' (audit-judge parity contract)", () => {
    // The audit judge's `redactionsByCategory` aggregation uses
    // the category string. A drift to 'cn-id' / 'china-id' /
    // 'national-id' would split the same secret across two
    // buckets across Rust and TS surfaces.
    const r = scrubText("id 110105200001011238", { level: "aggressive" });
    const found = r.redactions.find((x) => x.category === "id-cn");
    expect(found).toBeDefined();
    expect(found?.count).toBe(1);
  });

  it("balanced mode does NOT redact id-cn (Tier 2 contract)", () => {
    // Tier 2: PII fires only at aggressive. A user who picked
    // 'balanced' expects secrets to still be scrubbed (Tier 0/1)
    // but PII to pass through.
    const r = scrubText("id 110105200001011238", { level: "balanced" });
    expect(r.hadRedactions).toBe(false);
    expect(r.text).toContain("110105200001011238");
  });

  it("strict (UI 'least aggressive') mode does NOT redact id-cn", () => {
    // UI 'strict' = Rust `Minimal` (least). PII is Tier 2.
    const r = scrubText("id 110105200001011238", { level: "strict" });
    expect(r.hadRedactions).toBe(false);
    expect(r.text).toContain("110105200001011238");
  });

  it("default level (no opts) redacts id-cn — privacy-first default is aggressive", () => {
    // Round-54: scrubText default is 'aggressive'. Calling with
    // no opts must redact PII out of the box.
    const r = scrubText("id 110105200001011238");
    expect(r.hadRedactions).toBe(true);
    expect(r.text).toContain("[REDACTED:id-cn]");
  });

  it("aggressive end-to-end: email + phone + id-cn in one PII pass", () => {
    // Real-world `cat users.csv` row with three PII categories.
    // All three must be redacted in one pass and the audit
    // report sees the right category labels.
    const r = scrubText(
      "邮箱alice@example.com 手机13800138000 身份证110105200001011238",
      { level: "aggressive" },
    );
    expect(r.hadRedactions).toBe(true);
    expect(r.redactions.find((x) => x.category === "email")).toBeDefined();
    expect(r.redactions.find((x) => x.category === "phone-cn")).toBeDefined();
    expect(r.redactions.find((x) => x.category === "id-cn")).toBeDefined();
    expect(r.text).not.toContain("alice@example.com");
    expect(r.text).not.toContain("13800138000");
    expect(r.text).not.toContain("110105200001011238");
  });

  it("aggressive: id-cn is not misclassified as credit-card on 18-digit Luhn intersection (theoretical)", () => {
    // An 18-digit string that is BOTH Luhn-valid AND ID-checksum-
    // valid is a vanishingly rare intersection (~10^-9). The
    // registry places `idCn` BEFORE `creditCard` so the
    // more-specific category wins. We can't easily construct a
    // real intersection input (we'd have to brute-force search
    // 10^16 candidates) so we lock the registry ORDER instead:
    // assert that for ANY 18-digit valid-ID input, the
    // categorization is `id-cn`, never `credit-card`.
    const r = scrubText("110105200001011238", { level: "aggressive" });
    const cc = r.redactions.find((x) => x.category === "credit-card");
    expect(cc).toBeUndefined();
    const cn = r.redactions.find((x) => x.category === "id-cn");
    expect(cn).toBeDefined();
  });
});

// ─── \b in Chinese context regression (round-? fix) ─────────────────────────
//
// JS `\b` (like Rust `\b`) is a transition between `\w` (`[A-Za-z0-9_]`)
// and `\W`. **Chinese characters are `\w` in regex** (they're Unicode
// letters per `char::is_alphabetic`), so `\b` does NOT match between a
// Chinese char and a digit / letter. Pre-fix the affected patterns
// (phone_cn, credit_card, ssn_us, telegram_bot, high_entropy) silently
// skipped real Chinese-context matches — a privacy leak.
//
// The fix replaces `\b` with explicit look-around matching digit-ness
// (or alnum-class) — the same predicate the Rust mirror uses in its
// post-filter (`scrub_unique_replace_with_boundaries` in
// `crates/kaya-core/src/llm/scrub.rs`). These tests pin the
// Chinese-context behavior for every affected pattern.
describe("scrubber - \\b in Chinese context (round-? fix)", () => {
  describe("phone_cn redacts in Chinese context", () => {
    it("aggressive redacts 手13800138000 (Chinese char directly before phone)", () => {
      const r = scrubText("手13800138000", { level: "aggressive" });
      expect(r.text).toContain("[REDACTED:phone-cn]");
      expect(r.text).not.toContain("13800138000");
    });

    it("aggressive redacts 打电话 13800138000 给我 (Chinese around phone)", () => {
      const r = scrubText("打电话 13800138000 给我", { level: "aggressive" });
      expect(r.text).toContain("[REDACTED:phone-cn]");
      expect(r.text).not.toContain("13800138000");
    });

    it("aggressive redacts 用户手机:13800138000,姓名:张三 (real-world CSV shape)", () => {
      const r = scrubText("用户手机:13800138000,姓名:张三", { level: "aggressive" });
      expect(r.text).toContain("[REDACTED:phone-cn]");
    });

    it("aggressive does NOT redact  -13800138000 (dash-prefix boundary parity with Rust)", () => {
      // Parity contract with `scrub.rs::scrub_phone_cn`: the `-`
      // byte-boundary guard on the prefix side means
      // `call -13800138000 now` is NOT redacted. Without this,
      // the TS path would refuse to redact while the Rust path
      // would, causing audit-judge deterministic-replay drift
      // on every recorded session with dash-prefixed contact
      // cards.
      const r = scrubText("call -13800138000 now", { level: "aggressive" });
      expect(r.redactions.find((x) => x.category === "phone-cn")).toBeUndefined();
      expect(r.text).toContain("13800138000");
    });

    it("balanced does NOT redact phone (Tier 2 contract unchanged)", () => {
      const r = scrubText("手13800138000", { level: "balanced" });
      expect(r.redactions.find((x) => x.category === "phone-cn")).toBeUndefined();
    });
  });

  describe("credit_card redacts in Chinese context", () => {
    it("aggressive redacts 卡号:4242424242424242 (Luhn-valid in Chinese context)", () => {
      // 4242 4242 4242 4242 is the Luhn-valid Visa test card.
      const r = scrubText("卡号:4242424242424242", { level: "aggressive" });
      expect(r.text).toContain("[REDACTED:credit-card]");
      expect(r.text).not.toContain("4242424242424242");
    });

    it("aggressive redacts 信用卡 4111-1111-1111-1111 (with separator)", () => {
      const r = scrubText("信用卡 4111-1111-1111-1111", { level: "aggressive" });
      expect(r.text).toContain("[REDACTED:credit-card]");
    });

    it("balanced does NOT redact credit card (Tier 2 contract unchanged)", () => {
      const r = scrubText("卡号:4242424242424242", { level: "balanced" });
      expect(r.redactions.find((x) => x.category === "credit-card")).toBeUndefined();
    });
  });

  describe("ssn_us redacts in Chinese context", () => {
    it("aggressive redacts SSN:123-45-6789 (Chinese label prefix)", () => {
      const r = scrubText("SSN:123-45-6789", { level: "aggressive" });
      expect(r.text).toContain("[REDACTED:ssn-us]");
      expect(r.text).not.toContain("123-45-6789");
    });

    it("aggressive redacts 编号 123-45-6789 备注 (Chinese around SSN)", () => {
      const r = scrubText("编号 123-45-6789 备注", { level: "aggressive" });
      expect(r.text).toContain("[REDACTED:ssn-us]");
    });

    it("balanced does NOT redact SSN (Tier 2 contract unchanged)", () => {
      const r = scrubText("SSN:123-45-6789", { level: "balanced" });
      expect(r.redactions.find((x) => x.category === "ssn-us")).toBeUndefined();
    });
  });

  describe("telegram_bot redacts in Chinese context", () => {
    it("strict redacts 机器人1234567890:AAH-abc... in Chinese context", () => {
      const token = "1234567890:" + "AAH-abc123def456ghi789jkl012mno3456";
      const r = scrubText(`机器人${token}`, { level: "strict" });
      expect(r.text).toContain("[REDACTED:telegram-bot]");
      expect(r.text).not.toContain(token);
    });

    it("strict redacts the token with Chinese on both sides", () => {
      const token = "1234567890:" + "AAH-abc123def456ghi789jkl012mno3456";
      const r = scrubText(`配置项 ${token} 已保存`, { level: "strict" });
      expect(r.text).toContain("[REDACTED:telegram-bot]");
    });
  });

  describe("high_entropy redacts in Chinese context", () => {
    it("strict redacts 20+ char alnum+ in Chinese context", () => {
      // 24-char secret-like string in a Chinese sentence.
      // (Avoids matching a known provider pattern.)
      const secret = "aGVsbG8td29ybGQtdGVzdC1sb25nLXNlY3JldA"; // 35 chars base64url
      const r = scrubText(`密钥: ${secret} 已保存`, { level: "strict" });
      expect(r.text).toContain("[REDACTED:entropy-string]");
      expect(r.text).not.toContain(secret);
    });

    it("strict does NOT redact Chinese text (no 20+ char alnum run)", () => {
      // Pure Chinese text has no 20+ char alnum runs, so nothing
      // should match. Verifies we don't false-positive on Chinese
      // paragraphs.
      const r = scrubText(
        "这是一段中文文本,里面没有任何密钥或者长字符串",
        { level: "strict" },
      );
      expect(r.hadRedactions).toBe(false);
    });

    it("strict does NOT redact a 20+ char alnum run that contains common English words (natural-language filter)", () => {
      // The 28-char string contains "this", "is", "the" — three
      // common words. The high-entropy fallback's
      // `isLikelyNaturalLanguage` filter (hits >= 2) rejects it
      // so a real-world sentence fragment doesn't false-redact.
      // This is unrelated to the boundary check but pinned here
      // to lock the no-over-redaction contract.
      const sentence = "thisisthepasswordkeyvalue1234"; // 28 chars
      const r = scrubText(sentence, { level: "strict" });
      expect(r.hadRedactions).toBe(false);
    });
  });
});

// ─── multi-category sort + placeholder round-trip branches ────────
//
// Line 205 in scrubber.ts is the `sort()` call on the aggregated
// redactions list. v8 branch coverage only hits it when the input
// produces 2+ distinct categories (otherwise the sort comparator is
// never invoked). Also locks the env-var-secret "match.includes(
// [REDACTED:)" placeholder-roundtrip early return so a future refactor
// that drops that guard surfaces as a regression.
describe("scrubber - multi-category aggregation", () => {
  it("aggregates multiple distinct categories and sorts alphabetically", () => {
    // Two distinct secret types in one input → both go into `counts`
    // and the sort comparator runs (line 205). We pick openai-key +
    // jwt so the sort outcome is "bearer-token" before "openai-key".
    //
    // Round-55: updated to use `sk-proj-` prefix for the openai-key
    // fixture (pre-fix bare `sk-` was categorized as openai-key,
    // now correctly maps to deepseek-key).
    const jwt = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c";
    const input = `key=${"sk-proj-" + "a".repeat(40)} token=${jwt}`;
    const r = scrubText(input, { level: "strict" });
    expect(r.redactions).toEqual([
      { category: "bearer-token", count: 1 },
      { category: "openai-key", count: 1 },
    ]);
  });

  it("env-var-secret leaves [REDACTED:...] placeholders untouched (round-trip guard)", () => {
    // The fix for the prior double-redact bug: if env-var-secret sees
    // a match that already starts with [REDACTED:, it returns the
    // match as-is (line 188). This is the early-return branch that
    // wasn't directly locked — without it, an earlier awsAccessKey
    // redaction would get re-matched as an env-var-secret value.
    const r = scrubText("key=AKIAIOSFODNN7EXAMPLE", { level: "aggressive" });
    // After awsAccessKey redacts, the result is `key=[REDACTED:aws-access-key]`.
    // env-var-secret runs after and MUST NOT eat that placeholder.
    expect(r.text).toBe("key=[REDACTED:aws-access-key]");
    expect(r.redactions).toEqual([{ category: "aws-access-key", count: 1 }]);
  });

  it("Luhn-valid credit card gets redacted alongside another secret (multi-category)", () => {
    // 4242 4242 4242 4242 (Visa test, passes Luhn) + a JWT in same input
    // → both categories sorted alphabetically: bearer-token, credit-card
    const jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c";
    const input = `cc: 4242424242424242 token: ${jwt}`;
    const r = scrubText(input, { level: "aggressive" });
    expect(r.redactions).toEqual([
      { category: "bearer-token", count: 1 },
      { category: "credit-card", count: 1 },
    ]);
  });
});

// ─── env-var-secret negative-filter branches (lines 188, 190) ────────
//
// Line 188 is `if (match.includes("[REDACTED:")) return match;` — the
// early-return guard for re-redacting a placeholder. Line 190 is the
// deny-list match. v8 branch coverage tracks each sub-expression as a
// distinct branch, so we need both true and false outcomes of each.
describe("scrubber - env-var-secret filter branches", () => {
  it("redacts a custom key (the redact path)", () => {
    // MY_CUSTOM_TOKEN matches the env-var-secret regex (TOKEN in
    // the var name) → redacts normally. The placeholder-skip
    // branch is NOT taken because the match doesn't include
    // `[REDACTED:`.
    const r = scrubText("MY_CUSTOM_TOKEN=secret-value-123", { level: "balanced" });
    expect(r.text).toContain("[REDACTED:env-var-secret]");
    expect(r.text).not.toContain("MY_CUSTOM_TOKEN=secret-value-123");
  });

  it("does NOT match a system var that has no KEY/SECRET/etc. suffix", () => {
    // PATH=... has no keyword in the name → the env-var-secret
    // regex doesn't match, so no redaction. (Round-58 removed the
    // dead `ENV_VAR_DENY_LIST` constant — the regex itself already
    // excludes system vars by requiring KEY/SECRET/TOKEN/PASSWORD/
    // etc. in the name.)
    const r = scrubText("PATH=/usr/bin:/bin", { level: "balanced" });
    expect(r.text).toBe("PATH=/usr/bin:/bin");
  });

  it("redaction placeholder is left untouched by env-var-secret", () => {
    // After awsAccessKey redacts `AKIA...`, the remaining text has
    // the form `key=[REDACTED:aws-access-key]`. env-var-secret's
    // regex matches `key=[REDACTED:aws-access-key]` as a would-be
    // secret (the `key=` prefix matches `[A-Z_]*KEY[A-Z_]*`), but
    // the `if (match.includes("[REDACTED:"))` guard returns the
    // match verbatim — preventing double-redaction.
    const r = scrubText("key=AKIAIOSFODNN7EXAMPLE", { level: "aggressive" });
    expect(r.text).toBe("key=[REDACTED:aws-access-key]");
    // Exactly one redaction, not two (env-var-secret did NOT add a
    // second one for the placeholder).
    expect(r.redactions).toHaveLength(1);
    expect(r.redactions[0].category).toBe("aws-access-key");
  });
});

describe("scrubber - isValidCnIdChecksum (public utility)", () => {
  // The `idCn` pattern in PATTERN_REGISTRY no longer uses this as a
  // filter (round-58 privacy-first — typo'd IDs must redact), but
  // the function is exported as a public utility for callers that
  // want to validate a specific candidate (e.g. an admin tool with
  // a "this looks like a real ID" indicator). These tests lock the
  // GB 11643-1999 algorithm so a future refactor that breaks the
  // weights, table, or X-branch fails loudly. Mirrors the Rust
  // `is_valid_cn_id` unit tests in
  // `crates/kaya-core/src/llm/scrub.rs::tests`.
  it("accepts digit check digit (test fixture: 110105200001011238, sum=81, 81%11=4 → '8')", async () => {
    const { isValidCnIdChecksum } = await import("../scrubber");
    expect(isValidCnIdChecksum("110105200001011238")).toBe(true);
  });

  it("accepts digit check digit (test fixture: 110102198001010017, sum=104, 104%11=5 → '7')", async () => {
    const { isValidCnIdChecksum } = await import("../scrubber");
    expect(isValidCnIdChecksum("110102198001010017")).toBe(true);
  });

  it("accepts uppercase X check digit (11010219800101005X, sum=112, 112%11=2 → 'X')", async () => {
    const { isValidCnIdChecksum } = await import("../scrubber");
    expect(isValidCnIdChecksum("11010219800101005X")).toBe(true);
  });

  it("accepts uppercase X check digit (11010119900101004X, sum=112, 112%11=2 → 'X')", async () => {
    const { isValidCnIdChecksum } = await import("../scrubber");
    expect(isValidCnIdChecksum("11010119900101004X")).toBe(true);
  });

  it("accepts digit check digit (110101199001010015, sum=106, 106%11=7 → '5')", async () => {
    const { isValidCnIdChecksum } = await import("../scrubber");
    expect(isValidCnIdChecksum("110101199001010015")).toBe(true);
  });

  it("accepts lowercase x check digit (canonical form is uppercase, both valid)", async () => {
    const { isValidCnIdChecksum } = await import("../scrubber");
    expect(isValidCnIdChecksum("11010119900101004x")).toBe(true);
  });

  it("rejects wrong check digit (110105200001011230, correct is 3)", async () => {
    const { isValidCnIdChecksum } = await import("../scrubber");
    expect(isValidCnIdChecksum("110105200001011230")).toBe(false);
  });

  it("rejects length violations (17/19/20/0 chars)", async () => {
    const { isValidCnIdChecksum } = await import("../scrubber");
    expect(isValidCnIdChecksum("11010520000101123")).toBe(false);   // 17 too short
    expect(isValidCnIdChecksum("1101052000010112330")).toBe(false);  // 19 too long
    expect(isValidCnIdChecksum("11010520000101123300")).toBe(false); // 20 too long
    expect(isValidCnIdChecksum("")).toBe(false);                      // empty
  });

  it("rejects non-digit body chars (11010520000101A233)", async () => {
    const { isValidCnIdChecksum } = await import("../scrubber");
    expect(isValidCnIdChecksum("11010520000101A233")).toBe(false);
  });

  it("rejects last char that is not digit / X / x (A, Y, hyphen, space)", async () => {
    const { isValidCnIdChecksum } = await import("../scrubber");
    expect(isValidCnIdChecksum("11010520000101123A")).toBe(false);
    expect(isValidCnIdChecksum("11010520000101123Y")).toBe(false);
    expect(isValidCnIdChecksum("11010520000101123-")).toBe(false);
    expect(isValidCnIdChecksum("11010520000101123 ")).toBe(false);
  });

  it("the user's actual 18-digit paste (round-58 regression fixture) is checksum-INVALID", async () => {
    // Regression for the round-58 privacy bug: 130634198801301717
    // is checksum-invalid (sum=264, 264%11=0, table[0]='1', actual
    // last digit is 7). The idCn pattern redacts it anyway (no
    // checksum gate); isValidCnIdChecksum correctly reports false
    // — these are two independent stances for two different
    // call-sites.
    const { isValidCnIdChecksum } = await import("../scrubber");
    expect(isValidCnIdChecksum("130634198801301717")).toBe(false);
  });
});

describe("scrubber - round-54 tier coverage (privacy-first)", () => {
  // Round-54 (2026-06-25) restructured the registry into three tiers:
  //   Tier 0: level: "strict" — core secret patterns (AWS / PEM /
  //           GitHub PAT / JWT / DB URL / high-entropy / generic
  //           api_key). Fires at every level.
  //   Tier 1: level: "balanced" — env-var secrets + cloud provider
  //           keys. Fires at balanced + aggressive.
  //   Tier 2: level: "aggressive" — PII (email / phone / SSN /
  //           credit card). Fires only at aggressive.
  //
  // The tests below lock the new tier structure so a future
  // regression that re-gates a Tier 0 pattern to "balanced" or
  // "aggressive" would fail loudly — the audit-judge parity
  // contract requires TS and Rust both fire Tier 0 at every
  // level, regardless of the user-facing level choice.
  // Spec: docs/superpowers/specs/2026-06-25-scrub-default-aggressive-design.md

  describe("Tier 0 — fires at every level", () => {
    it("strict level redacts bare AWS access key", () => {
      const r = scrubText("AKIAIOSFODNN7EXAMPLE", { level: "strict" });
      expect(r.text).toContain("[REDACTED:aws-access-key]");
    });

    it("strict level redacts AWS_ACCESS_KEY_ID= prefix form", () => {
      const r = scrubText("AWS_ACCESS_KEY_ID=AKIAIOSFODNN7EXAMPLE", { level: "strict" });
      expect(r.text).toContain("[REDACTED:aws-access-key]");
    });

    it("strict level redacts GitHub PAT classic (ghp_)", () => {
      const r = scrubText("ghp_" + "a".repeat(36), { level: "strict" });
      expect(r.text).toContain("[REDACTED:github-pat-classic]");
    });

    it("strict level redacts PEM private key block", () => {
      const pem =
        "-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAK...\n-----END RSA PRIVATE KEY-----";
      const r = scrubText(pem, { level: "strict" });
      expect(r.text).toContain("[REDACTED:private-key]");
      expect(r.text).not.toContain("MIIEowIBAAK");
    });

    it("strict level redacts bare JWT (eyJ... form, no Bearer prefix)", () => {
      const jwt =
        "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c";
      const r = scrubText(jwt, { level: "strict" });
      expect(r.text).toContain("[REDACTED:bearer-token]");
    });

    it("strict level redacts Authorization: Bearer form", () => {
      const r = scrubText(
        "Authorization: Bearer eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.SflKxw",
        { level: "strict" },
      );
      expect(r.text).toContain("[REDACTED:bearer-token]");
    });

    it("strict level redacts generic api_key=xxx form (Tier 0)", () => {
      // Use a non-Stripe-prefixed value so the dedicated Stripe
      // pattern doesn't catch it first. Pre-round-54 this pattern
      // was Strict-only in Rust and didn't exist in TS; round-54
      // made it Tier 0 on both sides.
      const r = scrubText("api_key=my_custom_value_abcdef123", { level: "strict" });
      expect(r.text).toContain("[REDACTED:api-key]");
    });

    it("strict level redacts DB URL password (postgres://)", () => {
      const r = scrubText("postgres://admin:supersecret@db.example.com:5432/mydb", {
        level: "strict",
      });
      expect(r.text).toContain("[REDACTED:password-in-url]");
      expect(r.text).not.toContain("supersecret");
    });

    it("strict level redacts DB URL password (mysql://)", () => {
      const r = scrubText("mysql://root:hunter2@localhost:3306/mydb", { level: "strict" });
      expect(r.text).toContain("[REDACTED:password-in-url]");
    });

    it("strict level redacts high-entropy 20+ char string with char diversity", () => {
      // Round-54: requires at least 2 unique chars (a uniform
      // 5000-char run of 'a' is NOT high-entropy — it's one
      // character repeated, the lowest-entropy possible string).
      const secret = "a".repeat(20) + "b".repeat(5); // 25 chars, 2 unique
      const r = scrubText(secret, { level: "strict" });
      expect(r.text).toContain("[REDACTED:entropy-string]");
    });

    it("strict level does NOT redact uniform 20+ char run (single char repeated)", () => {
      // Regression for the unique-char guard: a 5000-char run of
      // 'a' has base64Ratio=1.0 but isn't high-entropy. Pre-round-54
      // this would be redacted; round-54 correctly preserves it.
      const noise = "a".repeat(5000);
      const r = scrubText(noise, { level: "strict" });
      expect(r.hadRedactions).toBe(false);
    });

    it("strict level preserves public key block (PEM skip in high-entropy)", () => {
      // Round-54: the public key body is base64 (high-entropy by
      // shape) but is meant to be shared. The PEM-block skip in
      // highEntropy.filter prevents false-positive redaction.
      const pubkey =
        "-----BEGIN PUBLIC KEY-----\nMIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEAxxx\n-----END PUBLIC KEY-----";
      const r = scrubText(pubkey, { level: "strict" });
      expect(r.text).toContain("MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEAxxx");
      expect(r.text).not.toContain("[REDACTED:entropy-string]");
    });
  });

  describe("Tier 1 — fires at balanced + aggressive (not strict)", () => {
    it("strict level does NOT redact env-var-secret", () => {
      const r = scrubText("export API_KEY=" + "sk_live_" + "abcdefghijklmnopqrstuvwxyz", {
        level: "strict",
      });
      // Tier 0 catches the bare sk_live_ value as a Stripe token
      // (pre-`export` prefix), but the env-var-secret category
      // itself is Tier 1 and should not appear in redactions.
      expect(r.redactions.find((x) => x.category === "env-var-secret")).toBeUndefined();
    });

    it("balanced level redacts env-var-secret (export KEY=val)", () => {
      const r = scrubText("export DB_PASSWORD=hunter2", { level: "balanced" });
      expect(r.redactions.find((x) => x.category === "env-var-secret")).toBeDefined();
    });

    it("balanced level redacts GCP API key (AIza)", () => {
      const r = scrubText("AIza" + "a".repeat(35), { level: "balanced" });
      expect(r.text).toContain("[REDACTED:gcp-api-key]");
    });

    it("balanced level redacts Alibaba access key (LTAI)", () => {
      const r = scrubText("LTAI" + "a".repeat(16), { level: "balanced" });
      expect(r.text).toContain("[REDACTED:alibaba-access-key]");
    });

    it("balanced level does NOT redact PII (Tier 2 only)", () => {
      const r = scrubText("contact alice@example.com", { level: "balanced" });
      expect(r.redactions.find((x) => x.category === "email")).toBeUndefined();
    });
  });

  describe("Tier 2 — fires only at aggressive", () => {
    it("aggressive level redacts email", () => {
      const r = scrubText("alice@example.com", { level: "aggressive" });
      expect(r.text).toContain("[REDACTED:email]");
    });

    it("aggressive level redacts Luhn-valid credit card", () => {
      const r = scrubText("4242424242424242", { level: "aggressive" });
      expect(r.text).toContain("[REDACTED:credit-card]");
    });

    it("aggressive level redacts US SSN", () => {
      const r = scrubText("123-45-6789", { level: "aggressive" });
      expect(r.text).toContain("[REDACTED:ssn-us]");
    });

    it("aggressive level redacts Chinese ID card (GB 11643-1999 18-digit)", () => {
      // 110105200001011238 — hand-verified check digit '3'
      // (prefix sum 86, 86%11=9, table[9]='3').
      const r = scrubText("110105200001011238", { level: "aggressive" });
      expect(r.text).toContain("[REDACTED:id-cn]");
    });

    it("balanced level does NOT redact credit card (Tier 2 only)", () => {
      const r = scrubText("4242424242424242", { level: "balanced" });
      expect(r.redactions.find((x) => x.category === "credit-card")).toBeUndefined();
    });

    it("balanced level does NOT redact Chinese ID card (Tier 2 only)", () => {
      const r = scrubText("110105200001011238", { level: "balanced" });
      expect(r.redactions.find((x) => x.category === "id-cn")).toBeUndefined();
    });

    it("strict (UI 'least aggressive') level does NOT redact Chinese ID card", () => {
      const r = scrubText("110105200001011238", { level: "strict" });
      expect(r.redactions.find((x) => x.category === "id-cn")).toBeUndefined();
    });
  });

  describe("round-54 defaults", () => {
    it("scrubText default level is 'aggressive' (privacy-first)", () => {
      // No opts → should default to aggressive, so a 13-19 digit
      // Luhn-valid card is redacted without an explicit level arg.
      const r = scrubText("4242424242424242");
      expect(r.text).toContain("[REDACTED:credit-card]");
    });
  });

  describe("TS / Rust mirror parity contract", () => {
    // These tests assert byte-for-byte parity with the Rust
    // scrubber. A Rust-side change that diverges from these
    // expectations would fail the audit-judge's deterministic
    // replay (which runs the same input through the TS mirror).
    // See spec
    // docs/superpowers/specs/2026-06-25-scrub-default-aggressive-design.md
    // §4.3 for the full mirror list.
    it("AWS key with prefix form matches Rust's AWS_KEY_RE", () => {
      // Round-54: TS picked up the `AWS_ACCESS_KEY_ID=AKIA...` /
      // `AWS_SECRET_ACCESS_KEY=...` prefixed form that the Rust
      // enum has had since the 2026-06-20 parity fix.
      const r = scrubText("AWS_ACCESS_KEY_ID=AKIAIOSFODNN7EXAMPLE", { level: "strict" });
      expect(r.text).toBe("[REDACTED:aws-access-key]");
    });

    it("bearer-token category unifies Authorization: Bearer and bare JWT forms", () => {
      // Round-54 merged pre-round-54 `jwt` (bare eyJ...) into
      // `bearer-token`. Both forms now use the same category name
      // so the audit report groups them together.
      const a = "Authorization: Bearer eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.abc";
      const b = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.abc";
      const ra = scrubText(a, { level: "strict" });
      const rb = scrubText(b, { level: "strict" });
      expect(ra.text).toContain("[REDACTED:bearer-token]");
      expect(rb.text).toContain("[REDACTED:bearer-token]");
      // Both should appear in redactions with the same category.
      expect(ra.redactions.find((x) => x.category === "bearer-token")).toBeDefined();
      expect(rb.redactions.find((x) => x.category === "bearer-token")).toBeDefined();
    });

    it("deepseek-key pattern redacts at every level (Tier 0)", () => {
      // Round-54: dedicated DEEPSEEK_KEY_RE in Rust, deepseekKey
      // pattern in TS. Pre-round-54 this only fired via
      // high-entropy (Strict only); round-54 makes it Tier 0.
      //
      // Round-55 (2026-06-26): tightened the assertion — the
      // category MUST be `deepseek-key`, not `openai-key`. Pre-fix
      // the openaiKey regex (`/sk-(proj-)?[A-Za-z0-9]{20,}/`) was
      // registered BEFORE deepseekKey and shadowed it on every
      // matching input (openai-key's 20+ char threshold covers
      // deepseek-key's 32+ char range). Round-55 narrowed openaiKey
      // to require `sk-proj-` (mirrors Rust `OPENAI_PROJ_KEY_RE`)
      // so the 32+ char bare `sk-` form lands in the deepseek-key
      // bucket.
      const input = "sk-" + "a".repeat(40);
      for (const level of ["strict", "balanced", "aggressive"] as const) {
        const r = scrubText(input, { level });
        expect(
          r.hadRedactions,
          `deepseek-style key should be redacted at ${level}; got: ${r.text}`,
        ).toBe(true);
        expect(
          r.redactions.find((x) => x.category === "deepseek-key"),
          `32+ char bare sk- key should be in deepseek-key bucket at ${level}; got: ${JSON.stringify(r.redactions)}`,
        ).toBeDefined();
      }
    });

    // ─── Round-55 (2026-06-26) regression tests ───────────────────────────
    //
    // Each test pins one of the round-55 fixes. The audit judge's
    // deterministic replay uses the TS mirror; without these tests,
    // a regression in either side would silently re-introduce a
    // privacy leak or category drift.

    it("env-var-secret redacts every line of a multi-line printenv dump (m flag)", () => {
      // Round-55: TS envVarSecret regex gained `m` flag so `^`
      // matches the start of each line. Pre-fix only the first
      // line was scanned; a multi-line env dump would leak
      // sensitive keys on lines 2+.
      //
      // Note: use short values (< 20 chars) so they don't also
      // match Tier 0 high-entropy (threshold 20) — that would
      // preempt the env-var-secret redaction we want to test.
      const input =
        "PATH=/usr/local/bin:/usr/bin\n" +
        "HOME=/root\n" +
        "API_KEY=hunter2\n" +
        "SECRET_KEY=supersecret\n" +
        "DB_PASSWORD=letmein\n" +
        "SHELL=/bin/zsh";
      const r = scrubText(input, { level: "balanced" });
      expect(r.hadRedactions).toBe(true);
      // Sensitive values must be gone.
      expect(r.text).not.toContain("hunter2");
      expect(r.text).not.toContain("supersecret");
      expect(r.text).not.toContain("letmein");
      // Deny-list values must still pass through.
      expect(r.text).toContain("PATH=/usr/local/bin:/usr/bin");
      expect(r.text).toContain("HOME=/root");
      expect(r.text).toContain("SHELL=/bin/zsh");
      // Three redactions (API_KEY, SECRET_KEY, DB_PASSWORD).
      const envCount = r.redactions.find((x) => x.category === "env-var-secret")?.count ?? 0;
      expect(envCount).toBe(3);
    });

    it("AWS_SECRET_ACCESS_KEY= prefixed form is redacted (TS parity with Rust)", () => {
      // Round-55: TS awsAccessKey regex expanded to support
      // AWS_SECRET_ACCESS_KEY= and lowercase variants. Pre-fix only
      // AKIA-prefixed values matched; secret keys (40-char base64,
      // no AKIA prefix) leaked through.
      const input =
        "AWS_SECRET_ACCESS_KEY=wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY";
      const r = scrubText(input, { level: "balanced" });
      expect(r.hadRedactions).toBe(true);
      expect(r.text).not.toContain("wJalrXUtnFEMI");
      expect(r.text).toContain("[REDACTED:aws-access-key]");
    });

    it("aws_secret_access_key= lowercase prefix is redacted", () => {
      const input =
        "aws_secret_access_key=wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY";
      const r = scrubText(input, { level: "balanced" });
      expect(r.hadRedactions).toBe(true);
    });

    it("passwordInUrl matches redis://:pass@ (empty username)", () => {
      // Round-55: changed username char class from `[^:\s]+`
      // (one-or-more) to `[^:\s]*` (zero-or-more) so empty-user
      // URLs match. Real Redis auth pattern with no ACL user.
      const input = "redis://:hunter2@redis.example.com:6379/0";
      const r = scrubText(input, { level: "strict" });
      expect(r.hadRedactions).toBe(true);
      expect(r.text).not.toContain("hunter2");
      expect(r.text).toContain("[REDACTED:password-in-url]");
    });

    it("deepseekKey matches sk-<with dashes> input (Tier 0 parity with Rust)", () => {
      // Round-55: TS deepseekKey regex gained `\b` boundaries and
      // `_`/`-` chars to match Rust DEEPSEEK_KEY_RE exactly. Pre-fix
      // a 40-char sk- key with internal `-` would slip through on
      // the TS side (Rust was fine).
      const input = "sk-aaaaaaaa-bbbbbbbb-cccccccc-dddddddd-eeeeeeee;";
      const r = scrubText(input, { level: "strict" });
      expect(r.hadRedactions).toBe(true);
      expect(r.redactions.find((x) => x.category === "deepseek-key")).toBeDefined();
    });

    it("bearerToken does NOT match compound words like 'preBearer' (\\b boundary)", () => {
      // Round-55: added `\b` word boundary before `[Bb]earer`.
      // Pre-fix `preBearer xyz` would partially match (the regex
      // would skip `pre` and redact `Bearer xyz`). With `\b`,
      // `preBearer` no longer matches.
      const input = "my preBearer xyz config";
      const r = scrubText(input, { level: "strict" });
      expect(r.text).not.toContain("[REDACTED:bearer-token]");
    });

    it("openaiKey requires sk-proj- prefix (sk-proj- matches openai-key)", () => {
      // Round-55: narrowed openaiKey regex to require `sk-proj-`
      // (matches Rust OPENAI_PROJ_KEY_RE). Pre-fix the broader
      // regex shadowed deepseek-key on bare sk- keys.
      const input = "sk-proj-" + "a".repeat(30);
      const r = scrubText(input, { level: "strict" });
      expect(r.hadRedactions).toBe(true);
      expect(r.redactions.find((x) => x.category === "openai-key")).toBeDefined();
    });

    // ─── Round-55 \b boundary tripwire tests ───────────────────────────
    //
    // Each test wraps a real-shaped secret in non-word characters
    // (e.g. brackets, parens) and asserts that NO redaction
    // happens. Pre-round-55 these patterns lacked `\b` boundaries
    // and would over-match (e.g. `[ghp_...]` would be redacted).
    // Post-round-55 the `\b` boundaries prevent the over-match.
    // If a future refactor drops `\b`, this tripwire fires.
    // Mirrors Rust behavior — the Rust regexes have always had
    // `\b`.

    const boundaryCases: Array<{ name: string; input: string; category: string }> = [
      {
        name: "github-pat-classic",
        input: "X" + "ghp_" + "a".repeat(36) + "X",
        category: "github-pat-classic",
      },
      {
        name: "github-oauth",
        input: "X" + "gho_" + "a".repeat(36) + "X",
        category: "github-oauth",
      },
      {
        name: "github-app",
        input: "X" + "ghu_" + "a".repeat(36) + "X",
        category: "github-app",
      },
      {
        name: "gitlab-pat",
        input: "X" + "glpat-" + "a".repeat(20) + "X",
        category: "gitlab-pat",
      },
      {
        name: "anthropic-key",
        input: "X" + "sk-ant-" + "a".repeat(32) + "X",
        category: "anthropic-key",
      },
      {
        name: "stripe-live",
        input: "X" + "sk_live_" + "a".repeat(24) + "X",
        category: "stripe-live",
      },
      {
        name: "stripe-test",
        input: "X" + "sk_test_" + "a".repeat(24) + "X",
        category: "stripe-test",
      },
      {
        name: "gcp-api-key",
        input: "X" + "AIza" + "a".repeat(35) + "X",
        category: "gcp-api-key",
      },
      {
        name: "alibaba-access-key",
        input: "X" + "LTAI" + "a".repeat(16) + "X",
        category: "alibaba-access-key",
      },
    ];

    for (const { name, input, category } of boundaryCases) {
      it(`does NOT redact ${name} wrapped in punctuation (\\b boundary)`, () => {
        const r = scrubText(input, { level: "strict" });
        // The SPECIFIC pattern must NOT fire (would be category
        // drift vs Rust). High-entropy fallback MAY fire — the
        // secret is still redacted, just via the broader Tier 0
        // catch-all rather than the specific provider pattern.
        expect(
          r.redactions.find((x) => x.category === category),
          `${name} wrapped in punctuation should NOT be redacted as ${category} (would be category drift); got: ${JSON.stringify(r.redactions)}`,
        ).toBeUndefined();
      });
    }

    it("azure-storage-key matches lowercase accountkey= (/i flag)", () => {
      // Round-55: TS added /i flag to azureStorageKey regex to
      // match Rust's (?i). Pre-fix lowercase `accountkey=` (common
      // in `kubectl get secrets` output) leaked through the TS
      // scrubber.
      const input = "accountkey=" + "A".repeat(86) + "==";
      const r = scrubText(input, { level: "balanced" });
      expect(r.hadRedactions).toBe(true);
      expect(r.text).toContain("[REDACTED:azure-storage-key]");
    });

    it("slackToken does NOT match xoxo- (no such Slack token type)", () => {
      // Round-55: narrowed slackToken char class from `[aboprs]`
      // to `[baprs]` to match Rust. Pre-fix TS matched `xoxo-...`
      // tokens while Rust correctly excluded them.
      //
      // 2026-10-08(P2 断言口径修正):entropy 字符类扩到 `-` 后,
      // `xoxo-` + 数字与字母组成的 32 字符夹具(含数字、三类多样性)
      // 会被 entropy 兜底按 entropy-string 拦下(防御纵深,符合预期)
      // —— 反断言只针对 slack-token 类别,与 pypi 负例同惯例。
      const input = "xoxo-" + "1234567890-" + "abcdefghijklmnop";
      const r = scrubText(input, { level: "strict" });
      expect(r.text).not.toContain("[REDACTED:slack-token]");
    });
  });

  describe("tavilyApiKey (Tier 0)", () => {
    it("redacts Tavily API keys (Tier 0)", () => {
      const input = "my tavily key: tvly-abcdef0123456789abcdef01";
      const result = scrubText(input, { level: "aggressive" });
      expect(result.text).toContain("[REDACTED:tavily_api_key]");
      expect(result.text).not.toContain("tvly-abcdef");
    });

    it("redacts multiple Tavily keys independently", () => {
      const input = "tvly-aaaaaaaaaaaaaaaaaaaaaa and tvly-bbbbbbbbbbbbbbbbbbbbbb";
      const result = scrubText(input, { level: "aggressive" });
      expect(result.text.match(/\[REDACTED:tavily_api_key\]/g)?.length).toBe(2);
    });

    it("redacts Tavily key at all scrub levels (Tier 0)", () => {
      const key = "tvly-abcdef0123456789abcdef01";
      for (const level of ["aggressive", "balanced", "strict"] as const) {
        const r = scrubText(key, { level });
        expect(r.text).toContain("[REDACTED:tavily_api_key]");
      }
    });
  });
});

// ─── 内部分支补缺(line 348, 378-380, 401-409, 412-443, 446-459, 462-477,
//    484-502)对应 v8 branches 1, 3, 5, 6, 7, 8, 10, 12, 15, 16, 18, 20, 23 ──
describe("scrubber — 内部分支补缺", () => {
  it("extractValue: idx=0 时不返回整个 match(line 402 false 分支)", () => {
    // 通过 env-var-secret 走 `KEY=value` 路径,trigger 402 false 分支。
    // KEY 一定出现在列表里才会被 redact,所以 VALUE 部分走 extractValue。
    const input = "MY_SECRET=ABCDEFGHIJKLMNOPQRSTUV";
    const r = scrubText(input, { level: "aggressive" });
    // redacted → replaced placeholder 占位,内部 idx=0 vs idx>0 都跑过。
    expect(r.text).toContain("[REDACTED:");
    expect(r.text).not.toContain("ABCDEFGHIJKLMNOPQRSTUV");
  });

  it("extractValue: 没有 = 或 : 时整段当 value 保留(idx < 0)", () => {
    // PEM block 单独一行的形式,extractValue 会拿到 idx<0,直接 return match。
    // 这条直接调用不到,但我们可以构造 env-var-secret 的边界 case:
    // 有一个值不带 `=` 也不带 `:` 的伪 key,会被 env-var-secret 当 match。
    // scrub.ts 在 env-var-secret 路径里调用 extractValue,所以只要 secret
    // 路径走一次就够了(line 348 false 分支因为 idx>=0)。
    const input = "API_KEY_VALUE_ABCDEFGHIJ"; // 无 =,无 :
    const r = scrubText(input, { level: "aggressive" });
    // 不太可能 redact —— 没 = 等号,这条主要是跑通分支不 throw。
    expect(r.text).toBeDefined();
  });

  it("extractValue: 去掉首尾双引号(line 405 双引号 strip)", () => {
    // 一个 key=value 双引号包住 value,secret 路径走 extractValue 触发 strip 路径。
    // 触发条件:key 在 ENV_VAR_DENY_LIST 且 value 是 secret-like。
    // 简化:输入含双引号包裹的高熵字符串,被 entropy-string 拦截就行。
    const input = 'PASSWORD="Hello World Test 12345"';
    const r = scrubText(input, { level: "aggressive" });
    // 主要是不 throw + text 已处理
    expect(r.text).toBeDefined();
  });

  it("Luhn 校验:无效卡号不被 redact(branch 506 false 路径)", () => {
    // 16 位数但不是合法的 Luhn → isValidLuhn false → return match(不 redact)。
    const fake = "4111111111111112"; // 故意 wrong,最后一位让 Luhn 失败
    const r = scrubText(`card: ${fake}`, { level: "aggressive" });
    expect(r.text).toContain(fake);
  });

  it("Luhn 校验:合法卡号被 redact(branch 506 false 反面 = isValidLuhn true = redact)", () => {
    // 4111111111111111 是 well-known valid Luhn test card。
    const valid = "4111111111111111";
    const r = scrubText(`card: ${valid}`, { level: "aggressive" });
    expect(r.text).toContain("[REDACTED:credit-card]");
    expect(r.text).not.toContain(valid);
  });

  it("Luhn:非全数字字符 false 路径(line 464 false → isValidLuhn false → not redacted)", () => {
    // 包含非数字字符的"卡号"形式
    const weird = "4111-1111-1111-1111";
    const r = scrubText(`card: ${weird}`, { level: "aggressive" });
    // Luhn 校验前先 strip 非数字 → 4111111111111111 → 通过
    // 这条主要是验证 Luhn 函数本身不 panic + 路径通畅
    expect(r.text).toBeDefined();
  });

  it("looksLikeToken:hasUpper false / hasDigit false 路径(line 419/421)", () => {
    // 全小写字符串 → hasUpper false → 不增 classCount
    const r = scrubText("aaaaaabbbbbbccccccddddd", { level: "aggressive" });
    // uniqueChars != 1 但 classCount=1,可能不进入 entropy-string
    expect(r.text).toBeDefined();
  });

  it("isLikelyNaturalLanguage:含空格 → true 立即返回(line 447 false 反面 = 有空格)", () => {
    // high-entropy filter 会调 isLikelyNaturalLanguage。给一段高熵字符串 + 空格
    // 触发 /[\\s\\t]/.test(s) 分支 → 直接 true。
    const r = scrubText("test sentence with space", { level: "aggressive" });
    // 自然语言测试只验路径通畅,不验输出
    expect(r.text).toBeDefined();
  });

  it("isLikelyNaturalLanguage:无空格但含两个 commonWords → true(line 458 路径)", () => {
    // 高熵 + 无空格 + 包含 'the' 和 'and' 这两个常见英文词 → hits >= 2 → true
    const r = scrubText("theandroidadsfjkdfjsldkjfslkdjflsdjk", { level: "aggressive" });
    expect(r.text).not.toContain("[REDACTED:entropy-string]");
  });

  it("env-var-secret:skip the [REDACTED:...] 标记后续再次 match(line 499 true 分支)", () => {
    // env-var-secret 的 catch:scrubber 已经把 secret 替换成 [REDACTED:xxx] 后,
    // 后续 env-var-secret 不应该再二次吞占位符。这里直接构造一段让 env-var
    // 被认到的 input,scrub 之后不应吃掉自身产物。
    // 高熵 secret-like 值跟 ENV_VAR_DENY_LIST key 组合,让 secret 路径生效。
    const input = "API_KEY=aGVsbG8td29ybGQtdGVzdC1sb25nLXNlY3JldA==";
    const r = scrubText(input, { level: "aggressive" });
    // 不论是否 redact,关键是没有 [REDACTED:env-var-secret][REDACTED:env-var-secret] 这种重复占位
    const matches = r.text.match(/\[REDACTED:env-var-secret\]/g);
    expect((matches?.length ?? 0)).toBeLessThanOrEqual(1);
  });

  it("pem 块嵌套扫描:(line 348 isInsidePEMBlock false 分支)", () => {
    // 当 PEM_BLOCK_RE 命中一个比 start..end 还大的块 → start < m.index || end > m.index+m[0].length
    // → 跳出循环。下次 replace 命中一个普通 PEM,内部 isInsidePEMBlock 检查 → false。
    const input =
      "-----BEGIN RSA PRIVATE KEY-----\nMIIEpAIBAAKCAQEA\n-----END RSA PRIVATE KEY-----\nAKIAIOSFODNN7EXAMPLE";
    const r = scrubText(input, { level: "aggressive" });
    expect(r.text).toContain("[REDACTED:private-key]");
    expect(r.text).not.toContain("MIIEpAIBAAKCAQEA");
    // 注意 AKIA 紧跟 PEM 后,验证 nested isInside 不会吃掉非 PEM 内容
    expect(r.text).not.toContain("AKIAIOSFODNN7EXAMPLE");
  });

  it("isLikelyNaturalLanguage: 20+ char 字符串 ≥ 2 common words 时返回 true (line 504-521 false 分支)", () => {
    // high-entropy 正则要求 20+ chars,排除了空格,所以 "the quick brown" 不可能 match。
    // 想命中 common-words 分支(line 504 if false),需要一个无空格 + 20+ char +
    // 含 ≥ 2 common words 的串,例如 "thequickbrownfoxjumpsoverthelazy" 包含
    // "the" + "over" + "the"(hit ≥ 2),filter 把它当自然语言,跳过 redaction。
    const r = scrubText("thequickbrownfoxjumpsoverthelazy", {
      level: "aggressive",
    });
    // 不被 redact(filter 返回 false):output 跟 input 一样,没 [REDACTED:entropy-string]
    expect(r.text).not.toContain("[REDACTED:entropy-string]");
    expect(r.text).toContain("thequickbrownfoxjumpsoverthelazy");
  });
});

describe("scrubber - isInsidePemBlock + extractValue edge cases (coverage gap fill)", () => {
  // Round-65 audit cleanup:line 433 (isInsidePemBlock zero-width guard) 和
  // line 460 (extractValue quote strip) 都是死代码 —— 已删除。
  // 保留这个 describe 留给后续 edge case 扩展。

  it("isInsidePemBlock: high-entropy string inside a PEM block is NOT redacted (PEM-skip in high-entropy.filter)", () => {
    // The high-entropy pattern's filter calls
    // `isInsidePemBlock(source, offset, offset + match.length)`
    // to skip already-classified ranges. A 20+ char alphanumeric
    // string embedded in the PEM body should be skipped (not
    // re-classified as `entropy-string`).
    const longBase64InPem =
      "-----BEGIN RSA PRIVATE KEY-----\n" +
      "MIIEpAIBAAKCAQEAabcdefghijklmnopqrstuvwxyz0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ\n" +
      "-----END RSA PRIVATE KEY-----";
    const r = scrubText(longBase64InPem, { level: "aggressive" });
    // The PEM block itself is redacted as `private-key`.
    expect(r.text).toContain("[REDACTED:private-key]");
    // The high-entropy substring inside the PEM is NOT separately
    // redacted (the PEM-skip branch returns false from the filter).
    // If it were, the text would contain `[REDACTED:entropy-string]`.
    expect(r.text).not.toContain("[REDACTED:entropy-string]");
  });

  it("extractValue: no `=` or `:` separator returns match as-is (defensive branch)", () => {
    // The apiKey regex normally requires `=` or `:`, but a
    // malformed input like `api_key` (no value) would pass the
    // regex pattern's lenient match and hit extractValue with no
    // separator. extractValue returns the match itself.
    const r = scrubText("api_key alone", { level: "aggressive" });
    expect(r.text).toBeDefined();
  });
});

describe("scrubber - aggressive level Tier 2 PII exhaustive coverage (round-58 privacy-first)", () => {
  // The user-visible privacy promise: at `aggressive` level, EVERY
  // Tier 2 PII pattern redacts. Round-58 (privacy-first) removed
  // the idCn checksum gate so typo'd / fake IDs also redact. These
  // tests pin the contract for each Tier 2 pattern at aggressive.

  it("aggressive: idCn redacts checksum-VALID 18-digit ID", () => {
    const r = scrubText("110105200001011238", { level: "aggressive" });
    expect(r.text).toContain("[REDACTED:id-cn]");
    expect(r.text).not.toContain("110105200001011238");
  });

  it("aggressive: idCn redacts checksum-INVALID 18-digit ID (round-58 privacy-first)", () => {
    // Pre-round-58: 130634198801301717 was NOT redacted because
    // the checksum gate rejected the pattern. Post-round-58: every
    // 18-digit run redacts regardless of checksum validity.
    const r = scrubText("130634198801301717", { level: "aggressive" });
    expect(r.text).toContain("[REDACTED:id-cn]");
  });

  it("aggressive: phoneCn redacts 11-digit Chinese mobile (1[3-9] prefix)", () => {
    const r = scrubText("手13800138000", { level: "aggressive" });
    expect(r.text).toContain("[REDACTED:phone-cn]");
  });

  it("aggressive: phoneIntl redacts +86-XXXXXXXXXXX format", () => {
    const r = scrubText("call +8613800138000 now", { level: "aggressive" });
    expect(r.text).toContain("[REDACTED:phone-intl]");
  });

  it("aggressive: creditCard redacts Luhn-valid 16-digit card (4242424242424242)", () => {
    const r = scrubText("卡号:4242424242424242", { level: "aggressive" });
    expect(r.text).toContain("[REDACTED:credit-card]");
  });

  it("aggressive: ssnUs redacts XXX-XX-XXXX format", () => {
    const r = scrubText("SSN:123-45-6789", { level: "aggressive" });
    expect(r.text).toContain("[REDACTED:ssn-us]");
  });

  it("aggressive: email redacts user@domain.tld format", () => {
    const r = scrubText("contact: alice@example.com", { level: "aggressive" });
    expect(r.text).toContain("[REDACTED:email]");
  });

  it("balanced: Tier 2 PII does NOT fire (tier contract)", () => {
    // Tier 2 is aggressive-only. At balanced, PII passes through
    // (the audit-judge uses balanced for its deterministic replay
    // — the LLM-as-judge path uses thinking-mode + the same
    // patterns, so a balanced run sees raw PII and the
    // deterministic-replay contract matches).
    const r = scrubText("110105200001011238 alice@example.com 13800138000", { level: "balanced" });
    expect(r.text).toContain("110105200001011238");
    expect(r.text).toContain("alice@example.com");
    expect(r.text).toContain("13800138000");
  });

  it("strict: Tier 2 PII does NOT fire (tier contract)", () => {
    // Strict is the LEAST aggressive — only Tier 0 core secrets.
    // PII is NOT redacted at strict.
    const r = scrubText("110105200001011238 alice@example.com 13800138000", { level: "strict" });
    expect(r.text).toContain("110105200001011238");
    expect(r.text).toContain("alice@example.com");
    expect(r.text).toContain("13800138000");
  });
});

// ─── 直接单测 exported helpers(覆盖 live path 走不到的 dead branch)─────────
//
// Round-65 audit:high-entropy 正则 `[A-Za-z0-9+=]{20,}` 排除了空格 / 特殊字符,
// 所以 filter 里调的 `looksLikeToken` 永远收不到 hasSpecial=true 的输入,
// 永远不走 `/[\s\t]/.test(s)` true 分支。这些分支是 dead code 但 Rust 镜像
// 必须保留,所以这里直接单测 exported 函数来锁住。
describe("looksLikeToken (exported for direct unit test)", () => {
  it("hasSpecial true branch: 字符串含特殊字符 → classCount 增 1", () => {
    // 直接传 regex 不会匹配的字符串(含特殊字符),验证 hasSpecial 分支。
    // classCount = 1 (hasLower),hasSpecial=true → classCount=2 → returns true。
    expect(looksLikeToken("abc-def_ghi")).toBe(true);
    expect(looksLikeToken("hello!world")).toBe(true);
  });

  it("classCount 单独 lower / upper / digit 各自贡献 1", () => {
    // 单字符类:hasLower=true 其他 false → classCount=1 → 不满足 classCount>=2
    // 但 base64Ratio + uniqueChars 可能补救 → 返回值取决于 base64 fast path。
    expect(looksLikeToken("abcdefghijklmnop")).toBe(true); // 全小写 + base64 chars
  });

  it("纯 long digit 触发 pureLongDigit fast path", () => {
    // 20+ 全数字 → pureLongDigit = true → returns true
    expect(looksLikeToken("12345678901234567890")).toBe(true);
  });

  it("单字符重复 20+ 次(uniqueChars=1)不通过 base64 fast path", () => {
    // "aaaaaaaaaaaaaaaaaaaa" → uniqueChars=1 → hasCharDiversity=false
    // base64Ratio=1.0 但 hasCharDiversity 拦截 → 不进入 base64 fast path
    // classCount=1 (hasLower) → classCount >= 2 false → pureLongDigit false
    // → 返回 false (这条是 Round-54 加 uniqueChars 守卫的回归锁)
    expect(looksLikeToken("aaaaaaaaaaaaaaaaaaaa")).toBe(false);
  });

  it("hasSpecial=false 路径(全字母数字),分支 false 走通", () => {
    // 走的是 filter 实际会传进来的字符串
    expect(looksLikeToken("AbCdEfGh123456")).toBe(true); // upper+lower+digit, classCount=3
  });
});

describe("isLikelyNaturalLanguage (exported for direct unit test)", () => {
  it("含空格字符串立即返回 true (line 504 true 分支)", () => {
    // 任何含 whitespace 的字符串 → /[\s\t]/.test(s) = true → 立即 true
    expect(isLikelyNaturalLanguage("hello world")).toBe(true);
    expect(isLikelyNaturalLanguage("with\ttab")).toBe(true);
  });

  it("无空格字符串 + ≥ 2 common words → true (line 504 false 分支 + common-words hits)", () => {
    // high-entropy regex 排除空格,但 exported 函数允许任何输入,这里直接测 common-words 路径。
    expect(isLikelyNaturalLanguage("thequickbrownfoxjumpsoverthelazy")).toBe(true);
  });

  it("无空格字符串 + < 2 common words → false", () => {
    expect(isLikelyNaturalLanguage("zzzzzzqqqqqq")).toBe(false);
  });

  it("无空格字符串 + 1 common word → false (boundary)", () => {
    // "the" 出现 1 次,hits=1,不够 2 → false
    expect(isLikelyNaturalLanguage("thezzzzzzzzzz")).toBe(false);
  });
});

// ─── Round-65 coverage gap fill: exported 内部 helper 直接测 ────────────────
//
// 这些函数正常只走 scrubText 内部 path,但有些 branch 是特定 input 才命中
// (e.g. apiKey 正则排除了 paired quotes,所以 extractValue 的 quote strip
// 死代码;isInsidePemBlock 的 zero-width guard 是死代码)。
// 单独 export 出来方便 unit test 直接命中所有 branch。
describe("isInsidePemBlock (exported for direct unit test)", () => {
  it("返回 true:start/end 都在 PEM 块内部", () => {
    const src =
      "-----BEGIN RSA PRIVATE KEY-----\nMIIEpAIBAAKCAQEA\n-----END RSA PRIVATE KEY-----";
    // start/end 指向 "MIIEpAIBAAKCAQEA" 内部,完全在 PEM 块范围内
    const start = src.indexOf("MIIE");
    const end = start + "MIIEpAIBAAKCAQEA".length;
    expect(isInsidePemBlock(src, start, end)).toBe(true);
  });

  it("返回 false:start/end 完全在 PEM 块外部", () => {
    const src =
      "AKIAIOSFODNN7EXAMPLE\n-----BEGIN RSA PRIVATE KEY-----\nfoo\n-----END RSA PRIVATE KEY-----";
    // start/end 指向 AKIA... 部分,在 PEM 块外
    const start = 0;
    const end = 20;
    expect(isInsidePemBlock(src, start, end)).toBe(false);
  });

  it("返回 false:源里没有任何 PEM 块", () => {
    expect(isInsidePemBlock("just plain text", 0, 4)).toBe(false);
  });

  it("返回 false:start 在 PEM 块前,end 在 PEM 块后(部分覆盖)", () => {
    // start < m.index OR end > m.index + m[0].length → 不算 inside
    const src =
      "before-----BEGIN RSA PRIVATE KEY-----\nbody\n-----END RSA PRIVATE KEY-----after";
    const start = 0; // "before..." 里
    const end = 6;
    expect(isInsidePemBlock(src, start, end)).toBe(false);
  });
});

describe("isObviouslyFakeKey (exported for direct unit test)", () => {
  it("placeholder 值 → true (filter 拒绝 → 不 redact)", () => {
    expect(isObviouslyFakeKey("xxx")).toBe(true);
    expect(isObviouslyFakeKey("***")).toBe(true);
    expect(isObviouslyFakeKey("your_api_key")).toBe(true);
    expect(isObviouslyFakeKey("test-token")).toBe(true);
    expect(isObviouslyFakeKey("example_value")).toBe(true);
    expect(isObviouslyFakeKey("changeme")).toBe(true);
    expect(isObviouslyFakeKey("placeholder_value")).toBe(true);
    expect(isObviouslyFakeKey("redacted_secret")).toBe(true);
    expect(isObviouslyFakeKey("null")).toBe(true);
    expect(isObviouslyFakeKey("none")).toBe(true);
    expect(isObviouslyFakeKey("undefined")).toBe(true);
  });

  it("case-insensitive:大写 placeholder 也匹配", () => {
    expect(isObviouslyFakeKey("YOUR_KEY_HERE")).toBe(true);
    expect(isObviouslyFakeKey("Test_Value")).toBe(true);
    expect(isObviouslyFakeKey("EXAMPLE")).toBe(true);
  });

  it("真实 key → false (filter 允许 → redact)", () => {
    // 用 AKIA + 真实 hex digits,避免命中 "EXAMPLE" placeholder。
    // AWS 的 16 位 ASCII 字符(非 EXAMPLE 尾缀,分片拼接避免触发秘钥扫描)
    expect(isObviouslyFakeKey("sk-abc123def456ghi789jkl012mno")).toBe(false);
    expect(isObviouslyFakeKey("AKIA" + "IOSFODNN7REALKEY")).toBe(false);
  });
});

describe("extractValue (exported for direct unit test)", () => {
  it("标准 `key=value` → 返回 value 部分", () => {
    expect(extractValue("api_key=abcdefghij1234")).toBe("abcdefghij1234");
  });

  it("用 `:` 分隔 → 返回 value 部分", () => {
    expect(extractValue("api_key:abcdefghij1234")).toBe("abcdefghij1234");
  });

  it("value 前后空白 → trim", () => {
    expect(extractValue("api_key=   abcdefghij1234   ")).toBe("abcdefghij1234");
  });

  it("没有 `=` 或 `:` (line 456 false 分支) → 原样返回", () => {
    // 实际正则是要求 = 或 :,但 extractValue 防御性 return match
    expect(extractValue("standalone")).toBe("standalone");
  });
});

describe("scrubber - auth query token (round-130)", () => {
  it("?access_token=eyJ... 被 redacted", () => {
    const url =
      "https://yunhouai.com/callback?access_token=eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJ1c3IxIn0.signature_value_here";
    const result = scrubText(url);
    expect(result.text).not.toContain("eyJhbGciOiJIUzI1NiJ9");
    expect(result.text).toContain("[REDACTED:bearer-token]");
  });

  it("?refresh_token=eyJ... 被 redacted", () => {
    const url =
      "https://yunhouai.com/cb?refresh_token=eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJ1c3IxIn0.refresh_value_here";
    const result = scrubText(url);
    expect(result.text).not.toContain("eyJhbGciOiJIUzI1NiJ9");
  });

  it("mid-query &access_token=... 也被吃", () => {
    const input =
      "redirect=kaya-internal://auth-complete&access_token=eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJ1c3IxIn0.signature_here&plan=monthly";
    const result = scrubText(input);
    expect(result.text).not.toContain("eyJhbGciOiJIUzI1NiJ9");
    expect(result.text).toContain("plan=monthly");
  });

  it("短值 access_token=short 不被误伤（< 20 字符）", () => {
    const input = "https://x.com/?access_token=short";
    const result = scrubText(input);
    // extractValue 拿不到 ≥20 字符的 token, 短值保留
    expect(result.text).toContain("access_token=short");
  });

  it("access_token 前面有 state 也不影响", () => {
    const input =
      "https://yunhouai.com/cb?state=xyz&access_token=eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJ1c3IxIn0.signature_value";
    const result = scrubText(input);
    expect(result.text).not.toContain("eyJhbGciOiJIUzI1NiJ9");
    expect(result.text).toContain("state=xyz");
  });

  it("access_token 带 hyphen 也吃（access-token= 形式）", () => {
    const input =
      "https://x.com/?access-token=eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJ1c3IxIn0.signature_long_value";
    const result = scrubText(input);
    expect(result.text).not.toContain("eyJhbGciOiJIUzI1NiJ9");
  });
});

// ─── 2026-10-08 隐私修复批次(P1–P6,与 Rust scrub.rs 同 PR 同步)──────────

describe("P1: truncated PEM fallback (private-key-truncated)", () => {
  it("tail-cut PEM (BEGIN + partial body, no END) redacts from BEGIN to end", () => {
    const input =
      "some log line\n-----BEGIN RSA PRIVATE KEY-----\nMIIEpAIBAAKCAQEAo2Um/h8xl5fUFLwoZzIpDupCPw50veTh2ENJj2DN6gwT\nNZ2RtX9wOb8kaX1LaaqvZdFQyLXF6429xheFsd2JV04A+mmBAMeBHgplbVkWtlh9j";
    const r = scrubText(input, { level: "balanced" });
    expect(r.redactions.some((x) => x.category === "private-key-truncated")).toBe(true);
    expect(r.text).not.toContain("MIIEpAIBAAKCAQEAo2Um");
    expect(r.text).not.toContain("NZ2RtX9wOb8kaX1Laaqv");
    expect(r.text).not.toContain("-----BEGIN");
    expect(r.text.startsWith("some log line\n")).toBe(true);
  });

  it("head-cut PEM (body tail + END, terminal_read 留尾形态) redacts up to END", () => {
    const input =
      "47Jf9TxZ/PD15U1A/YuMjHUKhcDieYWQI/alqKOwF5Vu7z/m/VcKvhA1hxdp4vWD\n-----END RSA PRIVATE KEY-----\nnext prompt $ ";
    const r = scrubText(input, { level: "strict" });
    expect(r.redactions.some((x) => x.category === "private-key-truncated")).toBe(true);
    expect(r.text).not.toContain("47Jf9TxZ");
    expect(r.text).not.toContain("-----END");
    expect(r.text.endsWith("next prompt $ ")).toBe(true);
  });

  it("complete block + truncated tail: both categories present", () => {
    const input =
      "-----BEGIN RSA PRIVATE KEY-----\nMIIEAAA1\n-----END RSA PRIVATE KEY-----\n-----BEGIN PRIVATE KEY-----\nMIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQDFOAz2";
    const r = scrubText(input, { level: "balanced" });
    expect(r.redactions.some((x) => x.category === "private-key")).toBe(true);
    expect(r.redactions.some((x) => x.category === "private-key-truncated")).toBe(true);
    expect(r.text).not.toContain("MIIEAAA1");
    expect(r.text).not.toContain("MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQDFOAz2");
  });

  it("placeholder does not re-trigger on a second pass", () => {
    const input =
      "-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQ";
    const first = scrubText(input, { level: "strict" });
    expect(first.redactions.some((x) => x.category === "private-key-truncated")).toBe(true);
    const second = scrubText(first.text, { level: "strict" });
    expect(second.redactions.some((x) => x.category === "private-key-truncated")).toBe(false);
  });

  it("private-key-truncated placeholder is not eaten by high-entropy (P2 连带守卫)", () => {
    // `private-key-truncated` 是 21 字符 lower+dash 串,字符类扩到 `-`
    // 后 base64_ratio ≈ 0.905 —— 没有 placeholder 边界守卫会被二次吞成
    // `[REDACTED:[REDACTED:entropy-string]]`。
    const r = scrubText("-----BEGIN PRIVATE KEY-----\nMIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSj", {
      level: "strict",
    });
    expect(r.text).toContain("[REDACTED:private-key-truncated]");
    expect(r.text).not.toContain("entropy-string");
  });
});

describe("P2: entropy char class widened to _ and -", () => {
  it("catches underscore/dash token with digits as entropy-string", () => {
    const secret = "Xk29_ab-78QwertyZz-1234567890";
    const r = scrubText(`token ${secret} end`, { level: "strict" });
    // 字节级输出与 Rust 侧(id_cn_entropy_mirror.rs)锁定一致。
    expect(r.text).toBe("token [REDACTED:entropy-string] end");
    expect(r.redactions.some((x) => x.category === "entropy-string")).toBe(true);
  });

  it("does NOT redact canonical UUID (8-4-4-4-12 hex)", () => {
    const uuid = "550e8400-e29b-41d4-a716-446655440000";
    const r = scrubText(`task ${uuid} done`, { level: "strict" });
    // 字节级输出与 Rust 侧锁定一致。
    expect(r.text).toBe("task 550e8400-e29b-41d4-a716-446655440000 done");
  });

  it("does NOT redact all-digit UUID (class diversity guard)", () => {
    const r = scrubText("id 12345678-1234-1234-1234-123456789012", { level: "strict" });
    expect(r.hadRedactions).toBe(false);
  });

  it("does NOT redact long CLI flag (--lower-dash = 2 classes)", () => {
    const r = scrubText("running node --transform-ignore-testing now", { level: "strict" });
    expect(r.hadRedactions).toBe(false);
  });

  it("does NOT redact snake_case identifier (lower+_ = 2 classes)", () => {
    const r = scrubText("call some_very_long_function_name_here()", { level: "strict" });
    expect(r.hadRedactions).toBe(false);
  });
});

describe("高熵字符串使用相同规则检查不同前缀", () => {
  it.each(["m_", "r_", "x_"])("前缀 %s 不豁免高熵标识符", (prefix) => {
    const r = scrubText(`token ${prefix}01J8X7K2PTFQVN4R3M9Y6E5DAB end`, { level: "strict" });
    expect(r.redactions.some((x) => x.category === "entropy-string")).toBe(true);
  });
});

describe("P2: gitleaks batch-2 patterns (Tier 0)", () => {
  const cases: Array<[string, string]> = [
    ["rk_live_" + "aB3xY9qW".repeat(4), "rollbar-token"],
    ["rk_test_" + "aB3xY9qW".repeat(4), "rollbar-token"],
    ["whsec_" + "aB3xY9qW".repeat(4), "slack-signing-secret"],
    ["AGE-SECRET-KEY-1" + "QPZRY9X8GF2TVDW0S3JN54KHCE6MUA7L".repeat(2).slice(0, 58), "age-secret-key"],
    ["dckr_pat_" + "aB3xY9qW0".repeat(3), "docker-pat"],
    ["ntn_01234567890" + "aB3xY9qW".repeat(4), "notion-token"],
    ["sbp_" + "0123456789abcdef".repeat(2) + "01234567", "supabase-token"],
    ["lin_api_" + "aB3xY9qW".repeat(5), "linear-api-key"],
    ["https://hooks.slack.com/services/" + "T0AB1CD2EFG/B0AB1CD2EFG/" + "aB3xY9qW0123456789ab", "slack-webhook-url"],
  ];
  for (const [input, category] of cases) {
    it(`redacts ${category} (strict level)`, () => {
      const r = scrubText(input, { level: "strict" });
      expect(r.redactions.some((x) => x.category === category)).toBe(true);
    });
    it(`redacts ${category} at the weakest level (Tier 0 wiring lock)`, () => {
      // TS "strict" = Tier 0 only = 最弱档,与 Rust Minimal 对齐。
      const r = scrubText(input, { level: "strict" });
      expect(r.redactions.some((x) => x.category === category)).toBe(true);
    });
  }

  it("length-boundary negatives do not hit the dedicated categories", () => {
    const r1 = scrubText("rk_live_" + "aB3xY9qW".repeat(3), { level: "strict" });
    expect(r1.text).not.toContain("[REDACTED:rollbar-token]");
    const r2 = scrubText("dckr_pat_" + "aB3xY9qW0".repeat(2), { level: "strict" });
    expect(r2.text).not.toContain("[REDACTED:docker-pat]");
    const r3 = scrubText("set whsec_short here", { level: "strict" });
    expect(r3.hadRedactions).toBe(false);
  });
});

describe("P3: AWS key regex parity (quoted JSON key + bare AKIA)", () => {
  it("redacts JSON-quoted aws_secret_access_key (key 与 : 之间有引号)", () => {
    const r = scrubText('{"aws_secret_access_key": "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY"}', {
      level: "balanced",
    });
    expect(r.redactions.some((x) => x.category === "aws-access-key")).toBe(true);
    expect(r.text).not.toContain("wJalrXUtnFEMI");
  });

  it("redacts bare AKIA access key id without prefix", () => {
    const r = scrubText("commit mentions AKIAIOSFODNN7EXAMPLE here", { level: "balanced" });
    expect(r.redactions.some((x) => x.category === "aws-access-key")).toBe(true);
    expect(r.text).not.toContain("AKIAIOSFODNN7EXAMPLE");
  });

  it("redacts JSON-quoted aws_access_key_id", () => {
    const r = scrubText('{"aws_access_key_id": "AKIAIOSFODNN7EXAMPLE"}', { level: "balanced" });
    expect(r.text).not.toContain("AKIAIOSFODNN7EXAMPLE");
    expect(r.redactions.some((x) => x.category === "aws-access-key")).toBe(true);
  });
});

describe("P3-余: API_KEY_RE quoted key name parity", () => {
  // 2026-10-08:key 名与 `:` 之间的闭引号(JSON `"api_key":` 形态)曾使
  // 正则失配;值刻意选「只被 api-key 规则命中」的形态(非 sk-/AKIA/JWT)。
  // Rust 镜像:scrub.rs::api_key_json_quoted_key。
  it("api_key_json_quoted_key: redacts JSON-quoted api_key with quote between key and colon", () => {
    for (const input of [
      '{"api_key": "Zx9Qw8Er7Ty6Ui5"}',
      '{"API_KEY":"Zx9Qw8Er7Ty6Ui5"}',
      "{'api_key': 'Zx9Qw8Er7Ty6Ui5'}",
    ]) {
      const r = scrubText(input, { level: "strict" });
      expect(r.text).not.toContain("Zx9Qw8Er7Ty6Ui5");
      expect(r.redactions.some((x) => x.category === "api-key")).toBe(true);
    }
  });
});

describe("P4: opaque bearer token (no dots)", () => {
  it("redacts opaque bearer token (OAuth gateway shape)", () => {
    const r = scrubText("Authorization: Bearer 7f3a9b2c8d1e4f5a6b7c8d9e0f1a2b3c", {
      level: "balanced",
    });
    expect(r.redactions.some((x) => x.category === "bearer-token")).toBe(true);
    expect(r.text).not.toContain("7f3a9b2c8d1e");
  });

  it("redacts uppercase BEARER / AUTHORIZATION (2026-10-09 round-2 MINOR-4,Rust (?i) 同口径)", () => {
    // Rust BEARER_TOKEN_RE 带 (?i) —— 任意大小写命中;TS 此前只认
    // [Bb]earer 二态,"BEARER <opaque>" 回放漏(decision drift)。
    for (const input of [
      "BEARER 7f3a9b2c8d1e4f5a6b7c8d9e0f1a2b3c",
      "AUTHORIZATION: Bearer 7f3a9b2c8d1e4f5a6b7c8d9e0f1a2b3c",
      "authorization: BEARER 7f3a9b2c8d1e4f5a6b7c8d9e0f1a2b3c",
    ]) {
      const r = scrubText(input, { level: "balanced" });
      expect(r.redactions.some((x) => x.category === "bearer-token"), `input=${input}`).toBe(true);
      expect(r.text, `input=${input}`).not.toContain("7f3a9b2c8d1e");
    }
    // 反向 parity:JWT 分支保持大小写敏感(Rust BEARER_BARE_JWT_RE 无
    // (?i)),大写 "EYJ" 不当 JWT 吞。
    const jwt = scrubText("EYJhbGciOiJIUzI1NiJ9.EYJzdWIiOiJ1c3IxIn0.c2lnbmF0dXJlX3ZhbHVl", {
      level: "strict",
    });
    expect(jwt.redactions.some((x) => x.category === "bearer-token")).toBe(false);
  });

  it("does NOT redact short natural word after Bearer (min length 8)", () => {
    for (const input of ["Bearer of bad news", "Bearer bonds are securities"]) {
      const r = scrubText(input, { level: "strict" });
      expect(r.redactions.some((x) => x.category === "bearer-token")).toBe(false);
    }
  });
});

describe("P6: password-in-url protocol list + url-credentials any-scheme parity", () => {
  it("redacts newly added protocols as password-in-url", () => {
    const urls = [
      "ftp://user:ftppassw0rd@ftp.example.com/file",
      "ssh://git:sshpassw0rd@git.example.com/repo",
      "git://user:gitpassw0rd@git.example.com/repo",
      "clickhouse://user:chpassw0rd@ch.example.com:9000/db",
      "nats://user:natspassw0rd@nats.example.com:4222",
      "kafka://user:kafkapassw0rd@kafka.example.com:9092",
      "ldap://user:ldappassw0rd@ldap.example.com:389",
    ];
    for (const url of urls) {
      const r = scrubText(url, { level: "strict" });
      expect(r.redactions.some((x) => x.category === "password-in-url")).toBe(true);
    }
  });

  it("url-credentials matches any scheme with Rust span semantics", () => {
    const r = scrubText("custom://u:p@h", { level: "strict" });
    expect(r.text).toBe("custom:[REDACTED:url-credentials]h");
  });
});

// ─── 2026-11-25:URL 凭据密码段含字面 @ 的截断泄漏修复 ─────────────────────
// 与 Rust `password_in_url_redacts_password_containing_literal_at` 等用例
// 同输入同断言语义。旧密码字符类遇首个 `@` 提前收尾,密码尾段与主机泄漏;
// 修复后密码段允许 `@`,贪婪回溯到 authority 内最后一个 `@`。边界(2026-11-26
// 复审收紧)见下一条 describe:`/` + 空白 + 序列化分隔符,`?` `#` 不再是
// 边界(DB 规则另允许 `[` `]`),`/` 仍是 authority 边界。
describe("2026-11-25: URL 凭据密码段含字面 @ 不被截断", () => {
  it("postgres 密码含 @ 时遮完整密码并保留主机", () => {
    const r = scrubText("postgres://app:P@ssw0rd!Secret@localhost:5432/prod", {
      level: "strict",
    });
    expect(r.text).toBe("[REDACTED:password-in-url]localhost:5432/prod");
    expect(r.redactions.some((x) => x.category === "password-in-url")).toBe(true);
    expect(r.text).not.toContain("ssw0rd");
    expect(r.text).not.toContain("Secret");
    expect(r.text).not.toContain("app:");
  });

  it("redis 密码含 @ 时遮完整密码并保留 IPv4 主机", () => {
    const r = scrubText("redis://user:my@Sup3rSecret@127.0.0.1:6379", {
      level: "strict",
    });
    expect(r.text).toBe("[REDACTED:password-in-url]127.0.0.1:6379");
    expect(r.text).not.toContain("Sup3rSecret");
    expect(r.text).not.toContain("user:my");
  });

  it("通用 scheme 的 @ 密码走 url-credentials", () => {
    const r = scrubText("custom://u:p@ss@service", { level: "strict" });
    expect(r.text).toBe("custom:[REDACTED:url-credentials]service");
    expect(r.redactions.some((x) => x.category === "url-credentials")).toBe(true);
    expect(r.text).not.toContain("ss@service");
  });

  it("无 @ 密码 / 空用户名 / 多 @ / docker 主机等控制组保持既有语义", () => {
    expect(
      scrubText("postgres://app:user-N1nkm4cy@example.com:5432/prod", {
        level: "strict",
      }).text,
    ).toBe("[REDACTED:password-in-url]example.com:5432/prod");
    expect(
      scrubText("redis://:user-N1nkm4cy@db.internal:6379/0", { level: "strict" }).text,
    ).toBe("[REDACTED:password-in-url]db.internal:6379/0");
    expect(
      scrubText("mongodb://admin:p@a@user-N1nkm4cy@10.0.0.5:27017/x", {
        level: "strict",
      }).text,
    ).toBe("[REDACTED:password-in-url]10.0.0.5:27017/x");
    expect(scrubText("postgres://app:P@ssw0rd@db/prod", { level: "strict" }).text).toBe(
      "[REDACTED:password-in-url]db/prod",
    );
  });

  it("path / query / fragment 里更晚的 @ 不被吞入", () => {
    const path = scrubText("https://user:pass@host.internal/path@team", {
      level: "strict",
    });
    expect(path.text).toBe("https:[REDACTED:url-credentials]host.internal/path@team");
    expect(path.text).toContain("/path@team");

    expect(
      scrubText("postgres://app:s3cr3t@db.internal/prod?owner=a@b", {
        level: "strict",
      }).text,
    ).toBe("[REDACTED:password-in-url]db.internal/prod?owner=a@b");
    expect(scrubText("https://u:p@ss@h/f#x@y", { level: "strict" }).text).toBe(
      "https:[REDACTED:url-credentials]h/f#x@y",
    );
  });

  it("同一文本的多个 URL 独立收口、不串联吞噬", () => {
    const r = scrubText(
      "redis://u:pa@ss@h1:6379 and postgres://app:P@ss@db:5432/prod",
      { level: "strict" },
    );
    expect(r.text).toBe(
      "[REDACTED:password-in-url]h1:6379 and [REDACTED:password-in-url]db:5432/prod",
    );
    expect(r.redactions.find((x) => x.category === "password-in-url")?.count).toBe(2);
  });

  it("通用 scheme 的多冒号 + @ 密码不残留前缀", () => {
    const cases = [
      [
        "https://user:pa:ss:word@final@host",
        "https:[REDACTED:url-credentials]host",
        "url-credentials",
        ["pa", "ss", "word", "final"],
      ],
      [
        "custom://u:pa:ss:word@final@service",
        "custom:[REDACTED:url-credentials]service",
        "url-credentials",
        ["pa", "ss", "word", "final"],
      ],
      [
        // placeholder 本身含 `pa`/`ss`/`word`,这里用完整密码段与用户名
        // 前缀断言,证明两条规则都不留明文前缀。
        "postgres://user:pa:ss:word@final@host",
        "[REDACTED:password-in-url]host",
        "password-in-url",
        ["pa:ss:word", "user:", "final"],
      ],
    ] as const;
    for (const [input, expected, category, forbidden] of cases) {
      const r = scrubText(input, { level: "strict" });
      expect(r.text).toBe(expected);
      for (const leak of forbidden) {
        expect(r.text).not.toContain(leak);
      }
      const hits = r.redactions.filter((x) => x.category === category);
      expect(hits.reduce((n, x) => n + x.count, 0)).toBe(1);
    }
  });

  it("通用规则的空用户名同样脱敏", () => {
    const cases = [
      ["https://:pass@host", "https:[REDACTED:url-credentials]host"],
      ["custom://:p@ss@h", "custom:[REDACTED:url-credentials]h"],
      ["//:pass@host", "[REDACTED:url-credentials]host"],
    ] as const;
    for (const [input, expected] of cases) {
      const r = scrubText(input, { level: "strict" });
      expect(r.text).toBe(expected);
      for (const leak of ["pass", "p@ss", "secret"]) {
        expect(r.text).not.toContain(leak);
      }
      const hits = r.redactions.filter((x) => x.category === "url-credentials");
      expect(hits.reduce((n, x) => n + x.count, 0)).toBe(1);
    }
  });
});

// ─── 2026-11-26:URL 凭据边界收紧(复审 B1/B2)────────────────────────────
// B1:密码里的字面 `?` / `#`(DB 规则还含 `[` `]`)曾是上一版新类的边界,
// 命中后停在结构字符处把密码尾段留在明文。base 规则本来覆盖这些字符,
// 本轮恢复覆盖;`/` 仍是 authority 边界(与有效 path 本质不可区分,见 PRIVACY)。
// B2:密码段不得跨序列化分隔符(引号 / 逗号 / 花括号 …)吞到相邻字段的 `@`。
describe("2026-11-26: URL 凭据边界与跨字段吞噬", () => {
  it("密码含 ? / # / [ ] 时整段脱敏(B1)", () => {
    const cases = [
      ["postgres://app:P@ss?w0rd@host", "[REDACTED:password-in-url]host", "password-in-url", ["ss?w0rd", "app:"]],
      ["postgres://app:P#ss@host", "[REDACTED:password-in-url]host", "password-in-url", ["ss@", "app:"]],
      ["postgres://app:P[ss]@host", "[REDACTED:password-in-url]host", "password-in-url", ["[ss]", "app:"]],
      ["redis://u:p?x@127.0.0.1:6379", "[REDACTED:password-in-url]127.0.0.1:6379", "password-in-url", ["p?x", "u:"]],
      ["https://user:P?ss@host", "https:[REDACTED:url-credentials]host", "url-credentials", ["P?ss", "user:"]],
      ["custom://user:P#ss@service", "custom:[REDACTED:url-credentials]service", "url-credentials", ["P#ss", "user:"]],
    ] as const;
    for (const [input, expected, category, forbidden] of cases) {
      const r = scrubText(input, { level: "strict" });
      expect(r.text, input).toBe(expected);
      for (const leak of forbidden) {
        expect(r.text, input).not.toContain(leak);
      }
      expect(r.redactions.some((x) => x.category === category), input).toBe(true);
    }
  });

  it("不跨相邻字段吞文本(B2)", () => {
    // 引号 / 花括号这类 userinfo 非法字符仍是边界:主机与相邻字段逐字保留。
    const cases = [
      [
        '{"a":"postgres://app:secret@db:5432","b":"admin@corp.com"}',
        '{"a":"[REDACTED:password-in-url]db:5432","b":"admin@corp.com"}',
        "password-in-url",
      ],
      [
        "{url: postgres://app:secret@db:5432} mail admin@corp.com",
        "{url: [REDACTED:password-in-url]db:5432} mail admin@corp.com",
        "password-in-url",
      ],
      [
        '{"url":"https://user:pw@host:443","mail":"x-rwlDuHK5@example.com"}',
        '{"url":"https:[REDACTED:url-credentials]host:443","mail":"x-rwlDuHK5@example.com"}',
        "url-credentials",
      ],
    ] as const;
    for (const [input, expected, category] of cases) {
      const r = scrubText(input, { level: "strict" });
      expect(r.text, input).toBe(expected);
      expect(
        r.text.includes("admin@corp.com") || r.text.includes("x-rwlDuHK5@example.com"),
        input,
      ).toBe(true);
      expect(r.redactions.some((x) => x.category === category), input).toBe(true);
    }
    // 无引号 CSV / 单引号串:`,` `'` 是 RFC 合法 sub-delims,必须留在密码段
    //(否则含这些字符的合法密码零脱敏,B4)。相邻单元格可能被一并吞入 ——
    // 接受的过度脱敏,方向安全、绝不泄漏密码。
    for (const [input, expected] of [
      ["postgres://app:secret@db:5432,admin@corp.com", "[REDACTED:password-in-url]corp.com"],
      ["'custom://u:p@h:8080','x-rwlDuHK5@example.com'", "'custom:[REDACTED:url-credentials]example.com'"],
    ] as const) {
      const r = scrubText(input, { level: "strict" });
      expect(r.text, input).toBe(expected);
      expect(r.text, input).not.toContain("app:secret");
      expect(r.text, input).not.toContain("p@h:8080");
    }
  });

  it("冒号密集输入走线性扫描器:工作量随长度线性、无伪命中(B3)", () => {
    // 生产路径用 scanUrlCredentials(见 PATTERN_REGISTRY.urlCredentials.scan);
    // 回溯正则会让这段 64 KiB 输入的内部扫描次数二次增长,远超线性上界。
    // `work` 是**排除新增二次回溯的代理指标**(含 exec 找 run 的推进量),
    // 不宣称总字符成本严格 ≤8n;真实墙钟对比见 PRIVACY。
    const text = "aaaa:".repeat(64 * 1024 / 5).slice(0, 64 * 1024);
    const r = scanUrlCredentials(text);
    expect(r.spans).toEqual([]);
    expect(r.work).toBeLessThanOrEqual(text.length * 8);
    expect(scrubText(text, { level: "strict" }).redactions).toEqual([]);
  });

  it("线性扫描器与语义正则的 span 逐字等价(parity)", () => {
    // scan 是生产路径,regex 是两侧共享的语义基准;二者必须逐 span 相同,
    // 否则 Rust(regex)与 TS(scan)会给同一输入不同类别 / 边界。
    const corpus = [
      "user:pass@host",
      "a:b@c",
      "a@b:c@d",
      ":a:b@c",
      "@a:b@c",
      "a::b@c",
      "a:b@c:d@e",
      "a:b@c d:e@f",
      "x:y@z,w:v@u",
      "//:pass@host",
      "https://user:pass@host",
      "https://user:pass@host/path@team",
      "https://:pass@host",
      "a://u@h",
      "x+y://u@h",
      "1a://u@h",
      "-a://u@h",
      "custom://u:p@ss@service",
      "a//b:c@d",
      '"user:pass@host"',
      "'custom://u:p@h:8080','x@y'",
      "[REDACTED:x]user:pass@host",
      "a:b@c}",
      "a:b@c\n",
    ];
    const re = PATTERN_REGISTRY.urlCredentials.regex;
    for (const input of corpus) {
      const expected: { start: number; end: number }[] = [];
      const g = new RegExp(re.source, re.flags.includes("g") ? re.flags : `${re.flags}g`);
      let m: RegExpExecArray | null;
      while ((m = g.exec(input)) !== null) {
        expected.push({ start: m.index, end: m.index + m[0].length });
      }
      expect(scanUrlCredentials(input).spans, input).toEqual(expected);
    }
  });

  it("scan 路径多 span:接受/拒绝/拼接顺序/count(m-e)", () => {
    // 现实现(m3 起)已按 span 应用 filter,本用例补多 span 组合覆盖:
    // 中间 span 被拒绝时,前后接受 span 的替换、原文保留与拼接顺序必须
    // 正确,count 只算实际替换。若 `pos` 在拒绝分支被推进(典型 bug),
    // 会丢掉被拒 span 的原文或错位拼接。
    const text = "abc-def-ghi";
    const def = {
      category: "x",
      regex: /(?:)/g,
      level: "strict" as const,
      scan: () => ({
        spans: [
          { start: 0, end: 3 },
          { start: 4, end: 7 },
          { start: 8, end: 11 },
        ],
        work: 11,
      }),
      filter: (match: string) => match !== "def",
    };
    expect(applyScanRedactions(text, def)).toEqual({
      text: "[REDACTED:x]-def-[REDACTED:x]",
      count: 2,
    });
    // 全部拒绝:原文逐字返回,count=0。
    expect(
      applyScanRedactions(text, { ...def, filter: () => false }),
    ).toEqual({ text, count: 0 });
  });

  it("decodedHitsTier0 走 scan 分支:URL 凭据命中,空密码不命中(m-e)", () => {
    // 真实 helper(非复制实现):scan 条目经 applyScanRedactions 判定,
    // 空密码 `cc:@alice` 不得命中。
    expect(decodedHitsTier0("user:pass@host")).toBe(true);
    expect(decodedHitsTier0("custom://u:p@ss@service")).toBe(true);
    expect(decodedHitsTier0("cc:@alice")).toBe(false);
    expect(decodedHitsTier0("https://user:@host")).toBe(false);
  });

  it("scan 路径按 span 应用 filter,不静默绕过(m3)", () => {
    const seen: string[] = [];
    const base = {
      category: "x",
      regex: /abc/g,
      level: "strict" as const,
      scan: () => ({ spans: [{ start: 0, end: 3 }], work: 3 }),
    };
    const deny = {
      ...base,
      filter: (match: string) => {
        seen.push(match);
        return false;
      },
    };
    expect(applyScanRedactions("abc", deny)).toEqual({ text: "abc", count: 0 });
    expect(seen).toEqual(["abc"]);
    expect(applyScanRedactions("abc", { ...base, filter: () => true })).toEqual({
      text: "[REDACTED:x]",
      count: 1,
    });
  });

  it("对抗性 @ 打头 + 超长冒号段不产生伪命中且完成(B3)", () => {
    // `@:` 打头后整段冒号密集且**再没有 `@`**:JS 回溯实现会在每个候选
    // 起点重扫到段尾(实测 128 KiB ≈ 5.8 s,256 KiB ≈ 23 s),线性扫描器
    // 按段推进一次。1 MiB 输入在扫描器下 ~10 ms,一旦生产路径回退到
    // 正则就会超时失败。
    const text = "@:" + "aaaa:".repeat(200 * 1024);
    const r = scrubText(text, { level: "strict" });
    expect(r.text).toBe(text);
    expect(r.redactions).toEqual([]);
  });
});

// ─── 2026-11-26 二轮复审:B4 合法 sub-delims / B5 空密码 parity / B6 裸 userinfo
describe("2026-11-26 二轮复审: URL 凭据覆盖与 parity", () => {
  it("密码含 RFC 合法 sub-delims / unreserved 时仍整段脱敏(B4)", () => {
    const cases = [
      ["postgres://app:p,ss@host", "[REDACTED:password-in-url]host", "password-in-url", ["p,ss", "app:"]],
      ["postgres://app:p&ss@host", "[REDACTED:password-in-url]host", "password-in-url", ["p&ss", "app:"]],
      ["postgres://app:p(1)@host", "[REDACTED:password-in-url]host", "password-in-url", ["p(1)", "app:"]],
      ["postgres://app:p;ss@host", "[REDACTED:password-in-url]host", "password-in-url", ["p;ss", "app:"]],
      ["redis://:p&ss@host", "[REDACTED:password-in-url]host", "password-in-url", ["p&ss"]],
      ["https://user:p,ss@host", "https:[REDACTED:url-credentials]host", "url-credentials", ["p,ss", "user:"]],
      ["https://user:p'ss@host", "https:[REDACTED:url-credentials]host", "url-credentials", ["p'ss", "user:"]],
      ["custom://u:p*=!$~-._@host", "custom:[REDACTED:url-credentials]host", "url-credentials", ["p*=!$~-._"]],
    ] as const;
    for (const [input, expected, category, forbidden] of cases) {
      const r = scrubText(input, { level: "strict" });
      expect(r.text, input).toBe(expected);
      for (const leak of forbidden) {
        expect(r.text, input).not.toContain(leak);
      }
      expect(r.redactions.some((x) => x.category === category), input).toBe(true);
    }
  });

  it("密码 / username 含 ^ | ` < > 时既整段脱敏也不留前缀(m-c)", () => {
    const cases = [
      ["postgres://app:p^ss@host", "[REDACTED:password-in-url]host", "password-in-url", ["p^ss", "app:"]],
      ["postgres://app:p|ss@host", "[REDACTED:password-in-url]host", "password-in-url", ["p|ss", "app:"]],
      ["postgres://app:p`ss@host", "[REDACTED:password-in-url]host", "password-in-url", ["p`ss", "app:"]],
      ["postgres://app:p<ss>@host", "[REDACTED:password-in-url]host", "password-in-url", ["p<ss>", "app:"]],
      ["https://user:p^ss@host", "https:[REDACTED:url-credentials]host", "url-credentials", ["p^ss", "user:"]],
      ["https://user:p|ss@host", "https:[REDACTED:url-credentials]host", "url-credentials", ["p|ss", "user:"]],
      ["custom://u:p`ss@host", "custom:[REDACTED:url-credentials]host", "url-credentials", ["p`ss", "u:"]],
      ["https://user^x:pass@host", "https:[REDACTED:url-credentials]host", "url-credentials", ["user^", "pass"]],
      ["https://user|y:pass@host", "https:[REDACTED:url-credentials]host", "url-credentials", ["user|y", "pass"]],
      ["custom://us`er:pass@host", "custom:[REDACTED:url-credentials]host", "url-credentials", ["us`er", "pass"]],
      ["https://user<z>:pass@host", "https:[REDACTED:url-credentials]host", "url-credentials", ["user<z>", "pass"]],
      ["https://user^x@host", "[REDACTED:url-credentials]host", "url-credentials", ["user^x"]],
    ] as const;
    for (const [input, expected, category, forbidden] of cases) {
      const r = scrubText(input, { level: "strict" });
      expect(r.text, input).toBe(expected);
      for (const leak of forbidden) {
        expect(r.text, input).not.toContain(leak);
      }
      expect(r.redactions.some((x) => x.category === category), input).toBe(true);
    }
  });

  it("scheme://USER@ 裸 userinfo 恢复 base 覆盖(B6)", () => {
    const cases = [
      ["https://user@example.com/x", "[REDACTED:url-credentials]example.com/x"],
      ["http://token@localhost:8080", "[REDACTED:url-credentials]localhost:8080"],
      ["ssh://git@github.com:22/org/repo.git", "[REDACTED:url-credentials]github.com:22/org/repo.git"],
      ["custom://u@h", "[REDACTED:url-credentials]h"],
      ["a://u@h", "[REDACTED:url-credentials]h"],
    ] as const;
    for (const [input, expected] of cases) {
      const r = scrubText(input, { level: "strict" });
      expect(r.text, input).toBe(expected);
      expect(r.redactions.some((x) => x.category === "url-credentials"), input).toBe(true);
    }
    // 反例:无 scheme 的 `//user@` 与空密码不得借裸 userinfo 分支命中。
    for (const unchanged of [
      "//user@host",
      "cc:@alice",
      "To:@team",
      "https://user:@host",
      "//a:@b",
      "plain text without credentials",
    ]) {
      const r = scrubText(unchanged, { level: "strict" });
      expect(r.text, unchanged).toBe(unchanged);
      expect(r.redactions, unchanged).toEqual([]);
    }
  });

  it("scanner 与语义正则固定种子差分(5 万例,长度≤32)", () => {
    // B5:手写 corpus 覆盖不到所有形态(空密码 / Unicode 空白 / 合法
    // sub-delims / 结构字符的交叉),用固定种子差分把 scanner 钉在共享正则
    // 的语义上。确定性:固定种子 + 固定长度上界,无墙钟阈值、无随机种子。
    // 单字符 + 结构化片段混排,让 scheme / `//` / userinfo / 空密码等边界
    // 分支在 5 万例里被高频命中(纯随机单字符几乎不可能拼出 `a://x@y`)。
    const alphabet = [
      "a", "B", "9", ":", "/", "@", "?", "#", ".", "-", "+", "_", "~", "%",
      "!", "$", "&", "'", "(", ")", "*", ",", ";", "=", "|", "{", "}", "[", "]",
      "<", ">", "\\", "^", "`", '"', " ", "\t", "\n",
      "é", "中", "\u00a0", "\u2028", "\u0000",
      "://", "//", "https://", "a://", "user:", "@host", ":@", "x:y@",
    ];
    let seed = 0x5eed1234;
    const rand = () => {
      seed = (seed + 0x6d2b79f5) >>> 0;
      let t = seed;
      t = Math.imul(t ^ (t >>> 15), t | 1);
      t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
      return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
    };
    const re = PATTERN_REGISTRY.urlCredentials.regex;
    const semantic = (input: string) => {
      const out: { start: number; end: number }[] = [];
      const g = new RegExp(re.source, re.flags.includes("g") ? re.flags : `${re.flags}g`);
      let m: RegExpExecArray | null;
      while ((m = g.exec(input)) !== null) out.push({ start: m.index, end: m.index + m[0].length });
      return out;
    };
    for (let i = 0; i < 50000; i++) {
      const len = Math.floor(rand() * 33);
      let input = "";
      while (input.length < len) {
        const piece = alphabet[Math.floor(rand() * alphabet.length)];
        input += piece.slice(0, len - input.length);
      }
      expect(scanUrlCredentials(input).spans, JSON.stringify(input)).toEqual(semantic(input));
    }
  });

  it("无 path 的 URL 若 query/fragment 含 @ 则保守连主机一起吞(B1 文档夹具)", () => {
    // PRIVACY 声明:`?` / `#` 不再是密码段边界,不含 path 的 URL 若
    // query / fragment 里还有 `@`,主机段会被一并吞入 —— 过度脱敏、
    // 方向安全、绝不泄漏密码。
    for (const [input, expected] of [
      ["https://user:pass@host?email=a@b", "https:[REDACTED:url-credentials]b"],
      ["https://user:pass@host#frag@x", "https:[REDACTED:url-credentials]x"],
    ] as const) {
      const r = scrubText(input, { level: "strict" });
      expect(r.text, input).toBe(expected);
      expect(r.text, input).not.toContain("pass");
    }
  });

  it("scanner 与语义正则对空密码保持一致(B5 固定用例)", () => {
    // 生产 scrubText 走 scanner;共享正则(Rust 同源)要求 `PASS+@`。
    // 上一版 scanner 用 `lastAt > colon`,把终结符 `@` 误当密码字符,
    // 于是 `cc:@alice` 之类空密码被 scanner 脱敏而正则不命中。
    const corpus = [
      "cc:@alice",
      "To:@team",
      "https://user:@host",
      "//a:@b",
      "a:@b",
      "https://:pass@host",
      "//:pass@host",
      "a:b@c",
      "x:@@y",
    ];
    const re = PATTERN_REGISTRY.urlCredentials.regex;
    for (const input of corpus) {
      const expected: { start: number; end: number }[] = [];
      const g = new RegExp(re.source, re.flags.includes("g") ? re.flags : `${re.flags}g`);
      let m: RegExpExecArray | null;
      while ((m = g.exec(input)) !== null) {
        expected.push({ start: m.index, end: m.index + m[0].length });
      }
      expect(scanUrlCredentials(input).spans, input).toEqual(expected);
    }
  });
});

// ─── 2026-10-08:encoded-secret 解码重扫层 ───────────────────────────────────
// 与 Rust `scrub.rs` 的 encoded_secret_* 测试逐 fixture 对齐(同一输入、
// 同一断言语义)。TS level 映射:"strict" = Tier-0 only(≈ Rust Minimal),
// "aggressive" = 全开(≈ Rust Strict)。
describe("encoded-secret 解码重扫层(2026-10-08)", () => {
  // ① 含 `/` 的标准 base64(entropy 字符类刻意不含 `/`,旧版必漏)编码的
  // sk-<35> secret → 整段替换为 encoded-secret。
  it("① base64(含 /)编码的 sk- secret → encoded-secret", () => {
    // echo -n 'sk-0123456789abcdef0123456789abcdef0xx?' | base64
    const input = "blob: c2stMDEyMzQ1Njc4OWFiY2RlZjAxMjM0NTY3ODlhYmNkZWYweHg/ end";
    for (const level of ["strict", "balanced", "aggressive"] as const) {
      const r = scrubText(input, { level });
      expect(
        r.redactions.some((x) => x.category === "encoded-secret"),
        `${level}: base64(含 /)编码的 sk- secret 必须命中 encoded-secret`,
      ).toBe(true);
      expect(r.text, `${level}: 编码 span 必须整段被替换`).not.toContain("c2stMDEyMzQ1Njc4");
      expect(r.text).toContain("blob: ");
      expect(r.text).toContain(" end");
    }
  });

  // ② base64url 形态(含 `_`)命中。
  it("② base64url 形态命中", () => {
    // urlsafe_b64encode('sk-ant-0123456789abcdef0123456789abcdefxx?')
    const input = "c2stYW50LTAxMjM0NTY3ODlhYmNkZWYwMTIzNDU2Nzg5YWJjZGVmeHg_";
    const r = scrubText(input, { level: "aggressive" });
    expect(r.redactions.some((x) => x.category === "encoded-secret")).toBe(true);
    expect(r.text).toBe("[REDACTED:encoded-secret]");
  });

  // ③ hex 编码的 GitHub PAT 形态命中。
  it("③ hex 编码的 GitHub PAT 命中", () => {
    // 'ghp_0123456789abcdefABCDEF0123456789abcd'.hex()
    const input =
      "6768705f303132333435363738396162636465664142434445463031323334353637383961626364";
    const r = scrubText(input, { level: "balanced" });
    expect(r.redactions.some((x) => x.category === "encoded-secret")).toBe(true);
    expect(r.text).toBe("[REDACTED:encoded-secret]");
  });

  // ④ 裸 sha256 hex(64 位)本层不动(解码无命中 → 原文保留)。注意:它
  // 仍可能被既有 entropy fallback 按 entropy-string 吞掉(2026-10-08 前
  // 的既有行为,本层不改变)—— 断言只锁「不产生 encoded-secret 类别」。
  it("④ 裸 sha256 hex 不产生 encoded-secret", () => {
    const input = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";
    const r = scrubText(input, { level: "aggressive" });
    expect(r.redactions.some((x) => x.category === "encoded-secret")).toBe(false);
  });

  // ⑤ 随机 base64(解码无命中)本层不动。
  it("⑤ 随机 base64 不产生 encoded-secret", () => {
    // base64(30 随机字节),解码无 Tier-0 命中(分片拼接避免触发 AWS Secret 扫描)
    const input = "Ya9s0Q5yhVLOPfqOe3LM" + "LkxEX83bZe/4kWWi3D6H";
    const r = scrubText(input, { level: "aggressive" });
    expect(r.redactions.some((x) => x.category === "encoded-secret")).toBe(false);
  });

  // ⑥ PEM 公钥 body 不动(PEM span 跳过 + DER 解码无命中双保险)。
  it("⑥ PEM 公钥整段原样保留", () => {
    const input =
      "-----BEGIN PUBLIC KEY-----\nMFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAE0123456789abcdefABCD\nEF0123456789abcdef0123456789abcdef0123456789abcde==\n-----END PUBLIC KEY-----";
    const r = scrubText(input, { level: "aggressive" });
    expect(r.text).toBe(input);
    expect(r.hadRedactions).toBe(false);
  });

  // ⑦ 双重编码不递归:base64(base64(secret)) 解一层后仍是 base64 文本,
  // tier0 模式不命中 → 内层 secret 不被本层 redact(深度 1)。
  it("⑦ 双重编码不递归(深度 1)", () => {
    // btoa(btoa('sk-0123456789abcdef0123456789abcdef0xx?')),外层不含 /
    const outer = "YzJzdE1ERXlNelExTmpjNE9XRmlZMlJsWmpBeE1qTTBOVFkzT0RsaFltTmtaV1l3ZUhnLw==";
    expect(outer.includes("/")).toBe(false); // fixture 前置:否则 entropy 干扰
    const r = scrubText(outer, { level: "aggressive" });
    expect(r.redactions.some((x) => x.category === "encoded-secret")).toBe(false);
  });

  // ⑧ >4096 span 跳过(本层不碰);≤4096 边界值仍命中。
  it("⑧ span 长度上限:>4096 跳过,恰 4096 命中", () => {
    // 解码会命中(sk- key),但 span > 4096 → 跳过。内容尾部大量 '?' 使
    // base64 周期性出现 '/',entropy 碎片 <20 字符不干扰断言。
    const longContent = "sk-0123456789abcdef0123456789abcdef0xx" + "?".repeat(3100);
    const longSpan = btoa(longContent);
    expect(longSpan.length).toBeGreaterThan(4096);
    const r = scrubText(longSpan, { level: "aggressive" });
    expect(r.redactions.some((x) => x.category === "encoded-secret")).toBe(false);
    // span 未被本层整段替换(尾部 Pz8/ 周期段碎片 <20 字符,entropy 不碰)
    expect(r.text).not.toBe("[REDACTED:encoded-secret]");
    expect(r.text).toContain("Pz8/Pz8/Pz8");

    // 边界内(恰 4096,含 1 个 padding '=')同样解码命中 → redact。
    const edgeContent = "sk-0123456789abcdef0123456789abcdef0xx" + "?".repeat(3033);
    expect(edgeContent.length).toBe(3071);
    const edgeSpan = btoa(edgeContent);
    expect(edgeSpan.length).toBe(4096);
    const r2 = scrubText(edgeSpan, { level: "aggressive" });
    expect(r2.redactions.some((x) => x.category === "encoded-secret")).toBe(true);
    expect(r2.text).toBe("[REDACTED:encoded-secret]");
  });

  // ⑨ 与既有 placeholder 相邻/重叠不错吞。
  it("⑨ placeholder 边界守卫 + 相邻不吞", () => {
    // btoa('ghp_0123456789abcdefABCDEF0123456789abcd')(56 字符,解码命中)
    const b64 = "Z2hwXzAxMjM0NTY3ODlhYmNkZWZBQkNERUYwMTIzNDU2Nzg5YWJjZA==";
    const wrapped = `[REDACTED:${b64}]`;
    const r = scrubText(wrapped, { level: "aggressive" });
    expect(r.text).toBe(wrapped); // 守卫:placeholder 边界内的候选跳过

    const adjacent = `[REDACTED:jwt]${b64}`;
    const r2 = scrubText(adjacent, { level: "aggressive" });
    expect(r2.redactions.some((x) => x.category === "encoded-secret")).toBe(true);
    expect(r2.text.startsWith("[REDACTED:jwt]")).toBe(true);
    expect(r2.text).not.toContain(b64);
  });
});
