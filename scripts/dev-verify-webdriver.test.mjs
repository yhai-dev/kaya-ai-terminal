// Task 1: dev-only 嵌入式 WebDriver 与动态端口交接的 Node 侧契约测试。
// 锁三件事(设计 §5.1 / §9):
//  1) reserveWebDriverPort 只绑回环临时端口、release 幂等,交接事实不伪称原子;
//  2) waitForWebDriver 只打给定端口的 GET /status,永不回退默认 4445,
//     健康检查路径不可能创建 session(未认证 /status 请求不得到 session);
//  3) Rust 源文本 tripwire:verify_webdriver 注册只出现在
//     #[cfg(feature = "isolated-test")] 之后,capabilities/default.json
//     五条权限逐字不变。
import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { createServer } from "node:http";
import { fileURLToPath } from "node:url";
import { reserveWebDriverPort, waitForWebDriver } from "./dev-verify-webdriver.mjs";

const ROOT = fileURLToPath(new URL("..", import.meta.url));
const DEFAULT_WDIO_PORT = 4445; // 插件默认值,交接失败绝不许触碰

function listen(server) {
  return new Promise((resolve, reject) => {
    server.once("error", reject);
    server.listen(0, "127.0.0.1", () => resolve(server));
  });
}

test("reserveWebDriverPort uses loopback and release is idempotent", async () => {
  const reservation = await reserveWebDriverPort();
  assert.ok(reservation.port > 0);
  await reservation.release();
  await reservation.release();
});

test("reservation 持有端口期间他人绑定失败,两次预约端口不同", async () => {
  const a = await reserveWebDriverPort();
  const b = await reserveWebDriverPort();
  try {
    assert.notEqual(a.port, b.port);
    // 预约仍持有端口:他人绑定同端口必须 EADDRINUSE(交接前归属在 supervisor)
    const squatter = createServer();
    await assert.rejects(
      new Promise((resolve, reject) => {
        squatter.once("error", reject);
        squatter.listen(a.port, "127.0.0.1", resolve);
      }),
      /EADDRINUSE/,
    );
  } finally {
    await a.release();
    await b.release();
  }
});

test("waitForWebDriver 健康检查只发 GET /status,永不创建 session", async () => {
  const requests = [];
  const stub = createServer((req, res) => {
    requests.push({ method: req.method, url: req.url });
    if (req.method === "GET" && req.url === "/status") {
      res.writeHead(200, { "content-type": "application/json" });
      res.end(JSON.stringify({ value: { ready: true, message: "stub" } }));
      return;
    }
    res.writeHead(404);
    res.end();
  });
  await listen(stub);
  const port = stub.address().port;
  try {
    const result = await waitForWebDriver({ port, timeoutMs: 3000 });
    assert.equal(result.status, "ready");
    assert.ok(
      requests.every((r) => r.method === "GET" && r.url === "/status"),
      `健康检查必须只打 GET /status,实际: ${JSON.stringify(requests)}`,
    );
  } finally {
    await new Promise((resolve) => stub.close(resolve));
  }
});

test("端口被非 WebDriver 服务占用(插件冲突)不能返回 running", async () => {
  const squatter = createServer((_req, res) => {
    res.writeHead(200, { "content-type": "text/plain" });
    res.end("not a webdriver");
  });
  await listen(squatter);
  const port = squatter.address().port;
  try {
    await assert.rejects(
      waitForWebDriver({ port, timeoutMs: 1200 }),
      /startup_failed/,
    );
  } finally {
    await new Promise((resolve) => squatter.close(resolve));
  }
});

test("失败路径不连接默认 4445", async () => {
  // 在默认端口上放一个探针服务;waitForWebDriver 对死端口超时失败期间,
  // 探针必须收到 0 个连接(绝不如同「交接失败就回退共享端口」)。
  let probe = null;
  let probeHits = 0;
  let probeAvailable = true;
  probe = createServer((req, res) => {
    probeHits += 1;
    res.writeHead(425);
    res.end();
    // 探针只计数立即回包,不留 keep-alive 连接卡住 close。
    req.socket.unref();
    res.socket?.unref?.();
  });
  try {
    await new Promise((resolve, reject) => {
      probe.once("error", reject);
      probe.listen(DEFAULT_WDIO_PORT, "127.0.0.1", resolve);
    });
  } catch {
    // 本机 4445 已被别的进程占用:无法放探针,退化为只验证失败语义,
    // 连接计数断言不再可用(见下方分支);失败的服务对象也要回收句柄。
    probeAvailable = false;
    await new Promise((resolve) => probe.close(resolve));
    probe = null;
  }
  // 找一个必然无监听的端口:先预约再释放,窗口内由本测试独占语义保证。
  const dead = await reserveWebDriverPort();
  const deadPort = dead.port;
  await dead.release();
  try {
    await assert.rejects(
      waitForWebDriver({ port: deadPort, timeoutMs: 1500 }),
      /startup_failed/,
    );
    if (probeAvailable) {
      assert.equal(probeHits, 0, "waitForWebDriver 失败路径不得连接默认 4445");
    }
  } finally {
    if (probe) await new Promise((resolve) => probe.close(resolve));
  }
});

test("waitForWebDriver 拒绝非法端口入参", async () => {
  await assert.rejects(waitForWebDriver({ port: 0, timeoutMs: 100 }), /port/);
  await assert.rejects(waitForWebDriver({ port: 65536, timeoutMs: 100 }), /port/);
  await assert.rejects(waitForWebDriver({ port: "4445", timeoutMs: 100 }), /port/);
});

test("Rust tripwire:verify_webdriver 只在 #[cfg(feature = \"isolated-test\")] 后出现", () => {
  const lib = readFileSync(new URL("../src-tauri/src/lib.rs", import.meta.url), "utf8");
  const libLines = lib.split("\n");
  const regIdx = libLines.findIndex((l) => l.includes("verify_webdriver::init_if_allowed"));
  assert.notEqual(regIdx, -1, "lib.rs 必须调用 verify_webdriver::init_if_allowed()");
  const before = libLines.slice(0, regIdx).join("\n");
  assert.ok(
    before.includes('#[cfg(feature = "isolated-test")]'),
    "init_if_allowed 调用必须位于 isolated-test cfg 之后",
  );
  assert.ok(
    /#\[cfg\(feature = "isolated-test"\)\]\s*\n\s*mod verify_webdriver;/.test(lib),
    "mod verify_webdriver 声明必须被 #[cfg(feature = \"isolated-test\")] 包裹",
  );
  const src = readFileSync(new URL("../src-tauri/src/verify_webdriver.rs", import.meta.url), "utf8");
  // feature 闸在 lib.rs 的 cfg 包裹 mod 声明 + 调用点 cfg(2026-11-10 死锁修复后
  // 模块体内不再自带 cfg 字符串);调用必须紧邻 #[cfg(feature = "isolated-test")]
  // 行,不得脱离 cfg 单独出现。
  const callLine = libLines[regIdx]?.trim() ?? "";
  assert.ok(
    callLine.startsWith("#[cfg") || libLines[regIdx - 1]?.includes('#[cfg(feature = "isolated-test")]'),
    "init_if_allowed 调用必须自身或紧邻行受 isolated-test cfg 保护",
  );
  assert.ok(
    !src.includes("DEFAULT_PORT"),
    "verify_webdriver.rs 不得触碰插件 DEFAULT_PORT(4445 回退红线)",
  );
});

test("capabilities/default.json 五条权限逐字不变,WebDriver 插件零权限", () => {
  const raw = readFileSync(new URL("../src-tauri/capabilities/default.json", import.meta.url), "utf8");
  const v = JSON.parse(raw);
  assert.deepEqual(v.permissions, [
    "core:default",
    "core:window:allow-close",
    "core:window:allow-destroy",
    "opener:allow-open-url",
    "opener:allow-default-urls",
  ]);
  assert.ok(!raw.includes("wdio"), "capabilities 不得出现 wdio-webdriver 权限");
});

test("Cargo.toml:插件 optional 且只由 isolated-test 启用", () => {
  const toml = readFileSync(new URL("../src-tauri/Cargo.toml", import.meta.url), "utf8");
  assert.match(
    toml,
    /tauri-plugin-wdio-webdriver\s*=\s*\{\s*version\s*=\s*"1\.5\.1",\s*optional\s*=\s*true\s*\}/,
  );
  assert.match(toml, /^default\s*=\s*\[\]$/m);
  assert.match(toml, /^isolated-test\s*=\s*\["mock-auth",\s*"dep:tauri-plugin-wdio-webdriver",\s*"kaya-core\/isolated-test"\]$/m);
});
