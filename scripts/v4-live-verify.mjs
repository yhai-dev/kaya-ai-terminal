#!/usr/bin/env node
// Kaya v4.0.0 macOS 单机真机验证主编排器（serve / wait-ready / status / run / stop）。
//
// 架构要点：
// - serve [--keep] [--persistent | --ephemeral]：默认启用持久化隔离验证 profile（mode="run",
//   secrets_backend="profile_keyring"，独立 dev Keychain namespace `com.kaya.byok.dev.<profile>`），
//   重启/重编后仍保留 DeepSeek API Key 与本地设置；显式 `--ephemeral` 退回随机 runId + InMemorySecretsBackend；
//   沙箱工作区（<runRoot>/workspace/{project-a, project-a-wt2, project-b, unbound-dir}）每次 serve 重建干净初始状态；
//   active.json（供 kaya-verify / kaya-verify-evidence MCP 连接）以及带令牌校验的回环控制服务；
// - 用户只需在已打开的 DEV 窗口 Settings 里录入一次官方 DeepSeek API Key（deepseek-flash），
//   后续可重复运行 `npm run v4:verify -- run preflight|v1..v6|all` 复用同一持久化隔离 profile 与凭据。
import { createHash, randomBytes, timingSafeEqual } from "node:crypto";
import {
  chmodSync,
  existsSync,
  lstatSync,
  mkdirSync,
  readFileSync,
  renameSync,
  rmSync,
  statSync,
  symlinkSync,
  writeFileSync,
} from "node:fs";
import { createServer as createHttpServer, request as httpRequest } from "node:http";
import { homedir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { runChild } from "./child-lifecycle.mjs";
import { assertRunRootIsolated, checkoutIdForPath, runProfile, writeRuntimeManifest } from "./dev-profiles.mjs";
import { writeConnectionFile } from "./dev-verify-connection.mjs";
import { startDesktopRun } from "./dev-verify-desktop.mjs";
import { mirrorAppLog } from "./dev-verify-evidence-mirror.mjs";
import { prependRust1960Path } from "./tauri-dev-isolated.mjs";
import { resolveLocalDevCodesignEnv } from "./macos-dev-codesign.mjs";
import { createPage } from "../tests/live/webdriver-page.mjs";
import { createSandboxWorkspace, detectInstalledClis, resolveLiveInstallRoots } from "./v4-live-fixtures.mjs";
import {
  V4_SCENARIOS,
  computeOverallStatus,
  ensureWorkspaceSurface,
  executePeerWebOp,
  runV4Scenario,
  writeV4Report,
} from "./v4-live-scenarios.mjs";

export const REPO_ROOT = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const DEFAULT_WAIT_TIMEOUT_MS = 600_000;
const CONTROL_MAX_BODY_BYTES = 16 * 1024;
const TOKEN_RE = /^[A-Za-z0-9_-]{24}$/;

function nowIso() {
  return new Date().toISOString();
}

function sha256Equal(provided, expected) {
  const a = createHash("sha256").update(typeof provided === "string" ? provided : "").digest();
  const b = createHash("sha256").update(expected).digest();
  return timingSafeEqual(a, b);
}

function atomicWriteJson0600(filePath, data) {
  mkdirSync(dirname(filePath), { recursive: true, mode: 0o700 });
  const tmp = `${filePath}.tmp-${process.pid}-${Date.now()}`;
  writeFileSync(tmp, `${JSON.stringify(data, null, 2)}\n`, { mode: 0o600 });
  chmodSync(tmp, 0o600);
  renameSync(tmp, filePath);
}

function safeUnlink(filePath) {
  try {
    rmSync(filePath, { force: true });
  } catch {
    // ignore cleanup error
  }
}

function isPidAlive(pid) {
  if (!Number.isInteger(pid) || pid <= 0) return false;
  try {
    process.kill(pid, 0);
    return true;
  } catch (err) {
    return err?.code === "EPERM";
  }
}

function readJsonNoSymlink(filePath) {
  const st = lstatSync(filePath);
  if (st.isSymbolicLink() || !st.isFile()) {
    throw new Error(`v4_unsafe_file:${filePath}`);
  }
  return JSON.parse(readFileSync(filePath, "utf8"));
}

export function persistentVerifyRunId(projectRoot = REPO_ROOT) {
  return createHash("sha256")
    .update(`v4-live-verify:${resolve(projectRoot)}`)
    .digest("hex")
    .slice(0, 12);
}

const PERSISTENT_KEYCHAIN_DANGLING_WARNING =
  "persistent verify HOME login keychain is a dangling symlink: macOS may still report " +
  "\"A default keychain could not be found\"; repoint it at the real user login keychain";

const defaultVerifyKeychainFs = Object.freeze({
  lstat: (path) => lstatSync(path),
  stat: (path) => statSync(path),
  mkdir: (path, options) => mkdirSync(path, options),
  symlink: (target, path) => symlinkSync(target, path),
});

export function ensurePersistentVerifyLoginKeychain(profile, {
  platform = process.platform,
  realHome = homedir(),
  fs = defaultVerifyKeychainFs,
} = {}) {
  if (profile?.mode !== "run" || profile?.persistent !== true) {
    throw new Error("ensurePersistentVerifyLoginKeychain requires persistent run profile");
  }
  if (platform !== "darwin") {
    return { created: false, target: null, source: null };
  }
  const target = join(profile.home, "Library", "Keychains", "login.keychain-db");
  const source = join(realHome, "Library", "Keychains", "login.keychain-db");
  let exists = false;
  try {
    fs.lstat(target);
    exists = true;
  } catch (err) {
    if (err?.code !== "ENOENT") {
      throw new Error(`persistent verify HOME login keychain provisioning failed: lstat target (${err?.code || "unknown"})`);
    }
  }
  if (exists) {
    try {
      fs.stat(target);
      return { created: false, target, source };
    } catch (err) {
      if (err?.code !== "ENOENT") {
        throw new Error(`persistent verify HOME login keychain provisioning failed: stat target (${err?.code || "unknown"})`);
      }
      return { created: false, target, source, dangling: true, warning: PERSISTENT_KEYCHAIN_DANGLING_WARNING };
    }
  }
  let sourceStat = null;
  try {
    sourceStat = fs.stat(source);
  } catch (err) {
    if (err?.code !== "ENOENT") {
      throw new Error(`persistent verify HOME login keychain provisioning failed: stat source (${err?.code || "unknown"})`);
    }
  }
  if (!sourceStat?.isFile()) {
    throw new Error(
      `macOS default login keychain not found as a regular file at ${source}; ` +
      "persistent verify HOME can only symlink to the real user login keychain",
    );
  }
  try {
    fs.mkdir(dirname(target), { recursive: true, mode: 0o700 });
  } catch (err) {
    throw new Error(`persistent verify HOME login keychain provisioning failed: mkdir parent (${err?.code || "unknown"})`);
  }
  try {
    fs.symlink(source, target);
    return { created: true, target, source };
  } catch (err) {
    if (err?.code === "EEXIST") {
      return { created: false, target, source };
    }
    throw new Error(`persistent verify HOME login keychain provisioning failed: symlink (${err?.code || "unknown"})`);
  }
}

export async function hasVisibleTerminalPanel(ui) {
  const panels = await ui.byTestIdAll("terminal-panel");
  for (const panel of panels) {
    if (await ui.visible(panel)) return true;
  }
  return false;
}

export function sessionPaths(realHome = homedir(), repoRoot = REPO_ROOT) {
  const checkoutId = checkoutIdForPath(repoRoot);
  const runsDir = join(realHome, ".kaya-dev-home", "runs", checkoutId);
  const reportDir = join(realHome, ".kaya-dev-home", "reports", checkoutId);
  return {
    checkoutId,
    runsDir,
    reportDir,
    bootPath: join(runsDir, "v4-live-boot.json"),
    bootErrorPath: join(runsDir, "v4-live-boot-error.json"),
    sessionPath: join(runsDir, "v4-live-session.json"),
    activePath: join(runsDir, "active.json"),
  };
}

export function parseV4Args(argv) {
  if (!Array.isArray(argv) || argv.length === 0) {
    return { ok: false, error: "v4_usage: subcommand required (serve|wait-ready|status|run|stop)" };
  }
  const [sub, ...rest] = argv;
  if (sub === "--help" || sub === "-h" || sub === "help") {
    return { ok: true, command: "help" };
  }
  if (sub === "serve") {
    let keep = false;
    let persistent = true;
    for (const arg of rest) {
      if (arg === "--keep") keep = true;
      else if (arg === "--persistent") persistent = true;
      else if (arg === "--ephemeral") persistent = false;
      else return { ok: false, error: `v4_usage: unknown serve flag ${arg}` };
    }
    return { ok: true, command: "serve", keep, persistent };
  }
  if (sub === "wait-ready") {
    let timeoutMs = DEFAULT_WAIT_TIMEOUT_MS;
    for (let i = 0; i < rest.length; i += 1) {
      if (rest[i] === "--timeout-ms" && i + 1 < rest.length) {
        const parsed = Number(rest[++i]);
        if (!Number.isInteger(parsed) || parsed <= 0) {
          return { ok: false, error: "v4_usage: invalid --timeout-ms" };
        }
        timeoutMs = parsed;
      } else {
        return { ok: false, error: `v4_usage: unknown wait-ready flag ${rest[i]}` };
      }
    }
    return { ok: true, command: "wait-ready", timeoutMs };
  }
  if (sub === "status") {
    if (rest.length > 0) return { ok: false, error: `v4_usage: unexpected arg ${rest[0]}` };
    return { ok: true, command: "status" };
  }
  if (sub === "stop") {
    if (rest.length > 0) return { ok: false, error: `v4_usage: unexpected arg ${rest[0]}` };
    return { ok: true, command: "stop" };
  }
  if (sub === "run") {
    if (rest.length === 0) return { ok: false, error: "v4_usage: scenario required" };
    const scenarios = [];
    for (const item of rest) {
      if (item === "all") {
        for (const s of V4_SCENARIOS) {
          if (!scenarios.includes(s)) scenarios.push(s);
        }
      } else if (V4_SCENARIOS.includes(item)) {
        if (!scenarios.includes(item)) scenarios.push(item);
      } else {
        return { ok: false, error: `v4_usage: unknown scenario ${item}` };
      }
    }
    return { ok: true, command: "run", scenarios };
  }
  return { ok: false, error: `v4_usage: unknown subcommand ${sub}` };
}

async function readBoundedJson(req, limit = CONTROL_MAX_BODY_BYTES) {
  const chunks = [];
  let bytes = 0;
  for await (const chunk of req) {
    bytes += chunk.length;
    if (bytes > limit) throw new Error("body_too_large");
    chunks.push(chunk);
  }
  if (bytes === 0) return {};
  return JSON.parse(Buffer.concat(chunks).toString("utf8"));
}

function sendJson(res, status, payload) {
  const body = JSON.stringify(payload);
  res.writeHead(status, { "content-type": "application/json" });
  res.end(body);
}

/**
 * 创建仅绑定 127.0.0.1 的鉴权控制 HTTP 服务。
 */
export async function createControlServer({ token, getStatus, onRunScenario, onPeerOp, onStop }) {
  if (!TOKEN_RE.test(token)) throw new TypeError("control token must be 24-char base64url");
  let busy = false;
  const server = createHttpServer(async (req, res) => {
    if (!sha256Equal(req.headers["x-kaya-v4-token"], token)) {
      sendJson(res, 401, { ok: false, error: "unauthorized" });
      return;
    }
    const url = new URL(req.url || "/", "http://127.0.0.1");
    if (req.method === "GET" && url.pathname === "/status") {
      sendJson(res, 200, { ok: true, ...getStatus() });
      return;
    }
    if (req.method === "POST" && url.pathname === "/scenario/run") {
      let body;
      try {
        body = await readBoundedJson(req);
      } catch {
        sendJson(res, 400, { ok: false, error: "invalid_json" });
        return;
      }
      const scenario = body?.scenario;
      if (typeof scenario !== "string" || !V4_SCENARIOS.includes(scenario)) {
        sendJson(res, 400, { ok: false, error: "invalid_scenario" });
        return;
      }
      if (busy) {
        sendJson(res, 409, { ok: false, error: "scenario_in_progress" });
        return;
      }
      busy = true;
      try {
        const outcome = await onRunScenario(scenario);
        sendJson(res, 200, { ok: true, ...outcome });
      } catch (error) {
        sendJson(res, 500, { ok: false, error: error?.message || String(error) });
      } finally {
        busy = false;
      }
      return;
    }
    if (req.method === "POST" && url.pathname === "/peer-op") {
      if (typeof onPeerOp !== "function") {
        sendJson(res, 404, { ok: false, error: "peer_op_not_configured" });
        return;
      }
      let body;
      try {
        body = await readBoundedJson(req);
      } catch {
        sendJson(res, 400, { ok: false, error: "invalid_json" });
        return;
      }
      if (busy) {
        sendJson(res, 409, { ok: false, error: "scenario_in_progress" });
        return;
      }
      busy = true;
      try {
        const result = await onPeerOp(body);
        sendJson(res, 200, { ok: true, result });
      } catch (error) {
        sendJson(res, 500, { ok: false, error: error?.message || String(error) });
      } finally {
        busy = false;
      }
      return;
    }
    if (req.method === "POST" && url.pathname === "/stop") {
      sendJson(res, 200, { ok: true, stopping: true });
      setImmediate(() => {
        void onStop();
      });
      return;
    }
    sendJson(res, 404, { ok: false, error: "not_found" });
  });

  server.requestTimeout = 0;

  await new Promise((resolveListen, rejectListen) => {
    server.once("error", rejectListen);
    server.listen(0, "127.0.0.1", resolveListen);
  });
  const address = server.address();
  if (!address || typeof address === "string") {
    server.close();
    throw new Error("v4_control_port_unavailable");
  }
  return {
    port: address.port,
    async close() {
      server.closeAllConnections?.();
      await new Promise((resolveClose) => server.close(resolveClose));
    },
  };
}

async function startProbeServer() {
  const server = createHttpServer((_req, res) => {
    sendJson(res, 200, { ok: true });
  });
  server.requestTimeout = 0;

  await new Promise((resolveListen, rejectListen) => {
    server.once("error", rejectListen);
    server.listen(0, "127.0.0.1", resolveListen);
  });
  const address = server.address();
  if (!address || typeof address === "string") {
    server.close();
    throw new Error("v4_probe_port_unavailable");
  }
  return {
    port: address.port,
    async close() {
      server.closeAllConnections?.();
      await new Promise((resolveClose) => server.close(resolveClose));
    },
  };
}

async function runServe({ keep, persistent = true, repoRoot = REPO_ROOT, realHome = homedir() }) {
  const paths = sessionPaths(realHome, repoRoot);
  mkdirSync(paths.runsDir, { recursive: true, mode: 0o700 });
  mkdirSync(paths.reportDir, { recursive: true, mode: 0o700 });

  if (existsSync(paths.sessionPath)) {
    try {
      const prev = readJsonNoSymlink(paths.sessionPath);
      if (isPidAlive(prev?.pid)) {
        throw new Error(`v4_verify_already_running: pid=${prev.pid}`);
      }
    } catch (err) {
      if (String(err?.message || "").startsWith("v4_verify_already_running")) throw err;
    }
    safeUnlink(paths.sessionPath);
    safeUnlink(paths.activePath);
  }
  safeUnlink(paths.bootErrorPath);

  const baseProfile = persistent
    ? runProfile(realHome, repoRoot, persistentVerifyRunId(repoRoot))
    : runProfile(realHome, repoRoot);
  const profile = { ...baseProfile, persistent };
  atomicWriteJson0600(paths.bootPath, {
    pid: process.pid,
    started_at_ms: Date.now(),
    checkout_id: paths.checkoutId,
    run_id: profile.id,
    persistent,
  });

  let probeServer = null;
  let desktop = null;
  let controlServer = null;
  let stopping = false;
  let resolveExit;
  const exitPromise = new Promise((res) => {
    resolveExit = res;
  });

  try {
    // 确保 Cargo/Rustc 使用仓库锁定的 1.96.0，供 isolatedVerificationEnv 继承。
    const env1960 = prependRust1960Path(process.env, realHome);
    process.env.PATH = env1960.PATH;
    if (env1960.RUSTUP_TOOLCHAIN) process.env.RUSTUP_TOOLCHAIN = env1960.RUSTUP_TOOLCHAIN;

    const observerExit = await runChild(process.execPath, [
      join(repoRoot, "scripts", "build-agent-observer.mjs"),
      "--debug",
    ], {
      spawnOptions: {
        cwd: repoRoot,
        env: { ...env1960, CARGO_TARGET_DIR: profile.targetDir },
        stdio: "inherit",
      },
    });
    if (observerExit !== 0) {
      throw new Error(`v4_build_agent_observer_failed: exit=${observerExit}`);
    }

    assertRunRootIsolated(profile, realHome);
    let devCodesign = {};
    if (persistent) {
      const kc = ensurePersistentVerifyLoginKeychain(profile, { realHome });
      if (kc.warning) console.warn(`[v4-verify] ${kc.warning}`);
      devCodesign = resolveLocalDevCodesignEnv({ realHome, env: env1960 });
      Object.assign(profile.env, devCodesign);
    }
    const workspaceDir = join(profile.root, "workspace");
    rmSync(workspaceDir, { recursive: true, force: true });
    const sandbox = createSandboxWorkspace(workspaceDir);

    const gwDir = join(profile.home, ".kaya", "gateway");
    const gwConfigPath = join(gwDir, "config.json");
    mkdirSync(gwDir, { recursive: true, mode: 0o700 });
    let nextGwConfig = { app_enabled: true, enabled: true, port: 0 };
    if (persistent && existsSync(gwConfigPath)) {
      try {
        const existingGw = readJsonNoSymlink(gwConfigPath);
        if (existingGw && typeof existingGw === "object" && !Array.isArray(existingGw)) {
          nextGwConfig = { ...existingGw, app_enabled: true, enabled: true, port: 0 };
        }
      } catch {
        // overwrite malformed persisted config with clean gateway config
      }
    }
    writeFileSync(
      gwConfigPath,
      `${JSON.stringify(nextGwConfig, null, 2)}\n`,
      { mode: 0o600 },
    );

    probeServer = await startProbeServer();
    profile.env.KAYA_VERIFY_FIXTURE_PORT = String(probeServer.port);

    const installRoots = await resolveLiveInstallRoots({ realHome, env: env1960 });
    writeRuntimeManifest(profile, {
      secrets_backend: persistent ? "profile_keyring" : "in_memory",
      sandbox: { install_roots: installRoots },
      scenarios: [...V4_SCENARIOS],
    });

    console.log(
      `[v4-verify] booting isolated desktop run_id=${profile.id} checkout=${paths.checkoutId} persistent=${persistent} keychain=${persistent ? `com.kaya.byok.dev.${profile.id}` : "in_memory"} codesign=${devCodesign.KAYA_DEV_CODESIGN_IDENTITY ? "Kaya Local Dev" : "adhoc"}`,
    );
    console.log(`[v4-verify] sandbox=${sandbox.workspaceRoot}`);
    desktop = await startDesktopRun(profile, {
      stderrSink: (chunk) => process.stderr.write(chunk),
    });

    const evidenceRoot = join(profile.root, "evidence");
    const reportPath = join(paths.reportDir, `v4-live-${profile.id}.json`);
    const screenshotDir = join(paths.reportDir, `v4-live-${profile.id}-screenshots`);
    const report = {
      format_version: 1,
      run_id: profile.id,
      checkout_id: paths.checkoutId,
      started_at: nowIso(),
      updated_at: nowIso(),
      overall_status: "not_run",
      sandbox,
      scenarios: Object.fromEntries(V4_SCENARIOS.map((id) => [id, { scenario_id: id, status: "not_run", duration_ms: 0 }])),
    };

    writeConnectionFile(paths.activePath, {
      format_version: 1,
      run_id: profile.id,
      checkout_id: paths.checkoutId,
      proxy: { port: desktop.webdriver.proxyPort, token: desktop.webdriver.token },
      report: reportPath,
      run_root: evidenceRoot,
    });

    let revision = 0;
    let runningScenario = null;
    let proxyPolicyTaintedDetail = null;
    const controlToken = randomBytes(18).toString("base64url");

    const shutdown = async () => {
      if (stopping) return;
      stopping = true;
      try {
        try {
          mirrorAppLog({ home: profile.home, destPath: join(evidenceRoot, profile.id, "app_log.jsonl") });
        } catch {
          // ignore log mirror failure on shutdown
        }
        safeUnlink(paths.sessionPath);
        safeUnlink(paths.activePath);
        safeUnlink(paths.bootPath);
        if (controlServer) await controlServer.close().catch(() => {});
        if (desktop) {
          await desktop.run.stop().catch(() => {});
          await desktop.closeVite().catch(() => {});
        }
        if (probeServer) await probeServer.close().catch(() => {});
        if (!keep && !persistent) {
          rmSync(profile.root, { recursive: true, force: true });
        }
      } finally {
        resolveExit();
      }
    };

    controlServer = await createControlServer({
      token: controlToken,
      getStatus: () => ({
        ready: true,
        run_id: profile.id,
        checkout_id: paths.checkoutId,
        persistent,
        keychain_namespace: persistent ? `com.kaya.byok.dev.${profile.id}` : "in_memory",
        pid: process.pid,
        keep,
        sandbox,
        home: profile.home,
        run_root: profile.root,
        report_dir: paths.reportDir,
        report_path: reportPath,
        screenshot_dir: screenshotDir,
        active_json: paths.activePath,
        clis: detectInstalledClis({ realHome }),
        running_scenario: runningScenario,
        overall_status: report.overall_status,
        results: Object.fromEntries(
          Object.entries(report.scenarios).map(([k, v]) => [k, { status: v.status, summary: v.summary || null, duration_ms: v.duration_ms || 0 }]),
        ),
      }),
      onRunScenario: async (scenarioId) => {
        if (proxyPolicyTaintedDetail) {
          const taintedStarted = nowIso();
          const result = {
            scenario_id: scenarioId,
            started_at: taintedStarted,
            finished_at: taintedStarted,
            duration_ms: 0,
            status: "failed",
            ok: false,
            proxy_policy_unconfirmed: true,
            summary: `前序场景代理恢复未确认 (${proxyPolicyTaintedDetail})，已阻断后续场景模型/网络外发。`,
            checks: [
              {
                name: "proxy_policy_precondition",
                ok: false,
                detail: `skipped_send=prior_proxy_restore_unconfirmed:${proxyPolicyTaintedDetail}`,
              },
            ],
            findings: [
              {
                severity: "error",
                code: "prior_proxy_restore_unconfirmed",
                detail: proxyPolicyTaintedDetail,
              },
            ],
            screenshots: [],
          };
          report.scenarios[scenarioId] = result;
          report.updated_at = nowIso();
          report.overall_status = computeOverallStatus(report.scenarios);
          const reportPaths = writeV4Report({ reportDir: paths.reportDir, runId: profile.id, report });
          return { result, report_paths: reportPaths };
        }
        runningScenario = scenarioId;
        revision += 1;
        desktop.webdriver.proxy.updateScope({ scenario_id: scenarioId, revision });
        const page = await createPage({
          port: desktop.webdriver.proxyPort,
          token: desktop.webdriver.token,
        });
        try {
          await desktop.webdriver.forwarder.attachSession({
            upstreamPort: desktop.webdriver.port,
            sessionId: page.browser.sessionId,
          });
          await ensureWorkspaceSurface(page.ui).catch(() => {});
          await page.ui.waitFor(
            async () => (await page.ui.visible(page.ui.byTestId("settings-btn")))
              && (await hasVisibleTerminalPanel(page.ui)),
            { timeout: 60_000 },
          );
          const result = await runV4Scenario(scenarioId, {
            page,
            profile,
            sandbox,
            runId: profile.id,
            screenshotDir,
            repoRoot,
            persistent,
          });
          if (result?.proxy_policy_unconfirmed === true) {
            proxyPolicyTaintedDetail = result?.findings?.[0]?.detail || `${scenarioId}_proxy_restore_failed`;
          }
          report.scenarios[scenarioId] = result;
          report.updated_at = nowIso();
          report.overall_status = computeOverallStatus(report.scenarios);
          try {
            mirrorAppLog({ home: profile.home, destPath: join(evidenceRoot, profile.id, "app_log.jsonl") });
          } catch {
            // best-effort mirror
          }
          const reportPaths = writeV4Report({ reportDir: paths.reportDir, runId: profile.id, report });
          return { result, report_paths: reportPaths };
        } finally {
          await page.close().catch(() => {});
          try {
            desktop.webdriver.forwarder.detachSession();
          } catch {
            // ignore detach errors during close
          }
          runningScenario = null;
        }
      },
      onPeerOp: async (body) => {
        runningScenario = `peer:${body?.op || "op"}`;
        revision += 1;
        desktop.webdriver.proxy.updateScope({ scenario_id: "peer", revision });
        const page = await createPage({
          port: desktop.webdriver.proxyPort,
          token: desktop.webdriver.token,
        });
        try {
          await desktop.webdriver.forwarder.attachSession({
            upstreamPort: desktop.webdriver.port,
            sessionId: page.browser.sessionId,
          });
          await ensureWorkspaceSurface(page.ui).catch(() => {});
          await page.ui.waitFor(
            async () => (await page.ui.visible(page.ui.byTestId("settings-btn")))
              && (await hasVisibleTerminalPanel(page.ui)),
            { timeout: 60_000 },
          );
          return await executePeerWebOp(page, body, {
            targetDir: profile.targetDir,
            screenshotDir,
          });
        } finally {
          await page.close().catch(() => {});
          try {
            desktop.webdriver.forwarder.detachSession();
          } catch {
            // ignore detach errors during close
          }
          runningScenario = null;
        }
      },
      onStop: shutdown,
    });

    atomicWriteJson0600(paths.sessionPath, {
      format_version: 1,
      pid: process.pid,
      run_id: profile.id,
      checkout_id: paths.checkoutId,
      control_port: controlServer.port,
      control_token: controlToken,
      active_json: paths.activePath,
      report_path: reportPath,
      sandbox,
    });

    const onSignal = () => {
      void shutdown();
    };
    process.once("SIGINT", onSignal);
    process.once("SIGTERM", onSignal);

    console.log(`[v4-verify] READY! run_id=${profile.id} control_port=${controlServer.port}`);
    console.log(`[v4-verify] active.json=${paths.activePath}`);
    console.log(`[v4-verify] report_dir=${paths.reportDir}`);
    console.log(`[v4-verify] Enter official DeepSeek API Key (deepseek-flash) in Settings -> Models, then run: npm run v4:verify -- run preflight`);

    await exitPromise;
    return 0;
  } catch (error) {
    atomicWriteJson0600(paths.bootErrorPath, {
      pid: process.pid,
      run_id: profile.id,
      failed_at_ms: Date.now(),
      error: error?.message || String(error),
    });
    safeUnlink(paths.sessionPath);
    safeUnlink(paths.activePath);
    safeUnlink(paths.bootPath);
    if (controlServer) await controlServer.close().catch(() => {});
    if (desktop) {
      await desktop.run.stop().catch(() => {});
      await desktop.closeVite().catch(() => {});
    }
    if (probeServer) await probeServer.close().catch(() => {});
    throw error;
  }
}

export async function requestControl(session, method, pathname, body = null, timeoutMs = 15_000) {
  const payload = body !== null ? Buffer.from(JSON.stringify(body), "utf8") : null;
  const headers = { "x-kaya-v4-token": session.control_token };
  if (payload !== null) {
    headers["content-type"] = "application/json";
    headers["content-length"] = String(payload.length);
  }
  return await new Promise((resolvePromise, rejectPromise) => {
    let settled = false;
    const finish = (err, val) => {
      if (settled) return;
      settled = true;
      if (err) rejectPromise(err);
      else resolvePromise(val);
    };
    const req = httpRequest(
      {
        hostname: "127.0.0.1",
        port: session.control_port,
        path: pathname,
        method,
        headers,
        timeout: timeoutMs,
      },
      (res) => {
        const chunks = [];
        res.on("data", (chunk) => chunks.push(chunk));
        res.on("error", (err) => finish(err));
        res.on("end", () => {
          const raw = Buffer.concat(chunks).toString("utf8");
          let json;
          try {
            json = raw ? JSON.parse(raw) : null;
          } catch {
            finish(new Error(`v4_control_failed: ${res.statusCode || 0} invalid_json`));
            return;
          }
          if ((res.statusCode || 0) < 200 || (res.statusCode || 0) >= 300 || json?.ok !== true) {
            finish(new Error(`v4_control_failed: ${res.statusCode || 0} ${json?.error || ""}`.trim()));
            return;
          }
          finish(null, json);
        });
      },
    );
    req.on("timeout", () => {
      req.destroy(new Error(`v4_control_timeout:${timeoutMs}`));
    });
    req.on("error", (err) => finish(err));
    if (payload !== null) {
      req.write(payload);
    }
    req.end();
  });
}

async function runWaitReady({ timeoutMs, repoRoot = REPO_ROOT, realHome = homedir() }) {
  const paths = sessionPaths(realHome, repoRoot);
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    if (existsSync(paths.bootErrorPath)) {
      const errInfo = readJsonNoSymlink(paths.bootErrorPath);
      throw new Error(`v4_serve_boot_failed: ${errInfo?.error || "unknown"}`);
    }
    if (existsSync(paths.sessionPath)) {
      try {
        const session = readJsonNoSymlink(paths.sessionPath);
        const status = await requestControl(session, "GET", "/status", null, 5_000);
        if (status?.ready === true) {
          console.log(JSON.stringify(status, null, 2));
          return 0;
        }
      } catch {
        // retry until deadline
      }
    } else if (existsSync(paths.bootPath)) {
      const boot = readJsonNoSymlink(paths.bootPath);
      if (boot?.pid && !isPidAlive(boot.pid) && !existsSync(paths.sessionPath)) {
        if (existsSync(paths.bootErrorPath)) {
          const errInfo = readJsonNoSymlink(paths.bootErrorPath);
          throw new Error(`v4_serve_boot_failed: ${errInfo?.error || "boot_exited"}`);
        }
        throw new Error(`v4_serve_exited_before_ready: pid=${boot.pid}`);
      }
    }
    await new Promise((r) => setTimeout(r, 1_500));
  }
  throw new Error(`v4_wait_ready_timeout:${timeoutMs}`);
}

async function runStatus({ repoRoot = REPO_ROOT, realHome = homedir() }) {
  const paths = sessionPaths(realHome, repoRoot);
  if (!existsSync(paths.sessionPath)) {
    throw new Error("v4_session_not_running");
  }
  const session = readJsonNoSymlink(paths.sessionPath);
  const status = await requestControl(session, "GET", "/status");
  console.log(JSON.stringify(status, null, 2));
  return 0;
}

async function runScenariosCli({ scenarios, repoRoot = REPO_ROOT, realHome = homedir() }) {
  const paths = sessionPaths(realHome, repoRoot);
  if (!existsSync(paths.sessionPath)) {
    throw new Error("v4_session_not_running");
  }
  const session = readJsonNoSymlink(paths.sessionPath);
  const outcomes = [];
  for (let i = 0; i < scenarios.length; i += 1) {
    const scenario = scenarios[i];
    const resp = await requestControl(session, "POST", "/scenario/run", { scenario }, 600_000);
    outcomes.push(resp.result);
    console.log(JSON.stringify(resp, null, 2));
    if (resp?.result?.proxy_policy_unconfirmed === true) {
      for (const remaining of scenarios.slice(i + 1)) {
        const skippedResp = await requestControl(session, "POST", "/scenario/run", { scenario: remaining }, 60_000);
        outcomes.push(skippedResp.result);
        console.log(JSON.stringify(skippedResp, null, 2));
      }
      break;
    }
  }
  const overall = computeOverallStatus(Object.fromEntries(outcomes.map((r) => [r.scenario_id, r])));
  if (overall === "failed") return 1;
  return 0;
}

async function runStop({ repoRoot = REPO_ROOT, realHome = homedir() }) {
  const paths = sessionPaths(realHome, repoRoot);
  if (!existsSync(paths.sessionPath)) {
    console.log(JSON.stringify({ ok: true, already_stopped: true }));
    return 0;
  }
  const session = readJsonNoSymlink(paths.sessionPath);
  await requestControl(session, "POST", "/stop", {}, 15_000).catch(() => {});
  const deadline = Date.now() + 30_000;
  while (Date.now() < deadline && isPidAlive(session.pid)) {
    await new Promise((r) => setTimeout(r, 250));
  }
  console.log(JSON.stringify({ ok: true, stopped: !isPidAlive(session.pid), pid: session.pid }));
  return 0;
}

const invokedDirectly = (() => {
  const entry = process.argv[1];
  if (typeof entry !== "string") return false;
  try {
    return import.meta.url === pathToFileURL(resolve(entry)).href;
  } catch {
    return false;
  }
})();

if (invokedDirectly) {
  const parsed = parseV4Args(process.argv.slice(2));
  if (!parsed.ok) {
    console.error(parsed.error);
    process.exitCode = 1;
  } else if (parsed.command === "help") {
    console.log([
      "Usage: node scripts/v4-live-verify.mjs <command>",
      "  serve [--keep] [--persistent|--ephemeral]  Launch isolated DEV desktop (default: persistent isolated profile)",
      "  wait-ready [--timeout-ms N]    Wait until the live DEV session is ready (default 600000ms)",
      "  status                         Query live session status, sandbox paths, and scenario verdicts",
      "  run <preflight|v1..v12|all>    Run one or more live scenarios against the active session",
      "  stop                           Cleanly stop the active verification session",
    ].join("\n"));
  } else {
    try {
      if (parsed.command === "serve") process.exitCode = await runServe({ keep: parsed.keep, persistent: parsed.persistent });
      else if (parsed.command === "wait-ready") process.exitCode = await runWaitReady({ timeoutMs: parsed.timeoutMs });
      else if (parsed.command === "status") process.exitCode = await runStatus({});
      else if (parsed.command === "run") process.exitCode = await runScenariosCli({ scenarios: parsed.scenarios });
      else if (parsed.command === "stop") process.exitCode = await runStop({});
    } catch (error) {
      console.error(`[v4-verify] ${error?.message || String(error)}`);
      process.exitCode = 1;
    }
  }
}
