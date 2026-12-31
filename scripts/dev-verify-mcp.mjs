#!/usr/bin/env node
// kaya verify MCP 启动器(Task 4a):薄封装 mcp-tauri-automation 固定提交 dist。
// 职责:读取受控 connection JSON → 校验 → fetch guard(只放行本 run trace
// proxy,注入 x-kaya-verify-token,不改 method/body)→ 禁用 launch_app /
// execute_tauri_command → stdio MCP server。
// 不配置 TAURI_APP_PATH、不启动/回收应用、不打印 token。
// connection 文件默认由 scripts/dev-profiles.mjs 同一 checkout id 派生:
//   ~/.kaya-dev-home/runs/<checkoutId>/active.json
// supervisor / 测试可用 KAYA_VERIFY_MCP_CONNECTION 指定受控文件。
import { lstatSync, readFileSync, realpathSync } from "node:fs";
import { homedir } from "node:os";
import { isAbsolute, join, resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { StdioServerTransport } from "@modelcontextprotocol/sdk/server/stdio.js";
import { checkoutIdForPath } from "./dev-profiles.mjs";

const MAX_CONNECTION_BYTES = 16 * 1024;
const TOKEN_HEADER = "x-kaya-verify-token";
const HEX12 = /^[0-9a-f]{12}$/;
// 18-byte base64url 无填充:24 字符,可逆编码逐字回环。
const TOKEN_RE = /^[A-Za-z0-9_-]{24}$/;

function fail(message) {
  console.error(`kaya-verify-mcp: ${message}`);
  process.exit(1);
}

function validateToken(raw) {
  if (typeof raw !== "string" || !TOKEN_RE.test(raw)) return false;
  const decoded = Buffer.from(raw, "base64url");
  return decoded.length === 18 && decoded.toString("base64url") === raw;
}

function validateAbsolutePath(value, field) {
  if (typeof value !== "string" || !isAbsolute(value) || value.includes("\0")) {
    fail(`connection field "${field}" must be an absolute path`);
  }
}

function loadConnection() {
  const override = process.env.KAYA_VERIFY_MCP_CONNECTION;
  const projectRoot = fileURLToPath(new URL("..", import.meta.url));
  const path =
    typeof override === "string" && override.length > 0
      ? resolve(override)
      : join(homedir(), ".kaya-dev-home", "runs", checkoutIdForPath(projectRoot), "active.json");

  let stat;
  try {
    stat = lstatSync(path);
  } catch {
    fail(`connection file not found: ${path}`);
  }
  if (stat.isSymbolicLink()) fail("connection file must not be a symlink");
  if (!stat.isFile()) fail("connection file is not a regular file");
  if (stat.size > MAX_CONNECTION_BYTES) fail("connection file exceeds the size bound");
  if (process.platform === "darwin" && (stat.mode & 0o777) !== 0o600) {
    fail("connection file mode must be 0600");
  }

  let json;
  try {
    json = JSON.parse(readFileSync(path, "utf8"));
  } catch {
    fail("connection file is not valid JSON");
  }
  if (json === null || typeof json !== "object" || Array.isArray(json)) {
    fail("connection file must be a JSON object");
  }
  if (json.format_version !== 1) {
    // 只回显固定码 + 类型,绝不反射任意原值(原值可能恰好是 token)。
    fail(`unsupported format_version: expected 1, got type ${typeof json.format_version}`);
  }
  if (typeof json.run_id !== "string" || !HEX12.test(json.run_id)) fail("run_id must be 12 lowercase hex chars");
  if (typeof json.checkout_id !== "string" || !HEX12.test(json.checkout_id)) {
    fail("checkout_id must be 12 lowercase hex chars");
  }
  const proxy = json.proxy;
  if (proxy === null || typeof proxy !== "object" || Array.isArray(proxy)) fail("proxy must be an object");
  const port = proxy.port;
  if (!Number.isInteger(port) || port < 1 || port > 65535) fail("proxy.port must be an integer from 1 to 65535");
  if (!validateToken(proxy.token)) fail("proxy.token must be strict 18-byte base64url");
  validateAbsolutePath(json.report, "report");
  validateAbsolutePath(json.run_root, "run_root");
  return { port, token: proxy.token, runRoot: json.run_root };
}

// TauriDriver 配置的单一来源(测试可直接 import 本模块断言)。screenshotDir
// 钉在已校验 run_root 下的有界子目录;启动时不创建,vendor 只在非 base64
// 返回的截图路径下才 mkdir。绝不落 vendor 默认的 path.resolve(cwd, "screenshots")。
export function buildDriverConfig(connection) {
  return {
    webdriverPort: connection.port,
    appPath: "",
    screenshotDir: join(connection.runRoot, "mcp-screenshots"),
  };
}

// 只允许精确 http://127.0.0.1:<proxyPort> 请求;附加 token header,
// method / body / redirect / signal 原样透传。错误信息不得包含 token。
// vendor TauriDriver.request 只发字符串 URL(tauri-driver.js),因此只收
// string target;升级 vendor 时须重审本 guard。
function installFetchGuard(port, token) {
  const realFetch = globalThis.fetch;
  globalThis.fetch = async (target, init) => {
    if (typeof target !== "string") throw new Error("blocked: fetch target must be a URL string");
    let url;
    try {
      url = new URL(target);
    } catch {
      throw new Error("blocked: fetch target is not a valid URL");
    }
    if (url.protocol !== "http:" || url.hostname !== "127.0.0.1" || url.port !== String(port)) {
      failBlocked(url);
    }
    const headers = new Headers(init?.headers);
    headers.set(TOKEN_HEADER, token);
    return realFetch(target, { ...init, headers });
  };
}

function failBlocked(url) {
  throw new Error(`blocked: fetch target ${url.protocol}//${url.host} is not the verify trace proxy`);
}

async function main() {
  const connection = loadConnection();
  installFetchGuard(connection.port, connection.token);

  // dist/index.js 在 import 时直接执行 main(),因此只动态 import 无副作用的
  // server / tauri-driver 子模块;vendor 源码与本 dist 均不改。
  const { createServer, shutdownServer } = await import("mcp-tauri-automation/dist/server.js");
  const { TauriDriver } = await import("mcp-tauri-automation/dist/tauri-driver.js");

  // launch_app 需要 TAURI_APP_PATH / tauri-driver 进程启动;execute_tauri_command
  // 是自由 IPC 捷径。两者在本启动器 fail-closed(实例属性遮蔽原型方法)。
  const driver = new TauriDriver(buildDriverConfig(connection));
  const disabled = async () => {
    throw new Error("launch_app / execute_tauri_command are disabled by the kaya verify launcher");
  };
  driver.launchApp = disabled;
  driver.executeTauriCommand = disabled;

  let server;
  const exit = async (code) => {
    try {
      if (server) await shutdownServer(server);
    } catch {
      process.exit(1);
    }
    process.exit(code);
  };
  process.once("SIGINT", () => void exit(0));
  process.once("SIGTERM", () => void exit(0));
  process.stdin.once("end", () => void exit(0));

  server = createServer(driver);
  server.server.onclose = () => void exit(0);
  await server.connect(new StdioServerTransport());
  console.error("kaya-verify-mcp: guarded mcp-tauri-automation running on stdio");
}

// 仅作为 stdio 入口被 node 直接执行时跑 main();被测试 import 时保持无副作用
// (realpath 双侧归一,兼容 argv 相对路径与 symlink checkout)。
function invokedDirectly() {
  const entry = process.argv[1];
  if (!entry) return false;
  try {
    return realpathSync(fileURLToPath(import.meta.url)) === realpathSync(entry);
  } catch {
    return false;
  }
}

if (invokedDirectly()) {
  main().catch((error) => {
    console.error("kaya-verify-mcp: fatal:", error instanceof Error ? error.message : "unknown error");
    process.exit(1);
  });
}
