// Task 4: startDesktopRun —— 以给定 profile(独立 HOME/identifier/网关 port)
// 启动真实桌面:写/更运行清单、启 Vite+控制端(挂同 fixture)+ 注入 driver
// 虚拟模块与最小 scope 模块、cargo 构建(isolated-test)+ tauri dev(runChild
// 进程组所有权,stderr 全量捕获进有界环)。
//
// Task 4 集成:同一入口完成官方嵌入式 WebDriver 动态端口交接(reserve →
// env 注入 → release → spawn → /status 健康检查,切片轮询间复核构建失败)
// 与有鉴权 trace proxy(另一个回环动态端口,WDIO/MCP 唯一转发面,
// trace 落 <runRoot>/evidence/<run_id>/trace.jsonl);proxy onScope 经
// scope forwarder(scripts/dev-verify-scope.mjs)以裸上游 execute/async
// 转发给页面 window.__recordVerifyAction —— 绝不递归穿过 proxy。
// A 主 run 与每个 C fresh run 共用,避免 dev-verify.mjs 巨型化,也避免
// 递归 npm run dev:verify。
//
// driver 注入红线:虚拟模块 /@kaya-verify/driver(driver 需要配置注入)与
// 最小 scope 模块 /tests/live/scenarios/verify-scope.mjs(无配置,直接服务)
// 只由本验收 Vite 实例的 transformIndexHtml 引入;
// 生产 src/main.tsx / production bundle 不含。注入的配置
// (fixtureApiKey / control token)只存在于 supervisor 进程内存与本 vite
// 实例的模块代码里 —— 占位 token(kayagw_*)绝不注入页面;scope 模块
// 本身不带任何配置。
import { randomBytes } from "node:crypto";
import { execFile, spawn } from "node:child_process";
import { promisify } from "node:util";

const execFilePromisified = promisify(execFile);
import { mkdirSync, writeFileSync } from "node:fs";
import { createServer as createHttpServer } from "node:http";
import { homedir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { runChild } from "./child-lifecycle.mjs";
import { readRuntimeManifest, writeRuntimeManifest, tauriOverride } from "./dev-profiles.mjs";
import { reserveWebDriverPort, waitForWebDriver } from "./dev-verify-webdriver.mjs";
import { createWdioSession, startTraceProxy } from "./dev-verify-trace.mjs";
import { requestDesktopShutdown, stopDesktopAfterShutdown } from "./dev-verify-shutdown.mjs";
import { createScopeForwarder } from "./dev-verify-scope.mjs";

const SCOPE_MODULE_ID = "/tests/live/scenarios/verify-scope.mjs";
export const WEBDRIVER_ENV_VAR = "TAURI_WEBDRIVER_PORT";
const DEFAULT_STDERR_CAP = 2 * 1024 * 1024; // 2 MiB:构建期旧日志可被丢,近期事件行必留
const WEBDRIVER_STATUS_TIMEOUT_MS = 900_000; // 与 waitAppRunning 同预算:首构建可很久
const WEBDRIVER_STATUS_SLICE_MS = 5_000; // 切片轮询 /status,切片间复核构建失败/退出

// 验收 CLI 不得继承调用者的 API key / token / 代理密码或其它未知环境。
// 构建所需环境按名称闭集继承，所有 HOME 与 Agent 目录只取 run profile。
export function isolatedVerificationEnv(source, profile, realHome = homedir()) {
  const inherited = ["PATH", "USER", "LOGNAME", "SHELL", "LANG", "LC_ALL", "LC_CTYPE", "TERM",
    "SDKROOT", "DEVELOPER_DIR", "MACOSX_DEPLOYMENT_TARGET", "CC", "CXX", "AR",
    "RUSTUP_HOME", "RUSTUP_TOOLCHAIN", "CARGO_BUILD_JOBS", "CI"];
  const isolated = ["HOME", "USERPROFILE", "TMPDIR", "KAYA_DEV_PROFILE_ID", "KAYA_VERIFY_MANIFEST", "TAURI_WEBDRIVER_PORT",
    "CARGO_HOME", "CARGO_TARGET_DIR", "KIMI_CODE_TRUST_WORKSPACE", "KIMI_CODE_HOME", "CLAUDE_CONFIG_DIR",
    "CODEX_HOME", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME", "KAYA_VERIFY_FIXTURE_PORT",
    "CARGO_TARGET_AARCH64_APPLE_DARWIN_RUNNER", "CARGO_TARGET_X86_64_APPLE_DARWIN_RUNNER",
    "KAYA_DEV_CODESIGN_IDENTITY", "KAYA_DEV_CODESIGN_IDENTIFIER", "KAYA_DEV_CODESIGN_KEYCHAIN"];
  const env = {};
  for (const key of inherited) if (typeof source[key] === "string") env[key] = source[key];
  for (const key of isolated) if (typeof profile[key] === "string") env[key] = profile[key];
  if (profile.KAYA_G2_KIMI_WAIT_CHALLENGE === "1") env.KAYA_G2_KIMI_WAIT_CHALLENGE = "1";
  env.RUSTUP_HOME ??= join(realHome, ".rustup");
  return env;
}

// Vite runs in the supervisor, so a clean child env alone is insufficient:
// suppress inherited VITE_* variables and explicitly define the two public
// isolated-build values used by the frontend.
export function verificationViteConfig() {
  let prefix;
  do { prefix = `KAYA_VERIFY_UNUSED_${randomBytes(16).toString("hex")}_`; }
  while (Object.keys(process.env).some((key) => key.startsWith(prefix)));
  return {
    envPrefix: prefix,
    define: { "import.meta.env.VITE_YUNHOU_ENV": JSON.stringify("staging"), "import.meta.env.VITE_YUNHOU_REGION": JSON.stringify("cn") },
  };
}

/** 交接给应用的 WebDriver env(只接受 1..65535;非法入参即 TypeError)。 */
export function webdriverEnv(port) {
  if (!Number.isInteger(port) || port < 1 || port > 65535) {
    throw new TypeError(`invalid webdriver port: ${JSON.stringify(port)}`);
  }
  return { [WEBDRIVER_ENV_VAR]: String(port) };
}

/** 验收 Vite 实例只注入无 Node 依赖的最小 scope 全局。 */
export function injectedVerifyModules() {
  return [SCOPE_MODULE_ID];
}

// 有界 stderr 环形缓冲:保留**最新**输出(场景窗口与构建错误尾部都在近期),
// 超限丢最旧字节并记 droppedBytes;window(startOffset) 的 offset 语义锚定
// 原始流 —— 起点落在已丢区时如实从保留起点开始(带显式截断标记),不伪造
// 缺口内容。截断标记不以 `[kaya-verify] ` 行形出现(Task 5 的
// parseVerifyEvents 只认逐字 event= 行,标记行进 rejected 会污染计数)。
export class StderrRing {
  constructor({ cap = DEFAULT_STDERR_CAP } = {}) {
    if (!(cap > 0)) throw new Error("stderr ring cap must be positive");
    this.cap = cap;
    this.chunks = [];
    this.size = 0;
    this.dropped = 0;
  }
  droppedBytes() { return this.dropped; }
  // 原始流当前偏移(dropped + 保留量):supervisor 在场景 start 前取一次,
  // 作为该场景 stderr 窗口的起点(窗口外历史行不进窗口文本)。
  offset() { return this.dropped + this.size; }
  append(chunk) {
    const buf = Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk);
    if (buf.length === 0) return;
    this.chunks.push(buf);
    this.size += buf.length;
    while (this.size > this.cap) {
      const over = this.size - this.cap;
      const first = this.chunks[0];
      if (first.length <= over) {
        this.dropped += first.length;
        this.size -= first.length;
        this.chunks.shift();
      } else {
        this.chunks[0] = first.subarray(over);
        this.dropped += over;
        this.size -= over;
        break;
      }
    }
  }
  window(startOffset = 0) {
    if (this.chunks.length === 0) {
      return this.dropped > 0
        ? Buffer.from(`<<<kaya-verify stderr truncated: ${this.dropped} bytes dropped>>>\n`)
        : Buffer.alloc(0);
    }
    // startOffset 落在保留区内:纯切片(无标记 —— 窗口不含截断点,等价全流
    // 从该 offset 起的后缀,Task 5 场景窗口因此不受构建期截断影响)。
    if (startOffset > this.dropped) {
      let skip = startOffset - this.dropped;
      const parts = [];
      for (const c of this.chunks) {
        if (skip >= c.length) { skip -= c.length; continue; }
        parts.push(skip > 0 ? c.subarray(skip) : c);
        skip = 0;
      }
      return Buffer.concat(parts);
    }
    // 起点落在已丢区(或 0):如实从保留起点开始;有丢弃时带显式截断标记。
    const head = this.dropped > 0
      ? Buffer.from(`<<<kaya-verify stderr truncated: ${this.dropped} bytes dropped>>>\n`)
      : Buffer.alloc(0);
    return Buffer.concat([head, ...this.chunks]);
  }
}

// 启动失败的固定分类(纯函数:只读 stderr 文本,不重试、不重建,也不启动任何
// 东西)。端口交接窗口内被别的进程抢走时,应用侧绑定本地端口的原始报错
// 是 EADDRINUSE / "Address already in use" —— 单独成码,验收报告能直接指出
// 「端口冲突」,不会混进笼统的 build_failed / app_exited。两类同时出现时端口
// 冲突优先:依据是这两句字面量目前只来自运行时端口绑定(不是构建期输出),
// 而同一 stderr 里的 `error:` 行可能只是该冲突的次生输出。识别不到返回 null,
// 由调用方按既有退出 / 超时 fail-closed 收敛,不伪造分类。
// 2026-11-21(台账 241):冲突**来源未知**(可能是 WebDriver,也可能是网关
// 等其它本地绑定),不再强指 webdriver —— 这是当前启动窗口内的保守归因;
// 其余错误码不动,也不因此引入重试。
const PORT_CONFLICT_RE = /EADDRINUSE|Address already in use/i;
const BUILD_FAILED_RE = /^error(\[|:| )/m;

export function desktopStartupFailure(stderrText) {
  if (typeof stderrText !== "string") throw new TypeError("stderrText must be a string");
  if (PORT_CONFLICT_RE.test(stderrText)) return "startup_failed: port_conflict";
  if (BUILD_FAILED_RE.test(stderrText) || stderrText.includes("could not compile")) {
    return "startup_failed: webdriver build_failed";
  }
  return null;
}

export async function closeHttpServer(server) {
  server.closeAllConnections?.();
  await new Promise((resolve, reject) => server.close((error) => error ? reject(error) : resolve()));
}

// 仅验收 Vite 实例注入无依赖的 scope 模块;生产构建不加载。
function verifyInjectPlugin() {
  return {
    name: "kaya-verify-inject",
    transformIndexHtml(html) {
      return {
        html,
        tags: [{
          tag: "script",
          attrs: { type: "module", src: SCOPE_MODULE_ID },
          injectTo: "body-prepend",
        }],
      };
    },
  };
}

function mergeManifestPorts(profile, patch) {
  const current = readRuntimeManifest(joinManifestPath(profile));
  return {
    ...current,
    ports: { ...current.ports, ...patch },
  };
}
function joinManifestPath(profile) {
  return profile.env.KAYA_VERIFY_MANIFEST;
}

export async function activateDesktopForTest(
  parentPid,
  exec = promisify(execFile),
  { waitMs = 0, appPath = null, sleep = (ms) => new Promise((r) => setTimeout(r, ms)) } = {},
) {
  if (!Number.isInteger(parentPid) || parentPid < 1) throw new Error("verify_window_activation_failed");
  // 应用进程是 CLI 的**孙进程**(node → cargo → kaya):只查直接子进程会
  // 永远找不到 → 窗口永远没被激活 → 后台 WKWebView 不建 PTY(实测:新 tab
  // 的 sessionId 永远为空)。这里按进程树往下找。
  // 应用进程可能还没起来(cargo 还在编译/链接):有界等待它出现。
  const deadline = Date.now() + Math.max(0, waitMs);
  let appPid = null;
  for (;;) {
    // macOS 的 `ps -o comm=` 只给**命令名**(如 "kaya"),不含路径 ——
    // 按路径认进程必须用 `command=`(整条命令行,首段就是可执行路径)。
    // **必须带 -A**:不带时 ps 只列**当前会话**(终端)里的进程,而验收 run
    // 是后台进程(没有控制终端)→ 它的应用进程根本不在输出里 → 激活永远失败
    // (实测:窗口不在前台 → 新 tab 不建 PTY → 场景卡在 pane session)。
    const { stdout } = await exec("/bin/ps", ["-A", "-o", "pid=,ppid=,command="]);
    const rows = stdout
      .split("\n")
      .map((line) => line.trim())
      .filter((line) => line.length > 0)
      .map((line) => {
        const parts = line.split(/\s+/);
        return { pid: Number(parts[0]), ppid: Number(parts[1]), command: parts.slice(2).join(" ") };
      })
      .filter((row) => Number.isSafeInteger(row.pid) && Number.isSafeInteger(row.ppid));
    const children = new Map();
    for (const row of rows) {
      if (!children.has(row.ppid)) children.set(row.ppid, []);
      children.get(row.ppid).push(row.pid);
    }
    const stack = [parentPid];
    while (stack.length > 0) {
      const current = stack.pop();
      for (const child of children.get(current) ?? []) {
        const row = rows.find((candidate) => candidate.pid === child);
        // 进程树里找:appPath 已知时优先按**可执行文件路径**认(本次 run 的
        // target 目录里那个 kaya),路径对不上时按名字认 —— 进程树已经限定
        // 在 CLI 的后代里,不会误认用户自己装的同名应用。
        if (row && appPath && row.command.startsWith(appPath)) appPid = child;
        else if (row && /(^|\/)kaya(\s|$)/.test(row.command)) appPid = child;
        stack.push(child);
      }
    }
    if (appPid === null && appPath) {
      // 进程树之外(launchd 收养 / cargo exec 换父子)→ 按可执行路径找。
      // argv[0] 可能是相对路径:只认**本 profile 的 target 目录**里那个
      // 二进制(不按 "/debug/kaya" 全局匹配 —— 那会选到别的 worktree 的 app)。
      const marker = `${appPath.split("/").slice(-2).join("/")}`;
      const hit = rows.find(
        (row) => row.command.startsWith(appPath) || row.command.includes(marker),
      );
      if (hit) appPid = hit.pid;
    }
    if (appPid !== null && Number.isSafeInteger(appPid)) break;
    if (Date.now() >= deadline) throw new Error("verify_window_activation_failed");
    await sleep(500);
  }
  await exec("/usr/bin/osascript", [
    "-e",
    `tell application "System Events" to set frontmost of first process whose unix id is ${appPid} to true`,
  ]);
  return appPid;
}

export async function startDesktopRun(profile, {
  stderrSink,
  signal = null,
  runChildImpl = runChild,
  waitForWebDriverImpl = waitForWebDriver,
  spawnImpl = spawn,
} = {}) {
  if (signal?.aborted) throw (signal.reason ?? new DOMException("aborted", "AbortError"));
  const projectRoot = profile.projectRoot;
  mkdirSync(profile.env.TMPDIR, { recursive: true, mode: 0o700 });

  // 0) WebDriver 动态端口交接:先持有回环临时 listener 取得端口、注入 env,
  //    启动前释放并交给应用(短交接窗口不伪称原子分配,归属由 proxy 会话
  //    绑定 + smoke 的页面 URL 校验兜底;绝不回退共享默认端口)。
  const reservation = await reserveWebDriverPort();
  Object.assign(profile.env, webdriverEnv(reservation.port));

  // 1) Vite 只提供生产页面与无依赖 scope 模块,不再注册旧控制协议。
  const stats = { driverRequests: 0 }; // scope 模块加载信号(见 waitAppRunning)
  const httpServer = createHttpServer((req, res) => {
    if (req.url?.split("?")[0] === SCOPE_MODULE_ID) stats.driverRequests += 1;
    vite.middlewares(req, res);
  });
  const ac = new AbortController();
  let runSettled = Promise.resolve();
  let stopPromise = null;
  let proxy = null;
  let vite = null;
  let onAbort = null;

  try {
  const { createServer: createViteServer } = await import("vite");
  const { default: react } = await import("@vitejs/plugin-react");
  vite = await createViteServer({
    ...verificationViteConfig(),
    root: projectRoot,
    configFile: false,
    plugins: [react(), verifyInjectPlugin()],
    server: {
      middlewareMode: { server: httpServer },
      ws: false,
      hmr: false,
    },
  });
  await new Promise((resolve, reject) => {
    httpServer.once("error", reject);
    httpServer.listen(0, "127.0.0.1", resolve);
  });
  const address = httpServer.address();
  if (!address || typeof address === "string") throw new Error("startup_failed: vite server 无实际端口");
  if (signal?.aborted) throw (signal.reason ?? new DOMException("aborted", "AbortError"));
  const origin = `http://127.0.0.1:${address.port}`;

  if (signal) {
    onAbort = () => {
      if (!ac.signal.aborted) ac.abort(signal.reason ?? new DOMException("aborted", "AbortError"));
    };
    if (signal.aborted) onAbort();
    else signal.addEventListener("abort", onAbort, { once: true });
  }

  // 2) 运行清单回写实际 vite 端口(supervisor 已写好 install_roots 等)。
  writeRuntimeManifest(profile, mergeManifestPorts(profile, { vite: address.port }));

  // 3) 桌面 stderr 全量捕获进有界环(child-supervisor 硬编码 inherit,故经
  //    自定义 spawn 拿到 pipe;detached 进程组清理仍由 runChild owner 路径负责)。
  const ring = new StderrRing({ cap: DEFAULT_STDERR_CAP });
  const appendStderr = (chunk) => {
    ring.append(chunk);
    try { stderrSink?.(chunk); } catch { /* sink 故障不影响捕获 */ }
  };

  // 4) tauri dev(isolated-test 含 mock-auth;identifier 经 tauriOverride)。
  await reservation.release(); // 交接窗口开启;应用构建完成后才绑定
  const override = tauriOverride(profile, origin);
  const env = isolatedVerificationEnv(process.env, profile.env);
  let cliPid = null;
  const runPromise = runChildImpl(
    process.execPath,
    [
      fileURLToPath(new URL("../node_modules/@tauri-apps/cli/tauri.js", import.meta.url)),
      "dev", "--config", "src-tauri/tauri.dev.conf.json",
      "--config", JSON.stringify(override),
      "--features", "isolated-test", "--no-watch",
    ],
    {
      spawnOptions: { cwd: projectRoot, env, stdio: ["ignore", "inherit", "pipe"] },
      spawn: (command, args, spawnOptions) => {
        const child = spawnImpl(command, args, spawnOptions);
        cliPid = child.pid;
        child.stderr?.on("data", appendStderr);
        return child;
      },
      signal: ac.signal,
      graceMs: 8000,
    },
  );
  runSettled = runPromise.catch((error) => ({ error })).then((result) => {
    writeFileSync(join(profile.root, "desktop-exit.stderr.log"), ring.window(), { mode: 0o600 });
    return result;
  });
  const proxyTokenHolder = { value: null }; // startTraceProxy 回包不含 token,单独持有
  let forwarder = null;

  // 5) WebDriver /status 健康检查(切片轮询,切片间复核端口冲突 / 构建失败 /
  //    提前退出,不挂到整段超时)。成功后启动 trace proxy(另一个回环动态端口)。
  //    失败分类只走 desktopStartupFailure(单一判定);退出后再看一次 stderr,
  //    端口冲突 / 编译错误才不会被笼统的 app_exited 盖掉。
  const startupFailure = () => desktopStartupFailure(ring.window().toString("utf8"));
  const statusDeadline = Date.now() + WEBDRIVER_STATUS_TIMEOUT_MS;
  for (;;) {
    if (signal?.aborted) {
      throw (signal.reason ?? new DOMException("aborted", "AbortError"));
    }
    const failure = startupFailure();
    if (failure) {
      throw new Error(failure);
    }
    let onStatusAbort = null;
    const statusAbortPromise = signal
      ? new Promise((resolve) => {
          onStatusAbort = () => resolve("aborted");
          if (signal.aborted) resolve("aborted");
          else signal.addEventListener("abort", onStatusAbort, { once: true });
        })
      : null;
    let outcome;
    try {
      outcome = await Promise.race([
        waitForWebDriverImpl({ port: reservation.port, timeoutMs: WEBDRIVER_STATUS_SLICE_MS }).then(() => "ready", () => "pending"),
        Promise.resolve(runSettled).then(() => "exited", () => "exited"),
        ...(statusAbortPromise ? [statusAbortPromise] : []),
      ]);
    } finally {
      if (onStatusAbort && signal) signal.removeEventListener("abort", onStatusAbort);
    }
    if (outcome === "aborted" || signal?.aborted) {
      throw (signal.reason ?? new DOMException("aborted", "AbortError"));
    }
    if (outcome === "ready") break;
    if (outcome === "exited") {
      throw new Error(startupFailure() ?? "startup_failed: webdriver app_exited");
    }
    if (Date.now() > statusDeadline) {
      throw new Error("startup_failed: webdriver /status timeout");
    }
  }

  // 启动期**不做**窗口激活:实测激活之后(应用抢到前台)新 tab 的 PTY
  // 反而起不来(D1 卡住 → d1-timeout → sessionId 永远为空),未激活时同一
  // 段稳定通过 —— 激活与这个失败强相关,不做。窗口能否被 AX 置前也实测
  // 无效(dev app 的窗口在 AX 里 count=0)。
  //
  // 这里**没有**可降级的失败面:scope forwarder 与 trace proxy 都是后续
  // 证据链的前提(WebDriver 转发只走 proxy),起不来就是启动失败,不能
  // 吞掉再重试同一段(旧实现正是这么写的死路径)。
  forwarder = createScopeForwarder({ runId: profile.id });
  const proxyToken = randomBytes(18).toString("base64url");
  proxy = await startTraceProxy({
    upstreamPort: reservation.port,
    token: proxyToken,
    manifest: { run_id: profile.id, scenario_id: "init", revision: 0 },
    tracePath: join(profile.root, "evidence", profile.id, "trace.jsonl"),
    onScope: forwarder.onScope,
  });
  proxyTokenHolder.value = proxyToken;
  writeRuntimeManifest(profile, mergeManifestPorts(profile, { webdriver: reservation.port, proxy: proxy.port }));

  return {
    profile,
    origin,
    stats,
    webdriver: {
      port: reservation.port, // 嵌入式 WebDriver 回环端口(proxy 上游)
      proxyPort: proxy.port,
      proxyOrigin: proxy.origin,
      token: proxyTokenHolder.value, // 只存 supervisor 内存/受控连接文件,不进报告
      forwarder,
      proxy,
    },
    run: {
      settled: runSettled,
      async stop() {
        if (!stopPromise) {
          stopPromise = stopDesktopAfterShutdown(
            () => requestDesktopShutdown({
              profile,
              wd: { port: reservation.port, proxyPort: proxy.port, token: proxyTokenHolder.value, forwarder },
              createSession: createWdioSession,
            }),
            ac,
            runSettled,
          );
        }
        return stopPromise;
      },
    },
    stderrWindow(startOffset = 0) {
      // offset 语义锚定原始流;截断后起点落在已丢区时带标记取尽保留数据。
      return ring.window(startOffset).toString("utf8");
    },
    stderrOffset() {
      return ring.offset();
    },
    async closeVite() {
      await closeAllVerifyServers({
        closeProxy: () => proxy?.close(),
        closeVite: () => vite.close(),
        closeHttp: () => closeHttpServer(httpServer),
      });
    },
  };
  } catch (error) {
    try {
      await cleanupFailedDesktopStart({
        stopChild: () => stopDesktopAfterShutdown(() => reservation.release(), ac, runSettled),
        closeProxy: () => proxy?.close(),
        closeVite: () => vite?.close(),
        closeHttp: () => httpServer.listening ? closeHttpServer(httpServer) : undefined,
      });
    } catch {
      throw Object.assign(new Error("startup_cleanup_failed", { cause: error }), { cleanup_failed: true });
    }
    throw error;
  } finally {
    if (onAbort && signal) signal.removeEventListener("abort", onAbort);
  }
}


export async function closeAllVerifyServers({ closeProxy, closeVite, closeHttp }) {
  const errors = [];
  for (const close of [closeProxy, closeVite, closeHttp]) {
    try { await close?.(); } catch (error) { errors.push(error); }
  }
  if (errors.length === 1) throw errors[0];
  if (errors.length > 1) throw new AggregateError(errors, "vite_close_failed");
}

export async function cleanupFailedDesktopStart({ stopChild, closeProxy, closeVite, closeHttp }) {
  const errors = [];
  for (const cleanup of [stopChild, closeProxy, closeVite, closeHttp]) {
    try { await cleanup?.(); } catch (error) { errors.push(error); }
  }
  if (errors.length > 0) throw new AggregateError(errors, "startup_cleanup_failed");
}
