import { describe, it, expect } from "vitest";
import {
  Osc7Scanner,
  findOsc7Sentinel,
  parseOsc7Payload,
} from "./osc7Scanner";

describe("findOsc7Sentinel", () => {
  it("returns offset when present", () => {
    const bytes = new TextEncoder().encode("hello\x1b]7;file://host/foo\x07world");
    expect(findOsc7Sentinel(bytes)).toBe(5);
  });

  it("returns null when absent", () => {
    expect(findOsc7Sentinel(new Uint8Array([104, 105]))).toBeNull();
  });

  it("returns null for empty input", () => {
    expect(findOsc7Sentinel(new Uint8Array(0))).toBeNull();
  });
});

describe("parseOsc7Payload", () => {
  it("extracts host and path", () => {
    const payload = new TextEncoder().encode("file://host/Users/me/projects");
    const result = parseOsc7Payload(payload);
    expect(result).toEqual(["host", "/Users/me/projects"]);
  });

  it("decodes percent-encoded spaces", () => {
    const payload = new TextEncoder().encode("file://host/Users/me/My%20Projects");
    expect(parseOsc7Payload(payload)?.[1]).toBe("/Users/me/My Projects");
  });

  it("decodes percent-encoded unicode", () => {
    // "中文" = E4 B8 AD E6 96 87 in UTF-8 → %E4%B8%AD%E6%96%87
    const payload = new TextEncoder().encode("file://host/%E4%B8%AD%E6%96%87");
    expect(parseOsc7Payload(payload)?.[1]).toBe("/中文");
  });

  // Regression (perf-round114 review): the round-114/115 percentDecode
  // rewrite iterated by JS code UNIT and encoded each `s[i]` alone. A
  // supplementary-plane char (emoji) is two UTF-16 code units, so `s[i]`
  // handed a lone surrogate to TextEncoder → U+FFFD replacement bytes.
  // The bug only fires on the SLOW path (input contains a `%`), so a path
  // that mixes a percent-escape with a raw emoji corrupted the emoji.
  it("preserves raw emoji when the path also contains a percent-escape", () => {
    // "/a%20b/📁c" — %20 forces the slow path; 📁 (U+1F4C1) is a raw
    // surrogate pair that must survive as its 4 UTF-8 bytes.
    const payload = new TextEncoder().encode("file://host/a%20b/📁c");
    expect(parseOsc7Payload(payload)?.[1]).toBe("/a b/📁c");
  });

  it("preserves raw emoji directory name with no percent-escape (fast path)", () => {
    const payload = new TextEncoder().encode("file://host/Users/me/📁Projects");
    expect(parseOsc7Payload(payload)?.[1]).toBe("/Users/me/📁Projects");
  });

  // Regression (perf-round114 review): the rewrite used `parseInt(hex, 16)`
  // + `!isNaN`, which accepts a partial-hex pair — `parseInt("1z", 16)`
  // returns 1 (stops at the non-hex byte), so `%1z` was wrongly decoded to
  // byte 0x01 and the `1z` dropped. A strict two-hex-digit check treats a
  // literal `%1z` as passthrough.
  it("treats %<hex><non-hex> as a literal, not a valid escape", () => {
    const payload = new TextEncoder().encode("file://host/a%1zb");
    expect(parseOsc7Payload(payload)?.[1]).toBe("/a%1zb");
  });

  it("treats a trailing incomplete %X at end of path as literal", () => {
    const payload = new TextEncoder().encode("file://host/dir%2");
    expect(parseOsc7Payload(payload)?.[1]).toBe("/dir%2");
  });

  it("returns null when no file:// prefix", () => {
    const payload = new TextEncoder().encode("http://host/foo");
    expect(parseOsc7Payload(payload)).toBeNull();
  });

  // ── Windows 移植 Phase 2(2026-08-24):盘符 / UNC 形态 ──
  // 与 crates/kaya-core/src/osc7/parser.rs 的同名用例逐条镜像。

  it("strips leading slash for Windows drive-letter paths", () => {
    // init.ps1 发射的契约形式 file:///C:/foo → C:/foo
    const payload = new TextEncoder().encode("file:///C:/Users/me/projects");
    expect(parseOsc7Payload(payload)).toEqual(["", "C:/Users/me/projects"]);
  });

  it("decodes percent-encoding in Windows drive-letter paths", () => {
    const payload = new TextEncoder().encode(
      "file:///D:/My%20Projects/%E4%B8%AD%E6%96%87",
    );
    expect(parseOsc7Payload(payload)?.[1]).toBe("D:/My Projects/中文");
  });

  it("handles Windows drive root with and without trailing slash", () => {
    expect(
      parseOsc7Payload(new TextEncoder().encode("file:///C:"))?.[1],
    ).toBe("C:");
    expect(
      parseOsc7Payload(new TextEncoder().encode("file:///C:/"))?.[1],
    ).toBe("C:/");
  });

  it("rejects UNC paths (//server/share)", () => {
    // 与 trusted-root 的 UNC deny 对齐;空 path 被 scanner 忽略。
    const payload = new TextEncoder().encode("file:////server/share");
    expect(parseOsc7Payload(payload)?.[1]).toBe("");
  });

  it("leaves Unix absolute paths unchanged (zero regression)", () => {
    const payload = new TextEncoder().encode("file://macbook/Users/me/projects");
    expect(parseOsc7Payload(payload)).toEqual(["macbook", "/Users/me/projects"]);
  });
});

describe("Osc7Scanner", () => {
  it("decodes complete sequence in one chunk", () => {
    const s = new Osc7Scanner();
    s.feed(new TextEncoder().encode("\x1b]7;file://host/foo\x07"));
    expect(s.takeLastPath()).toBe("/foo");
    expect(s.takeLastPath()).toBeNull();
  });

  it("handles sentinel split across chunks", () => {
    const s = new Osc7Scanner();
    s.feed(new TextEncoder().encode("\x1b"));
    expect(s.takeLastPath()).toBeNull();
    s.feed(new TextEncoder().encode("]7;file://host/foo\x07"));
    expect(s.takeLastPath()).toBe("/foo");
  });

  it("handles payload split across chunks", () => {
    const s = new Osc7Scanner();
    s.feed(new TextEncoder().encode("\x1b]7;file://host/Use"));
    expect(s.takeLastPath()).toBeNull();
    s.feed(new TextEncoder().encode("rs/me/foo\x07"));
    expect(s.takeLastPath()).toBe("/Users/me/foo");
  });

  it("keeps last path when multiple in one chunk", () => {
    const s = new Osc7Scanner();
    s.feed(
      new TextEncoder().encode(
        "\x1b]7;file://host/first\x07middle\x1b]7;file://host/second\x07",
      ),
    );
    expect(s.takeLastPath()).toBe("/second");
  });

  it("handles ST terminator", () => {
    const s = new Osc7Scanner();
    s.feed(new TextEncoder().encode("\x1b]7;file://host/foo\x1b\\"));
    expect(s.takeLastPath()).toBe("/foo");
  });

  // 2026-10-04(P2-①):host 字段随路径一并带出(供 setTabCwd 的 Rust
  // host 白名单校验),消费语义与 takeLastPath 一致。
  it("takeLastHostPath carries the payload host and consumes both", () => {
    const s = new Osc7Scanner();
    s.feed(new TextEncoder().encode("\x1b]7;file://Jacks-Mac/Users/me/work\x07"));
    expect(s.takeLastHostPath()).toEqual({
      host: "Jacks-Mac",
      path: "/Users/me/work",
    });
    // 消费后即空;空 host 契约形态(init.ps1 `file:///C:/...`)host 为 ""。
    expect(s.takeLastHostPath()).toBeNull();
    s.feed(new TextEncoder().encode("\x1b]7;file:///C:/Users/me\x07"));
    expect(s.takeLastHostPath()).toEqual({ host: "", path: "C:/Users/me" });
  });

  // round-115 follow-up: ST terminator is 2 bytes (`\x1b\\`); pre-fix
  // the call site advanced by 1 byte leaving a stray `\\` in the
  // residual. The next OSC 7 sequence would then see `\\` at the
  // head of its scan window, which `findOsc7Sentinel` correctly
  // ignores (no `\x1b` match) but it pollutes the residual and
  // counts against the 64 KiB cap. Lock-in: inspect the residual
  // buffer length after a ST-terminated sequence to verify it
  // accounts for BOTH terminator bytes (len: 2), not just one.
  it("ST terminator does not leave stray bytes in residual buffer", () => {
    const s = new Osc7Scanner();
    const beforeFix = s as unknown as { residualLength(): number };
    // Single ST-terminated sequence: 4-byte sentinel + 16-char URL + 2-byte ST = 22 bytes input.
    s.feed(new TextEncoder().encode("\x1b]7;file://host/foo\x1b\\"));
    expect(s.takeLastPath()).toBe("/foo");
    // Pre-fix: residual = 1 (the stray `\`). Post-fix: residual = 0.
    expect(beforeFix.residualLength()).toBe(0);

    // BEL-terminated sequence: same shape, single 1-byte terminator.
    s.feed(new TextEncoder().encode("\x1b]7;file://host/bar\x07"));
    expect(s.takeLastPath()).toBe("/bar");
    expect(beforeFix.residualLength()).toBe(0);
  });

  // round-115 follow-up split-chunk parity: ST terminator split across
  // two chunks must also drop BOTH bytes from residual (not just one).
  // Same fix path as the contiguous case but exercised at the chunk
  // boundary — `findTerminator` returns `{pos, len: 2}` on the merged
  // buffer and `feed()` advances `start` by `pos + len`.
  it("ST terminator split across chunks does not leave stray bytes", () => {
    const s = new Osc7Scanner();
    const beforeFix = s as unknown as { residualLength(): number };
    // First chunk: payload + first ST byte (`\x1b`).
    s.feed(new TextEncoder().encode("\x1b]7;file://host/foo\x1b"));
    expect(s.takeLastPath()).toBeNull(); // ST incomplete, wait
    expect(beforeFix.residualLength()).toBeGreaterThan(0);
    // Second chunk: closing `\\` (the second ST byte).
    s.feed(new TextEncoder().encode("\\"));
    expect(s.takeLastPath()).toBe("/foo");
    // Post-fix: residual = 0 (both ST bytes consumed).
    // Pre-fix: residual = 1 (the closing `\\` would have been stranded).
    expect(beforeFix.residualLength()).toBe(0);
  });

  it("does not match OSC 0 or OSC 2 sentinels", () => {
    const s = new Osc7Scanner();
    s.feed(new TextEncoder().encode("\x1b]0;hello\x07"));
    expect(s.takeLastPath()).toBeNull();
    s.feed(new TextEncoder().encode("\x1b]2;hello\x07"));
    expect(s.takeLastPath()).toBeNull();
  });

  it("ignores empty path", () => {
    const s = new Osc7Scanner();
    s.feed(new TextEncoder().encode("\x1b]7;file://host/\x07"));
    expect(s.takeLastPath()).toBeNull();
  });

  // CRITICAL: 3-byte partial sentinel (Round-111 review fix #C1)
  // The sentinel is 4 bytes (\x1b]7;) — keep last 3 bytes when
  // no complete sentinel is found, so the next chunk's byte can
  // complete the pattern.
  it("handles 3-byte partial sentinel across chunks", () => {
    const s = new Osc7Scanner();
    s.feed(new TextEncoder().encode("\x1b]7"));
    expect(s.takeLastPath()).toBeNull();
    s.feed(new TextEncoder().encode(";file://host/foo\x07"));
    expect(s.takeLastPath()).toBe("/foo");
  });

  // Round-111 review C2 (JS parity): the residual buffer is capped
  // at 64 KiB so a pathological PTY that emits an OSC 7 sentinel
  // but never a terminator cannot grow it without limit. The cap
  // is exposed via a private member (we test the observable
  // behavior — no panic, a subsequent valid OSC 7 still resolves).
  it("caps residual at 64 KiB even without a terminator", () => {
    const s = new Osc7Scanner();
    // Sentinel + 200 KiB of unterminated filler bytes (no \x07, no ST).
    const buf = new Uint8Array(200 * 1024);
    buf.set([0x1b, 0x5d, 0x37, 0x3b], 0); // \x1b]7; at offset 0
    // Pre-C2-fix this would push 200 KiB into residual; post-fix
    // the cap keeps residual at 64 KiB.
    s.feed(buf);
    expect(s.takeLastPath()).toBeNull();
    // After the cap path, a fresh OSC 7 with a terminator still
    // resolves correctly (the scanner isn't wedged).
    s.feed(new TextEncoder().encode("\x1b]7;file://host/recovered\x07"));
    expect(s.takeLastPath()).toBe("/recovered");
  });
});
