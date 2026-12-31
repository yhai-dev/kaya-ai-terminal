// Task 4 集成:webdriver-smoke 场景判定(Node-only 确定性测试)。
// 真实 MCP 会话由 supervisor 注入;这里用 fake automation/evidence 锁
// 调用序列、URL 归属、action_seq 匹配与 token 零透出判定。
import { test } from "node:test";
import assert from "node:assert/strict";
import { runWebdriverSmoke } from "./dev-verify-smoke.mjs";

const RUN_ID = "abc123def456";
const TOKEN = "B".repeat(24);
const ORIGIN = "http://127.0.0.1:14321";
const SESSION = "verify-session-9";

function fakeAutomation(overrides = {}) {
  const calls = [];
  const impl = {
    connect_app: async () => ({ structuredContent: { success: true, data: { mode: "embedded", sessionId: SESSION } } }),
    inspect_ui: async () => ({ structuredContent: { success: true, data: { elements: 3 } } }),
    click_element: async () => ({ structuredContent: { success: true, data: {} } }),
    wait_for_element: async () => ({ structuredContent: { success: true, data: {} } }),
    close_app: async () => ({ structuredContent: { success: true, data: {} } }),
    ...overrides,
  };
  return {
    calls,
    async call(name, args) {
      calls.push({ name, args });
      const out = await impl[name]?.(args);
      if (!out) return { isError: true, content: [{ type: "text", text: "unknown" }] };
      return out;
    },
  };
}

function fakeEvidence({ traceSeqs = [1, 2, 3, 4], backendSeqs = [1, 2, 3, 4], leak = null } = {}) {
  const trace = {
    structuredContent: {
      entries: traceSeqs.map((action_seq) => ({ action_seq, route: "r", outcome: "ok" })),
    },
  };
  const backend = {
    structuredContent: {
      entries: backendSeqs.map((action_seq) => ({ ts: "t", tag: "verify_action", level: "info", verify: { run_id: RUN_ID, scenario_id: "webdriver-smoke", revision: 1, action_seq } })),
    },
  };
  if (leak) backend.structuredContent.entries.push({ ts: "t", tag: "x", level: "info", note: leak });
  return { trace, backend, calls: [], async call(name) { this.calls.push(name); return name === "get_trace" ? trace : backend; } };
}

function smokeArgs(over) {
  return {
    runId: RUN_ID,
    expectedOrigin: ORIGIN,
    proxy: { origin: "http://127.0.0.1:9", token: TOKEN },
    upstreamPort: 9999,
    fetchImpl: async () => ({ ok: true, json: async () => ({ value: { url: `${ORIGIN}/` } }) }),
    ...over,
  };
}

test("proven:connect → URL 归属 → scope 建立 → inspect → click settings-btn → wait models nav → close;trace 与后端 action_seq 完全一致", async () => {
  const automation = fakeAutomation();
  const evidence = fakeEvidence();
  const attached = [];
  const mirrored = [];
  const res = await runWebdriverSmoke(smokeArgs({
    automation, evidence,
    forwarder: { attachSession: async (s) => { attached.push(s); } },
    mirror: async () => { mirrored.push(1); },
  }));
  assert.equal(res.result, "proven");
  assert.deepEqual(automation.calls.map((c) => c.name), [
    "connect_app", "wait_for_element", "inspect_ui", "click_element", "wait_for_element", "close_app",
  ]);
  assert.equal(automation.calls[3].args.selector, '[data-testid="settings-btn"]');
  assert.deepEqual(automation.calls[4].args, {
    selector: '[data-testid="settings-tab-models"],[data-testid="settings-nav-models"]', state: "visible", timeout: 15000,
  });
  assert.deepEqual(attached, [{ upstreamPort: 9999, sessionId: SESSION }], "connect 后立即建立 scope");
  assert.equal(mirrored.length, 1, "证据读取前镜像后端日志");
  assert.deepEqual(evidence.calls, ["get_trace", "read_backend_log"]);
  const raw = JSON.stringify(res);
  assert.ok(!raw.includes(TOKEN), "判定结果不含 token");
});

test("not_proven:session URL 不属于本桌面 origin(连接到别的应用)", async () => {
  const res = await runWebdriverSmoke(smokeArgs({
    automation: fakeAutomation(),
    evidence: fakeEvidence(),
    forwarder: { attachSession: async () => { throw new Error("must not attach"); } },
    fetchImpl: async () => ({ ok: true, json: async () => ({ value: { url: "http://127.0.0.1:9999/other-app" } }) }),
  }));
  assert.equal(res.result, "not_proven");
  assert.equal(res.checks.url_owned, false);
});

test("not_proven:MCP 动作失败(click 返回 isError)即停,不再继续动作", async () => {
  const automation = fakeAutomation({
    click_element: async () => ({ isError: true, content: [{ type: "text", text: "element not found" }] }),
  });
  const res = await runWebdriverSmoke(smokeArgs({ automation, evidence: fakeEvidence(), forwarder: { attachSession: async () => {} } }));
  assert.equal(res.result, "not_proven");
  assert.equal(res.checks.actions_ok, false);
  assert.deepEqual(automation.calls.map((c) => c.name), ["connect_app", "wait_for_element", "inspect_ui", "click_element"], "失败后即停");
});

test("not_proven:trace 与后端 verify_action 的 action_seq 集合不一致", async () => {
  const res = await runWebdriverSmoke(smokeArgs({
    automation: fakeAutomation(),
    evidence: fakeEvidence({ backendSeqs: [1, 2, 3] }),
    forwarder: { attachSession: async () => {} },
  }));
  assert.equal(res.result, "not_proven");
  assert.equal(res.checks.action_seq_match, false);
});

test("not_proven:证据输出出现 token 即整体否决(零透出判定)", async () => {
  const res = await runWebdriverSmoke(smokeArgs({
    automation: fakeAutomation(),
    evidence: fakeEvidence({ leak: TOKEN }),
    forwarder: { attachSession: async () => {} },
  }));
  assert.equal(res.result, "not_proven");
  assert.equal(res.checks.no_token_leak, false);
  assert.ok(!JSON.stringify(res).includes(TOKEN));
});

test("not_proven:scope 建立失败(attach 抛错)不继续动作", async () => {
  const automation = fakeAutomation();
  const res = await runWebdriverSmoke(smokeArgs({
    automation,
    evidence: fakeEvidence(),
    forwarder: { attachSession: async () => { throw new Error("verify_scope_forward_failed"); } },
  }));
  assert.equal(res.result, "not_proven");
  assert.equal(res.checks.scope_attached, false);
  assert.deepEqual(automation.calls.map((c) => c.name), ["connect_app"], "attach 失败即停");
});


test("proven:W3C /url 返回字符串,窄窗口 settings-tab-models 也可作为定向证据", async () => {
  const automation = fakeAutomation();
  const res = await runWebdriverSmoke(smokeArgs({
    automation,
    evidence: fakeEvidence(),
    forwarder: { attachSession: async () => {} },
    fetchImpl: async () => ({ ok: true, json: async () => ({ value: `${ORIGIN}/` }) }),
  }));
  assert.equal(res.checks.url_owned, true);
  assert.equal(res.result, "proven");
  assert.equal(automation.calls[4].args.selector, '[data-testid="settings-tab-models"],[data-testid="settings-nav-models"]');
});
