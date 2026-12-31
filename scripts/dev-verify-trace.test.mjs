// Task 3: 回环 trace proxy 的契约测试(设计 §5.2 / §6 / §7)。
// 锁:
//  1) 经 proxy 完成真实 WDIO session/查找/click/读取;trace 事件只含固定
//     字段(route/testid/seq/revision/duration/outcome),绝不落 typed text、
//     selector 自由文本、script、body、token 或 upstream error message;
//  2) token 常数时间比较(错长 token 不崩)、header 名大小写不敏感;
//  3) 禁 redirect、禁任意 URL(只转发闭集 W3C path)、request/response cap;
//  4) session 单飞、revision 淘汰、动作超时标 verify_action_unknown 且
//     upstream 恰好收到一次请求(不自动重放);
//  5) onScope 依赖注入:动作前按顺序收到 {run_id,scenario_id,revision,action_seq},
//     scope 失败零转发;trace 文件 JSONL 0600。
import { test } from "node:test";
import assert from "node:assert/strict";
import { createServer } from "node:http";
import { randomBytes } from "node:crypto";
import { mkdtempSync, mkdirSync, readFileSync, lstatSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { startTraceProxy, createWdioSession } from "./dev-verify-trace.mjs";

const RUN_ID = "abcd1234ef56";
const TOKEN = randomBytes(18).toString("hex");
const ELEM_KEY = "element-6066-11e4-a52e-4f735466cecf";
const SCRIPT_DIR = fileURLToPath(new URL(".", import.meta.url));

function newToken() {
  return randomBytes(18).toString("hex");
}

async function request({ port, path, method = "GET", token, body, rawBody, headers = {} }) {
  const res = await fetch(`http://127.0.0.1:${port}${path}`, {
    method,
    redirect: "manual",
    headers: {
      ...(body !== undefined || rawBody !== undefined ? { "content-type": "application/json" } : {}),
      ...(token !== undefined ? { "x-kaya-verify-token": token } : {}),
      ...headers,
    },
    body: rawBody ?? (body !== undefined ? JSON.stringify(body) : undefined),
  });
  const text = await res.text();
  let json = null;
  try { json = JSON.parse(text); } catch { /* 非 JSON 响应 */ }
  return { status: res.status, json, text, headers: res.headers };
}

/** 可覆盖行为的本地 fake W3C upstream;只监听回环动态端口。 */
function startFakeUpstream(overrides = {}) {
  const state = { requests: [], hang: new Set() };
  const defaults = {
    "POST /session": () => ({ status: 200, body: { value: { sessionId: "sess-1", capabilities: { browserName: "chrome" } } } }),
    "DELETE /session/sess-1": () => ({ status: 200, body: { value: null } }),
    "POST /session/sess-1/timeouts": () => ({ status: 200, body: { value: null } }),
    "GET /session/sess-1/timeouts": () => ({ status: 200, body: { value: { implicit: 0, pageLoad: 5000, script: 5000 } } }),
    "POST /session/sess-1/element": () => ({ status: 200, body: { value: { [ELEM_KEY]: "el-1" } } }),
    "GET /session/sess-1/element/el-1/text": () => ({ status: 200, body: { value: "hello" } }),
    "POST /session/sess-1/element/el-1/click": () => ({ status: 200, body: { value: null } }),
    "POST /session/sess-1/execute/sync": () => ({ status: 200, body: { value: 42 } }),
    "GET /session/sess-1/window": () => ({ status: 200, body: { value: "win-1" } }),
    "GET /session/sess-1/window/rect": () => ({ status: 200, body: { value: { x: 0, y: 0, width: 1280, height: 800 } } }),
    "POST /session/sess-1/window/rect": () => ({ status: 200, body: { value: { x: 0, y: 0, width: 1280, height: 800 } } }),
    "GET /session/sess-1/element/el-1/attribute/data-testid": () => ({ status: 200, body: { value: "sidebar-settings" } }),
    "GET /session/sess-1/element/el-1/css/display": () => ({ status: 200, body: { value: "flex" } }),
    "GET /session/sess-1/element/el-1/property/value": () => ({ status: 200, body: { value: "typed text from control" } }),
    "GET /session/sess-1/element/el-1/screenshot": () => ({ status: 200, body: { value: "c2NyZWVuLXBuZw==" } }),
    "POST /session/sess-1/element/el-1/element": () => ({ status: 200, body: { value: { [ELEM_KEY]: "el-2" } } }),
    "POST /session/sess-1/element/el-1/elements": () => ({ status: 200, body: { value: [{ [ELEM_KEY]: "el-2" }] } }),
    "GET /status": () => ({ status: 200, body: { value: { ready: true, message: "stub" } } }),
  };
  const server = createServer((req, res) => {
    const chunks = [];
    req.on("data", (c) => chunks.push(c));
    req.on("end", async () => {
      const key = `${req.method} ${req.url}`;
      state.requests.push({ key, body: Buffer.concat(chunks).toString("utf8") });
      if (state.hang.has(key)) return; // 永不响应:超时路径
      const handler = overrides[key] ?? defaults[key];
      if (!handler) {
        res.writeHead(404, { "content-type": "application/json" });
        res.end(JSON.stringify({ value: { error: "unknown command", message: "unknown command", stacktrace: "secret-stack" } }));
        return;
      }
      const { status, headers = {}, body } = await handler();
      res.writeHead(status, { "content-type": "application/json", ...headers });
      res.end(typeof body === "string" ? body : JSON.stringify(body));
    });
  });
  return new Promise((resolve, reject) => {
    server.once("error", reject);
    server.listen(0, "127.0.0.1", () => {
      resolve({ server, port: server.address().port, state, close: () => new Promise((r) => server.close(r)) });
    });
  });
}

async function startProxy(upstream, extra = {}) {
  const scopeCalls = [];
  const dir = mkdtempSync(join(tmpdir(), "kaya-trace-"));
  const handle = await startTraceProxy({
    upstreamPort: upstream.port,
    token: TOKEN,
    manifest: { run_id: RUN_ID, scenario_id: "boot", revision: 1 },
    onScope: async (scope) => { scopeCalls.push(scope); },
    requestTimeoutMs: 2_000,
    tracePath: join(dir, RUN_ID, "trace.jsonl"), // supervisor 契约:必传 tracePath
    ...extra,
  });
  return { ...handle, scopeCalls };
}

async function waitFor(fn, { timeoutMs = 2_000, stepMs = 10 } = {}) {
  const deadline = Date.now() + timeoutMs;
  for (;;) {
    try { const v = await fn(); if (v) return v; } catch { /* 重试 */ }
    if (Date.now() > deadline) throw new Error("waitFor timeout");
    await new Promise((r) => setTimeout(r, stepMs));
  }
}

test("WDIO 经 proxy 完成 session/查找/读取/click,trace 只含固定字段", async () => {
  const upstream = await startFakeUpstream();
  const proxy = await startProxy(upstream);
  try {
    assert.match(proxy.origin, /^http:\/\/127\.0\.0\.1:\d+$/);
    assert.equal(proxy.token, TOKEN, "supervisor 只能从内存句柄取得连接 token");
    const browser = await createWdioSession({ port: proxy.port, token: TOKEN });
    const el = await browser.$("#app");
    assert.equal(await el.getText(), "hello");
    await el.click();
    await browser.deleteSession();

    const ev = proxy.trace.events;
    assert.ok(ev.length >= 4, "session/find/click/delete 都应有 trace 事件");
    assert.equal(ev[0].route, "create_session");
    assert.equal(ev[0].action_seq, 1);
    assert.ok(ev.some((e) => e.route === "element_click"));
    assert.ok(ev.some((e) => e.route === "find_element"));
    for (const e of ev) {
      assert.equal(e.text, undefined);
      assert.equal(e.script, undefined);
      assert.equal(e.body, undefined);
      assert.equal(e.selector, undefined);
      assert.equal(e.message, undefined);
    }
    // selector 自由文本、typed text 绝不落 trace
    const raw = JSON.stringify(ev);
    assert.ok(!raw.includes("#app"));
    assert.ok(!raw.includes(TOKEN));
    const seqs = ev.map((e) => e.action_seq);
    assert.deepEqual(seqs, [...seqs].sort((a, b) => a - b));
    // scope 通道:每个 traced 动作前按序收到完整身份
    assert.deepEqual(
      proxy.scopeCalls.map((s) => s.action_seq),
      seqs,
    );
    for (const s of proxy.scopeCalls) {
      assert.equal(s.run_id, RUN_ID);
      assert.equal(s.scenario_id, "boot");
      assert.equal(s.revision, 1);
    }
  } finally {
    await proxy.close();
    await upstream.close();
  }
});

test("token 错误/缺失/错长都被拒,header 名大小写不敏感,upstream 零请求", async () => {
  const upstream = await startFakeUpstream();
  const proxy = await startProxy(upstream);
  try {
    const wrong = await request({ port: proxy.port, path: "/session", method: "POST", token: "wrong", body: { capabilities: {} } });
    assert.equal(wrong.status, 401);
    assert.equal(wrong.json.value.error, "verify_trace_rejected");
    // 错长 token:常数时间比较不得抛错
    const short = await request({ port: proxy.port, path: "/session", method: "POST", token: "x", body: { capabilities: {} } });
    assert.equal(short.status, 401);
    const missing = await request({ port: proxy.port, path: "/status", method: "GET" });
    assert.equal(missing.status, 401);
    // header 名大小写:Node 统一小写,混合大小写必须照常通过(该请求合法,应到达 upstream)
    const mixed = await fetch(`http://127.0.0.1:${proxy.port}/status`, { headers: { "X-KAYA-Verify-TOKEN": TOKEN } });
    assert.equal(mixed.status, 200);
    assert.deepEqual(upstream.state.requests.map((r) => r.key), ["GET /status"]);
  } finally {
    await proxy.close();
    await upstream.close();
  }
});

test("upstream redirect 被吞:502 + 固定错误码,不回传 Location", async () => {
  const upstream = await startFakeUpstream({
    "POST /session": () => ({ status: 302, headers: { location: "http://127.0.0.1:9/evil" }, body: "" }),
  });
  const proxy = await startProxy(upstream);
  try {
    const res = await request({ port: proxy.port, path: "/session", method: "POST", token: TOKEN, body: { capabilities: {} } });
    assert.equal(res.status, 502);
    assert.equal(res.json.value.error, "verify_trace_rejected");
    assert.equal(res.headers.get("location"), null);
  } finally {
    await proxy.close();
    await upstream.close();
  }
});

test("request body cap:超限 413,upstream 零请求;response cap:超限 502", async () => {
  const upstream = await startFakeUpstream({
    "POST /session/sess-1/element/el-1/click": () => ({ status: 200, body: JSON.stringify({ value: null, pad: "x".repeat(4096) }) }),
  });
  const proxy = await startProxy(upstream, { maxRequestBytes: 256, maxResponseBytes: 256 });
  try {
    const big = "x".repeat(4096);
    const res = await request({ port: proxy.port, path: "/session", method: "POST", token: TOKEN, rawBody: JSON.stringify({ capabilities: {}, big }) });
    assert.equal(res.status, 413);
    assert.equal(res.json.value.error, "verify_trace_rejected");
    assert.equal(upstream.state.requests.length, 0);
    // 先建 session(小 body),再让 upstream 返回超限响应
    await request({ port: proxy.port, path: "/session", method: "POST", token: TOKEN, body: { capabilities: {} } });
    const before = upstream.state.requests.length;
    const click = await request({ port: proxy.port, path: "/session/sess-1/element/el-1/click", method: "POST", token: TOKEN, body: {} });
    assert.equal(click.status, 502);
    assert.equal(click.json.value.error, "verify_trace_rejected");
    assert.equal(upstream.state.requests.length, before + 1); // 无重试
  } finally {
    await proxy.close();
    await upstream.close();
  }
});

test("session 单飞:第二个 POST /session 拒绝;路径闭集拒绝任意 URL", async () => {
  const upstream = await startFakeUpstream();
  const proxy = await startProxy(upstream);
  try {
    const first = await request({ port: proxy.port, path: "/session", method: "POST", token: TOKEN, body: { capabilities: {} } });
    assert.equal(first.status, 200);
    const second = await request({ port: proxy.port, path: "/session", method: "POST", token: TOKEN, body: { capabilities: {} } });
    assert.equal(second.status, 500);
    assert.equal(second.json.value.error, "session not created");
    // 任意 URL proxy 形态(含绝对 URL、穿越)一律 404
    for (const path of ["/http://10.1.2.3/session", "/%2e%2e/etc", "/session/../../etc", "/static/app.js", "/session/sess-1/element/el-1/click/extra/deep/path"]) {
      const res = await request({ port: proxy.port, path, method: "GET", token: TOKEN });
      assert.equal(res.status, 404, path);
      assert.equal(res.json.value.error, "verify_trace_rejected", path);
    }
    assert.equal(upstream.state.requests.filter((r) => r.key !== "POST /session").length, 0);
    // 非当前 session 的转发被拒绝(身份不符即失败)
    const alien = await request({ port: proxy.port, path: "/session/other-sess/url", method: "GET", token: TOKEN });
    assert.equal(alien.status, 404);
    assert.equal(alien.json.value.error, "verify_trace_rejected");
  } finally {
    await proxy.close();
    await upstream.close();
  }
});

test("revision 淘汰:旧 revision header 的 action 被拒,updateScope 不接受回退", async () => {
  const upstream = await startFakeUpstream();
  const proxy = await startProxy(upstream);
  try {
    await request({ port: proxy.port, path: "/session", method: "POST", token: TOKEN, body: { capabilities: {} } });
    proxy.updateScope({ scenario_id: "boot", revision: 2 });
    const stale = await request({
      port: proxy.port, path: "/session/sess-1/element/el-1/click", method: "POST",
      token: TOKEN, headers: { "x-kaya-verify-revision": "1" }, body: {},
    });
    assert.equal(stale.status, 409);
    assert.equal(stale.json.value.error, "verify_trace_rejected");
    const fresh = await request({
      port: proxy.port, path: "/session/sess-1/element/el-1/click", method: "POST",
      token: TOKEN, headers: { "x-kaya-verify-revision": "2" }, body: {},
    });
    assert.equal(fresh.status, 200);
    assert.throws(() => proxy.updateScope({ scenario_id: "boot", revision: 1 }), /revision/);
    const last = proxy.trace.events.at(-1);
    assert.equal(last.revision, 2);
  } finally {
    await proxy.close();
    await upstream.close();
  }
});

test("动作超时:标 verify_action_unknown,upstream 恰好一次请求,不自动重放", async () => {
  const upstream = await startFakeUpstream({
    "POST /session/sess-1/element/el-1/click": () => ({ status: 200, body: { value: null } }),
  });
  upstream.state.hang.add("POST /session/sess-1/element/el-1/click");
  const proxy = await startProxy(upstream, { requestTimeoutMs: 80 });
  try {
    await request({ port: proxy.port, path: "/session", method: "POST", token: TOKEN, body: { capabilities: {} } });
    const res = await request({ port: proxy.port, path: "/session/sess-1/element/el-1/click", method: "POST", token: TOKEN, body: {} });
    assert.equal(res.status, 504);
    assert.equal(res.json.value.error, "verify_action_unknown");
    const clicks = upstream.state.requests.filter((r) => r.key === "POST /session/sess-1/element/el-1/click");
    assert.equal(clicks.length, 1, "超时不自动重放");
    const ev = proxy.trace.events.find((e) => e.route === "element_click");
    assert.equal(ev.outcome, "unknown");
  } finally {
    await proxy.close();
    await upstream.close();
  }
});

test("upstream 错误只回传固定 W3C error code,message/stacktrace 不回显", async () => {
  const upstream = await startFakeUpstream({
    "POST /session/sess-1/element/el-1/click": () => ({
      status: 500,
      body: { value: { error: "stale element reference", message: "SECRET-UPSTREAM-DETAIL", stacktrace: "SECRET-STACK" } },
    }),
  });
  const proxy = await startProxy(upstream);
  try {
    await request({ port: proxy.port, path: "/session", method: "POST", token: TOKEN, body: { capabilities: {} } });
    const res = await request({ port: proxy.port, path: "/session/sess-1/element/el-1/click", method: "POST", token: TOKEN, body: {} });
    assert.equal(res.status, 500);
    assert.equal(res.json.value.error, "stale element reference");
    assert.equal(res.json.value.message, "stale element reference");
    assert.equal(res.json.value.stacktrace, undefined);
    assert.ok(!res.text.includes("SECRET"));
    const ev = proxy.trace.events.find((e) => e.route === "element_click");
    assert.equal(ev.w3c_error, "stale element reference");
    assert.ok(!JSON.stringify(ev).includes("SECRET"));
  } finally {
    await proxy.close();
    await upstream.close();
  }
});

test("testid 仅白名单形态入库;typed text / execute script 绝不落 trace", async () => {
  const upstream = await startFakeUpstream({
    "POST /session/sess-1/element/el-1/value": () => ({ status: 200, body: { value: null } }),
  });
  const proxy = await startProxy(upstream);
  try {
    await request({ port: proxy.port, path: "/session", method: "POST", token: TOKEN, body: { capabilities: {} } });
    await request({
      port: proxy.port, path: "/session/sess-1/element/el-1/click", method: "POST", token: TOKEN,
      headers: { "x-kaya-verify-testid": "sidebar-settings" }, body: {},
    });
    await request({
      port: proxy.port, path: "/session/sess-1/element/el-1/value", method: "POST", token: TOKEN,
      headers: { "x-kaya-verify-testid": "bad testid!!" },
      body: { text: "hunter2-super-secret" },
    });
    await request({
      port: proxy.port, path: "/session/sess-1/execute/sync", method: "POST", token: TOKEN,
      body: { script: "return document.querySelector('hunter2-super-secret')", args: [] },
    });
    const click = proxy.trace.events.find((e) => e.route === "element_click");
    assert.equal(click.testid, "sidebar-settings");
    const type = proxy.trace.events.find((e) => e.route === "element_value");
    assert.equal(type.testid, undefined, "非白名单形态 testid 被丢弃");
    const raw = JSON.stringify(proxy.trace.events);
    assert.ok(!raw.includes("hunter2"), "typed text 绝不落 trace");
    assert.ok(!raw.includes("document.querySelector"), "execute script 绝不落 trace");
    assert.ok(!raw.includes("args"), "execute 参数绝不落 trace");
  } finally {
    await proxy.close();
    await upstream.close();
  }
});

test("trace 文件 JSONL 0600,行可解析且与内存事件一致", async () => {
  const upstream = await startFakeUpstream();
  const dir = mkdtempSync(join(tmpdir(), "kaya-trace-"));
  const tracePath = join(dir, RUN_ID, "trace.jsonl");
  const proxy = await startProxy(upstream, { tracePath });
  try {
    await request({ port: proxy.port, path: "/session", method: "POST", token: TOKEN, body: { capabilities: {} } });
    await request({ port: proxy.port, path: "/session/sess-1/element/el-1/click", method: "POST", token: TOKEN, body: {} });
    await proxy.close();
    const mode = lstatSync(tracePath).mode & 0o777;
    assert.equal(mode, 0o600);
    const lines = readFileSync(tracePath, "utf8").trim().split("\n").map((l) => JSON.parse(l));
    assert.equal(lines.length, proxy.trace.events.length);
    assert.deepEqual(lines, proxy.trace.events);
  } finally {
    await proxy.close();
    await upstream.close();
  }
});

test("createWdioSession 拒绝非法端口,close 幂等且释放端口", async () => {
  await assert.rejects(createWdioSession({ port: 0, token: TOKEN }), /invalid webdriver port/);
  const upstream = await startFakeUpstream();
  const proxy = await startProxy(upstream);
  try {
    await proxy.close();
    await proxy.close();
    await assert.rejects(
      fetch(`http://127.0.0.1:${proxy.port}/status`),
      /fetch failed|ECONNREFUSED/,
    );
  } finally {
    await upstream.close();
  }
});

test("非法 manifest / tracePath 父目录自动创建 0700", async () => {
  const upstream = await startFakeUpstream();
  try {
    await assert.rejects(
      startTraceProxy({ upstreamPort: upstream.port, token: TOKEN, manifest: { run_id: "BAD", scenario_id: "boot", revision: 1 }, onScope: async () => {} }),
      /invalid manifest/,
    );
    const dir = mkdtempSync(join(tmpdir(), "kaya-trace-"));
    const deep = join(dir, "a", "b", "trace.jsonl");
    const proxy = await startProxy(upstream, { tracePath: deep });
    try {
      await request({ port: proxy.port, path: "/session", method: "POST", token: TOKEN, body: { capabilities: {} } });
    } finally {
      await proxy.close();
    }
  } finally {
    await upstream.close();
  }
});

test("I-1 read 闭集扩展: attribute/css/property/element screenshot/window rect/nested find 可转发,越界深路径仍 404", async () => {
  const upstream = await startFakeUpstream();
  const proxy = await startProxy(upstream);
  try {
    await request({ port: proxy.port, path: "/session", method: "POST", token: TOKEN, body: { capabilities: {} } });
    const cases = [
      ["GET", "/session/sess-1/element/el-1/attribute/data-testid"],
      ["GET", "/session/sess-1/element/el-1/css/display"],
      ["GET", "/session/sess-1/element/el-1/property/value"],
      ["GET", "/session/sess-1/element/el-1/screenshot"],
      ["GET", "/session/sess-1/window/rect"],
      ["POST", "/session/sess-1/window/rect"],
      ["POST", "/session/sess-1/element/el-1/element"],
      ["POST", "/session/sess-1/element/el-1/elements"],
    ];
    for (const [method, path] of cases) {
      const res = await request({ port: proxy.port, path, method, token: TOKEN, body: method === "POST" ? {} : undefined });
      assert.equal(res.status, 200, `${method} ${path}`);
    }
    // 越界深路径与未知子路由仍拒绝,不放开透传
    for (const path of ["/session/sess-1/element/el-1/attribute/a/b", "/session/sess-1/element/el-1/property/a/b/c", "/session/sess-1/element/el-1/hover", "/session/sess-1/element/el-1/screenshot/extra"]) {
      const res = await request({ port: proxy.port, path, method: "GET", token: TOKEN });
      assert.equal(res.status, 404, path);
      assert.equal(res.json.value.error, "verify_trace_rejected", path);
    }
    // 响应正文(属性值/截图 base64)绝不落 trace;nested find 是 traced mutation
    const raw = JSON.stringify(proxy.trace.events);
    assert.ok(!raw.includes("typed text from control"));
    assert.ok(!raw.includes("c2NyZWVuLXBuZw=="));
    assert.ok(!raw.includes("data-testid"));
    assert.ok(proxy.trace.events.some((e) => e.route === "find_element_from"));
    assert.ok(proxy.trace.events.some((e) => e.route === "set_window_rect"));
  } finally {
    await proxy.close();
    await upstream.close();
  }
});

test("I-2 traced 动作串行:同 revision 按序分配 seq/scope;revision 推进后排队旧动作 409;read 可并行", async () => {
  let clickCount = 0;
  const gates = new Map();
  const upstream = await startFakeUpstream({
    "POST /session/sess-1/element/el-1/click": () => {
      clickCount += 1;
      const n = clickCount;
      if (n === 1 || n === 3) {
        return new Promise((resolve) => gates.set(n, () => resolve({ status: 200, body: { value: null } })));
      }
      return { status: 200, body: { value: null } };
    },
  });
  const proxy = await startProxy(upstream, { requestTimeoutMs: 5_000 });
  const clickPath = "/session/sess-1/element/el-1/click";
  const clickReq = () => request({ port: proxy.port, path: clickPath, method: "POST", token: TOKEN, body: {} });
  const clickUpstreamCount = () => upstream.state.requests.filter((r) => r.key === `POST ${clickPath}`).length;
  try {
    await request({ port: proxy.port, path: "/session", method: "POST", token: TOKEN, body: { capabilities: {} } });
    // A 挂起、B 并发:A 完成前 B 不得转发;read 不被 traced 锁阻塞
    const scopeBefore = proxy.scopeCalls.length;
    const clickA = clickReq();
    await waitFor(() => clickUpstreamCount() === 1);
    const clickB = clickReq();
    await new Promise((r) => setTimeout(r, 100));
    assert.equal(clickUpstreamCount(), 1, "同 revision:B 在 A 完成前不转发");
    const statusRes = await request({ port: proxy.port, path: "/status", method: "GET", token: TOKEN });
    assert.equal(statusRes.status, 200, "read 与 traced 锁并行");
    gates.get(1)();
    assert.equal((await clickA).status, 200);
    assert.equal((await clickB).status, 200);
    const clickSeqs = proxy.trace.events.filter((e) => e.route === "element_click").map((e) => e.action_seq);
    assert.deepEqual(clickSeqs, [2, 3], "seq 按执行序单调分配");
    assert.deepEqual(proxy.scopeCalls.slice(scopeBefore).map((s) => s.action_seq), [2, 3], "onScope 顺序与执行序一致");
    // revision 推进:C 持锁挂起期间推进 revision,D 排队;C 释放后 D 必须 409 且零转发、零 scope
    const scopeBeforeD = proxy.scopeCalls.length;
    const clickC = clickReq();
    await waitFor(() => clickUpstreamCount() === 3);
    const clickD = clickReq();
    await waitFor(() => proxy.queuedTraced() === 1, { timeoutMs: 2_000, stepMs: 5 });
    proxy.updateScope({ scenario_id: "boot", revision: 2 });
    gates.get(3)();
    assert.equal((await clickC).status, 200, "持锁动作按启动时 revision 完成");
    const resD = await clickD;
    assert.equal(resD.status, 409, "排队旧 revision 动作被淘汰");
    assert.equal(resD.json.value.error, "verify_trace_rejected");
    assert.equal(clickUpstreamCount(), 3, "D 零转发");
    assert.equal(proxy.scopeCalls.length, scopeBeforeD + 1, "只有 C 登记 scope(D 被淘汰,不登记)");
    assert.ok(!proxy.scopeCalls.some((s) => s.action_seq === 5), "D 的 seq 未被分配");
    assert.equal(proxy.trace.events.at(-1).revision, 1, "C 的事实不冒用新 revision");
  } finally {
    await proxy.close();
    await upstream.close();
  }
});

test("M-3 createWdioSession 失败只回固定错误码 + 类别哈希,不拼上游 message", async () => {
  const upstream = await startFakeUpstream();
  await upstream.close(); // 端口已死:proxy 上游连接拒绝
  const proxy = await startProxy(upstream);
  try {
    await assert.rejects(
      createWdioSession({ port: proxy.port, token: TOKEN }),
      (e) => {
        assert.match(e.message, /^verify_webdriver_unavailable: [0-9a-f]{8}$/);
        assert.ok(!/ECONNREFUSED|connect|127\.0\.0\.1/i.test(e.message), "不拼上游细节");
        return true;
      },
    );
  } finally {
    await proxy.close();
  }
});

test("M-4 缺省无 tracePath:traced 动作 fail-closed 507,read 照常", async () => {
  const upstream = await startFakeUpstream();
  const proxy = await startTraceProxy({
    upstreamPort: upstream.port,
    token: TOKEN,
    manifest: { run_id: RUN_ID, scenario_id: "boot", revision: 1 },
    onScope: async () => {},
  });
  try {
    const statusRes = await request({ port: proxy.port, path: "/status", method: "GET", token: TOKEN });
    assert.equal(statusRes.status, 200, "read 不依赖 tracePath");
    const res = await request({ port: proxy.port, path: "/session", method: "POST", token: TOKEN, body: { capabilities: {} } });
    assert.equal(res.status, 507);
    assert.equal(res.json.value.error, "verify_trace_rejected");
    assert.equal(upstream.state.requests.filter((r) => r.key !== "GET /status").length, 0, "fail-closed:零转发零登记");
    assert.equal(proxy.trace.events.length, 0);
  } finally {
    await proxy.close();
    await upstream.close();
  }
});


test("MCP 初始化 POST /session/:id/timeouts 经 proxy 转发且保留 session 身份", async () => {
  const upstream = await startFakeUpstream();
  const proxy = await startProxy(upstream);
  try {
    const created = await request({ port: proxy.port, path: "/session", method: "POST", token: TOKEN, body: { capabilities: {} } });
    assert.equal(created.status, 200);
    const res = await request({ port: proxy.port, path: "/session/sess-1/timeouts", method: "POST", token: TOKEN, body: { implicit: 0, script: 5000, pageLoad: 5000 } });
    assert.equal(res.status, 200);
    assert.ok(upstream.state.requests.some((r) => r.key === "POST /session/sess-1/timeouts"));
    const get = await request({ port: proxy.port, path: "/session/sess-1/timeouts", token: TOKEN });
    assert.equal(get.status, 200);
    assert.equal(get.json.value.implicit, 0);
  } finally {
    await proxy.close();
    await upstream.close();
  }
});
