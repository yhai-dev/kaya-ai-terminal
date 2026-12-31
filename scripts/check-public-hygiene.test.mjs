import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { mkdirSync, mkdtempSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

import {
  ALLOWED_AGENT_DOC_PATHS,
  parseDenylist,
  scanFileContent,
  scanPath,
  scanTrackedFiles,
} from "./check-public-hygiene.mjs";

const REPO_ROOT = fileURLToPath(new URL("../", import.meta.url));
const SCRIPT_PATH = join(REPO_ROOT, "scripts", "check-public-hygiene.mjs");

// Construct forbidden tokens dynamically so this test file itself passes --strict self-scan.
const tok = (...parts) => parts.join("");

function writeFixture(root, relPath, content) {
  const full = join(root, relPath);
  mkdirSync(dirname(full), { recursive: true });
  writeFileSync(full, content);
}

test("parseDenylist ignores blank lines and comments and trims entries", () => {
  const raw = [
    "# private literals",
    "",
    "  alpha-secret-token  ",
    "# another comment",
    "beta-host-entry",
    "alpha-secret-token",
  ].join("\n");
  assert.deepEqual(parseDenylist(raw), ["alpha-secret-token", "beta-host-entry"]);
  assert.deepEqual(parseDenylist("# only comments\n\n"), []);
});

test("scanPath enforces forbidden certificate/key extensions case-insensitively", () => {
  for (const ext of [".p12", ".P12", ".pem", ".key", ".cer", ".p8", ".mobileprovision", ".keystore", ".jks"]) {
    const hits = scanPath(`assets/cert${ext}`);
    assert.equal(hits.length, 1, `expected violation for ${ext}`);
    assert.equal(hits[0].rule, "forbidden_extension");
  }
  assert.deepEqual(scanPath("src/lib/app.ts"), []);
  assert.deepEqual(scanPath("docs/PRIVACY.md"), []);
});

test("scanPath enforces exact 4-file whitelist under docs/agents/ and rejects unsafe paths", () => {
  assert.equal(ALLOWED_AGENT_DOC_PATHS.size, 4);
  for (const allowed of [
    "docs/agents/claude-code/INDEX.md",
    "docs/agents/codex/INDEX.md",
    "docs/agents/kimi-code/INDEX.md",
    "docs/agents/opencode/INDEX.md",
  ]) {
    assert.deepEqual(scanPath(allowed), [], `expected ${allowed} to be allowed`);
  }
  // 5th agent directory INDEX.md must be rejected
  assert.equal(scanPath("docs/agents/other-agent/INDEX.md")[0].rule, "agent_docs_not_whitelisted");
  // Non-INDEX scraped page under allowed agent directory must be rejected
  assert.equal(scanPath("docs/agents/codex/cli.md")[0].rule, "agent_docs_not_whitelisted");
  // Top-level internal doc under docs/agents/ must be rejected
  assert.equal(scanPath("docs/agents/desktop-verification.md")[0].rule, "agent_docs_not_whitelisted");
  // Windows backslash normalization, case-variant bypass, and path traversal
  assert.deepEqual(scanPath("docs\\agents\\codex\\INDEX.md"), []);
  assert.equal(scanPath("docs\\agents\\extra\\INDEX.md").length, 1);
  assert.equal(scanPath("Docs/Agents/codex/INDEX.md")[0].rule, "agent_docs_not_whitelisted");
  assert.equal(scanPath("../outside.txt")[0].rule, "invalid_path");
  assert.equal(scanPath("/etc/passwd")[0].rule, "invalid_path");
});

test("scanFileContent blocks scraped source header inside whitelisted docs/agents/INDEX.md", () => {
  const scrapedHeader = tok("<!", "-- source: https://example.com/page -->\n# Index\n");
  const res = scanFileContent("docs/agents/codex/INDEX.md", scrapedHeader);
  assert.equal(res.violations.length, 1);
  assert.equal(res.violations[0].rule, "agent_docs_scraped_header");

  const clean = scanFileContent("docs/agents/codex/INDEX.md", "# Codex Driving Reference\n");
  assert.deepEqual(clean.violations, []);
});

test("scanFileContent blocks dangerous directives anywhere under .github/workflows/** regardless of extension", () => {
  const wfDirectives = [
    tok("runs-on: [self", "-hosted, macOS]"),
    tok("on:\n  pull_request", "_target:"),
    tok("secret: ${{ secrets.MACOS_CERT", "_P12 }}"),
    tok("key: ${{ secrets.TAURI_SIGNING", "_PRIVATE_KEY }}"),
    tok("cert: .github/certs/DeveloperID", "G2CA.cer"),
  ];
  for (const workflowFile of [
    ".github/workflows/ci.yml",
    ".github/workflows/ci.yml.disabled",
    ".github/workflows/ci.yml.in",
  ]) {
    for (const snippet of wfDirectives) {
      const wfRes = scanFileContent(workflowFile, snippet);
      assert.equal(wfRes.violations.length, 1, `expected failure in ${workflowFile}: ${snippet}`);
      assert.equal(wfRes.violations[0].rule, "workflow_forbidden_directive");
    }
  }
  // Normal prose outside .github/workflows/ mentioning self-hosted runners is allowed
  const nonWf = scanFileContent("docs/README.md", `We migrated away from ${tok("self", "-hosted")} runners.\n`);
  assert.deepEqual(nonWf.violations, []);

  const cleanWf = scanFileContent(
    ".github/workflows/ci.yml",
    "on: [push, pull_request]\njobs:\n  test:\n    runs-on: ubuntu-latest\n",
  );
  assert.deepEqual(cleanWf.violations, []);
});

test("scanFileContent blocks structural leaks (including parenthesized org CN and Unicode/non-allowlisted macOS usernames)", () => {
  const cases = [
    { rule: "alibaba_wuying_id", text: tok("DesktopId=ecd-", "abc123def456") },
    {
      rule: "apple_developer_id_cn",
      text: tok('identity = "Developer ID ', 'Application: Acme Private Co. (ABCD123456)"'),
    },
    {
      rule: "apple_developer_id_cn",
      text: tok('identity = "Developer ID ', 'Application: Acme (Shanghai) Ltd. (ABCD123456)"'),
    },
    {
      rule: "apple_developer_id_cn",
      text: tok('identity = "Developer ID ', 'Application: Example Corp (REALTEAM99)"'),
    },
    { rule: "personal_macos_home_path", text: tok("cache = /Us", "ers/li", "li/project") },
    { rule: "personal_macos_home_path", text: tok("cache = /Us", "ers/li", "li2/project") },
    { rule: "personal_macos_home_path", text: tok("cache = /Us", "ers/jack", "-tian/project") },
    { rule: "personal_macos_home_path", text: tok("cache = /Us", "ers/测试员/project") },
    { rule: "personal_macos_home_path", text: tok("cache = /Us", "ers/zhang", "san/ci-cache") },
    {
      rule: "personal_macos_home_path",
      text: `${tok("/Us", "ers/example/ok")} and ${tok("/Us", "ers/realdev/bad")}`,
    },
    { rule: "local_bogon_host", text: tok("email = dev@bo", "gon.host") },
    { rule: "staging_origin", text: tok("url = https://sta", "ging.yunhouai.com/auth") },
    { rule: "staging_origin", text: tok("url = https://api-sta", "ging.yhai.dev/auth") },
    { rule: "staging_origin", text: tok("url = https://sta", "ging.yhai.dev/console") },
  ];
  for (const { rule, text } of cases) {
    const res = scanFileContent("src/example.ts", text);
    assert.equal(res.violations.length, 1, `expected ${rule} violation for: ${text}`);
    assert.equal(res.violations[0].rule, rule);
    assert.equal(res.violations[0].line, 1);
    assert.ok(!res.violations[0].detail.includes("ABCD123456"), "must not echo raw Team ID");
    assert.ok(!res.violations[0].detail.includes("abc123def456"), "must not echo raw ECD ID");
  }

  // Approved synthetic/i18n placeholders (including example2, comma-delimited, template tokens) + prod domains pass
  const allowedPlaceholders = [
    "example", "example2", "test", "runner", "user", "username", "yourname", "alice", "bob",
    "you", "me", "dev", "foo", "demo", "fake", "fake-home", "tester", "someone", "other",
    "secret", "private", "remote", "real", "very-long-username", "alice@example.com", "开发者",
    "a", "o", "t", "u", "x", "xy", "...", "…",
  ];
  const cleanText = [
    'identity = "Developer ID Application: Example Corp (TESTTEAM01)"',
    ...allowedPlaceholders.map((u) => `path = /Users/${u}/project`),
    "// home=/Users/test, cwd=/tmp; alt=(/Users/example2)",
    "template = /Users/{USERNAME}/projects",
    "prod = https://www.yunhouai.com",
    "intl = https://yhai.dev",
    "api = https://api.yhai.dev",
  ].join("\n");
  assert.deepEqual(scanFileContent("src/example.ts", cleanText).violations, []);
});

test("scanFileContent gates unfilled TBD placeholders in strict mode vs warning in non-strict mode", () => {
  const secPlaceholder = tok("Contact: <SECURITY_EMAIL_", "TBD>");
  const authPlaceholder = tok("Author: <AUTHOR_EMAIL_", "TBD>");

  const nonStrict = scanFileContent("SECURITY.md", `${secPlaceholder}\n${authPlaceholder}`, { strict: false });
  assert.equal(nonStrict.violations.length, 0);
  assert.equal(nonStrict.warnings.length, 2);

  const strict = scanFileContent("SECURITY.md", `${secPlaceholder}\n${authPlaceholder}`, { strict: true });
  assert.equal(strict.violations.length, 2);
  assert.equal(strict.warnings.length, 0);
  assert.ok(strict.violations.every((v) => v.rule === "unfilled_placeholder"));
});

test("scanTrackedFiles catches leaks injected into files named check-public-hygiene.{mjs,test.mjs} (no whole-file exemption)", (t) => {
  const root = mkdtempSync(join(tmpdir(), "hygiene-self-inject-"));
  t.after(() => rmSync(root, { recursive: true, force: true }));

  const customToken = tok("private-corp-", "secret-slug-99");
  const extra = parseDenylist(`${customToken}\n`);
  const injected = `const leaked = "${tok("/Us", "ers/aliceprivate/cache")}";\nconst p = "${customToken.toUpperCase()}";\n`;

  for (const selfPath of [
    "scripts/check-public-hygiene.mjs",
    "scripts/check-public-hygiene.test.mjs",
  ]) {
    writeFixture(root, selfPath, injected);
    const res = scanTrackedFiles({
      repoRoot: root,
      files: [selfPath],
      strict: true,
      extraDenylist: extra,
    });
    assert.equal(res.ok, false, `expected scanTrackedFiles to fail on injected ${selfPath}`);
    assert.deepEqual(
      res.violations.map((v) => v.rule).sort(),
      ["extra_denylist", "personal_macos_home_path"],
    );
  }
});

test("scanner and its test file pass --strict self-scan cleanly", () => {
  const res = scanTrackedFiles({
    repoRoot: REPO_ROOT,
    files: ["scripts/check-public-hygiene.mjs", "scripts/check-public-hygiene.test.mjs"],
    strict: true,
    extraDenylist: [
      tok("li", "li"),
      tok("li", "li2"),
      tok("jack", "-tian"),
      tok("zhang", "san"),
    ],
  });
  assert.equal(res.ok, true, `unexpected self-scan violations: ${JSON.stringify(res.violations)}`);
  assert.deepEqual(res.violations, []);
  assert.deepEqual(res.warnings, []);
});

test("scanTrackedFiles inspects content bytes: allows real PNG, rejects .p12/.cer, scans plain-text .bin, decodes UTF-16LE BOM, rejects NUL-corrupted text", (t) => {
  const root = mkdtempSync(join(tmpdir(), "hygiene-bin-"));
  t.after(() => rmSync(root, { recursive: true, force: true }));

  // Valid PNG magic header passes cleanly
  writeFixture(root, "assets/logo.png", Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00]));
  const cleanPng = scanTrackedFiles({ repoRoot: root, files: ["assets/logo.png"], strict: true });
  assert.equal(cleanPng.ok, true);

  // Forbidden binary certs (.p12 and .cer) are rejected
  writeFixture(root, "certs/signing.p12", Buffer.from([0x30, 0x82, 0x00, 0x01]));
  writeFixture(root, "certs/ca.cer", Buffer.from([0x30, 0x82, 0x04, 0x3e, 0x00, 0x01]));
  const certScan = scanTrackedFiles({
    repoRoot: root,
    files: ["certs/signing.p12", "certs/ca.cer"],
    strict: true,
  });
  assert.equal(certScan.ok, false);
  assert.deepEqual(
    certScan.violations.map((v) => `${v.file}:${v.rule}`).sort(),
    ["certs/ca.cer:forbidden_extension", "certs/signing.p12:forbidden_extension"],
  );

  // Plain-text .bin containing external denylist secret must NOT be skipped by extension
  const secretToken = tok("secret-bin-", "payload-42");
  writeFixture(root, "data/payload.bin", `leaked=${secretToken}\n`);
  const binScan = scanTrackedFiles({
    repoRoot: root,
    files: ["data/payload.bin"],
    strict: true,
    extraDenylist: [secretToken],
  });
  assert.equal(binScan.ok, false);
  assert.equal(binScan.violations[0].rule, "extra_denylist");

  // UTF-16LE BOM INDEX.md containing scraped source header must be decoded and caught
  const utf16Content = Buffer.concat([
    Buffer.from([0xff, 0xfe]),
    Buffer.from(tok("<!", "-- source: https://example.com/doc -->\n# Index\n"), "utf16le"),
  ]);
  writeFixture(root, "docs/agents/codex/INDEX.md", utf16Content);
  const utf16Scan = scanTrackedFiles({
    repoRoot: root,
    files: ["docs/agents/codex/INDEX.md"],
    strict: true,
  });
  assert.equal(utf16Scan.ok, false);
  assert.equal(utf16Scan.violations[0].rule, "agent_docs_scraped_header");

  // Unrecognized binary / NUL-corrupted text file without BOM fails closed
  writeFixture(root, "src/corrupt.txt", Buffer.from([0x68, 0x69, 0x00, 0xff, 0xfe]));
  const corruptScan = scanTrackedFiles({
    repoRoot: root,
    files: ["src/corrupt.txt"],
    strict: true,
  });
  assert.equal(corruptScan.ok, false);
  assert.equal(corruptScan.violations[0].rule, "unreadable_text_encoding");
});

test("scanTrackedFiles does not follow symlinks outside repoRoot and flags symlink violations safely", (t) => {
  if (process.platform === "win32") return;
  const root = mkdtempSync(join(tmpdir(), "hygiene-sym-"));
  const outside = mkdtempSync(join(tmpdir(), "hygiene-out-"));
  t.after(() => {
    rmSync(root, { recursive: true, force: true });
    rmSync(outside, { recursive: true, force: true });
  });
  const target = join(outside, "outside.txt");
  writeFileSync(target, tok("url = https://sta", "ging.yunhouai.com"));
  mkdirSync(join(root, "docs", "agents", "codex"), { recursive: true });
  symlinkSync(target, join(root, "docs", "agents", "codex", "INDEX.md"));

  const res = scanTrackedFiles({
    repoRoot: root,
    files: ["docs/agents/codex/INDEX.md"],
    strict: true,
  });
  assert.equal(res.ok, false);
  assert.equal(res.violations[0].rule, "forbidden_symlink");
});

test("CLI covers git mode, --walk pass/fail, --strict, valid denylist hit/miss, and fail-closed errors", (t) => {
  const root = mkdtempSync(join(tmpdir(), "hygiene-cli-"));
  t.after(() => rmSync(root, { recursive: true, force: true }));

  writeFixture(root, "src/index.ts", "export const prod = 'https://yhai.dev';\n");
  writeFixture(root, "docs/agents/codex/INDEX.md", "# Codex Driving Reference\n");
  writeFixture(root, "SECURITY.md", tok("Report to <SECURITY_EMAIL_", "TBD>\n"));

  const env = { PATH: process.env.PATH, HOME: root, GIT_CONFIG_NOSYSTEM: "1" };
  execFileSync("git", ["init", "-q"], { cwd: root, env });
  execFileSync("git", ["add", "-A"], { cwd: root, env });

  // Non-strict passes with warning on placeholder
  const okOut = execFileSync(process.execPath, [SCRIPT_PATH, "--root", root], { encoding: "utf8", stdio: "pipe" });
  assert.match(okOut, /OK|0 violation/i);

  // Strict fails on placeholder (git mode and --walk mode)
  for (const extraArgs of [[], ["--walk"]]) {
    assert.throws(
      () => execFileSync(process.execPath, [SCRIPT_PATH, "--root", root, "--strict", ...extraArgs], { encoding: "utf8", stdio: "pipe" }),
      (err) => err.status === 1,
    );
  }

  // Fix placeholder -> strict + --walk passes
  writeFixture(root, "SECURITY.md", "Report to security@example.com\n");
  execFileSync(process.execPath, [SCRIPT_PATH, "--root", root, "--strict", "--walk"], { encoding: "utf8", stdio: "pipe" });

  // Valid denylist with NO hit exits 0
  const missDenyPath = join(root, "..", `deny-miss-${Date.now()}.txt`);
  t.after(() => rmSync(missDenyPath, { force: true }));
  writeFileSync(missDenyPath, "# deny\nnever-present-token-xyz\n");
  const missOut = execFileSync(
    process.execPath,
    [SCRIPT_PATH, "--root", root, "--strict", "--denylist-file", missDenyPath],
    { encoding: "utf8", stdio: "pipe" },
  );
  assert.match(missOut, /0 violations/i);

  // Valid denylist WITH hit exits 1
  const hitDenyPath = join(root, "..", `deny-hit-${Date.now()}.txt`);
  t.after(() => rmSync(hitDenyPath, { force: true }));
  writeFileSync(hitDenyPath, "# deny\nyhai.dev\n");
  assert.throws(
    () =>
      execFileSync(
        process.execPath,
        [SCRIPT_PATH, "--root", root, "--strict", "--denylist-file", hitDenyPath],
        { encoding: "utf8", stdio: "pipe" },
      ),
    (err) => err.status === 1,
  );

  // Missing denylist file -> fail closed (exit 2)
  assert.throws(
    () =>
      execFileSync(
        process.execPath,
        [SCRIPT_PATH, "--root", root, "--denylist-file", join(root, "does-not-exist.txt")],
        { encoding: "utf8", stdio: "pipe" },
      ),
    (err) => err.status === 2,
  );

  // Unknown flag -> fail closed (exit 2)
  assert.throws(
    () => execFileSync(process.execPath, [SCRIPT_PATH, "--bogus-flag"], { encoding: "utf8", stdio: "pipe" }),
    (err) => err.status === 2,
  );
});
