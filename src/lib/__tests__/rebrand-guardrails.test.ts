// src/lib/__tests__/rebrand-guardrails.test.ts
//
// Rebrand + privacy guard rails — fires at `npm test` time if anyone
// re-introduces the specific drift patterns the round-58 review
// (commits be3724b + 3d95d11) caught. This is the AUTOMATED layer
// of the review checklist; the `rebrand-review-checklist` memory
// file is the human-readable layer.
//
// Each `it()` block corresponds to a finding from the post-mortem
// and is intentionally narrow: a future maintainer who legitimately
// needs to use the search term (e.g. cites the historical design
// doc) can use a comment marker like `// guard-rail-allow: yunhou`
// and the test will skip that line. The default is to fail loudly.
//
// KEEP / ALLOW rules (repository/CLI env-var compatibility):
//   - Public GitHub URLs: yhai-dev/kaya-ai-terminal
//   - install.sh env vars: YUNHOU_REPO, YUNHOU_VERSION
//   - PRODUCT.md (explains the dual-name scheme)

import { describe, it, expect, vi } from "vitest";
import { readFileSync, readdirSync, statSync } from "node:fs";
import { join, relative } from "node:path";

// 2026-09-14:本套件递归扫全仓库源文件,SMB 卷 + 高并发 worker 下 I/O
// 墙钟会超 vitest 默认 5s(绝对阈值类 flake,时序三反模式 §1;孤立
// 单跑必绿)。文件级放宽到 20s。
vi.setConfig({ testTimeout: 20_000 });

const REPO_ROOT = join(__dirname, "..", "..", "..");

/** Recursively collect file paths under `root` matching the predicate. */
function collectFiles(
  root: string,
  predicate: (path: string) => boolean,
): string[] {
  const out: string[] = [];
  const walk = (dir: string): void => {
    for (const entry of readdirSync(dir)) {
      const p = join(dir, entry);
      const s = statSync(p);
      if (s.isDirectory()) {
        walk(p);
      } else if (predicate(p)) {
        out.push(p);
      }
    }
  };
  walk(root);
  return out;
}

/** Read a file and return its lines as `[lineNo, content]` pairs. */
function readLines(path: string): Array<[number, string]> {
  return readFileSync(path, "utf8")
    .split("\n")
    .map((line, i) => [i + 1, line] as [number, string]);
}

/** Filter out lines that explicitly opt out via the `guard-rail-allow` marker. */
function isAllowed(content: string): boolean {
  return content.includes("guard-rail-allow");
}

describe("rebrand guard rails (round-58 review post-mortem)", () => {
  // Production code under audit. Tests, build scripts, lockfiles, and
  // historical design docs are excluded — those are owned by their own
  // review checklists (pre-push-lint, yunhou-doc-review, the historical
  // plans themselves).
  const PRODUCTION_DIRS = [
    join(REPO_ROOT, "crates", "kaya-core", "src"),
    join(REPO_ROOT, "crates", "kaya-cli", "src"),
    join(REPO_ROOT, "src-tauri", "src"),
    join(REPO_ROOT, "src", "lib"),
    join(REPO_ROOT, "src", "components"),
  ];
  const SOURCE_EXTS = new Set([".ts", ".tsx", ".rs", ".py"]);
  // The guard-rail test file itself contains the literal patterns
  // it scans for (in test descriptions + regex patterns). Skipping
  // itself avoids the chicken-and-egg; a future maintainer who
  // wants to widen the scan can do so explicitly by removing this
  // filter and adding `// guard-rail-allow` markers.
  const SELF_FILE = join(REPO_ROOT, "src", "lib", "__tests__", "rebrand-guardrails.test.ts");

  const allSourceFiles = PRODUCTION_DIRS.flatMap((d) =>
    collectFiles(d, (p) => SOURCE_EXTS.has(p.slice(p.lastIndexOf("."))) && p !== SELF_FILE),
  );

  it("no .yunhou_terminal path literal in production code", () => {
    // P0 finding: Rust-side audit_base_dir / debug_base_dir /
    // llm-trace.log / YH_CWD fallback all joined `.yunhou_terminal`
    // while the Tauri layer used `~/.kaya/...`. Fresh users had
    // audit/debug/trace JSONL written to the wrong dir and the
    // Settings → Audit UI showed "no sessions".
    const offenders: string[] = [];
    for (const file of allSourceFiles) {
      for (const [line, content] of readLines(file)) {
        if (content.includes(".yunhou_terminal") && !isAllowed(content)) {
          offenders.push(`${relative(REPO_ROOT, file)}:${line}: ${content.trim()}`);
        }
      }
    }
    expect(offenders, "P0: production data dir must be ~/.kaya/, not ~/.yunhou_terminal/").toEqual([]);
  });

  it('no "yunhou-terminal" as a product name string in production code', () => {
    // Legacy GitHub URL lines are skipped below,
    // but the PRODUCT NAME in code/UI/logs must be `kaya`. The
    // most common miss surfaces: eprintln prefixes, tauri-shim
    // default bundle_id, test fixture overrides, Cargo
    // description, Tavily user_agent.
    const offenders: string[] = [];
    for (const file of allSourceFiles) {
      for (const [line, content] of readLines(file)) {
        // Skip lines that look like GitHub URLs (those are
        // intentionally the repo name).
        if (content.includes("github.com")) continue;
        if (content.includes("raw.githubusercontent.com")) continue;
        if (/yunhou-terminal/.test(content) && !isAllowed(content)) {
          offenders.push(`${relative(REPO_ROOT, file)}:${line}: ${content.trim()}`);
        }
      }
    }
    expect(
      offenders,
      'P0: product name must be "kaya" in production code, not "yunhou-terminal"',
    ).toEqual([]);
  });

  it('AI SDK provider name is "kaya", not "yunhou"', () => {
    // The Vercel AI SDK `createOpenAICompatible({ name })` field
    // is the brand the SDK stamps on internal logs. Pre-fix was
    // `name: "yunhou"` — leaks the old brand into any future SDK
    // debug output or third-party observability.
    const offenders: string[] = [];
    for (const file of allSourceFiles) {
      for (const [line, content] of readLines(file)) {
        if (/name:\s*"yunhou"/.test(content) && !isAllowed(content)) {
          offenders.push(`${relative(REPO_ROOT, file)}:${line}: ${content.trim()}`);
        }
      }
    }
    expect(offenders, 'AI SDK provider name must be "kaya"').toEqual([]);
  });

  it("no yunhou-core / yunhou-cli crate path references in production code", () => {
    // The a0281cd rebrand renamed the crates; any in-code path
    // reference to the old crate names (e.g. test fixtures,
    // doc comments) is drift.
    const offenders: string[] = [];
    for (const file of allSourceFiles) {
      for (const [line, content] of readLines(file)) {
        if (/(yunhou-core|yunhou-cli|yunhou_core|yunhou_cli)/.test(content) && !isAllowed(content)) {
          offenders.push(`${relative(REPO_ROOT, file)}:${line}: ${content.trim()}`);
        }
      }
    }
    expect(offenders, "crate names must be kaya-core / kaya-cli").toEqual([]);
  });

  it("Tauri eprintln log prefixes use [kaya], not [yunhou]", () => {
    // The hot-path eprintln in TauriLlmEventSink used
    // `[yunhou] failed to emit llm event: ...` — leaks the old
    // brand to the user's terminal on every event-emit failure
    // and confuses grep-based incident triage.
    const offenders: string[] = [];
    for (const file of allSourceFiles) {
      for (const [line, content] of readLines(file)) {
        if (file.endsWith(".rs") && /eprintln!\("\[yunhou\]/.test(content) && !isAllowed(content)) {
          offenders.push(`${relative(REPO_ROOT, file)}:${line}: ${content.trim()}`);
        }
      }
    }
    expect(offenders, 'eprintln! prefix must be "[kaya] ..."').toEqual([]);
  });

  it("Terminal.tsx has no raw console.log outside DBG wrapper", () => {
    // Pre-fix had 4 raw console.log("[YH-BI-IN]", ...), etc.
    // firing in shipped Tauri builds — every beforeinput event
    // dumped a JSON line to the user's terminal. The DBG
    // constant is gated by import.meta.env.DEV at the top of
    // the file; raw console.log escapes that gate.
    const terminalFile = join(REPO_ROOT, "src", "components", "Terminal.tsx");
    const lines = readLines(terminalFile);
    const offenders: string[] = [];
    for (const [line, content] of lines) {
      // Allow the single console.log inside the DBG function body
      // (line 45) and any future ones wrapped in a `// guard-rail-allow`
      // comment.
      if (/console\.log/.test(content) && !isAllowed(content) && !/DBG\(/.test(content)) {
        // The DBG function itself contains `console.log(...)` —
        // that's the gate. Detect it: the DBG function is the only
        // place `console.log` should appear outside a `DBG(...)` call.
        // If we see a `console.log` not preceded by a `DBG` wrapping
        // helper, it's a regression.
        //
        // Allowlist: any console.log with a `[YH-*]` dev-gated prefix
        // is permitted. `[YH-TERM]` is the original `DBG` prefix
        // (line 45); `[YH-CURSOR]` is the round-126 cursor diagnostic
        // prefix (snapshotCursor helper). Both call sites are wrapped
        // in `if (!import.meta.env.DEV) return;` guards, so they never
        // reach prod.
        const yhPrefixed = content.match(/console\.log\(`\[YH-(TERM|CURSOR)\]/);
        if (!yhPrefixed) {
          offenders.push(`Terminal.tsx:${line}: ${content.trim()}`);
          continue;
        }
        // review E-3 (2026-07-20): the prefix allowlist alone is not
        // the guard — it only matched the string, not the DEV gate.
        // A future `console.log("[YH-CURSOR]…")` added WITHOUT a DEV
        // gate would have sailed through, which is exactly the leak
        // this guardrail exists to prevent. Assert the gate is
        // actually nearby (within 12 source lines above the call).
        const idx = line - 1;
        const nearby = lines
          .slice(Math.max(0, idx - 12), idx + 1)
          .map(([, c]) => c)
          .join("\n");
        if (!nearby.includes("import.meta.env.DEV")) {
          offenders.push(
            `Terminal.tsx:${line}: [YH-*] console.log with no DEV gate ` +
              `within 12 lines: ${content.trim()}`,
          );
        }
      }
    }
    expect(
      offenders,
      "production IME overlay must use DBG(...), not raw console.log",
    ).toEqual([]);
  });

  it("scrubber has no idCn checksum filter (privacy-first)", () => {
    // Round-58 removed the isValidCnId filter because a typo'd
    // / fake 18-digit ID (e.g. 130634198801301717) was
    // silently leaking to the LLM. Re-introducing the filter
    // brings back the privacy leak.
    const scrubberFile = join(REPO_ROOT, "src", "lib", "scrubber.ts");
    const offenders: string[] = [];
    for (const [line, content] of readLines(scrubberFile)) {
      if (isAllowed(content)) continue;
      // Match the filter field or a function call that gates on
      // isValidCnId. The function isValidCnId itself may stay
      // (it's a public utility with its own tests) — only its
      // use as a filter or in scrub_cn_id is the regression.
      if (/filter:\s*\(match\)\s*=>\s*isValidCnId\(match\)/.test(content)) {
        offenders.push(`scrubber.ts:${line}: ${content.trim()}`);
      }
    }
    expect(
      offenders,
      "idCn must NOT have an isValidCnId filter (round-58 privacy-first)",
    ).toEqual([]);
  });

  it("scrub_cn_id (Rust) does not gate on is_valid_cn_id (privacy-first)", () => {
    // Symmetric to the TS guard rail. The Rust `scrub_cn_id`
    // function must redact any 18-digit run, not just
    // checksum-valid ones.
    const scrubRsFile = join(REPO_ROOT, "crates", "kaya-core", "src", "llm", "scrub.rs");
    // We look for the `if !is_valid_cn_id(candidate) { continue; }`
    // pattern inside `scrub_cn_id`. To avoid false positives on
    // the doc comment that REFERENCES this pattern (the round-58
    // explainer block), we only match the actual control-flow
    // form.
    const content = readFileSync(scrubRsFile, "utf8");
    const hasGate = /if\s+!is_valid_cn_id\(candidate\)\s*\{\s*continue;\s*\}/.test(content);
    expect(
      hasGate,
      "scrub_cn_id must not gate on is_valid_cn_id (round-58 privacy-first)",
    ).toBe(false);
  });
});
