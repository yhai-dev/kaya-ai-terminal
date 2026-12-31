#!/usr/bin/env node
import { execFileSync } from "node:child_process";
import { lstatSync, readdirSync, readFileSync, realpathSync } from "node:fs";
import { extname, join, resolve } from "node:path";
import { pathToFileURL } from "node:url";

export const ALLOWED_AGENT_DOC_PATHS = new Set([
  "docs/agents/claude-code/INDEX.md",
  "docs/agents/codex/INDEX.md",
  "docs/agents/kimi-code/INDEX.md",
  "docs/agents/opencode/INDEX.md",
]);

const FORBIDDEN_EXTENSIONS = new Set([
  ".p12", ".pem", ".key", ".cer", ".p8", ".mobileprovision", ".keystore", ".jks",
]);
const SAFE_MACOS_HOME_NAMES = new Set([
  "example", "example2", "test", "runner", "user", "username", "yourname", "alice", "bob",
  "you", "me", "dev", "foo", "demo", "fake", "fake-home", "tester", "someone", "other",
  "secret", "private", "remote", "real", "very-long-username", "alice@example.com", "开发者",
  "a", "o", "t", "u", "x", "xy", "...", "…",
]);
const WORKFLOW_FORBIDDEN_TOKENS = [
  ["self", "-hosted"].join(""),
  ["pull_request", "_target"].join(""),
  ["MACOS_CERT", "_P12"].join(""),
  ["TAURI_SIGNING", "_PRIVATE_KEY"].join(""),
  ["DeveloperID", "G2CA"].join(""),
];
const PLACEHOLDER_TOKENS = [
  ["<SECURITY_EMAIL_", "TBD>"].join(""),
  ["<AUTHOR_EMAIL_", "TBD>"].join(""),
];

const ALIBABA_WUYING_RE = new RegExp(["\\be", "cd-[a-z0-9]{10,}\\b"].join(""), "i");
const APPLE_DEVID_CN_RE = new RegExp(
  ["Developer ID ", "Application:\\s+([^\\n\"']+?)\\s*\\(([A-Z0-9]{10})\\)"].join(""),
  "g",
);
const PERSONAL_MACOS_HOME_RE = new RegExp(
  ["/Us", "ers/([^/\\\\'\"`\\s<>:|?*$,;)\\]}]+)(?:/|['\"`\\s,;)\\]}]|$)"].join(""),
  "gu",
);
const BOGON_HOST_RE = new RegExp(["@bo", "gon\\.host\\b"].join(""), "i");
const STAGING_ORIGIN_RE = new RegExp(["\\b(?:api-)?sta", "ging\\.(?:yunhouai\\.com|yhai\\.dev)\\b"].join(""), "i");
const SCRAPED_SOURCE_HEADER_RE = new RegExp(["<!", "--\\s*source:"].join(""), "i");
const UTF8_DECODER = new TextDecoder("utf-8", { fatal: true });
const UTF16LE_DECODER = new TextDecoder("utf-16le", { fatal: true });
const UTF16BE_DECODER = new TextDecoder("utf-16be", { fatal: true });

function normalizeRelPath(relPath) {
  return relPath.replaceAll("\\", "/").replace(/^\.\//, "");
}

function isUnsafeRelPath(normPath) {
  return !normPath || normPath.startsWith("/") || /^[a-zA-Z]:\//.test(normPath) ||
    normPath.split("/").some((seg) => seg === "..");
}

function isWorkflowPath(normPath) {
  return normPath.toLowerCase().startsWith(".github/workflows/");
}

const MEDIA_BINARY_EXTENSIONS = new Set([
  ".png", ".jpg", ".jpeg", ".gif", ".webp", ".icns", ".ico", ".woff", ".woff2", ".wasm", ".zip", ".gz",
]);
const BINARY_MAGICS = [
  [0, [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]],
  [0, [0xff, 0xd8, 0xff]],
  [0, [0x69, 0x63, 0x6e, 0x73]],
  [0, [0x00, 0x00, 0x01, 0x00]],
  [0, [0x47, 0x49, 0x46, 0x38, 0x37, 0x61]],
  [0, [0x47, 0x49, 0x46, 0x38, 0x39, 0x61]],
  [0, [0x77, 0x4f, 0x46, 0x46]],
  [0, [0x77, 0x4f, 0x46, 0x32]],
  [0, [0x00, 0x61, 0x73, 0x6d]],
  [0, [0x50, 0x4b, 0x03, 0x04]],
  [0, [0x1f, 0x8b]],
];

function hasKnownBinaryMagic(buf) {
  if (buf.length >= 12 && buf.subarray(0, 4).toString("ascii") === "RIFF" &&
      buf.subarray(8, 12).toString("ascii") === "WEBP") return true;
  return BINARY_MAGICS.some(([off, bytes]) =>
    buf.length >= off + bytes.length && bytes.every((b, idx) => buf[off + idx] === b));
}

function decodeScannableText(normPath, buf) {
  if (buf.length >= 2 && buf[0] === 0xff && buf[1] === 0xfe) {
    try { return { kind: "text", text: UTF16LE_DECODER.decode(buf.subarray(2)) }; } catch { return { kind: "invalid" }; }
  }
  if (buf.length >= 2 && buf[0] === 0xfe && buf[1] === 0xff) {
    try { return { kind: "text", text: UTF16BE_DECODER.decode(buf.subarray(2)) }; } catch { return { kind: "invalid" }; }
  }
  if (buf.length >= 3 && buf[0] === 0xef && buf[1] === 0xbb && buf[2] === 0xbf) {
    try { return { kind: "text", text: UTF8_DECODER.decode(buf.subarray(3)) }; } catch { return { kind: "invalid" }; }
  }
  if (MEDIA_BINARY_EXTENSIONS.has(extname(normPath).toLowerCase()) && hasKnownBinaryMagic(buf)) return { kind: "binary" };
  if (buf.includes(0)) return { kind: "invalid" };
  try { return { kind: "text", text: UTF8_DECODER.decode(buf) }; } catch { return { kind: "invalid" }; }
}

export function parseDenylist(text) {
  const out = [];
  const seen = new Set();
  for (const rawLine of text.split(/\r?\n/)) {
    const trimmed = rawLine.trim();
    if (!trimmed || trimmed.startsWith("#")) continue;
    const key = trimmed.toLowerCase();
    if (seen.has(key)) continue;
    seen.add(key);
    out.push(trimmed);
  }
  return out;
}

export function scanPath(relPath) {
  const norm = normalizeRelPath(relPath);
  const violations = [];
  if (isUnsafeRelPath(norm)) {
    violations.push({ file: norm, rule: "invalid_path", line: 0, detail: "path must stay relative inside repo root" });
    return violations;
  }
  const ext = extname(norm).toLowerCase();
  if (FORBIDDEN_EXTENSIONS.has(ext)) {
    violations.push({ file: norm, rule: "forbidden_extension", line: 0, detail: `forbidden key/certificate extension (${ext})` });
  }
  if (norm.toLowerCase().startsWith("docs/agents/") && !ALLOWED_AGENT_DOC_PATHS.has(norm)) {
    violations.push({ file: norm, rule: "agent_docs_not_whitelisted", line: 0, detail: "only the 4 original docs/agents/*/INDEX.md files may be tracked" });
  }
  return violations;
}

export function scanFileContent(relPath, content, options = {}) {
  const norm = normalizeRelPath(relPath);
  const strict = Boolean(options.strict);
  const extraLower = (options.extraDenylist ?? []).map((entry) => entry.toLowerCase());
  const violations = [];
  const warnings = [];
  const lines = content.split(/\r?\n/);
  const workflow = isWorkflowPath(norm);
  const inAgentDocs = norm.toLowerCase().startsWith("docs/agents/");

  for (let i = 0; i < lines.length; i += 1) {
    const line = lines[i];
    const lineNo = i + 1;
    const lower = line.toLowerCase();
    const add = (rule, detail, list = violations) => list.push({ file: norm, rule, line: lineNo, detail });

    if (inAgentDocs && SCRAPED_SOURCE_HEADER_RE.test(line)) {
      add("agent_docs_scraped_header", "scraped third-party documentation header is forbidden in tracked docs/agents/");
    }
    if (workflow) {
      for (const directive of WORKFLOW_FORBIDDEN_TOKENS) {
        if (lower.includes(directive.toLowerCase())) {
          add("workflow_forbidden_directive", "forbidden runner/signing/trigger directive in public GitHub workflow");
        }
      }
    }
    if (ALIBABA_WUYING_RE.test(line)) add("alibaba_wuying_id", "cloud desktop instance identifier detected");

    APPLE_DEVID_CN_RE.lastIndex = 0;
    for (let m; (m = APPLE_DEVID_CN_RE.exec(line)) !== null;) {
      if (!(m[1].trim() === "Example Corp" && m[2] === "TESTTEAM01")) {
        add("apple_developer_id_cn", "non-placeholder Apple Developer ID certificate identity detected");
        break;
      }
    }
    PERSONAL_MACOS_HOME_RE.lastIndex = 0;
    for (let m; (m = PERSONAL_MACOS_HOME_RE.exec(line)) !== null;) {
      const candidate = m[1];
      if (!SAFE_MACOS_HOME_NAMES.has(candidate.toLowerCase()) && !/^\{[^}]*\}?$/.test(candidate)) {
        add("personal_macos_home_path", "non-placeholder developer macOS home directory path detected");
        break;
      }
    }
    if (BOGON_HOST_RE.test(line)) add("local_bogon_host", "local bogon host email address detected");
    if (STAGING_ORIGIN_RE.test(line)) add("staging_origin", "hardcoded staging origin URL detected");

    for (const token of PLACEHOLDER_TOKENS) {
      if (line.includes(token)) {
        add("unfilled_placeholder", "unfilled public contact placeholder must be replaced before release", strict ? violations : warnings);
      }
    }
    for (let idx = 0; idx < extraLower.length; idx += 1) {
      if (lower.includes(extraLower[idx])) add("extra_denylist", `matched external denylist rule #${idx + 1}`);
    }
  }
  return { violations, warnings };
}

export function scanTrackedFiles({ repoRoot, files, strict = false, extraDenylist = [] }) {
  const violations = [];
  const warnings = [];
  for (const relPath of files) {
    const norm = normalizeRelPath(relPath);
    const pathHits = scanPath(norm);
    violations.push(...pathHits);
    if (pathHits.some((v) => v.rule === "invalid_path")) continue;

    const absPath = join(repoRoot, norm);
    let stat;
    try { stat = lstatSync(absPath); }
    catch {
      violations.push({ file: norm, rule: "unreadable_file", line: 0, detail: "tracked file could not be stat'd" });
      continue;
    }
    if (stat.isSymbolicLink()) {
      violations.push({ file: norm, rule: "forbidden_symlink", line: 0, detail: "symbolic links are not permitted in the public release tree" });
      continue;
    }
    if (!stat.isFile()) continue;
    const decoded = decodeScannableText(norm, readFileSync(absPath));
    if (decoded.kind === "binary") continue;
    if (decoded.kind === "invalid") {
      if (!pathHits.some((v) => v.rule === "forbidden_extension")) {
        violations.push({ file: norm, rule: "unreadable_text_encoding", line: 0, detail: "non-media file is not valid UTF-8/UTF-16 text and cannot be safely scanned" });
      }
      continue;
    }
    const res = scanFileContent(norm, decoded.text, { strict, extraDenylist });
    violations.push(...res.violations);
    warnings.push(...res.warnings);
  }
  return { ok: violations.length === 0, violations, warnings };
}

function listGitTrackedFiles(repoRoot) {
  return execFileSync("git", ["-C", repoRoot, "ls-files", "-z"], { encoding: "utf8" }).split("\0").filter(Boolean);
}

function walkRepoFiles(repoRoot, prefix = "") {
  const out = [];
  const dir = prefix ? join(repoRoot, prefix) : repoRoot;
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    if (entry.name === ".git") continue;
    const rel = prefix ? `${prefix}/${entry.name}` : entry.name;
    if (entry.isSymbolicLink() || entry.isFile()) out.push(rel);
    else if (entry.isDirectory()) out.push(...walkRepoFiles(repoRoot, rel));
  }
  return out;
}

function parseArgs(argv) {
  let root = process.cwd(), strict = false, walk = false, denylistFile = null;
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === "--strict") strict = true;
    else if (arg === "--walk") walk = true;
    else if (arg === "--root") {
      if (i + 1 >= argv.length) throw new Error("--root requires a directory path");
      root = resolve(argv[++i]);
    } else if (arg === "--denylist-file") {
      if (i + 1 >= argv.length) throw new Error("--denylist-file requires a file path");
      denylistFile = resolve(argv[++i]);
    } else throw new Error(`unknown argument: ${arg}`);
  }
  return { root, strict, walk, denylistFile };
}

function main() {
  try {
    const { root, strict, walk, denylistFile } = parseArgs(process.argv.slice(2));
    const extraDenylist = denylistFile ? parseDenylist(readFileSync(denylistFile, "utf8")) : [];
    const files = walk ? walkRepoFiles(root) : listGitTrackedFiles(root);
    const res = scanTrackedFiles({ repoRoot: root, files, strict, extraDenylist });
    for (const w of res.warnings) process.stderr.write(`WARN  [${w.rule}] ${w.file}:${w.line} ${w.detail}\n`);
    for (const v of res.violations) process.stderr.write(`FAIL  [${v.rule}] ${v.file}:${v.line} ${v.detail}\n`);
    if (!res.ok) {
      process.stderr.write(`public hygiene check failed: ${res.violations.length} violation(s)\n`);
      process.exit(1);
    }
    process.stdout.write(`public hygiene check OK: ${files.length} files scanned, 0 violations, ${res.warnings.length} warning(s)\n`);
  } catch (err) {
    process.stderr.write(`public hygiene check error: ${err instanceof Error ? err.message : String(err)}\n`);
    process.exit(2);
  }
}

if (process.argv[1] && import.meta.url === pathToFileURL(realpathSync(process.argv[1])).href) {
  main();
}
