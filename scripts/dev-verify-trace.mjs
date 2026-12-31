// Task 3(设计 §5.2 / §6 / §7):回环 trace proxy 与 WDIO driver。
//
// proxy 是 WDIO 与 MCP 共用的唯一 W3C 转发面:只监听回环动态端口,只转发
// 当前 upstream(127.0.0.1:<upstreamPort>)的闭集 W3C path —— 结构上不可
// 能把任意 URL / 其他主机变成代理目标。token 由调用方(supervisor)随机
// 生成并以 sha256 + timingSafeEqual 常数时间比较;禁 redirect、请求/响应
// 有界;每连接单 session;revision 固定 scenario 淘汰旧请求;动作超时标
// verify_action_unknown 且不自动重放。
//
// trace 事件只含固定字段(route/testid/seq/revision/duration/outcome/字节
// 计数),绝不落 typed text、selector 自由文本、execute script、body、
// token 或 upstream error message(W3C 错误只回传固定 error code)。
// onScope 是 Task 2 Rust scope 通道的依赖注入:动作前按序收到
// {run_id, scenario_id, revision, action_seq},本模块不自行实现 Rust scope。
import { createServer } from "node:http";
import { createHash, timingSafeEqual } from "node:crypto";
import { appendFileSync, mkdirSync } from "node:fs";
import { dirname } from "node:path";
import { remote } from "webdriverio";
import { isScopeFailureCode } from "./dev-verify-scope.mjs";

const RUN_ID_RE = /^[a-z0-9]{12}$/;
const SCENARIO_ID_RE = /^[a-z0-9][a-z0-9_-]{0,63}$/;
const TESTID_RE = /^[a-z0-9][a-z0-9_-]{0,63}$/;
const REVISION_HEADER_RE = /^\d+$/;
const W3C_ERROR_RE = /^[a-z][a-z0-9 _-]{0,63}$/;

const DEFAULT_REQUEST_TIMEOUT_MS = 30_000;
const DEFAULT_MAX_REQUEST_BYTES = 1024 * 1024;
const DEFAULT_MAX_RESPONSE_BYTES = 4 * 1024 * 1024;
const DEFAULT_MAX_TRACE_BYTES = 16 * 1024 * 1024;
const DEFAULT_MAX_EVENTS = 4096;

function assertValidPort(port) {
  if (!Number.isInteger(port) || port < 1 || port > 65535) {
    throw new TypeError(`invalid webdriver port: ${JSON.stringify(port)}`);
  }
}

function w3cSend(res, status, error) {
  const body = JSON.stringify({ value: { error, message: error } });
  try {
    res.writeHead(status, { "content-type": "application/json" });
    res.end(body);
  } catch { /* 连接已被对端销毁 */ }
}

/** 常数时间 token 比较:先 sha256 定长摘要,错长输入不抛错。 */
function tokenEqual(provided, expected) {
  const a = createHash("sha256").update(typeof provided === "string" ? provided : "").digest();
  const b = createHash("sha256").update(expected).digest();
  return timingSafeEqual(a, b);
}

async function readBody(stream, cap) {
  const chunks = [];
  let size = 0;
  for await (const chunk of stream) {
    size += chunk.length;
    if (size > cap) {
      const e = new Error("verify_trace_rejected: body over budget");
      e.code = "verify_trace_rejected";
      throw e;
    }
    chunks.push(chunk);
  }
  return Buffer.concat(chunks);
}

// —— 闭集 W3C 路由分类。返回 null 的路径一律 404 verify_trace_rejected,
//    不存在「未知路径透传」。kind: session / mutation / execute 会分配
//    action_seq 并登记 scope;read 只转发不追踪。
const ELEMENT_POSTS = new Map([
  ["click", "element_click"],
  ["clear", "element_clear"],
  ["value", "element_value"],
  ["submit", "element_submit"],
]);
const ELEMENT_GETS = new Set(["text", "name", "rect", "displayed", "enabled", "selected"]);
const SESSION_GETS = new Map([
  ["/url", "get_url"],
  ["/title", "get_title"],
  ["/window", "get_window"],
  ["/window/handles", "get_window_handles"],
  ["/window/size", "get_window_size"],
  ["/window/rect", "get_window_rect"],
  ["/timeouts", "get_timeouts"],
  ["/screenshot", "screenshot"],
  ["/alert/text", "get_alert_text"],
]);
const SESSION_POSTS = new Map([
  ["/back", "navigate_back"],
  ["/forward", "navigate_forward"],
  ["/refresh", "navigate_refresh"],
  ["/timeouts", "set_timeouts"],
  ["/url", "set_url"],
  ["/window/maximize", "window_maximize"],
  ["/window/minimize", "window_minimize"],
  ["/window/size", "set_window_size"],
  ["/window/rect", "set_window_rect"],
  ["/frame", "switch_frame"],
  ["/actions", "actions"],
  ["/accept_alert", "accept_alert"],
  ["/dismiss_alert", "dismiss_alert"],
]);
const SESSION_DELETES = new Map([
  ["/window", "close_window"],
  ["/actions", "release_actions"],
]);

export function classifyRoute(method, pathname) {
  if (method === "GET" && pathname === "/status") return { kind: "read", action: "status", sid: null, traced: false };
  if (pathname === "/session") {
    if (method === "POST") return { kind: "session", action: "create_session", sid: null };
    return null;
  }
  const m = /^\/session\/([A-Za-z0-9-]+)(\/.*)?$/.exec(pathname);
  if (!m) return null;
  const sid = m[1];
  const sub = m[2] ?? "";
  if (sub === "") {
    if (method === "DELETE") return { kind: "session", action: "delete_session", sid };
    return null;
  }
  if (method === "POST" && sub === "/element") return { kind: "mutation", action: "find_element", sid };
  if (method === "POST" && (sub === "/execute/sync" || sub === "/execute/async")) {
    return { kind: "execute", action: "execute_script", sid };
  }
  if (method === "POST" && sub === "/elements") return { kind: "read", action: "find_elements", sid, traced: false };
  const em = /^\/element\/[A-Za-z0-9-]+(\/.*)?$/.exec(sub);
  if (em) {
    const rest = em[1] ?? "";
    // 嵌套查找(定向 UI 证据的容器内定位)
    if (method === "POST" && (rest === "/element" || rest === "/elements")) {
      return { kind: "mutation", action: rest === "/element" ? "find_element_from" : "find_elements_from", sid };
    }
    // 元素级截图(read;正文只回给本机调用方,绝不落 trace)
    if (method === "GET" && rest === "/screenshot") return { kind: "read", action: "element_screenshot", sid, traced: false };
    // attribute/css/property/:name 三段形态(name 白名单字符,非任意路径)
    const named = /^\/(attribute|css|property)\/([A-Za-z0-9_-]{1,64})$/.exec(rest);
    if (method === "GET" && named) return { kind: "read", action: `element_get_${named[1]}`, sid, traced: false };
    const word = /^\/([a-z_]+)$/.exec(rest);
    if (word) {
      const verb = word[1];
      if (method === "POST" && ELEMENT_POSTS.has(verb)) return { kind: "mutation", action: ELEMENT_POSTS.get(verb), sid };
      if (method === "GET" && ELEMENT_GETS.has(verb)) return { kind: "read", action: `element_get_${verb}`, sid, traced: false };
    }
    return null;
  }
  if (method === "GET" && SESSION_GETS.has(sub)) return { kind: "read", action: SESSION_GETS.get(sub), sid, traced: false };
  if (method === "POST" && SESSION_POSTS.has(sub)) return { kind: "mutation", action: SESSION_POSTS.get(sub), sid };
  if (method === "DELETE" && SESSION_DELETES.has(sub)) return { kind: "mutation", action: SESSION_DELETES.get(sub), sid };
  return null;
}

/**
 * 启动回环 trace proxy。
 * @returns {Promise<{origin, port, close, trace, updateScope}>}
 */
export async function startTraceProxy({
  upstreamPort,
  token,
  manifest,
  onScope,
  requestTimeoutMs = DEFAULT_REQUEST_TIMEOUT_MS,
  maxRequestBytes = DEFAULT_MAX_REQUEST_BYTES,
  maxResponseBytes = DEFAULT_MAX_RESPONSE_BYTES,
  tracePath = null,
  maxTraceBytes = DEFAULT_MAX_TRACE_BYTES,
  maxEvents = DEFAULT_MAX_EVENTS,
  fetchImpl = fetch,
} = {}) {
  assertValidPort(upstreamPort);
  if (typeof token !== "string" || token.length === 0) throw new TypeError("invalid token");
  if (typeof onScope !== "function") throw new TypeError("invalid onScope");
  if (typeof manifest?.run_id !== "string" || !RUN_ID_RE.test(manifest.run_id)) throw new TypeError("invalid manifest.run_id");
  if (typeof manifest?.scenario_id !== "string" || !SCENARIO_ID_RE.test(manifest.scenario_id)) throw new TypeError("invalid manifest.scenario_id");
  if (!Number.isInteger(manifest?.revision) || manifest.revision < 0) throw new TypeError("invalid manifest.revision");
  if (tracePath !== null && typeof tracePath !== "string") throw new TypeError("invalid tracePath");
  if (typeof fetchImpl !== "function") throw new TypeError("invalid fetchImpl");

  let { run_id, scenario_id, revision } = manifest;
  let sessionId = null;
  let seq = 0;
  let exhausted = false;
  const pendingControllers = new Set();

  const trace = { events: [], path: tracePath, stats: { written: 0, bytes: 0 } };
  if (tracePath) mkdirSync(dirname(tracePath), { recursive: true, mode: 0o700 });

  const record = (event) => {
    if (trace.events.length >= maxEvents) trace.events.shift(); // 有界内存:丢弃最旧
    trace.events.push(event);
    if (tracePath) {
      const line = JSON.stringify(event);
      appendFileSync(tracePath, `${line}\n`, { mode: 0o600 }); // JSONL 0600
      trace.stats.written += 1;
      trace.stats.bytes += Buffer.byteLength(line) + 1;
      if (trace.stats.bytes > maxTraceBytes) exhausted = true; // 后续 traced 动作 fail-closed
    }
  };

  const finishAction = (ctx, outcome, extra = {}) => {
    ctx.event.duration_ms = Math.max(0, Date.now() - ctx.started);
    ctx.event.outcome = outcome;
    if (extra.w3c_error) ctx.event.w3c_error = extra.w3c_error;
    if (extra.bytes_in !== undefined) ctx.event.bytes_in = extra.bytes_in;
    if (extra.bytes_out !== undefined) ctx.event.bytes_out = extra.bytes_out;
    record(ctx.event);
  };

  const server = createServer((req, res) => {
    handle(req, res).catch((err) => {
      const msg = String(err?.message ?? err);
      w3cSend(res, Number.isInteger(err?.status) ? err.status : 500, msg.startsWith("verify_") ? msg.split(":")[0] : "verify_trace_rejected");
    });
  });

  // traced(session/mutation/execute)互斥链:按到达序串行执行,revision 快照、
  // action_seq 分配与 onScope 登记都在锁内按同一顺序发生;read 不进锁,
  // 与 traced 并行。链上 rejection 不外溢到后续动作。
  let tracedChain = Promise.resolve();
  let pendingTraced = 0; // 在 traced 锁内等待的动作数(supervisor 背压可见)
  const enqueueTraced = (fn) => {
    const run = tracedChain.then(fn, fn);
    tracedChain = run.then(() => undefined, () => undefined);
    return run;
  };

  async function handle(req, res) {
    if (!tokenEqual(req.headers["x-kaya-verify-token"], token)) return w3cSend(res, 401, "verify_trace_rejected");
    let url;
    try { url = new URL(req.url, "http://127.0.0.1"); } catch { return w3cSend(res, 404, "verify_trace_rejected"); }
    const route = classifyRoute(req.method, url.pathname);
    if (!route) return w3cSend(res, 404, "verify_trace_rejected");
    // revision 淘汰:显式携带旧 revision 的 action 一律拒绝(409)。
    const revHeader = req.headers["x-kaya-verify-revision"];
    if (revHeader !== undefined && (!REVISION_HEADER_RE.test(revHeader) || Number(revHeader) !== revision)) {
      return w3cSend(res, 409, "verify_trace_rejected");
    }
    // 会话身份绑定:非当前 session 的转发拒绝(对端身份不符即失败)。
    if (route.sid !== null && route.sid !== sessionId) return w3cSend(res, 404, "verify_trace_rejected");
    if (route.action === "create_session" && sessionId !== null) return w3cSend(res, 500, "session not created");

    let body = Buffer.alloc(0);
    if (req.method === "POST" || req.method === "PUT") {
      try { body = await readBody(req, maxRequestBytes); } catch { return w3cSend(res, 413, "verify_trace_rejected"); }
    }

    // testid 仅白名单形态入库;自由文本/控制字符直接丢弃。
    const rawTestid = req.headers["x-kaya-verify-testid"];
    const testid = typeof rawTestid === "string" && TESTID_RE.test(rawTestid) ? rawTestid : undefined;

    if (route.traced !== false) {
      // 到达时刻快照 revision(必须在入队前取值);锁内复验,推进后排队的旧动作 409 淘汰。
      const revisionAtArrival = revision;
      pendingTraced += 1;
      return enqueueTraced(() => {
        pendingTraced -= 1;
        return runTraced(route, req, res, body, testid, url.pathname, revisionAtArrival);
      });
    }
    return dispatchUpstream(req, res, route, body, url.pathname, null);
  }

  // traced 动作(session/mutation/execute):缺 tracePath 或预算耗尽 fail-closed;
  // 分配单调 action_seq 并先登记 scope;scope 失败零转发。
  async function runTraced(route, req, res, body, testid, pathname, revisionAtArrival) {
    if (!tracePath || exhausted) return w3cSend(res, 507, "verify_trace_rejected");
    if (revision !== revisionAtArrival) return w3cSend(res, 409, "verify_trace_rejected");
    const actionSeq = ++seq;
    let scopeError = null;
    try {
      await onScope({ run_id, scenario_id, revision, action_seq: actionSeq });
    } catch (error) {
      scopeError = isScopeFailureCode(error?.scopeFailure) ? error.scopeFailure : "scope_unknown_failure";
    }
    const event = {
      action_seq: actionSeq, run_id, scenario_id, revision,
      route: route.action, started_ms: Date.now(), duration_ms: 0, outcome: "ok",
    };
    if (testid) event.testid = testid;
    const ctx = { event, started: event.started_ms };
    if (scopeError) {
      event.outcome = "error";
      event.w3c_error = "verify_trace_rejected";
      event.scope_error = scopeError;
      record(event);
      return w3cSend(res, 500, "verify_trace_rejected");
    }
    return dispatchUpstream(req, res, route, body, pathname, ctx);
  }

  async function dispatchUpstream(req, res, route, body, pathname, ctx) {
    // 只构造 127.0.0.1:<upstreamPort> + 闭集 path 的目标 URL;redirect manual。
    const controller = new AbortController();
    pendingControllers.add(controller);
    const timer = setTimeout(() => controller.abort(), requestTimeoutMs);
    let upstreamRes;
    try {
      upstreamRes = await fetchImpl(`http://127.0.0.1:${upstreamPort}${pathname}`, {
        method: req.method,
        headers: body.length > 0 ? { "content-type": req.headers["content-type"] ?? "application/json" } : {},
        body: body.length > 0 ? body : undefined,
        redirect: "manual",
        signal: controller.signal,
      });
    } catch {
      const timedOut = controller.signal.aborted;
      if (ctx) finishAction(ctx, "unknown", { w3c_error: timedOut ? "verify_action_unknown" : "verify_webdriver_unavailable", bytes_in: body.length });
      // 动作超时可能已执行:标 verify_action_unknown,绝不自动重放;GET 读超时按拒绝处理。
      return w3cSend(res, 504, timedOut ? (req.method === "GET" ? "verify_trace_rejected" : "verify_action_unknown") : "verify_webdriver_unavailable");
    } finally {
      clearTimeout(timer);
      pendingControllers.delete(controller);
    }

    if (upstreamRes.status >= 300 && upstreamRes.status < 400) {
      // 禁 redirect:不回传 Location,不把客户端带去别处。
      upstreamRes.body?.cancel?.().catch(() => {});
      if (ctx) finishAction(ctx, "error", { w3c_error: "verify_trace_rejected", bytes_in: body.length });
      return w3cSend(res, 502, "verify_trace_rejected");
    }

    let resBody;
    try { resBody = await readBody(upstreamRes.body ?? upstreamRes, maxResponseBytes); } catch {
      if (ctx) finishAction(ctx, "error", { w3c_error: "verify_trace_rejected", bytes_in: body.length });
      return w3cSend(res, 502, "verify_trace_rejected");
    }

    if (upstreamRes.status < 300) {
      if (ctx) finishAction(ctx, "ok", { bytes_in: body.length, bytes_out: resBody.length });
      if (route.action === "create_session") {
        try { sessionId = JSON.parse(resBody.toString("utf8"))?.value?.sessionId ?? null; } catch { sessionId = null; }
      }
      if (route.action === "delete_session") sessionId = null;
      res.writeHead(upstreamRes.status, { "content-type": upstreamRes.headers.get("content-type") ?? "application/json" });
      res.end(resBody);
      return;
    }

    // 上游错误只回传固定 W3C error code;message/stacktrace 不回显。
    let parsed = null;
    try { parsed = JSON.parse(resBody.toString("utf8")); } catch { /* 非 JSON 错误 */ }
    const upstreamError = parsed?.value?.error;
    if (typeof upstreamError === "string" && W3C_ERROR_RE.test(upstreamError)) {
      if (ctx) finishAction(ctx, "error", { w3c_error: upstreamError, bytes_in: body.length, bytes_out: resBody.length });
      return w3cSend(res, upstreamRes.status, upstreamError);
    }
    if (ctx) finishAction(ctx, "error", { w3c_error: "verify_webdriver_unavailable", bytes_in: body.length, bytes_out: resBody.length });
    return w3cSend(res, 502, "verify_webdriver_unavailable");
  }

  await new Promise((resolve, reject) => {
    server.once("error", reject);
    server.listen(0, "127.0.0.1", resolve);
  });
  const address = server.address();
  if (!address || typeof address === "string") {
    server.close();
    throw new Error("startup_failed: trace proxy 无实际端口");
  }

  let closed = false;
  const close = async () => {
    if (closed) return; // 幂等
    closed = true;
    for (const c of pendingControllers) c.abort(); // 在途上游请求随关闭销毁
    server.closeAllConnections?.();
    await new Promise((resolve) => server.close(resolve));
  };

  /** 固定 scenario revision 推进;回退拒绝。 */
  const updateScope = ({ scenario_id: nextScenario, revision: nextRevision }) => {
    if (typeof nextScenario !== "string" || !SCENARIO_ID_RE.test(nextScenario)) throw new TypeError("invalid scenario_id");
    if (!Number.isInteger(nextRevision) || nextRevision < revision) throw new TypeError("invalid revision: must not decrease");
    scenario_id = nextScenario;
    revision = nextRevision;
  };

  return {
    origin: `http://127.0.0.1:${address.port}`,
    port: address.port,
    token,
    close,
    trace,
    updateScope,
    /** 在 traced 锁内等待的动作数(MCP/supervisor 背压可见)。 */
    queuedTraced: () => pendingTraced,
  };
}

/**
 * 经 proxy 建 WDIO session(不启动应用;应用由 supervisor 经
 * TAURI_WEBDRIVER_PORT 交接端口后启动,proxy 只做转发与追踪)。
 * 失败只回固定错误码 + 类别哈希(sha256 前 8 位),不拼上游 message ——
 * 上游细节不进 supervisor stderr / MCP 输出面。
 */
export async function createWdioSession({ port, token, wdioOptions = {} }) {
  assertValidPort(port);
  if (typeof token !== "string" || token.length === 0) throw new TypeError("invalid token");
  if (typeof wdioOptions !== "object" || wdioOptions === null || Array.isArray(wdioOptions)) throw new TypeError("invalid wdioOptions");
  try {
    return await remote({
      hostname: "127.0.0.1",
      port,
      protocol: "http",
      path: "/",
      connectionRetryCount: 0,
      headers: { "x-kaya-verify-token": token },
      capabilities: { browserName: "chrome" },
      logLevel: "silent",
      ...wdioOptions,
    });
  } catch (err) {
    const digest = createHash("sha256").update(String(err?.message ?? err)).digest("hex").slice(0, 8);
    throw new Error(`verify_webdriver_unavailable: ${digest}`);
  }
}
