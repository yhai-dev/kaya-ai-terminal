// Kaya v4.0.0 真机验证沙箱夹具与只读 CLI 环境探测：
// - 在隔离 runRoot/workspace 下构建 project-a（含 linked worktree project-a-wt2）、
//   project-b（独立 Git 仓库）与 unbound-dir（非 Git 普通目录）；
// - 只读解析 agy 安装根目录并安全并入 sandbox.install_roots；
// - 只读 PATH 探测本机外部 CLI（codex / claude / kimi / opencode / agy / node / git），绝不执行未知外部程序。
import { spawnSync } from "node:child_process";
import { accessSync, constants, existsSync, mkdirSync, realpathSync, writeFileSync } from "node:fs";
import { homedir } from "node:os";
import { delimiter, dirname, isAbsolute, join, resolve } from "node:path";
import { resolveInstallRoots } from "./dev-verify-sandbox.mjs";

const FORBIDDEN_PATH_CHARS = /["\\\n\r\0]/;

function runGit(cwd, args) {
  const res = spawnSync("git", args, {
    cwd,
    encoding: "utf8",
    timeout: 30_000,
    env: {
      ...process.env,
      GIT_TERMINAL_PROMPT: "0",
    },
  });
  if (res.error || res.status !== 0) {
    const detail = (res.stderr || res.stdout || res.error?.message || "git_failed").trim();
    throw new Error(`v4_fixture_git_failed: git ${args.join(" ")} -> ${detail}`);
  }
  return (res.stdout || "").trim();
}

function initGitRepo(repoDir, files, commitMessage) {
  mkdirSync(repoDir, { recursive: true, mode: 0o700 });
  runGit(repoDir, ["init", "-b", "main"]);
  runGit(repoDir, ["config", "user.name", "Kaya Live Verify"]);
  runGit(repoDir, ["config", "user.email", "verify@kaya.local"]);
  for (const [relPath, content] of Object.entries(files)) {
    const absPath = join(repoDir, relPath);
    mkdirSync(dirname(absPath), { recursive: true, mode: 0o700 });
    writeFileSync(absPath, content, { mode: 0o600 });
  }
  runGit(repoDir, ["add", "."]);
  runGit(repoDir, ["-c", "commit.gpgsign=false", "commit", "-m", commitMessage]);
}

/**
 * 在隔离 workspaceRoot 下构建 V1–V6 所需沙箱工作区：
 * - project-a：Git 仓库 + passing node:test 夹具
 * - project-a-wt2：project-a 的真实 linked worktree（分支 wt2）
 * - project-b：独立 Git 仓库（用于跨项目硬 ACL 隔离）
 * - unbound-dir：普通非 Git 目录（用于 Unbound 作用域隔离）
 */
export function createSandboxWorkspace(workspaceRoot) {
  if (typeof workspaceRoot !== "string" || workspaceRoot.trim().length === 0) {
    throw new TypeError("workspaceRoot must be a non-empty path");
  }
  const resolvedRoot = resolve(workspaceRoot);
  mkdirSync(resolvedRoot, { recursive: true, mode: 0o700 });

  const projectA = join(resolvedRoot, "project-a");
  const projectAWt2 = join(resolvedRoot, "project-a-wt2");
  const projectB = join(resolvedRoot, "project-b");
  const unboundDir = join(resolvedRoot, "unbound-dir");

  initGitRepo(
    projectA,
    {
      "package.json": `${JSON.stringify({
        name: "kaya-live-project-a",
        private: true,
        type: "module",
        scripts: { test: "node --test" },
      }, null, 2)}\n`,
      "src/calculator.mjs": [
        "// Baseline math helpers for Kaya v4.0.0 live verification (Project A).",
        "export function add(a, b) {",
        "  return a + b;",
        "}",
        "",
        "export function multiply(a, b) {",
        "  return a * b;",
        "}",
        "",
        "// Baseline helper: clamp a value into [min, max].",
        "export function clamp(value, min, max) {",
        "  if (min > max) throw new RangeError(\"min must not exceed max\");",
        "  return Math.min(Math.max(value, min), max);",
        "}",
        "",
      ].join("\n"),
      "test/calculator.test.mjs": [
        "import assert from \"node:assert/strict\";",
        "import test from \"node:test\";",
        "import { add, clamp, multiply } from \"../src/calculator.mjs\";",
        "",
        "test(\"baseline calculator helpers pass\", () => {",
        "  assert.equal(add(2, 3), 5);",
        "  assert.equal(multiply(4, 5), 20);",
        "  assert.equal(clamp(12, 0, 10), 10);",
        "  assert.equal(clamp(-3, 0, 10), 0);",
        "});",
        "",
      ].join("\n"),
      "README.md": "# Kaya Live Verification Project A\n\nControlled sandbox repository for V1–V6 live scenarios.\n",
    },
    "baseline fixture",
  );

  runGit(projectA, ["worktree", "add", projectAWt2, "-b", "wt2"]);

  initGitRepo(
    projectB,
    {
      "src/service.mjs": [
        "// Independent repository for cross-project ACL verification (Project B).",
        "export function projectTag() {",
        "  return \"PROJECT_B_ISOLATED\";",
        "}",
        "",
      ].join("\n"),
      "README.md": "# Kaya Live Verification Project B\n\nIndependent Git repository for cross-project memory isolation.\n",
    },
    "project-b baseline",
  );

  mkdirSync(unboundDir, { recursive: true, mode: 0o700 });
  writeFileSync(
    join(unboundDir, "notes.txt"),
    "Unbound non-git workspace notes for Kaya v4.0.0 ACL verification.\n",
    { mode: 0o600 },
  );

  return {
    workspaceRoot: resolvedRoot,
    projectA,
    projectAWt2,
    projectB,
    unboundDir,
  };
}

function findExecutableInDirs(name, dirs, isExecutable) {
  for (const dir of dirs) {
    if (!dir || !isAbsolute(dir)) continue;
    const candidate = join(dir, name);
    if (isExecutable(candidate)) return candidate;
  }
  return null;
}

function defaultIsExecutable(filePath) {
  try {
    if (!existsSync(filePath)) return false;
    accessSync(filePath, constants.X_OK);
    return true;
  } catch {
    return false;
  }
}

function buildSearchDirs(env = process.env, realHome = homedir()) {
  const pathDirs = typeof env?.PATH === "string"
    ? env.PATH.split(delimiter).filter(Boolean)
    : [];
  const fallbackDirs = [
    join(realHome, ".local", "bin"),
    join(realHome, ".kimi-code", "bin"),
    "/opt/homebrew/bin",
    "/usr/local/bin",
    "/usr/bin",
    "/bin",
  ];
  return Array.from(new Set([...pathDirs, ...fallbackDirs]));
}

function canonicalSafe(pathStr, realpathImpl = realpathSync) {
  try {
    return realpathImpl(resolve(pathStr));
  } catch {
    return resolve(pathStr);
  }
}

/**
 * 只读定位 agy 安装根目录（用于 V6 在 Seatbelt 沙箱内允许读取 agy 可执行文件）。
 * 若缺失、相对路径或命中禁止根（/、/tmp、/private/tmp、/var/tmp、$HOME）一律返回 null。
 */
export function resolveAgyInstallRoot({
  env = process.env,
  homeDir = homedir(),
  whichImpl = null,
  isExecutableImpl = defaultIsExecutable,
  realpathImpl = realpathSync,
} = {}) {
  let candidate = null;
  if (typeof whichImpl === "function") {
    candidate = whichImpl("agy");
  } else {
    candidate = findExecutableInDirs("agy", buildSearchDirs(env, homeDir), isExecutableImpl);
  }
  if (typeof candidate !== "string" || candidate.length === 0 || !isAbsolute(candidate)) {
    return null;
  }
  let resolvedBinary;
  try {
    resolvedBinary = realpathImpl(candidate);
  } catch {
    return null;
  }
  if (!isAbsolute(resolvedBinary) || FORBIDDEN_PATH_CHARS.test(resolvedBinary)) {
    return null;
  }
  const installDir = dirname(resolvedBinary);
  if (!isAbsolute(installDir) || FORBIDDEN_PATH_CHARS.test(installDir)) {
    return null;
  }
  const canonicalDir = canonicalSafe(installDir, realpathImpl);
  const forbidden = new Set([
    "/",
    "/tmp",
    "/private/tmp",
    "/var/tmp",
    "/private/var/tmp",
    resolve(homeDir),
    canonicalSafe(homeDir, realpathImpl),
  ]);
  if (forbidden.has(installDir) || forbidden.has(canonicalDir)) {
    return null;
  }
  return installDir;
}

/**
 * 合并基础 Agent 安装根与 agy 安装根，返回去重后的绝对路径列表。
 */
export async function resolveLiveInstallRoots({
  resolveBaseRoots = resolveInstallRoots,
  env = process.env,
  realHome = homedir(),
  whichImpl = null,
  isExecutableImpl = defaultIsExecutable,
  realpathImpl = realpathSync,
} = {}) {
  const baseRoots = await resolveBaseRoots();
  const merged = [];
  for (const entry of Array.isArray(baseRoots) ? baseRoots : []) {
    if (typeof entry === "string" && isAbsolute(entry) && !merged.includes(entry)) {
      merged.push(entry);
    }
  }
  const agyRoot = resolveAgyInstallRoot({
    env,
    homeDir: realHome,
    whichImpl,
    isExecutableImpl,
    realpathImpl,
  });
  if (agyRoot && !merged.includes(agyRoot)) {
    merged.push(agyRoot);
  }
  return merged;
}

/**
 * 只读扫描外部 CLI 在 PATH / 常规安装目录的可用性（不执行任何子进程）。
 */
export function detectInstalledClis({
  env = process.env,
  realHome = homedir(),
  isExecutableImpl = defaultIsExecutable,
} = {}) {
  const dirs = buildSearchDirs(env, realHome);
  const targets = ["codex", "claude", "kimi", "opencode", "agy", "node", "git"];
  const result = {};
  for (const name of targets) {
    const found = findExecutableInDirs(name, dirs, isExecutableImpl);
    result[name] = {
      installed: Boolean(found),
      path: found,
    };
  }
  return result;
}
