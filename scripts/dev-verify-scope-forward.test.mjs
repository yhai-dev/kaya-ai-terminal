// Task 4 集成:scope handoff(proxy onScope → 页面 recordVerifyAction)与
// app_log 镜像的确定性契约测试。全部 fixtures 在 tempdir,不触碰真实
// HOME / Keychain / 正式版。
import { test } from "node:test";
import assert from "node:assert/strict";
import { createServer } from "node:http";
import { mkdtempSync, mkdirSync, readFileSync, statSync, symlinkSync, writeFileSync, existsSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { once } from "node:events";
import { createScopeForwarder, rawExecuteAsync, validateScope, SCOPE_PAGE_GLOBAL } from "./dev-verify-scope.mjs";
import { startTraceProxy } from "./dev-verify-trace.mjs";
import { mirrorAppLog } from "./dev-verify-evidence-mirror.mjs";

const RUN_ID = "abc123def456";
const TOKEN = "token-token-token-token";

/** 记录请求体的假上游 W3C 服务(execute/async 可注入故障)。 */
async function fakeUpstream({ executeFails = false } = {}) {
  const requests = [];
  const server = createServer((req, res) => {
    const chunks = [];
    req.on("data", (c) => chunks.push(c));
    req.on("end", () => {
      const body = Buffer.concat(chunks).toString("utf8");
      requests.push({ method: req.method, path: req.url, body });
      const json = (value, status = 200) => {
        res.writeHead(status, { "content-type": "application/json" });
        res.end(JSON.stringify(value));
      };
      if (req.url === "/status") return json({ value: { ready: true } });
      if (req.url === "/session" && req.method === "POST") {
        return json({ value: { sessionId: "verify-session-1" } });
      }
      if (req.url === "/session/verify-session-1/execute/async" && req.method === "POST") {
        if (executeFails) return json({ value: { error: "javascript error", message: "boom" } }, 500);
        return json({ value: { ok: true } });
      }
      if (req.url === "/session/verify-session-1/element" && req.method === "POST") {
        return json({ value: { "element-6066-11": "e1" } });
      }
      return json({ value: { error: "unknown command", message: "?" } }, 404);
    });
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const port = server.address().port;
  return {
    port, requests,
    async close() { server.closeAllConnections?.(); await new Promise((resolve) => server.close(resolve)); },
  };
}

async function withProxy(t, upstream, forwarder, fn) {
  const proxy = await startTraceProxy({
    upstreamPort: upstream.port,
    token: TOKEN,
    manifest: { run_id: RUN_ID, scenario_id: "webdriver-smoke", revision: 1 },
    onScope: forwarder.onScope,
    tracePath: join(mkdtempSync(join(tmpdir(), "kaya-forward-trace-")), "trace.jsonl"),
  });
  try { await fn(proxy); } finally { await proxy.close(); }
}

test("validateScope 只接受严格四键形状", () => {
  const ok = { run_id: RUN_ID, scenario_id: "webdriver-smoke", revision: 1, action_seq: 2 };
  assert.deepEqual(validateScope(ok), ok);
  const withoutSeq = { run_id: RUN_ID, scenario_id: "webdriver-smoke", revision: 1 };
  assert.deepEqual(validateScope(withoutSeq), withoutSeq, "action_seq 可缺省(Rust parse_scope 允许 None)");
  for (const bad of [
    { ...ok, run_id: "ABC123" },
    { ...ok, run_id: "abc" },
    { ...ok, scenario_id: "../x" },
    { ...ok, scenario_id: "" },
    { ...ok, revision: -1 },
    { ...ok, action_seq: 0 },
    { ...ok, extra: "nope" },
    null, "x", [], { run_id: RUN_ID },
  ]) {
    assert.equal(validateScope(bad), null, `必须拒绝 ${JSON.stringify(bad)}`);
  }
});

test("handoff:POST /session 的 scope 延后,attach 后经裸上游 execute/async 建立;后续动作逐个转发", async (t) => {
  const upstream = await fakeUpstream();
  t.after(upstream.close);
  const forwarder = createScopeForwarder({ runId: RUN_ID });
  await withProxy(t, upstream, forwarder, async (proxy) => {
    const call = async (method, path, body) => {
      const res = await fetch(`${proxy.origin}${path}`, {
        method,
        headers: { "content-type": "application/json", "x-kaya-verify-token": TOKEN },
        body: body ? JSON.stringify(body) : undefined,
      });
      return { status: res.status, json: await res.json().catch(() => null) };
    };
    // 1) create_session:scope 到达时无页面 session → 延后,不转发。
    const created = await call("POST", "/session", { capabilities: {} });
    assert.equal(created.status, 200, "session 创建不受延后影响");
    assert.equal(forwarder.state().attached, false);
    assert.equal(forwarder.state().failed, false);
    // 延后期间裸上游没有 execute 请求。
    assert.ok(!upstream.requests.some((r) => r.path.endsWith("/execute/async")), "无 session 不转发 scope");

    // 2) attach(等价 supervisor 从 connect_app 拿到 sessionId 后立即建立)。
    await forwarder.attachSession({ upstreamPort: upstream.port, sessionId: "verify-session-1" });
    assert.equal(forwarder.state().attached, true);
    const execs = upstream.requests.filter((r) => r.path.endsWith("/execute/async"));
    assert.equal(execs.length, 1, "attach 后立即补登延后的 action_seq=1");
    const flushed = JSON.parse(execs[0].body);
    assert.ok(flushed.script.includes('"action_seq":1'), "补登的 scope 含 create_session 的 action_seq");
    assert.ok(flushed.script.includes(SCOPE_PAGE_GLOBAL), "script 调用页面 recordVerifyAction 全局");

    // 3) 后续 traced 动作:scope 先经裸上游转发,动作再上行,两者都到达。
    upstream.requests.length = 0;
    const clicked = await call("POST", "/session/verify-session-1/element", { using: "css selector", value: "[data-testid=\"settings-btn\"]" });
    assert.equal(clicked.status, 200);
    const paths = upstream.requests.map((r) => `${r.method} ${r.path}`);
    const execIdx = upstream.requests.findIndex((r) => r.path.endsWith("/execute/async"));
    const actionIdx = upstream.requests.findIndex((r) => r.path.endsWith("/element"));
    assert.ok(execIdx !== -1 && actionIdx !== -1, "scope 转发与动作都到上游");
    assert.ok(execIdx < actionIdx, "scope 先登记,动作后执行");
    assert.ok(JSON.parse(upstream.requests[execIdx].body).script.includes('"action_seq":2'));
    // trace 记录了两条事件,序号单调。
    const seqs = proxy.trace.events.map((e) => e.action_seq).sort((a, b) => a - b);
    assert.deepEqual(seqs, [1, 2]);
  });
});

test("fail-closed:scope 建立/转发失败后再不放行任何动作(零转发)", async (t) => {
  const upstream = await fakeUpstream({ executeFails: true });
  t.after(upstream.close);
  const forwarder = createScopeForwarder({ runId: RUN_ID });
  await withProxy(t, upstream, forwarder, async (proxy) => {
    const call = (method, path, body) => fetch(`${proxy.origin}${path}`, {
      method,
      headers: { "content-type": "application/json", "x-kaya-verify-token": TOKEN },
      body: body ? JSON.stringify(body) : undefined,
    });
    // create_session 成功(它的 scope 只是延后),但 attach 补登失败。
    const created = await call("POST", "/session", { capabilities: {} });
    assert.equal(created.status, 200);
    await assert.rejects(
      forwarder.attachSession({ upstreamPort: upstream.port, sessionId: "verify-session-1" }),
      /verify_scope/,
    );
    assert.equal(forwarder.state().failed, true);
    // 后续动作:proxy 500 且上游零 element 请求。
    upstream.requests.length = 0;
    const res = await call("POST", "/session/verify-session-1/element", { using: "css selector", value: "x" });
    assert.equal(res.status, 500, "scope 失败零转发");
    assert.ok(!upstream.requests.some((r) => r.path.endsWith("/element")), "上游未收到动作");
    await res.text();
    // onScope 持续拒绝。
    await assert.rejects(
      forwarder.onScope({ run_id: RUN_ID, scenario_id: "webdriver-smoke", revision: 1, action_seq: 3 }),
      /verify_scope/,
    );
  });
});

test("onScope 拒绝外来 run_id 与非法形状(不触碰上游)", async (t) => {
  const upstream = await fakeUpstream();
  t.after(upstream.close);
  const forwarder = createScopeForwarder({ runId: RUN_ID });
  await forwarder.attachSession({ upstreamPort: upstream.port, sessionId: "verify-session-1" });
  upstream.requests.length = 0;
  await assert.rejects(
    forwarder.onScope({ run_id: "fff456fff456", scenario_id: "webdriver-smoke", revision: 1, action_seq: 9 }),
    /run_id/,
  );
  await assert.rejects(
    forwarder.onScope({ run_id: RUN_ID, scenario_id: "bad/scenario", revision: 1, action_seq: 9 }),
    /scope/,
  );
  assert.equal(upstream.requests.filter((r) => r.path.endsWith("/execute/async")).length, 0, "无 pending 时 attach 补登零请求,拒绝后也不转发");
});

test("转发 script 不含 proxy token / 配置(secret 不进页面执行面)", async (t) => {
  const upstream = await fakeUpstream();
  t.after(upstream.close);
  const forwarder = createScopeForwarder({ runId: RUN_ID });
  await forwarder.onScope({ run_id: RUN_ID, scenario_id: "webdriver-smoke", revision: 1, action_seq: 1 });
  await forwarder.attachSession({ upstreamPort: upstream.port, sessionId: "verify-session-1" });
  const exec = upstream.requests.find((r) => r.path.endsWith("/execute/async"));
  assert.ok(exec, "attach 产生补登");
  const body = JSON.parse(exec.body);
  assert.equal(typeof body.script, "string");
  assert.ok(!body.script.includes(TOKEN), "script 不含 token");
  assert.ok(!JSON.stringify(body).includes("127.0.0.1"), "script/args 不含回环地址等配置");
});

test("session id 返回前初始化 scope 有界 FIFO;溢出或序号回退拒绝", async (t) => {
  const upstream = await fakeUpstream();
  t.after(upstream.close);
  const forwarder = createScopeForwarder({ runId: RUN_ID });
  const scope = (action_seq) => forwarder.onScope({ run_id: RUN_ID, scenario_id: "webdriver-smoke", revision: 1, action_seq });
  await scope(1);
  await scope(2);
  await assert.rejects(scope(1), /out_of_order/);
  for (let seq = 3; seq <= 64; seq++) await scope(seq);
  await assert.rejects(scope(65), /out_of_order/);
  assert.equal(upstream.requests.filter((r) => r.path.endsWith("/execute/async")).length, 0, "attach 前不执行页面 scope");
  await forwarder.attachSession({ upstreamPort: upstream.port, sessionId: "verify-session-1" });
  const execs = upstream.requests.filter((r) => r.path.endsWith("/execute/async"));
  assert.equal(execs.length, 64, "标准 create_session/timeouts 初始化不丢 scope");
  assert.ok(JSON.parse(execs[0].body).script.includes('"action_seq":1'));
  assert.ok(JSON.parse(execs[1].body).script.includes('"action_seq":2'));
  assert.equal(forwarder.state().pending, false);
});

test("detach 后新 session 不复用已删除会话;未刷新的 scope 拒绝解绑", async (t) => {
  const upstream = await fakeUpstream();
  t.after(upstream.close);
  const forwarder = createScopeForwarder({ runId: RUN_ID });
  const scope = (action_seq) => forwarder.onScope({ run_id: RUN_ID, scenario_id: "webdriver-smoke", revision: 1, action_seq });
  await scope(1);
  assert.throws(forwarder.detachSession, /unflushed_scope/);
  await forwarder.attachSession({ upstreamPort: upstream.port, sessionId: "verify-session-1" });
  forwarder.detachSession();
  await scope(2);
  assert.equal(upstream.requests.filter((r) => r.path.endsWith("/execute/async")).length, 1, "create_session 不写到已删除会话");
  await forwarder.attachSession({ upstreamPort: upstream.port, sessionId: "verify-session-1" });
  const execs = upstream.requests.filter((r) => r.path.endsWith("/execute/async"));
  assert.equal(execs.length, 2);
  assert.ok(JSON.parse(execs[1].body).script.includes('"action_seq":2'));
});

// —— app_log 镜像 ——

function homeWithLogs(files) {
  const home = mkdtempSync(join(tmpdir(), "kaya-mirror-home-"));
  const logs = join(home, ".kaya", "logs");
  mkdirSync(logs, { recursive: true, mode: 0o700 });
  for (const [name, content] of Object.entries(files)) {
    writeFileSync(join(logs, name), content, { mode: 0o600 });
  }
  return home;
}

test("mirrorAppLog:多日合并、日期序、0600、原子落盘", () => {
  const home = homeWithLogs({
    "app-2026-11-09.jsonl": `{"ts":"2026-11-09T10:00:00+08:00","tag":"a","level":"info","payload":{}}\n`,
    "app-2026-11-10.jsonl": `{"ts":"2026-11-10T09:00:00+08:00","tag":"b","level":"info","payload":{}}\n`,
  });
  const dest = join(mkdtempSync(join(tmpdir(), "kaya-mirror-dest-")), "app_log.jsonl");
  mirrorAppLog({ home, destPath: dest });
  const lines = readFileSync(dest, "utf8").split("\n").filter(Boolean);
  assert.equal(lines.length, 2);
  assert.ok(lines[0].includes('"tag":"a"'), "按日期升序合并");
  assert.equal(statSync(dest).mode & 0o777, 0o600);
  // 幂等:同一输入重跑结果一致。
  mirrorAppLog({ home, destPath: dest });
  assert.equal(readFileSync(dest, "utf8").split("\n").filter(Boolean).length, 2);
});

test("mirrorAppLog:无日志目录 → 空文件;非 app-YYYY-MM-DD 形态忽略", () => {
  const empty = mkdtempSync(join(tmpdir(), "kaya-mirror-empty-"));
  const dest = join(mkdtempSync(join(tmpdir(), "kaya-mirror-dest-")), "app_log.jsonl");
  mirrorAppLog({ home: empty, destPath: dest });
  assert.equal(readFileSync(dest, "utf8"), "");
  const home = homeWithLogs({
    "app-2026-11-10.jsonl": `{"tag":"ok","level":"info","payload":{}}\n`,
    "app-evil.jsonl": `{"tag":"evil","level":"info","payload":{}}\n`,
    "other.txt": "x",
  });
  mirrorAppLog({ home, destPath: dest });
  const text = readFileSync(dest, "utf8");
  assert.ok(text.includes('"tag":"ok"'));
  assert.ok(!text.includes("evil"));
});

test("mirrorAppLog:symlink 源与超预算都 fail-closed,不产出半截文件", () => {
  const outside = mkdtempSync(join(tmpdir(), "kaya-mirror-out-"));
  writeFileSync(join(outside, "secret.jsonl"), `{"tag":"secret","level":"info","payload":{}}\n`, { mode: 0o600 });
  const home = homeWithLogs({ "app-2026-11-10.jsonl": `{"tag":"ok","level":"info","payload":{}}\n` });
  symlinkSync(join(outside, "secret.jsonl"), join(home, ".kaya", "logs", "app-2026-11-11.jsonl"));
  const destDir = mkdtempSync(join(tmpdir(), "kaya-mirror-dest-"));
  const dest = join(destDir, "app_log.jsonl");
  assert.throws(() => mirrorAppLog({ home, destPath: dest }), /verify_evidence_rejected|symlink/);
  assert.ok(!existsSync(dest), "fail-closed 不产出文件");
  // 超预算同样拒绝。
  const big = homeWithLogs({ "app-2026-11-10.jsonl": `{"tag":"${"x".repeat(64)}","level":"info","payload":{}}\n` });
  assert.throws(
    () => mirrorAppLog({ home: big, destPath: join(destDir, "app_log2.jsonl"), maxBytes: 16 }),
    /verify_evidence_rejected|budget/,
  );
});

test("mirrorAppLog:坏行保留原样(由 read_backend_log 投影标 degraded),不补造", () => {
  const home = homeWithLogs({ "app-2026-11-10.jsonl": `{broken\n{"tag":"ok","level":"info","payload":{}}\n` });
  const dest = join(mkdtempSync(join(tmpdir(), "kaya-mirror-dest-")), "app_log.jsonl");
  mirrorAppLog({ home, destPath: dest });
  const text = readFileSync(dest, "utf8");
  assert.ok(text.includes("{broken"), "坏行原样镜像,解析/降级是读取侧职责");
  assert.ok(text.includes('"tag":"ok"'));
});


test("scope handoff waits only for a missing module, without echoing page details", async () => {
  const scope = { run_id: RUN_ID, scenario_id: "boot", revision: 1, action_seq: 1 };
  await assert.rejects(rawExecuteAsync({
    upstreamPort: 12345,
    sessionId: "s1",
    scope,
    fetchImpl: async () => new Response(JSON.stringify({ value: { ok: false, error: "scope_module_missing", detail: "do-not-echo" } })),
  }), (error) => {
    assert.match(error.message, /scope_module_missing/);
    assert.ok(!error.message.includes("do-not-echo"));
    return true;
  });
});

test("scope deadline rejects an incomplete response body after headers", async (t) => {
  let finishResponse;
  const server = createServer((_req, res) => {
    res.writeHead(200, { "content-type": "application/json" });
    res.write('{"value":');
    finishResponse = setTimeout(() => res.end('{"ok":true}}'), 1000);
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  t.after(() => {
    clearTimeout(finishResponse);
    server.closeAllConnections();
    return new Promise((resolve) => server.close(resolve));
  });
  await assert.rejects(rawExecuteAsync({
    upstreamPort: server.address().port,
    sessionId: "s1",
    scope: { run_id: RUN_ID, scenario_id: "boot", revision: 1, action_seq: 1 },
    timeoutMs: 500,
  }), /verify_scope_forward_failed: scope_response_timeout/);
});

test("scope deadline reports a separate failure when headers never arrive", async (t) => {
  const server = createServer(() => {});
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  t.after(() => {
    server.closeAllConnections();
    return new Promise((resolve) => server.close(resolve));
  });
  await assert.rejects(rawExecuteAsync({
    upstreamPort: server.address().port,
    sessionId: "s1",
    scope: { run_id: RUN_ID, scenario_id: "boot", revision: 1, action_seq: 1 },
    timeoutMs: 100,
  }), /verify_scope_forward_failed: scope_header_timeout/);
});

test("scope rejection records a fixed diagnostic without forwarding the action", async (t) => {
  const upstream = await fakeUpstream();
  t.after(upstream.close);
  const forwarder = createScopeForwarder({ runId: RUN_ID });
  const reasons = ["scope_registration_failed", "unapproved_private_detail"];
  const scopeServer = createServer((_req, res) => {
    const reason = reasons.shift();
    res.writeHead(200, { "content-type": "application/json" });
    res.end(JSON.stringify({ value: { ok: false, error: reason } }));
  });
  await new Promise((resolve) => scopeServer.listen(0, "127.0.0.1", resolve));
  t.after(() => new Promise((resolve) => scopeServer.close(resolve)));
  await withProxy(t, upstream, forwarder, async (proxy) => {
    await forwarder.attachSession({ upstreamPort: scopeServer.address().port, sessionId: "verify-session-1" });
    for (let attempt = 0; attempt < 2; attempt++) {
      const response = await fetch(`${proxy.origin}/session`, {
        method: "POST", headers: { "x-kaya-verify-token": TOKEN }, body: '{"capabilities":{}}',
      });
      assert.equal(response.status, 500);
      assert.equal((await response.json()).value.error, "verify_trace_rejected");
    }
    assert.deepEqual(upstream.requests, []);
    assert.deepEqual(reasons, []);
    const lines = readFileSync(proxy.trace.path, "utf8").trim().split("\n").map((line) => JSON.parse(line));
    assert.deepEqual(lines.map((line) => line.scope_error), ["scope_registration_failed", "scope_page_rejected"]);
    assert.ok(!JSON.stringify(lines).includes("unapproved_private_detail"));
  });
});

test("attach retries only module-not-ready, then forwards once", async (t) => {
  const calls = [];
  const server = createServer((req, res) => {
    calls.push(req.url);
    res.writeHead(200, { "content-type": "application/json" });
    res.end(JSON.stringify({ value: calls.length === 1 ? { ok: false, error: "scope_module_missing" } : { ok: true } }));
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  t.after(() => new Promise((resolve) => server.close(resolve)));
  const forwarder = createScopeForwarder({ runId: RUN_ID });
  await forwarder.onScope({ run_id: RUN_ID, scenario_id: "boot", revision: 1, action_seq: 1 });
  await forwarder.attachSession({ upstreamPort: server.address().port, sessionId: "verify-session-1" });
  assert.equal(calls.length, 2);
});
