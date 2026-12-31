// Task 4a: kaya verify MCP 启动器测试。
// 真实 stdio MCP client(SDK StdioClientTransport)对本地 fake W3C WebDriver
// 服务跑 initialize / tools/list / connect_app / close_app;连接文件一律在
// tempdir,子进程 env 显式传入,绝不触碰真实 HOME / Keychain / 桌面应用。
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { randomBytes } from "node:crypto";
import { chmodSync, existsSync, mkdirSync, mkdtempSync, symlinkSync, writeFileSync } from "node:fs";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { test } from "node:test";
import { Client } from "@modelcontextprotocol/sdk/client/index.js";
import { StdioClientTransport } from "@modelcontextprotocol/sdk/client/stdio.js";
import { checkoutIdForPath } from "./dev-profiles.mjs";

const PROJECT_ROOT = resolve(new URL("..", import.meta.url).pathname);
const LAUNCHER = join(PROJECT_ROOT, "scripts", "dev-verify-mcp.mjs");
const VENDOR_DIST = join(PROJECT_ROOT, "node_modules", "mcp-tauri-automation", "dist", "index.js");
const MAX_CONNECTION_BYTES = 16 * 1024;

// ---- fake W3C WebDriver -----------------------------------------------------

function startFakeWebDriver() {
  const requests = [];
  const server = createServer((req, res) => {
    let body = "";
    req.on("data", (chunk) => (body += chunk));
    req.on("end", () => {
      requests.push({ method: req.method, url: req.url, headers: req.headers, body });
      res.setHeader("content-type", "application/json");
      if (req.method === "POST" && req.url === "/session") {
        res.end(JSON.stringify({ value: { sessionId: "verify-session-1" } }));
      } else {
        res.end(JSON.stringify({ value: null }));
      }
    });
  });
  return new Promise((resolvePromise) => {
    server.listen(0, "127.0.0.1", () => {
      resolvePromise({ server, requests, port: server.address().port });
    });
  });
}

// ---- connection fixtures ----------------------------------------------------

function baseConnection(overrides = {}) {
  const conn = {
    format_version: 1,
    run_id: "a1b2c3d4e5f6",
    checkout_id: "f6e5d4c3b2a1",
    proxy: { port: 0, token: randomBytes(18).toString("base64url") },
    report: "/tmp/kaya-verify-report",
    run_root: "/tmp/kaya-verify-run",
  };
  for (const [key, value] of Object.entries(overrides)) {
    if (value && typeof value === "object" && conn[key] && typeof conn[key] === "object") {
      Object.assign(conn[key], value);
    } else {
      conn[key] = value;
    }
  }
  return conn;
}

function writeConnection(dir, conn, { mode = 0o600 } = {}) {
  const path = join(dir, "active.json");
  writeFileSync(path, JSON.stringify(conn), { mode });
  chmodSync(path, mode);
  return path;
}

function childEnv(home, extra = {}) {
  const env = { ...process.env };
  delete env.TAURI_APP_PATH;
  delete env.TAURI_WEBDRIVER_PORT;
  delete env.TAURI_DRIVER_PATH;
  delete env.KAYA_VERIFY_MCP_CONNECTION;
  env.HOME = home;
  return { ...env, ...extra };
}

async function runLauncherUntilExit(env, timeoutMs = 10_000) {
  const child = spawn(process.execPath, [LAUNCHER], { env, stdio: ["ignore", "pipe", "pipe"] });
  let stdout = "";
  let stderr = "";
  child.stdout.on("data", (chunk) => (stdout += chunk));
  child.stderr.on("data", (chunk) => (stderr += chunk));
  const result = await Promise.race([
    new Promise((res) => child.on("exit", (code) => res({ code, stdout, stderr }))),
    new Promise((res) => setTimeout(() => {
      child.kill("SIGKILL");
      res({ code: null, stdout, stderr, timedOut: true });
    }, timeoutMs)),
  ]);
  return result;
}

// ---- tests ------------------------------------------------------------------

test("vendor dist entry exists (survives npm ci prepare rebuild)", () => {
  assert.ok(existsSync(VENDOR_DIST), `missing ${VENDOR_DIST}`);
});

test("MCP smoke: initialize/tools/list/connect_app hit proxy with token; close_app only deletes session", async (t) => {
  const home = mkdtempSync(join(tmpdir(), "kaya-mcp-home-"));
  const fake = await startFakeWebDriver();
  t.after(() => fake.server.close());
  const token = randomBytes(18).toString("base64url");
  const connPath = writeConnection(home, baseConnection({ proxy: { port: fake.port, token } }));
  const other = await startFakeWebDriver();
  t.after(() => other.server.close());

  const transport = new StdioClientTransport({
    command: process.execPath,
    args: [LAUNCHER],
    cwd: PROJECT_ROOT,
    env: childEnv(home, { KAYA_VERIFY_MCP_CONNECTION: connPath }),
    stderr: "pipe",
  });
  let stderrText = "";
  transport.stderr.on("data", (chunk) => (stderrText += chunk));
  const client = new Client({ name: "kaya-verify-test", version: "0.0.0" });
  await client.connect(transport);
  t.after(async () => {
    await client.close().catch(() => undefined);
    assert.ok(!stderrText.includes(token), "token leaked to launcher stderr");
  });

  const tools = await client.listTools();
  assert.equal(tools.tools.length, 12);
  const names = tools.tools.map((tool) => tool.name);
  for (const name of ["connect_app", "close_app", "inspect_ui", "click_element", "wait_for_element", "capture_screenshot"]) {
    assert.ok(names.includes(name), `missing tool ${name}`);
  }

  // 禁用的两个工具在 launcher 侧必须 fail-closed。
  const launch = await client.callTool({ name: "launch_app", arguments: {} });
  assert.equal(launch.isError, true);
  const exec = await client.callTool({ name: "execute_tauri_command", arguments: { command: "x" } });
  assert.equal(exec.isError, true);

  // connect_app → proxy:header 到达、method/body 不变。
  const connected = await client.callTool({ name: "connect_app", arguments: {} });
  assert.equal(connected.isError, undefined);
  assert.deepEqual(connected.structuredContent, {
    success: true,
    data: { mode: "embedded", sessionId: "verify-session-1" },
  });
  const sessionReq = fake.requests.find((r) => r.method === "POST" && r.url === "/session");
  assert.ok(sessionReq, "POST /session never reached the proxy");
  assert.equal(sessionReq.headers["x-kaya-verify-token"], token);
  assert.equal(sessionReq.headers["content-type"], "application/json");
  assert.deepEqual(JSON.parse(sessionReq.body), { capabilities: { alwaysMatch: { browserName: "tauri" } } });

  // 非 proxy 端口必须被拦:对端零请求。
  const wrongPort = await client.callTool({ name: "connect_app", arguments: { port: other.port } });
  assert.equal(wrongPort.isError, true);
  assert.equal(other.requests.length, 0, "request escaped to a non-proxy port");

  // close_app 只删 session,不产生额外动作,fake 服务仍存活。
  const before = fake.requests.length;
  const closed = await client.callTool({ name: "close_app", arguments: {} });
  assert.equal(closed.isError, undefined);
  assert.equal(fake.requests.length, before + 1);
  const last = fake.requests[fake.requests.length - 1];
  assert.equal(last.method, "DELETE");
  assert.match(last.url, /^\/session\/verify-session-1$/);
  assert.equal(last.headers["x-kaya-verify-token"], token);
  assert.ok(fake.server.listening, "close_app must not shut the app down");

  // MCP 输出与 stderr 全程不含 token。
  const allResults = JSON.stringify([connected, closed, wrongPort, launch, exec]);
  assert.ok(!allResults.includes(token), "token leaked through MCP tool results");
  assert.ok(!stderrText.includes(token), "token leaked to launcher stderr");
});

test("default connection path derives from dev-profiles checkout id", async (t) => {
  const home = mkdtempSync(join(tmpdir(), "kaya-mcp-home-"));
  const fake = await startFakeWebDriver();
  t.after(() => fake.server.close());
  const checkoutId = checkoutIdForPath(PROJECT_ROOT);
  const dir = join(home, ".kaya-dev-home", "runs", checkoutId);
  mkdirSync(dir, { recursive: true });
  const token = randomBytes(18).toString("base64url");
  writeConnection(dir, baseConnection({ proxy: { port: fake.port, token } }));

  const transport = new StdioClientTransport({
    command: process.execPath,
    args: [LAUNCHER],
    cwd: PROJECT_ROOT,
    env: childEnv(home),
    stderr: "pipe",
  });
  const client = new Client({ name: "kaya-verify-test", version: "0.0.0" });
  await client.connect(transport);
  t.after(() => client.close().catch(() => undefined));
  const connected = await client.callTool({ name: "connect_app", arguments: {} });
  assert.equal(connected.isError, undefined);
  await client.callTool({ name: "close_app", arguments: {} });
});

test("launcher exits 0 within 5s after successful handshake and client EOF", async () => {
  const home = mkdtempSync(join(tmpdir(), "kaya-mcp-home-"));
  const token = randomBytes(18).toString("base64url");
  const connPath = writeConnection(home, baseConnection({ proxy: { port: 39999, token } }));
  const child = spawn(process.execPath, [LAUNCHER], {
    cwd: PROJECT_ROOT,
    env: childEnv(home, { KAYA_VERIFY_MCP_CONNECTION: connPath }),
    stdio: ["pipe", "pipe", "pipe"],
  });
  let stderrText = "";
  child.stderr.on("data", (chunk) => (stderrText += chunk));

  // 注入观察:直接持有子进程,最小 MCP 握手后 EOF,断言有界退出码。
  child.stdin.write(JSON.stringify({
    jsonrpc: "2.0", id: 1, method: "initialize",
    params: { protocolVersion: "2024-11-05", capabilities: {}, clientInfo: { name: "exit-probe", version: "0.0.0" } },
  }) + "\n");
  await waitForStdout(child.stdout, (line) => line.includes('"id":1'));
  child.stdin.write(JSON.stringify({ jsonrpc: "2.0", method: "notifications/initialized" }) + "\n");
  child.stdin.end();

  const code = await new Promise((resolvePromise) => child.on("exit", resolvePromise));
  assert.equal(code, 0, "launcher must exit 0 on EOF after successful session");
  assert.ok(!stderrText.includes(token), "token leaked to launcher stderr");
});

function waitForStdout(stream, predicate, timeoutMs = 5_000) {
  return new Promise((resolvePromise, reject) => {
    let pending = "";
    const timer = setTimeout(() => {
      cleanup();
      reject(new Error("timed out waiting for launcher stdout"));
    }, timeoutMs);
    const cleanup = () => {
      clearTimeout(timer);
      stream.off("data", onData);
    };
    const onData = (chunk) => {
      pending += chunk;
      const hit = pending.split("\n").filter((line) => line.trim() !== "").find(predicate);
      if (hit !== undefined) {
        cleanup();
        resolvePromise(hit);
      }
    };
    stream.on("data", onData);
  });
}

test("driver config pins screenshotDir under validated run_root, not repo cwd", async () => {
  // 注入观察:import launcher 模块拿纯函数 buildDriverConfig(driver config 单一来源)。
  const { buildDriverConfig } = await import("./dev-verify-mcp.mjs");
  const runRoot = join(mkdtempSync(join(tmpdir(), "kaya-mcp-run-")), "run");
  const config = buildDriverConfig({ port: 45678, runRoot });
  assert.equal(config.webdriverPort, 45678);
  assert.equal(config.appPath, "", "TAURI_APP_PATH must never be set");
  assert.equal(config.screenshotDir, join(runRoot, "mcp-screenshots"));
  assert.ok(!existsSync(config.screenshotDir), "screenshotDir must not be created at startup");
  assert.notEqual(resolve(config.screenshotDir), resolve(PROJECT_ROOT, "screenshots"),
    "must not fall back to vendor default cwd/screenshots");
});

test("connection validation rejects bad files without leaking the token", async (t) => {
  const envHome = mkdtempSync(join(tmpdir(), "kaya-mcp-home-"));

  async function expectReject(name, connPath, { envExtra = {}, mode = 0o600 } = {}) {
    const run = await runLauncherUntilExit(childEnv(envHome, { KAYA_VERIFY_MCP_CONNECTION: connPath, ...envExtra }));
    assert.equal(run.timedOut, undefined, `${name}: launcher did not exit`);
    assert.notEqual(run.code, 0, `${name}: expected non-zero exit`);
    const allOutput = run.stdout + run.stderr;
    const token = TOKEN_OF[name];
    if (token) assert.ok(!allOutput.includes(token), `${name}: token leaked to logs`);
  }
  const TOKEN_OF = {};

  // 缺文件(默认路径在临时 HOME 下不存在)。
  {
    const run = await runLauncherUntilExit(childEnv(mkdtempSync(join(tmpdir(), "kaya-mcp-home-"))));
    assert.notEqual(run.code, 0);
    assert.match(run.stderr, /connection/i);
  }

  // symlink 拒绝。
  {
    const dir = mkdtempSync(join(tmpdir(), "kaya-mcp-conn-"));
    const real = writeConnection(dir, baseConnection());
    const link = join(dir, "linked.json");
    symlinkSync(real, link);
    TOKEN_OF.symlink = JSON.parse(JSON.stringify(baseConnection())).proxy.token;
    await expectReject("symlink", link);
  }

  // 超大文件拒绝。
  {
    const dir = mkdtempSync(join(tmpdir(), "kaya-mcp-conn-"));
    const padded = baseConnection();
    padded.pad = "x".repeat(MAX_CONNECTION_BYTES);
    const path = join(dir, "active.json");
    writeFileSync(path, JSON.stringify(padded), { mode: 0o600 });
    TOKEN_OF.oversize = padded.proxy.token;
    await expectReject("oversize", path);
  }

  if (process.platform === "darwin") {
    // 非 0600 拒绝(仅 macOS 语义)。
    const dir = mkdtempSync(join(tmpdir(), "kaya-mcp-conn-"));
    const conn = baseConnection();
    TOKEN_OF.mode = conn.proxy.token;
    const path = writeConnection(dir, conn, { mode: 0o644 });
    await expectReject("mode", path);
  }

  // 字段级拒绝:每个用例换一个新 token,验证错误输出不含 token。
  const fieldCases = {
    format_version: (c) => { c.format_version = 2; },
    run_id: (c) => { c.run_id = "XYZ"; },
    checkout_id: (c) => { c.checkout_id = "nothex000000"; },
    port_low: (c) => { c.proxy.port = 0; },
    port_high: (c) => { c.proxy.port = 65536; },
    token_short: (c) => { c.proxy.token = randomBytes(17).toString("base64url"); },
    token_badchar: (c) => { c.proxy.token = c.proxy.token.slice(0, 20) + "+/==".slice(0, 4); },
    token_std64: (c) => { c.proxy.token = randomBytes(18).toString("base64"); },
    report_relative: (c) => { c.report = "relative/report.json"; },
    run_root_relative: (c) => { c.run_root = "relative/run"; },
  };
  for (const [name, mutate] of Object.entries(fieldCases)) {
    const dir = mkdtempSync(join(tmpdir(), "kaya-mcp-conn-"));
    const conn = baseConnection();
    mutate(conn);
    TOKEN_OF[name] = conn.proxy.token;
    const path = writeConnection(dir, conn);
    await t.test(`rejects ${name}`, () => expectReject(name, path));
  }
});
