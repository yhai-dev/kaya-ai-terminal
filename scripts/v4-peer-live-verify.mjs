#!/usr/bin/env node
// Kaya v4.0.0 macOS 本机双实例跨机协同 v2（#223）+ Remote SPA 真机验证编排器。
// 架构要点：
// - 为「远程节点（Instance B）」维护完全独立的持久化隔离 profile（persistentPeerNodeRunId），
//   使用独立 boot/session 状态文件（v4-peer-node-*.json），绝不覆盖 Instance A（v4-live-verify）的
//   v4-live-session.json 或 active.json，也不触碰 ~/.kaya/。
// - 支持 serve-node / wait-node / status-node / stop-node，供用户在 Instance B 完成一次
//   Staging 登录后，与 Instance A（7288c86ee0ff）并行开展全自动跨机协同 v2 真机联调。
import { spawn, spawnSync } from "node:child_process";
import { createHash, randomBytes, timingSafeEqual } from "node:crypto";
import {
  chmodSync,
  existsSync,
  lstatSync,
  mkdirSync,
  readFileSync,
  renameSync,
  rmSync,
  symlinkSync,
  writeFileSync,
} from "node:fs";
import { createServer as createHttpServer, request as httpRequest } from "node:http";
import { homedir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { runChild } from "./child-lifecycle.mjs";
import { assertRunRootIsolated, checkoutIdForPath, runProfile, writeRuntimeManifest } from "./dev-profiles.mjs";
import { startDesktopRun } from "./dev-verify-desktop.mjs";
import { resolveLocalDevCodesignEnv } from "./macos-dev-codesign.mjs";
import { prependRust1960Path } from "./tauri-dev-isolated.mjs";
import { createSandboxWorkspace, resolveLiveInstallRoots } from "./v4-live-fixtures.mjs";
import {
  REPO_ROOT,
  ensurePersistentVerifyLoginKeychain,
  requestControl,
  sessionPaths,
} from "./v4-live-verify.mjs";
import {
  buildAgyOscFixtureSource,
  compileNativeFixture,
  ensureWorkspaceSurface,
  executePeerWebOp,
  installTempAgySymlink,
} from "./v4-live-scenarios.mjs";
import { createPage, snapshotHasPaidAccess } from "../tests/live/webdriver-page.mjs";

const DEFAULT_WAIT_TIMEOUT_MS = 300_000;
const CONTROL_TOKEN_RE = /^[A-Za-z0-9_-]{24}$/;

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
    throw new Error(`v4_peer_unsafe_file:${filePath}`);
  }
  return JSON.parse(readFileSync(filePath, "utf8"));
}

function sendJson(res, status, payload) {
  const body = JSON.stringify(payload);
  res.writeHead(status, { "content-type": "application/json" });
  res.end(body);
}

export function persistentPeerNodeRunId(projectRoot = REPO_ROOT) {
  return createHash("sha256")
    .update(`v4-peer-node:${resolve(projectRoot)}`)
    .digest("hex")
    .slice(0, 12);
}

export function peerNodeSessionPaths(realHome = homedir(), repoRoot = REPO_ROOT) {
  const checkoutId = checkoutIdForPath(repoRoot);
  const runsDir = join(realHome, ".kaya-dev-home", "runs", checkoutId);
  const reportDir = join(realHome, ".kaya-dev-home", "reports", checkoutId);
  return {
    checkoutId,
    runsDir,
    reportDir,
    bootPath: join(runsDir, "v4-peer-node-boot.json"),
    bootErrorPath: join(runsDir, "v4-peer-node-boot-error.json"),
    sessionPath: join(runsDir, "v4-peer-node-session.json"),
  };
}

export function parsePeerArgs(argv) {
  if (!Array.isArray(argv) || argv.length === 0) {
    return { ok: false, error: "v4_peer_usage: subcommand required (serve-node|wait-node|status-node|stop-node|run)" };
  }
  const [sub, ...rest] = argv;
  if (sub === "--help" || sub === "-h" || sub === "help") {
    return { ok: true, command: "help" };
  }
  if (sub === "serve-node") {
    if (rest.length > 0) return { ok: false, error: `v4_peer_usage: unexpected arg ${rest[0]}` };
    return { ok: true, command: "serve-node" };
  }
  if (sub === "wait-node") {
    let timeoutMs = DEFAULT_WAIT_TIMEOUT_MS;
    for (let i = 0; i < rest.length; i += 1) {
      if (rest[i] === "--timeout-ms" && i + 1 < rest.length) {
        const parsed = Number(rest[++i]);
        if (!Number.isInteger(parsed) || parsed <= 0) {
          return { ok: false, error: "v4_peer_usage: invalid --timeout-ms" };
        }
        timeoutMs = parsed;
      } else {
        return { ok: false, error: `v4_peer_usage: unknown wait-node flag ${rest[i]}` };
      }
    }
    return { ok: true, command: "wait-node", timeoutMs };
  }
  if (sub === "status-node") {
    if (rest.length > 0) return { ok: false, error: `v4_peer_usage: unexpected arg ${rest[0]}` };
    return { ok: true, command: "status-node" };
  }
  if (sub === "stop-node") {
    if (rest.length > 0) return { ok: false, error: `v4_peer_usage: unexpected arg ${rest[0]}` };
    return { ok: true, command: "stop-node" };
  }
  if (sub === "run") {
    let timeoutMs = DEFAULT_WAIT_TIMEOUT_MS;
    let stopAll = false;
    for (let i = 0; i < rest.length; i += 1) {
      if (rest[i] === "--timeout-ms" && i + 1 < rest.length) {
        const parsed = Number(rest[++i]);
        if (!Number.isInteger(parsed) || parsed <= 0) {
          return { ok: false, error: "v4_peer_usage: invalid --timeout-ms" };
        }
        timeoutMs = parsed;
      } else if (rest[i] === "--stop-all") {
        stopAll = true;
      } else {
        return { ok: false, error: `v4_peer_usage: unknown run flag ${rest[i]}` };
      }
    }
    return { ok: true, command: "run", timeoutMs, stopAll };
  }
  return { ok: false, error: `v4_peer_usage: unknown subcommand ${sub}` };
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
    throw new Error("v4_peer_probe_port_unavailable");
  }
  return {
    port: address.port,
    async close() {
      server.closeAllConnections?.();
      await new Promise((resolveClose) => server.close(resolveClose));
    },
  };
}

async function invokeTauri(page, command, args = {}) {
  const res = await page.browser.executeAsync((cmd, payload, done) => {
    try {
      const invoke = window.__TAURI_INTERNALS__?.invoke;
      if (typeof invoke !== "function") {
        done({ ok: false, error: "tauri_internals_invoke_missing" });
        return;
      }
      Promise.resolve(invoke(cmd, payload)).then(
        (value) => done({ ok: true, value }),
        (err) => done({ ok: false, error: err?.message || String(err) }),
      );
    } catch (err) {
      done({ ok: false, error: err?.message || String(err) });
    }
  }, command, args);
  if (!res?.ok) {
    throw new Error(`tauri_invoke_failed:${command}:${res?.error || "unknown"}`);
  }
  return res.value;
}

function sanitizeAuthSnapshot(auth) {
  if (!auth || typeof auth !== "object") {
    return { logged_in: false, paid: false, real_staging: false, plan: null, auth_status: null };
  }
  const loggedIn = typeof auth.user_id === "string" && auth.user_id.length > 0;
  return {
    logged_in: loggedIn,
    paid: snapshotHasPaidAccess(auth),
    real_staging: loggedIn && auth.user_id !== "usr_mock",
    plan: typeof auth.plan === "string" ? auth.plan : null,
    auth_status: typeof auth.status === "string" ? auth.status : null,
  };
}

async function createNodeControlServer({ token, getStatus, onNodeOp, onStop }) {
  if (!CONTROL_TOKEN_RE.test(token)) throw new TypeError("control token must be 24-char base64url");
  const server = createHttpServer(async (req, res) => {
    if (!sha256Equal(req.headers["x-kaya-v4-token"], token)) {
      sendJson(res, 401, { ok: false, error: "unauthorized" });
      return;
    }
    const url = new URL(req.url || "/", "http://127.0.0.1");
    if (req.method === "GET" && url.pathname === "/status") {
      try {
        const status = await getStatus();
        sendJson(res, 200, { ok: true, ...status });
      } catch (err) {
        sendJson(res, 500, { ok: false, error: err?.message || String(err) });
      }
      return;
    }
    if (req.method === "POST" && url.pathname === "/node/op") {
      const chunks = [];
      let total = 0;
      let tooLarge = false;
      req.on("data", (chunk) => {
        if (tooLarge) return;
        total += chunk.length;
        if (total > 64 * 1024) {
          tooLarge = true;
          sendJson(res, 413, { ok: false, error: "payload_too_large" });
          req.destroy();
          return;
        }
        chunks.push(chunk);
      });
      req.on("end", async () => {
        if (tooLarge) {
          return;
        }
        let body = {};
        try {
          const raw = Buffer.concat(chunks).toString("utf8");
          body = raw ? JSON.parse(raw) : {};
        } catch {
          sendJson(res, 400, { ok: false, error: "invalid_json" });
          return;
        }
        try {
          const result = await onNodeOp(body);
          sendJson(res, 200, { ok: true, result });
        } catch (err) {
          sendJson(res, 500, { ok: false, error: err?.message || String(err) });
        }
      });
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
    throw new Error("v4_peer_control_port_unavailable");
  }
  return {
    port: address.port,
    async close() {
      server.closeAllConnections?.();
      await new Promise((resolveClose) => server.close(resolveClose));
    },
  };
}

async function requestNodeControl(session, method, pathname, body = null, timeoutMs = 20_000) {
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
            finish(new Error(`v4_peer_control_failed: ${res.statusCode || 0} invalid_json`));
            return;
          }
          if ((res.statusCode || 0) < 200 || (res.statusCode || 0) >= 300 || json?.ok !== true) {
            finish(new Error(`v4_peer_control_failed: ${res.statusCode || 0} ${json?.error || ""}`.trim()));
            return;
          }
          finish(null, json);
        });
      },
    );
    req.on("timeout", () => {
      req.destroy(new Error(`v4_peer_control_timeout:${timeoutMs}`));
    });
    req.on("error", (err) => finish(err));
    if (payload !== null) {
      req.write(payload);
    }
    req.end();
  });
}

async function runServeNode({ repoRoot = REPO_ROOT, realHome = homedir() } = {}) {
  const paths = peerNodeSessionPaths(realHome, repoRoot);
  mkdirSync(paths.runsDir, { recursive: true, mode: 0o700 });
  mkdirSync(paths.reportDir, { recursive: true, mode: 0o700 });

  if (existsSync(paths.sessionPath)) {
    try {
      const prev = readJsonNoSymlink(paths.sessionPath);
      if (isPidAlive(prev?.pid)) {
        throw new Error(`v4_peer_node_already_running: pid=${prev.pid}`);
      }
    } catch (err) {
      if (String(err?.message || "").startsWith("v4_peer_node_already_running")) throw err;
    }
    safeUnlink(paths.sessionPath);
  }
  safeUnlink(paths.bootErrorPath);

  const runId = persistentPeerNodeRunId(repoRoot);
  const baseProfile = runProfile(realHome, repoRoot, runId);
  const profile = {
    ...baseProfile,
    persistent: true,
  };

  atomicWriteJson0600(paths.bootPath, {
    pid: process.pid,
    started_at_ms: Date.now(),
    checkout_id: paths.checkoutId,
    run_id: profile.id,
    persistent: true,
    role: "peer_node",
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
      throw new Error(`v4_peer_build_agent_observer_failed: exit=${observerExit}`);
    }

    assertRunRootIsolated(profile, realHome);
    const kc = ensurePersistentVerifyLoginKeychain(profile, { realHome });
    if (kc.warning) console.warn(`[v4-peer] ${kc.warning}`);
    const devCodesign = resolveLocalDevCodesignEnv({ realHome, env: env1960 });
    Object.assign(profile.env, devCodesign);

    const workspaceDir = join(profile.root, "workspace");
    rmSync(workspaceDir, { recursive: true, force: true });
    const sandbox = createSandboxWorkspace(workspaceDir);
    // 跨设备同名无 remote 本地目录隔离测试目录（与 Instance A 不同设备独立成组）
    const localSameNameDir = join(workspaceDir, "local-same-name");
    mkdirSync(localSameNameDir, { recursive: true, mode: 0o700 });
    writeFileSync(
      join(localSameNameDir, "NODE_MARKER.txt"),
      "Kaya Instance B non-git local-same-name directory\n",
      { mode: 0o600 },
    );

    const gwDir = join(profile.home, ".kaya", "gateway");
    const gwConfigPath = join(gwDir, "config.json");
    mkdirSync(gwDir, { recursive: true, mode: 0o700 });
    let nextGwConfig = { app_enabled: true, enabled: true, port: 0 };
    if (existsSync(gwConfigPath)) {
      try {
        const existingGw = readJsonNoSymlink(gwConfigPath);
        if (existingGw && typeof existingGw === "object" && !Array.isArray(existingGw)) {
          nextGwConfig = { ...existingGw, app_enabled: true, enabled: true, port: 0 };
        }
      } catch {
        // overwrite malformed persisted config with clean gateway config
      }
    }
    writeFileSync(gwConfigPath, `${JSON.stringify(nextGwConfig, null, 2)}\n`, { mode: 0o600 });

    probeServer = await startProbeServer();
    profile.env.KAYA_VERIFY_FIXTURE_PORT = String(probeServer.port);

    const installRoots = await resolveLiveInstallRoots({ realHome, env: env1960 });
    writeRuntimeManifest(profile, {
      secrets_backend: "profile_keyring",
      sandbox: { install_roots: installRoots },
      scenarios: ["peer-node"],
    });

    console.log(
      `[v4-peer] booting Instance B run_id=${profile.id} checkout=${paths.checkoutId} keychain=com.kaya.byok.dev.${profile.id} codesign=${devCodesign.KAYA_DEV_CODESIGN_IDENTITY ? "Kaya Local Dev" : "adhoc"}`,
    );
    desktop = await startDesktopRun(profile, {
      stderrSink: (chunk) => process.stderr.write(chunk),
    });

    // 串行化 WebDriver 探针与远程操作，防止并发 /status 或 /node/op 占用 forwarder 单会话句柄
    let probeQueue = Promise.resolve();
    const withNodePage = (fn) => {
      const next = probeQueue.then(async () => {
        const page = await createPage({
          port: desktop.webdriver.proxyPort,
          token: desktop.webdriver.token,
        });
        try {
          await desktop.webdriver.forwarder.attachSession({
            upstreamPort: desktop.webdriver.port,
            sessionId: page.browser.sessionId,
          });
          await page.ui.waitFor(async () => {
            const ready = await page.browser.execute(
              () => typeof window.__verifyReadOnly === "function" && typeof window.__TAURI_INTERNALS__?.invoke === "function",
            ).catch(() => false);
            return ready ? true : null;
          }, { timeout: 30_000 });
          await ensureWorkspaceSurface(page.ui).catch(() => {});
          return await fn(page);
        } finally {
          await page.close().catch(() => {});
          try {
            desktop.webdriver.forwarder.detachSession();
          } catch {
            // ignore detach errors during close
          }
        }
      });
      probeQueue = next.catch(() => {});
      return next;
    };
    const probeNodeRuntime = () => withNodePage(async (page) => {
      const auth = await invokeTauri(page, "auth_get_snapshot", {}).catch(() => null);
      const remote = await invokeTauri(page, "remote_status", {}).catch(() => null);
      const gateway = await page.readOnly.gatewayStatus().catch(() => null);
      return { auth, remote, gateway };
    });

    const bootProbe = await probeNodeRuntime();
    const bootAuth = sanitizeAuthSnapshot(bootProbe.auth);

    const controlToken = randomBytes(18).toString("base64url");
    const startedAt = nowIso();

    const shutdown = async () => {
      if (stopping) return;
      stopping = true;
      try {
        safeUnlink(paths.sessionPath);
        safeUnlink(paths.bootPath);
        if (controlServer) await controlServer.close().catch(() => {});
        if (desktop) {
          await desktop.run.stop().catch(() => {});
          await desktop.closeVite().catch(() => {});
        }
        if (probeServer) await probeServer.close().catch(() => {});
      } finally {
        resolveExit();
      }
    };

    controlServer = await createNodeControlServer({
      token: controlToken,
      getStatus: async () => {
        const { auth, remote, gateway } = await probeNodeRuntime();
        const sanitizedAuth = sanitizeAuthSnapshot(auth);
        return {
          ready: true,
          role: "peer_node",
          run_id: profile.id,
          checkout_id: paths.checkoutId,
          persistent: true,
          keychain_namespace: `com.kaya.byok.dev.${profile.id}`,
          pid: process.pid,
          home: profile.home,
          run_root: profile.root,
          workspace: sandbox.workspaceRoot,
          local_same_name: localSameNameDir,
          logged_in: sanitizedAuth.logged_in,
          paid: sanitizedAuth.paid,
          real_staging: sanitizedAuth.real_staging,
          plan: sanitizedAuth.plan,
          auth_status: sanitizedAuth.auth_status,
          device_id: remote?.device_id || null,
          device_name: remote?.device_name || null,
          peer_enabled: Boolean(remote?.peer_enabled),
          spa_enabled: Boolean(remote?.spa_enabled),
          relay_running: Boolean(remote?.running),
          relay_connected: Boolean(remote?.connected),
          transport: remote?.transport || null,
          gateway: gateway
            ? { running: Boolean(gateway.running), enabled: Boolean(gateway.enabled), port: gateway.port ?? null }
            : null,
        };
      },
      onNodeOp: async (body) => withNodePage((page) => executePeerWebOp(page, body, {
        targetDir: profile.targetDir,
        screenshotDir: paths.reportDir,
      })),
      onStop: shutdown,
    });

    atomicWriteJson0600(paths.sessionPath, {
      format_version: 1,
      pid: process.pid,
      port: controlServer.port,
      token: controlToken,
      control_port: controlServer.port,
      control_token: controlToken,
      run_id: profile.id,
      checkout_id: paths.checkoutId,
      home: profile.home,
      workspace: sandbox.workspaceRoot,
      started_at: startedAt,
    });

    const onSignal = () => {
      void shutdown();
    };
    process.once("SIGINT", onSignal);
    process.once("SIGTERM", onSignal);

    console.log(
      `[v4-peer] ready run_id=${profile.id} logged_in=${bootAuth.logged_in} paid=${bootAuth.paid} real_staging=${bootAuth.real_staging} device_id=${bootProbe.remote?.device_id || "none"}`,
    );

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

async function runWaitNode({ timeoutMs, repoRoot = REPO_ROOT, realHome = homedir() }) {
  const paths = peerNodeSessionPaths(realHome, repoRoot);
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    if (existsSync(paths.bootErrorPath)) {
      const errInfo = readJsonNoSymlink(paths.bootErrorPath);
      throw new Error(`v4_peer_serve_boot_failed: ${errInfo?.error || "unknown"}`);
    }
    if (existsSync(paths.sessionPath)) {
      try {
        const session = readJsonNoSymlink(paths.sessionPath);
        const status = await requestNodeControl(session, "GET", "/status", null, 15_000);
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
          throw new Error(`v4_peer_serve_boot_failed: ${errInfo?.error || "boot_exited"}`);
        }
        throw new Error(`v4_peer_serve_exited_before_ready: pid=${boot.pid}`);
      }
    }
    await new Promise((r) => setTimeout(r, 1_500));
  }
  throw new Error(`v4_peer_wait_ready_timeout:${timeoutMs}`);
}

async function runStatusNode({ repoRoot = REPO_ROOT, realHome = homedir() } = {}) {
  const paths = peerNodeSessionPaths(realHome, repoRoot);
  if (!existsSync(paths.sessionPath)) {
    throw new Error("v4_peer_node_not_running");
  }
  const session = readJsonNoSymlink(paths.sessionPath);
  const status = await requestNodeControl(session, "GET", "/status", null, 30_000);
  console.log(JSON.stringify(status, null, 2));
  return 0;
}

async function runStopNode({ repoRoot = REPO_ROOT, realHome = homedir() } = {}) {
  const paths = peerNodeSessionPaths(realHome, repoRoot);
  if (!existsSync(paths.sessionPath)) {
    console.log(JSON.stringify({ ok: true, already_stopped: true }));
    return 0;
  }
  const session = readJsonNoSymlink(paths.sessionPath);
  await requestNodeControl(session, "POST", "/stop", {}, 15_000).catch(() => {});
  const deadline = Date.now() + 30_000;
  while (Date.now() < deadline && isPidAlive(session.pid)) {
    await new Promise((r) => setTimeout(r, 250));
  }
  console.log(JSON.stringify({ ok: true, stopped: !isPidAlive(session.pid), pid: session.pid }));
  return 0;
}

async function waitUntil(fn, timeoutMs = 30_000, intervalMs = 800) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    try {
      const val = await fn();
      if (val) return val;
    } catch {
      // retry until deadline
    }
    await new Promise((r) => setTimeout(r, intervalMs));
  }
  return null;
}

function renderPeerMarkdownReport(report) {
  const lines = [
    `# Kaya Cross-Device Peer v2 (#223) + Remote SPA 真机验收报告`,
    ``,
    `- **Checkout ID**: \`${report.checkout_id}\``,
    `- **Overall Status**: \`${report.status}\``,
    `- **Started**: \`${report.started_at}\``,
    `- **Finished**: \`${report.finished_at}\``,
    `- **Duration**: \`${report.duration_ms} ms\``,
    ``,
    `| Check | Result | Detail |`,
    `|---|---|---|`,
  ];
  for (const c of report.checks) {
    lines.push(`| \`${c.name}\` | ${c.ok ? "PASS" : "FAIL"} | ${String(c.detail || "").replace(/\|/g, "\\|")} |`);
  }
  if (report.screenshots.length > 0) {
    lines.push("", "## Screenshots", "");
    for (const s of report.screenshots) lines.push(`- \`${s}\``);
  }
  return `${lines.join("\n")}\n`;
}

function atomicWriteText0600(filePath, content) {
  mkdirSync(dirname(filePath), { recursive: true, mode: 0o700 });
  const tmp = `${filePath}.tmp-${process.pid}-${Date.now()}`;
  writeFileSync(tmp, content, { mode: 0o600 });
  chmodSync(tmp, 0o600);
  renameSync(tmp, filePath);
}

async function ensureInstanceAReady({ repoRoot, realHome, timeoutMs }) {
  const aPaths = sessionPaths(realHome, repoRoot);
  if (existsSync(aPaths.sessionPath)) {
    try {
      const sess = readJsonNoSymlink(aPaths.sessionPath);
      if (isPidAlive(sess?.pid)) {
        const st = await requestControl(sess, "GET", "/status", null, 15_000).catch(() => null);
        if (st?.ready === true) return { session: sess, status: st, startedByUs: false };
      }
    } catch {
      // fall through to spawn
    }
  }
  const env1960 = prependRust1960Path(process.env, realHome);
  const child = spawn(process.execPath, [join(repoRoot, "scripts", "v4-live-verify.mjs"), "serve"], {
    cwd: repoRoot,
    env: env1960,
    stdio: "ignore",
    detached: true,
  });
  child.unref();
  const waitRes = spawnSync(process.execPath, [
    join(repoRoot, "scripts", "v4-live-verify.mjs"),
    "wait-ready",
    "--timeout-ms",
    String(timeoutMs),
  ], { cwd: repoRoot, env: env1960, encoding: "utf8" });
  if (waitRes.status !== 0) {
    throw new Error(`v4_peer_instance_a_wait_failed: ${(waitRes.stderr || waitRes.stdout || "").trim()}`);
  }
  const sess = readJsonNoSymlink(aPaths.sessionPath);
  const st = await requestControl(sess, "GET", "/status", null, 15_000);
  return { session: sess, status: st, startedByUs: true };
}

async function ensureInstanceBReady({ repoRoot, realHome, timeoutMs }) {
  const bPaths = peerNodeSessionPaths(realHome, repoRoot);
  if (existsSync(bPaths.sessionPath)) {
    try {
      const sess = readJsonNoSymlink(bPaths.sessionPath);
      if (isPidAlive(sess?.pid)) {
        const st = await requestNodeControl(sess, "GET", "/status", null, 20_000).catch(() => null);
        if (st?.ready === true) return { session: sess, status: st, startedByUs: false };
      }
    } catch {
      // fall through to spawn
    }
  }
  const env1960 = prependRust1960Path(process.env, realHome);
  const child = spawn(process.execPath, [join(repoRoot, "scripts", "v4-peer-live-verify.mjs"), "serve-node"], {
    cwd: repoRoot,
    env: env1960,
    stdio: "ignore",
    detached: true,
  });
  child.unref();
  await runWaitNode({ timeoutMs, repoRoot, realHome });
  const sess = readJsonNoSymlink(bPaths.sessionPath);
  const st = await requestNodeControl(sess, "GET", "/status", null, 20_000);
  return { session: sess, status: st, startedByUs: true };
}

async function runPeerLiveVerify({ timeoutMs = DEFAULT_WAIT_TIMEOUT_MS, stopAll = false, repoRoot = REPO_ROOT, realHome = homedir() } = {}) {
  const bPaths = peerNodeSessionPaths(realHome, repoRoot);
  const startedAtMs = Date.now();
  const startedAt = nowIso();
  const checks = [];
  const screenshots = [];

  let instA = null;
  let instB = null;
  let aPaneLocal = null;
  let bPaneAgent = null;
  let bPaneAgy = null;
  let peerAgyDir = null;
  let peerAgyInstall = null;

  const opA = async (body) => {
    const res = await requestControl(instA.session, "POST", "/peer-op", body, 120_000);
    return res.result;
  };
  const opB = async (body) => {
    const res = await requestNodeControl(instB.session, "POST", "/node/op", body, 120_000);
    return res.result;
  };
  const invA = async (command, args = {}) => (await opA({ op: "invoke", command, args })).value;
  const invB = async (command, args = {}) => (await opB({ op: "invoke", command, args })).value;

  try {
    // 严格串行启动 Instance A -> Instance B
    instA = await ensureInstanceAReady({ repoRoot, realHome, timeoutMs });
    instB = await ensureInstanceBReady({ repoRoot, realHome, timeoutMs });

    const aState = await opA({ op: "state" });
    const bState = await opB({ op: "state" });
    const devA = aState?.remote?.device_id || null;
    const devNameA = aState?.remote?.device_name || "Instance-A";
    const devB = bState?.remote?.device_id || null;
    const devNameB = bState?.remote?.device_name || "Instance-B";

    const bothAuthed = Boolean(
      aState?.auth?.logged_in && aState?.auth?.paid && aState?.auth?.real_staging
      && bState?.auth?.logged_in && bState?.auth?.paid && bState?.auth?.real_staging
      && devA && devB && devA !== devB,
    );
    checks.push({
      name: "both_instances_staging_paid_and_distinct_devices",
      ok: bothAuthed,
      detail: `A(staging=${Boolean(aState?.auth?.real_staging)},paid=${Boolean(aState?.auth?.paid)},dev=${devA}), B(staging=${Boolean(bState?.auth?.real_staging)},paid=${Boolean(bState?.auth?.paid)},dev=${devB})`,
    });

    if (bothAuthed) {
      // 2) Decoupled peer vs spa switches
      await invA("remote_disable");
      await invB("remote_disable");
      await invA("peer_access_set", {
        config: {
          version: 2,
          enabled: true,
          devices: { [devB]: { device_name: devNameB, mode: "off", agents: [] } },
        },
      });
      await invB("peer_access_set", {
        config: {
          version: 2,
          enabled: true,
          devices: { [devA]: { device_name: devNameA, mode: "off", agents: [] } },
        },
      });
      const decoupledPair = await waitUntil(async () => {
        const ra = await invA("remote_status");
        const rb = await invB("remote_status");
        if (ra?.spa_enabled === false && ra?.peer_enabled === true && ra?.connected === true
          && rb?.spa_enabled === false && rb?.peer_enabled === true && rb?.connected === true) {
          return { ra, rb };
        }
        return null;
      }, 30_000, 1_000);
      checks.push({
        name: "decoupled_peer_vs_spa_switches",
        ok: Boolean(decoupledPair),
        detail: decoupledPair ? "A&B: spa_enabled=false, peer_enabled=true, connected=true" : "timeout waiting decoupled relay",
      });

      // 3) Mutual Staging Relay discovery
      const peersFound = await waitUntil(async () => {
        const la = await invA("peer_list").catch(() => []);
        const lb = await invB("peer_list").catch(() => []);
        const seeB = Array.isArray(la) ? la.find((p) => p.device_id === devB && p.online === true) : null;
        const seeA = Array.isArray(lb) ? lb.find((p) => p.device_id === devA && p.online === true) : null;
        return seeB && seeA ? { seeB, seeA } : null;
      }, 45_000, 1_000);
      checks.push({
        name: "mutual_staging_relay_discovery",
        ok: Boolean(peersFound),
        detail: peersFound ? `A->B(${peersFound.seeB.device_name},v${peersFound.seeB.protocol_v}), B->A(${peersFound.seeA.device_name},v${peersFound.seeA.protocol_v})` : "peer discovery timeout",
      });

      // 4) Remote agent 3-state (off -> observe), read/write denial, same-name isolation
      const aLocalSameName = join(instA.status.sandbox.workspaceRoot, "local-same-name");
      const aAgents = Array.isArray(aState?.agents) ? aState.agents : (aState?.agents?.agents ?? []);
      const aOpencode = aAgents.find((a) => a.id === "opencode" && a.installed === true);
      const aClaude = aAgents.find((a) => a.id === "claude-code" && a.installed === true);
      const aChosenAgent = aOpencode || aClaude;
      const aOpened = await opA({
        op: "ensure_dir_agent",
        dirPath: aLocalSameName,
        ...(aChosenAgent
          ? {
              launchCmd: aChosenAgent.launch_command || aChosenAgent.id,
              expectedAgentId: aChosenAgent.id,
            }
          : {}),
      });
      aPaneLocal = aOpened.paneId;

      const bAgents = Array.isArray(bState?.agents) ? bState.agents : (bState?.agents?.agents ?? []);
      const bOpencode = bAgents.find((a) => a.id === "opencode" && a.installed === true);
      const bClaude = bAgents.find((a) => a.id === "claude-code" && a.installed === true);
      const chosenAgent = bOpencode || bClaude;
      let bAgentId = chosenAgent?.id || "opencode";
      let bGen = "";
      if (chosenAgent) {
        const launch = chosenAgent.launch_command || chosenAgent.id;
        const bRes = await opB({
          op: "ensure_dir_agent",
          dirPath: instB.status.local_same_name,
          launchCmd: launch,
          expectedAgentId: chosenAgent.id,
        });
        bPaneAgent = bRes.paneId;
        bGen = bRes.runningEntry?.generation || "";
      }

      // 4a) "off" -> B agent hidden on A
      await invB("peer_access_set", {
        config: { version: 2, enabled: true, devices: { [devA]: { device_name: devNameA, mode: "off", agents: [] } } },
      });
      await new Promise((r) => setTimeout(r, 2_000));
      const snapWhileOff = await invA("peer_agent_snapshot").catch(() => []);
      const hiddenWhileOff = Boolean(bPaneAgent) && !snapWhileOff.some(
        (ev) => ev?.from_device_id === devB && ev?.frame?.pane_id === bPaneAgent && ev?.frame?.event_kind !== "agent_exited",
      );

      // 4b) "observe" -> B agent appears on A, isolated same-name group, read ok, write denied
      await invB("peer_access_set", {
        config: { version: 2, enabled: true, devices: { [devA]: { device_name: devNameA, mode: "observe", agents: [] } } },
      });
      const obsFrame = bPaneAgent ? await waitUntil(async () => {
        const snaps = await invA("peer_agent_snapshot").catch(() => []);
        const hits = snaps.filter(
          (ev) => ev?.from_device_id === devB && ev?.frame?.pane_id === bPaneAgent && ev?.frame?.access_mode === "observe",
        );
        return hits.length > 0 ? hits[hits.length - 1] : null;
      }, 25_000, 800) : null;
      if (obsFrame?.frame?.generation) bGen = obsFrame.frame.generation;

      const remotePaneIdOnA = bPaneAgent ? `remote:${devB}:${bPaneAgent}` : "";
      const sidebarCheck = remotePaneIdOnA ? await opA({
        op: "check_a_sidebar",
        remotePaneId: remotePaneIdOnA,
        remoteDeviceName: devNameB,
        screenshotName: "v4-peer-observe-sidebar",
      }).catch(() => null) : null;
      if (sidebarCheck?.screenshot) screenshots.push(sidebarCheck.screenshot);

      const sameNameGroups = (sidebarCheck?.groups || []).filter((g) => g.name === "local-same-name");
      const sameNameIsolated = sameNameGroups.some((g) => g.hasRemoteCard && g.device)
        && sameNameGroups.some((g) => !g.hasRemoteCard && !g.device);

      const readRes = (bPaneAgent && bGen) ? await invA("peer_agent_read", {
        deviceId: devB,
        paneId: bPaneAgent,
        agentId: bAgentId,
        generation: bGen,
        mode: "screen",
      }).catch((e) => ({ error: e.message })) : null;
      const readOk = Boolean(typeof readRes?.text === "string" && readRes.text.trim().length > 0);

      const writeWhileObserve = (bPaneAgent && bGen) ? await invA("peer_agent_write", {
        deviceId: devB,
        paneId: bPaneAgent,
        agentId: bAgentId,
        generation: bGen,
        text: "V4_PEER_OBSERVE_DENIED",
        submit: false,
        queueOnGrant: true,
        origin: { kind: "direct_slash", conversation_id: null },
      }).catch((e) => ({ status: "err", code: e.message })) : null;
      const writeDeniedInObserve = writeWhileObserve?.status === "err";

      checks.push({
        name: "remote_agent_3state_off_observe_and_same_name_isolation",
        ok: Boolean(hiddenWhileOff && obsFrame && sidebarCheck?.cardVisible && sidebarCheck?.observeVisible && sameNameIsolated && readOk && writeDeniedInObserve),
        detail: `off_hidden=${hiddenWhileOff}, obs_frame=${Boolean(obsFrame)}, card=${Boolean(sidebarCheck?.cardVisible)}, obs_pill=${Boolean(sidebarCheck?.observeVisible)}, same_name_isolated=${sameNameIsolated}(groups=${sameNameGroups.length}), read=${readOk}, write_denied=${writeDeniedInObserve}(${writeWhileObserve?.code || writeWhileObserve?.status})`,
      });

      // 4c) Commit 2 regression: local AGY on Instance B never leaks into Instance A peer snapshot, read, or write
      let agyDetectedOnB = false;
      let agyHiddenInSnapA = false;
      let controlVisibleInSnapA = false;
      let agyAbsentInSnapA = false;
      let snapErr = "";
      let agyReadRejected = false;
      let agyReadErr = "";
      let agyWriteRejected = false;
      let agyWriteCode = "";
      let agyWriteErr = "";
      peerAgyDir = join(instB.status.workspace, "peer-agy-fixtures");
      rmSync(peerAgyDir, { recursive: true, force: true });
      mkdirSync(peerAgyDir, { recursive: true, mode: 0o700 });
      const peerAgyBin = compileNativeFixture(
        join(peerAgyDir, "agy_peer.c"),
        join(peerAgyDir, "agy-b"),
        buildAgyOscFixtureSource({ initialOsc: "working", banner: "PEER_B_AGY_READY" }),
      );
      peerAgyInstall = installTempAgySymlink(instB.status.home, peerAgyBin);
      const agyRes = await opB({
        op: "ensure_dir_agent",
        dirPath: join(instB.status.workspace, "unbound-dir"),
        launchCmd: `V_FIXTURE_REEMIT_INITIAL=1 "${peerAgyInstall.agyLink}"`,
        expectedAgentId: "antigravity-cli",
      }).catch(() => null);
      if (agyRes?.paneId) {
        bPaneAgy = agyRes.paneId;
        agyDetectedOnB = Boolean(agyRes.runningEntry);
        const bAgyGen = agyRes.runningEntry?.generation || "1:1";
        await new Promise((r) => setTimeout(r, 2_500));
        let snapsWithAgy = null;
        try {
          snapsWithAgy = await invA("peer_agent_snapshot");
        } catch (err) {
          snapErr = err?.message || String(err);
        }
        if (!snapErr && Array.isArray(snapsWithAgy)) {
          controlVisibleInSnapA = Boolean(bPaneAgent) && snapsWithAgy.some(
            (ev) => ev?.from_device_id === devB
              && ev?.frame?.pane_id === bPaneAgent
              && ev?.frame?.agent_id === bAgentId
              && ev?.frame?.event_kind !== "agent_exited",
          );
          agyAbsentInSnapA = !snapsWithAgy.some(
            (ev) => ev?.from_device_id === devB && (ev?.frame?.agent_id === "antigravity-cli" || ev?.frame?.pane_id === bPaneAgy),
          );
          agyHiddenInSnapA = controlVisibleInSnapA && agyAbsentInSnapA;
        }
        try {
          await invA("peer_agent_read", {
            deviceId: devB,
            paneId: bPaneAgy,
            agentId: "antigravity-cli",
            generation: bAgyGen,
            mode: "screen",
          });
        } catch (err) {
          agyReadErr = err?.message || String(err);
          agyReadRejected = agyReadErr.includes("out_of_scope");
        }
        try {
          const wRes = await invA("peer_agent_write", {
            deviceId: devB,
            paneId: bPaneAgy,
            agentId: "antigravity-cli",
            generation: bAgyGen,
            text: "V4_PEER_AGY_DENIED",
            submit: false,
            queueOnGrant: false,
            origin: { kind: "direct_slash", conversation_id: null },
          });
          agyWriteCode = typeof wRes?.code === "string" ? wRes.code : (typeof wRes?.status === "string" ? wRes.status : "");
          agyWriteRejected = wRes?.status === "err" && wRes?.code === "out_of_scope";
        } catch (err) {
          agyWriteErr = err?.message || String(err);
          agyWriteRejected = false;
        }
        await opB({ op: "cleanup_pane", paneId: bPaneAgy }).catch(() => {});
        bPaneAgy = null;
      }
      if (peerAgyInstall) {
        peerAgyInstall.restore();
        peerAgyInstall = null;
      }
      if (peerAgyDir) {
        rmSync(peerAgyDir, { recursive: true, force: true });
        peerAgyDir = null;
      }
      checks.push({
        name: "local_agy_never_leaks_across_peer",
        ok: Boolean(agyDetectedOnB && agyHiddenInSnapA && agyReadRejected && agyWriteRejected),
        detail: `b_detected=${agyDetectedOnB}, a_snap_hidden=${agyHiddenInSnapA}(control_visible=${controlVisibleInSnapA}, agy_absent=${agyAbsentInSnapA}, snap_err=${snapErr || "none"}), read_rejected=${agyReadRejected}(read_err=${agyReadErr || "none"}), write_rejected=${agyWriteRejected}(write_code=${agyWriteCode || "none"}, write_err=${agyWriteErr || "none"})`,
      });

      // 5) Control mode -> NeedGrant -> Deny (0 write) -> Approve (executed)
      let needGrantOk = false;
      let denyZeroWriteOk = false;
      let approveWriteOk = false;
      if (bPaneAgent && bGen) {
        await invB("peer_access_set", {
          config: { version: 2, enabled: true, devices: { [devA]: { device_name: devNameA, mode: "control", agents: [] } } },
        });
        await waitUntil(async () => {
          const snaps = await invA("peer_agent_snapshot").catch(() => []);
          const hit = snaps.find(
            (ev) => ev?.from_device_id === devB && ev?.frame?.pane_id === bPaneAgent && ev?.frame?.access_mode === "control",
          );
          if (hit?.frame?.generation) bGen = hit.frame.generation;
          return hit || null;
        }, 20_000, 800);

        const denyWrite = await invA("peer_agent_write", {
          deviceId: devB,
          paneId: bPaneAgent,
          agentId: bAgentId,
          generation: bGen,
          text: "V4_PEER_DENY_TOKEN_404",
          submit: true,
          queueOnGrant: true,
          origin: { kind: "direct_slash", conversation_id: null },
        }).catch(() => null);
        needGrantOk = Boolean(denyWrite?.status === "need_grant" && typeof denyWrite.grant_id === "string");
        if (needGrantOk) {
          await invA("peer_grant_respond", {
            deviceId: devB,
            grantId: denyWrite.grant_id,
            paneId: bPaneAgent,
            agentId: bAgentId,
            generation: bGen,
            approved: false,
          });
          await new Promise((r) => setTimeout(r, 2_000));
          const screenAfterDeny = await invA("peer_agent_read", {
            deviceId: devB, paneId: bPaneAgent, agentId: bAgentId, generation: bGen, mode: "screen",
          }).catch(() => null);
          denyZeroWriteOk = Boolean(screenAfterDeny && !String(screenAfterDeny.text || "").includes("V4_PEER_DENY_TOKEN_404"));
        }

        const approveWrite = await invA("peer_agent_write", {
          deviceId: devB,
          paneId: bPaneAgent,
          agentId: bAgentId,
          generation: bGen,
          text: "V4_PEER_APPROVE_OK",
          submit: false,
          queueOnGrant: true,
          origin: { kind: "direct_slash", conversation_id: null },
        }).catch(() => null);
        if (approveWrite?.status === "need_grant" && approveWrite.grant_id) {
          await invA("peer_grant_respond", {
            deviceId: devB,
            grantId: approveWrite.grant_id,
            paneId: bPaneAgent,
            agentId: bAgentId,
            generation: bGen,
            approved: true,
          });
          const seenApprove = await waitUntil(async () => {
            const scr = await invA("peer_agent_read", {
              deviceId: devB, paneId: bPaneAgent, agentId: bAgentId, generation: bGen, mode: "screen",
            }).catch(() => null);
            return scr && String(scr.text || "").includes("V4_PEER_APPROVE_OK") ? true : null;
          }, 15_000, 800);
          approveWriteOk = Boolean(seenApprove);
        }
      }
      checks.push({
        name: "control_grant_deny_and_approve",
        ok: Boolean(needGrantOk && denyZeroWriteOk && approveWriteOk),
        detail: `need_grant=${needGrantOk}, deny_zero_write=${denyZeroWriteOk}, approve_write=${approveWriteOk}`,
      });

      // 6) peer_access_set(enabled=false) clears snapshot & fails closed
      await invB("peer_access_set", {
        config: { version: 2, enabled: false, devices: {} },
      });
      const clearedSnap = bPaneAgent ? await waitUntil(async () => {
        const snaps = await invA("peer_agent_snapshot").catch(() => []);
        const still = snaps.some((ev) => ev?.from_device_id === devB && ev?.frame?.pane_id === bPaneAgent && ev?.frame?.event_kind !== "agent_exited");
        return !still ? true : null;
      }, 20_000, 800) : false;
      let failClosedRead = false;
      if (bPaneAgent && bGen) {
        try {
          await invA("peer_agent_read", {
            deviceId: devB, paneId: bPaneAgent, agentId: bAgentId, generation: bGen, mode: "screen",
          });
        } catch {
          failClosedRead = true;
        }
      }
      checks.push({
        name: "peer_disable_fail_closed_cleanup",
        ok: Boolean(clearedSnap && failClosedRead),
        detail: `snapshot_cleared=${Boolean(clearedSnap)}, read_rejected=${failClosedRead}`,
      });

      // 7) Remote SPA enable/disable fail-safe
      await invA("peer_access_set", {
        config: { version: 2, enabled: false, devices: {} },
      });
      await invA("remote_enable");
      const spaEnabledState = await waitUntil(async () => {
        const st = await invA("remote_status").catch(() => null);
        return st?.spa_enabled === true && st?.connected === true ? st : null;
      }, 25_000, 1_000);
      await invA("remote_disable");
      const spaDisabledImmediate = await invA("remote_status").catch(() => null);
      const relayStopped = await waitUntil(async () => {
        const st = await invA("remote_status").catch(() => null);
        return st && st.spa_enabled === false && st.running === false ? st : null;
      }, 10_000, 500);
      checks.push({
        name: "remote_spa_enable_disable_fail_safe",
        ok: Boolean(spaEnabledState && spaDisabledImmediate?.spa_enabled === false && relayStopped),
        detail: `enabled_connected=${Boolean(spaEnabledState)}, immediate_spa_off=${spaDisabledImmediate?.spa_enabled === false}, stopped=${Boolean(relayStopped)}`,
      });
    }
  } finally {
    if (bPaneAgy && instB) await opB({ op: "cleanup_pane", paneId: bPaneAgy }).catch(() => {});
    if (peerAgyInstall) peerAgyInstall.restore();
    if (peerAgyDir) rmSync(peerAgyDir, { recursive: true, force: true });
    if (bPaneAgent && instB) await opB({ op: "cleanup_pane", paneId: bPaneAgent }).catch(() => {});
    if (aPaneLocal && instA) await opA({ op: "cleanup_pane", paneId: aPaneLocal }).catch(() => {});
    if (instA) {
      await invA("peer_access_set", { config: { version: 2, enabled: false, devices: {} } }).catch(() => {});
      await invA("remote_disable").catch(() => {});
    }
    if (instB) {
      await invB("peer_access_set", { config: { version: 2, enabled: false, devices: {} } }).catch(() => {});
      await invB("remote_disable").catch(() => {});
    }
    if (instB && (instB.startedByUs || stopAll)) {
      await runStopNode({ repoRoot, realHome }).catch(() => {});
    }
    if (instA && (instA.startedByUs || stopAll)) {
      spawnSync(process.execPath, [join(repoRoot, "scripts", "v4-live-verify.mjs"), "stop"], {
        cwd: repoRoot,
        encoding: "utf8",
      });
    }
  }

  const allOk = checks.length > 0 && checks.every((c) => c.ok);
  const needsAuth = checks[0]?.name === "both_instances_staging_paid_and_distinct_devices" && !checks[0].ok;
  const status = allOk ? "proven" : (needsAuth ? "needs_user_setup" : "failed");
  const report = {
    format_version: 1,
    checkout_id: bPaths.checkoutId,
    status,
    started_at: startedAt,
    finished_at: nowIso(),
    duration_ms: Date.now() - startedAtMs,
    checks,
    screenshots,
  };
  const jsonPath = join(bPaths.reportDir, "v4-peer-live.json");
  const mdPath = join(bPaths.reportDir, "v4-peer-live.md");
  atomicWriteJson0600(jsonPath, report);
  atomicWriteText0600(mdPath, renderPeerMarkdownReport(report));
  console.log(JSON.stringify({ ok: allOk, status, report_paths: { jsonPath, mdPath }, checks }, null, 2));
  return allOk ? 0 : 1;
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
  const parsed = parsePeerArgs(process.argv.slice(2));
  if (!parsed.ok) {
    console.error(parsed.error);
    process.exitCode = 1;
  } else if (parsed.command === "help") {
    console.log([
      "Usage: node scripts/v4-peer-live-verify.mjs <command>",
      "  serve-node                        Launch persistent isolated Instance B (peer-node)",
      "  wait-node [--timeout-ms N]        Wait until Instance B is ready (default 300000ms)",
      "  status-node                       Query Instance B live auth/device/gateway status",
      "  stop-node                         Cleanly stop Instance B",
      "  run [--timeout-ms N] [--stop-all] Run #223 dual-instance Peer v2 + Remote SPA live suite",
    ].join("\n"));
  } else {
    try {
      if (parsed.command === "serve-node") process.exitCode = await runServeNode({});
      else if (parsed.command === "wait-node") process.exitCode = await runWaitNode({ timeoutMs: parsed.timeoutMs });
      else if (parsed.command === "status-node") process.exitCode = await runStatusNode({});
      else if (parsed.command === "stop-node") process.exitCode = await runStopNode({});
      else if (parsed.command === "run") {
        process.exitCode = await runPeerLiveVerify({ timeoutMs: parsed.timeoutMs, stopAll: parsed.stopAll });
      }
    } catch (error) {
      console.error(`[v4-peer] ${error?.message || String(error)}`);
      process.exitCode = 1;
    }
  }
}
