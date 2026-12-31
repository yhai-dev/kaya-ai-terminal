import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { PROBE_ERROR_CODES } from "./probe-error-codes.mjs";

async function loadProjection(tabs) {
  const source = readFileSync(new URL("./verify-scope.mjs", import.meta.url), "utf8")
    .replace(/^import .*;\n/gm, "");
  const calls = [];
  const findPaneById = (allTabs, paneId) => {
    calls.push(allTabs);
    const tab = allTabs.find((candidate) => candidate.panes[paneId]);
    return tab ? { tab, pane: tab.panes[paneId] } : undefined;
  };
  const useStore = { getState: () => ({ terminal: { tabs, activeTabId: "tab-a" } }) };
  globalThis.window = {};
  const readOnly = new Function(
    "appendAppLog", "invoke", "gatewayGetStatus", "modelLibraryList", "modelLibraryOverview",
    "getRunningAgent", "listRunningAgents", "getAgentRuntimeConfigState", "useStore", "findPaneById",
    "PROBE_ERROR_CODES",
    `${source}\nreturn window.__verifyReadOnly;`,
  )(
    async () => ({}),
    async () => { throw new Error("unexpected_ipc"); },
    async () => ({}), async () => [], async () => ({ bindings: {} }),
    () => null, () => [], () => null, useStore, findPaneById, PROBE_ERROR_CODES,
  );
  return { readOnly, calls };
}

test("pane_session and pane_cwd project the real tab array without throwing", async () => {
  const { readOnly, calls } = await loadProjection([{
    id: "tab-a", activePaneId: "pane-a",
    panes: { "pane-a": { id: "pane-a", sessionId: "session-a", cwd: "/isolated/home" } },
  }]);
  try {
    assert.deepEqual(await readOnly({ operation: "pane_session", pane_id: "pane-a" }), { ok: true, value: true });
    assert.deepEqual(await readOnly({ operation: "pane_cwd", pane_id: "pane-a" }), { ok: true, value: "/isolated/home" });
    assert.deepEqual(await readOnly({ operation: "pane_session", pane_id: "missing" }), { ok: true, value: null });
    assert.equal(calls.length > 0, true);
    assert.equal(calls.every(Array.isArray), true);
  } finally {
    delete globalThis.window;
  }
});

// —— fix round 2:探测桥的错误形态归一(run 631e8e3a1829 的教训)——
//
// Tauri invoke 的拒绝值不一定是裸字符串(项目既有归一
// `extractCode` / `isSessionDisconnectedError` 同时处理 string /
// Error.message / .code 三种形态)。桥只认 `typeof error === "string"` 时,
// Error/object 形态会被丢成 read_only_failed —— 固定码必须按生产同款
// 归一提取,且只带闭集内的固定码,自由文本绝不回传。
//
// —— fix round 4:结构化 DTO(run 9d5c9ee2e623 的教训)——
//
// **预期的探测失败不再以异常跨 IPC/WebDriver 边界**:命令返回固定
// `{ value, error }` DTO(恰一非空),异常只残留于基础设施故障。桥对
// 两条路径都归一到固定码闭集;形状诊断只走普通日志 tag ——
// `verify_scope` 会被 app_log_append 拦截成 scope 登记(形状不符直接
// 拒绝),诊断永远落不了日志(fix round 3 的实际教训)。
async function loadProbeBridge({ probeError, probeResult, instanceError, appLogError } = {}) {
  const source = readFileSync(new URL("./verify-scope.mjs", import.meta.url), "utf8")
    .replace(/^import .*;\n/gm, "");
  globalThis.window = {};
  const appLogCalls = [];
  const readOnly = new Function(
    "appendAppLog", "invoke", "gatewayGetStatus", "modelLibraryList", "modelLibraryOverview",
    "getRunningAgent", "listRunningAgents", "getAgentRuntimeConfigState", "useStore", "findPaneById",
    "agentRuntimeInstanceGet", "agentRuntimeNativeFieldProbe", "PROBE_STAGES",
    "PROBE_ERROR_CODES",
    `${source}\nreturn window.__verifyReadOnly;`,
  )(
    async (tag, level, payload) => {
      appLogCalls.push({ tag, level, payload });
      if (appLogError) throw new Error("app_log_unavailable");
      return {};
    },
    async () => { throw new Error("unexpected_ipc"); },
    async () => ({}), async () => [], async () => ({ bindings: {} }),
    () => null, () => [], () => null,
    { getState: () => ({ terminal: { tabs: [], activeTabId: "tab-a" } }) },
    (_tabs, _paneId) => undefined,
    async () => {
      if (instanceError !== undefined) throw instanceError;
      return { tab_id: "pane-a", agent_id: "codex", generation: "1:0" };
    },
    async () => {
      if (probeError !== undefined) throw probeError;
      return probeResult;
    },
    ["instance_get", "ipc_invoke", "dto_error", "dto_validate", "page_catch", "webdriver_return"],
    PROBE_ERROR_CODES,
  );
  return { readOnly, appLogCalls };
}

test("runtime_native_field:Error 形态的固定码按 message 归一,不丢成 read_only_failed", async () => {
  // Error 对象(项目既有归一证实的真实形态)→ 固定码按 .message 带出。
  const { readOnly } = await loadProbeBridge({ probeError: new Error("agent_runtime_verify_failed") });
  try {
    assert.deepEqual(
      await readOnly({ operation: "runtime_native_field", pane_id: "pane-a", field: "thinking" }),
      { ok: false, code: "agent_runtime_verify_failed", stage: "ipc_invoke" },
    );
  } finally {
    delete globalThis.window;
  }
});

test("runtime_native_field:.code 形态的固定码带出;裸字符串形态不受影响", async () => {
  const { readOnly: withCode } = await loadProbeBridge({ probeError: { code: "agent_runtime_not_idle" } });
  try {
    assert.deepEqual(
      await withCode({ operation: "runtime_native_field", pane_id: "pane-a", field: "permission" }),
      { ok: false, code: "agent_runtime_not_idle", stage: "ipc_invoke" },
    );
  } finally {
    delete globalThis.window;
  }
  const { readOnly: withString } = await loadProbeBridge({ probeError: "agent_runtime_instance_changed" });
  try {
    assert.deepEqual(
      await withString({ operation: "runtime_native_field", pane_id: "pane-a", field: "thinking" }),
      { ok: false, code: "agent_runtime_instance_changed", stage: "ipc_invoke" },
    );
  } finally {
    delete globalThis.window;
  }
});

test("runtime_native_field:自由文本 / 闭集外一律 read_only_failed,不外泄", async () => {
  for (const probeError of [
    new Error("Model: isolated mock (live-a) (reasoning none, summaries auto)"),
    new Error("some terminal text"),
    { message: "agent_runtime_verify_failed but with extra text" },
    { code: "not_a_fixed_code" },
    42,
    null,
  ]) {
    const { readOnly } = await loadProbeBridge({ probeError });
    try {
      assert.deepEqual(
        await readOnly({ operation: "runtime_native_field", pane_id: "pane-a", field: "thinking" }),
        { ok: false, code: "read_only_failed", stage: "ipc_invoke" },
        `自由文本形态必须归 read_only_failed:${String(probeError).slice(0, 40)}`,
      );
    } finally {
      delete globalThis.window;
    }
  }
});

// —— fix round 3:混形态 / 嵌套形态(controller 假设清单)——
//
// 真机拒绝值形态未捕获(瞬态失败未复现),但归一必须覆盖全部假设形态,
// 且只返回闭集固定码:未知 .code 不得遮挡合法 .message;嵌套 Error 要
// 递归;任何形态都不得回传自由文本。
test("runtime_native_field:未知 code 不遮挡合法 message(混形态)", async () => {
  const { readOnly } = await loadProbeBridge({
    probeError: { code: "SOME_UNKNOWN_CODE", message: "agent_runtime_verify_failed" },
  });
  try {
    assert.deepEqual(
      await readOnly({ operation: "runtime_native_field", pane_id: "pane-a", field: "thinking" }),
      { ok: false, code: "agent_runtime_verify_failed", stage: "ipc_invoke" },
    );
  } finally {
    delete globalThis.window;
  }
});

test("runtime_native_field:嵌套 Error 递归取固定码", async () => {
  const nested = new Error("agent_runtime_not_idle");
  const { readOnly } = await loadProbeBridge({ probeError: { cause: nested } });
  try {
    assert.deepEqual(
      await readOnly({ operation: "runtime_native_field", pane_id: "pane-a", field: "permission" }),
      { ok: false, code: "agent_runtime_not_idle", stage: "ipc_invoke" },
    );
  } finally {
    delete globalThis.window;
  }
});

test("runtime_native_field:合法 code 与自由文本 message 并存时取 code", async () => {
  const { readOnly } = await loadProbeBridge({
    probeError: { code: "agent_runtime_busy", message: "some terminal text" },
  });
  try {
    assert.deepEqual(
      await readOnly({ operation: "runtime_native_field", pane_id: "pane-a", field: "thinking" }),
      { ok: false, code: "agent_runtime_busy", stage: "ipc_invoke" },
    );
  } finally {
    delete globalThis.window;
  }
});

// —— fix round 4:结构化 DTO —— 预期探测失败不走异常跨边界 ——
//
// 命令返回固定 `{ value, error }`(恰一非空):成功臂 value 是闭集 token
// (含固定 "unknown"),失败臂 error 是固定码。桥对 DTO 逐字段校验:
// 形状非法 / 闭集外一律 read_only_failed,自由文本绝不回传。
test("runtime_native_field:DTO 成功臂原样带出闭集 token(含 unknown)", async () => {
  for (const token of ["medium", "xhigh", "auto", "read only", "unknown"]) {
    const { readOnly } = await loadProbeBridge({ probeResult: { value: token, error: null } });
    try {
      assert.deepEqual(
        await readOnly({ operation: "runtime_native_field", pane_id: "pane-a", field: "thinking" }),
        { ok: true, value: token },
      );
    } finally {
      delete globalThis.window;
    }
  }
});

test("runtime_native_field:DTO 失败臂带出固定码,不丢成 read_only_failed", async () => {
  const { readOnly } = await loadProbeBridge({ probeResult: { value: null, error: "agent_runtime_verify_failed" } });
  try {
    assert.deepEqual(
      await readOnly({ operation: "runtime_native_field", pane_id: "pane-a", field: "permission" }),
      { ok: false, code: "agent_runtime_verify_failed", stage: "dto_error" },
    );
  } finally {
    delete globalThis.window;
  }
});

test("runtime_native_field:DTO 形状非法 / 闭集外一律 read_only_failed,不外泄", async () => {
  for (const probeResult of [
    { value: null, error: null }, // 两臂皆空
    { value: "medium", error: "agent_runtime_busy" }, // 两臂皆非空
    { value: 42, error: null }, // value 非字符串
    { value: "", error: null }, // value 空串
    { value: "medium" }, // 缺 error 键
    null,
    "medium",
  ]) {
    const { readOnly } = await loadProbeBridge({ probeResult });
    try {
      assert.deepEqual(
        await readOnly({ operation: "runtime_native_field", pane_id: "pane-a", field: "thinking" }),
        { ok: false, code: "read_only_failed", stage: "dto_validate" },
        `非法 DTO 必须归 read_only_failed:${JSON.stringify(probeResult)}`,
      );
    } finally {
      delete globalThis.window;
    }
  }
});

// —— fix round 4:形状诊断的实际落日志路径 ——
//
// fix round 3 的诊断写在 `appendAppLog("verify_scope", …)` —— 该 tag 被
// app_log_append **拦截成 scope 登记**(apply_scope),payload 形状不符
// 直接拒绝,`.catch` 吞掉后诊断永远落不了日志(run 9d5c9ee2e623:app_log
// 里完全看不到 native_probe_error_shape)。契约:诊断走普通日志 tag;
// 只记结构元数据(类型 / 键存在性 / 闭集匹配布尔),绝不记 code/message
// 原文;诊断自身失败不得吞掉原固定结果。
test("runtime_native_field:残余异常的形状诊断走普通日志 tag,零正文", async () => {
  const { readOnly, appLogCalls } = await loadProbeBridge({
    probeError: new Error("Model: isolated mock (live-a) (reasoning none, summaries auto)"),
  });
  try {
    assert.deepEqual(
      await readOnly({ operation: "runtime_native_field", pane_id: "pane-a", field: "thinking" }),
      { ok: false, code: "read_only_failed", stage: "ipc_invoke" },
    );
    assert.equal(appLogCalls.length, 1);
    // 普通日志 tag(会被 apply_scope 拦截的 verify_scope 永远落不了诊断)。
    assert.equal(appLogCalls[0].tag, "verify_probe");
    assert.equal(appLogCalls[0].payload.event, "native_probe_error_shape");
    assert.equal(appLogCalls[0].payload.field, "thinking");
    assert.equal(appLogCalls[0].payload.stage, "ipc_invoke");
    // 零正文:只记结构元数据,不记 code/message 原文。
    const serialized = JSON.stringify(appLogCalls[0].payload);
    assert.ok(!serialized.includes("Model:"), "诊断不得含终端正文");
    assert.ok(!serialized.includes("reasoning none"), "诊断不得含终端正文");
    for (const key of ["kind", "is_error", "has_code", "has_message", "code_type", "message_type", "closed_match"]) {
      assert.ok(key in appLogCalls[0].payload, `诊断缺结构键 ${key}`);
    }
  } finally {
    delete globalThis.window;
  }
});

test("runtime_native_field:诊断写日志失败不吞原固定结果", async () => {
  const { readOnly, appLogCalls } = await loadProbeBridge({
    probeError: new Error("agent_runtime_verify_failed"),
    appLogError: true,
  });
  try {
    assert.deepEqual(
      await readOnly({ operation: "runtime_native_field", pane_id: "pane-a", field: "permission" }),
      { ok: false, code: "agent_runtime_verify_failed", stage: "ipc_invoke" },
      "诊断失败不得吞掉原固定码",
    );
    assert.equal(appLogCalls.length, 1);
  } finally {
    delete globalThis.window;
  }
});

// —— fix round 5:每个桥边界的固定阶段码(controller run 714ea563c775 的教训)——
//
// A 的 permission 探测(app_log:runtime_native_probe → identity 窗超 →
// driver_step_no_change)与 C 的 permission 探测(无 Rust 标记,88ms 快速
// 失败) outward 都只剩 read_only_failed —— 报告分不出失败落在哪个边界。
// 契约:桥的每个失败结果都带**固定阶段码**(闭集,零正文),且每个异常
// 边界都写一条零正文形状诊断(普通日志 tag verify_probe)。
test("runtime_native_field:instance_get 失败带 instance_get 阶段码与零正文诊断", async () => {
  const { readOnly, appLogCalls } = await loadProbeBridge({
    instanceError: new Error("runtime_session_unavailable:read_gate_busy"),
  });
  try {
    assert.deepEqual(
      await readOnly({ operation: "runtime_native_field", pane_id: "pane-a", field: "permission" }),
      { ok: false, code: "read_only_failed", stage: "instance_get" },
    );
    assert.equal(appLogCalls.length, 1);
    assert.equal(appLogCalls[0].tag, "verify_probe");
    assert.equal(appLogCalls[0].payload.event, "native_probe_error_shape");
    assert.equal(appLogCalls[0].payload.stage, "instance_get");
    // 零正文:不记原始 message。
    assert.ok(!JSON.stringify(appLogCalls[0].payload).includes("read_gate_busy"));
  } finally {
    delete globalThis.window;
  }
});

test("runtime_native_field:instance_get 抛出闭集固定码时原样带出", async () => {
  const { readOnly } = await loadProbeBridge({
    instanceError: new Error("agent_runtime_instance_changed"),
  });
  try {
    assert.deepEqual(
      await readOnly({ operation: "runtime_native_field", pane_id: "pane-a", field: "thinking" }),
      { ok: false, code: "agent_runtime_instance_changed", stage: "instance_get" },
    );
  } finally {
    delete globalThis.window;
  }
});

test("runtime_native_field:DTO 失败臂的闭集外错误码归 read_only_failed 并留 dto_error 阶段诊断", async () => {
  for (const badCode of ["agent_runtime_cleanup_failed", "some terminal text"]) {
    const { readOnly, appLogCalls } = await loadProbeBridge({
      probeResult: { value: null, error: badCode },
    });
    try {
      assert.deepEqual(
        await readOnly({ operation: "runtime_native_field", pane_id: "pane-a", field: "permission" }),
        { ok: false, code: "read_only_failed", stage: "dto_error" },
      );
      // 闭集外的 DTO 错误码是异常形态(预期失败不该出现)—— 留零正文诊断。
      assert.equal(appLogCalls.length, 1);
      assert.equal(appLogCalls[0].tag, "verify_probe");
      assert.equal(appLogCalls[0].payload.stage, "dto_error");
      assert.equal(appLogCalls[0].payload.closed_match, false);
      assert.ok(!JSON.stringify(appLogCalls[0].payload).includes(badCode));
    } finally {
      delete globalThis.window;
    }
  }
});

test("runtime_native_field:DTO 形状非法带 dto_validate 阶段并留零正文诊断", async () => {
  const { readOnly, appLogCalls } = await loadProbeBridge({
    probeResult: { value: null, error: null },
  });
  try {
    assert.deepEqual(
      await readOnly({ operation: "runtime_native_field", pane_id: "pane-a", field: "thinking" }),
      { ok: false, code: "read_only_failed", stage: "dto_validate" },
    );
    assert.equal(appLogCalls.length, 1);
    assert.equal(appLogCalls[0].payload.stage, "dto_validate");
  } finally {
    delete globalThis.window;
  }
});

// ─── Task 6J/6K:探测桥的 agent/字段双闭集(claude-code 全字段) ──────────
//
// 桥不再硬编码 codex:agent 身份来自**当轮实例读数**(agentRuntimeInstanceGet),
// (agent, field) 必须落在双闭集里 —— codex: thinking / permission;
// claude-code: model / thinking / permission。闭集外一律 read_only_rejected
// (窄边界,不是自由 IPC)。
async function loadAgentProbeBridge({ agentId, probeResult } = {}) {
  const source = readFileSync(new URL("./verify-scope.mjs", import.meta.url), "utf8")
    .replace(/^import .*;\n/gm, "");
  globalThis.window = {};
  const probeCalls = [];
  const readOnly = new Function(
    "appendAppLog", "invoke", "gatewayGetStatus", "modelLibraryList", "modelLibraryOverview",
    "getRunningAgent", "listRunningAgents", "getAgentRuntimeConfigState", "useStore", "findPaneById",
    "agentRuntimeInstanceGet", "agentRuntimeNativeFieldProbe", "PROBE_STAGES",
    `${source}\nreturn window.__verifyReadOnly;`,
  )(
    async () => ({}),
    async () => { throw new Error("unexpected_ipc"); },
    async () => ({}), async () => [], async () => ({ bindings: {} }),
    () => null, () => [], () => null,
    { getState: () => ({ terminal: { tabs: [], activeTabId: "tab-a" } }) },
    (_tabs, _paneId) => undefined,
    async () => ({ tab_id: "pane-a", agent_id: agentId, generation: "1:0" }),
    async (...args) => { probeCalls.push(args); return probeResult; },
    ["instance_get", "ipc_invoke", "dto_error", "dto_validate", "page_catch", "webdriver_return"],
  );
  return { readOnly, probeCalls };
}

test("runtime_native_field:claude-code 实例 + model 字段放行,agent 身份来自实例读数", async () => {
  const { readOnly, probeCalls } = await loadAgentProbeBridge({
    agentId: "claude-code",
    probeResult: { value: "kaya/live-a", error: null },
  });
  try {
    assert.deepEqual(
      await readOnly({ operation: "runtime_native_field", pane_id: "pane-a", field: "model" }),
      { ok: true, value: "kaya/live-a" },
    );
    // 探测 IPC 必须带**实例读出的 agent 身份**与实例代号(端到端身份闸)。
    assert.deepEqual(probeCalls, [["pane-a", "claude-code", "model", "1:0"]]);
  } finally {
    delete globalThis.window;
  }
});

test("runtime_native_field:codex 实例 + model 字段拒绝(agent/字段双闭集)", async () => {
  const { readOnly, probeCalls } = await loadAgentProbeBridge({
    agentId: "codex",
    probeResult: { value: "kaya/live-a", error: null },
  });
  try {
    assert.deepEqual(
      await readOnly({ operation: "runtime_native_field", pane_id: "pane-a", field: "model" }),
      { ok: false, code: "read_only_rejected" },
    );
    assert.deepEqual(probeCalls, [], "闭集外不得发出探测 IPC");
  } finally {
    delete globalThis.window;
  }
});

test("runtime_native_field:claude-code 实例 + thinking/permission 放行(Task 6K)", async () => {
  for (const field of ["thinking", "permission"]) {
    const { readOnly, probeCalls } = await loadAgentProbeBridge({
      agentId: "claude-code",
      probeResult: { value: field === "thinking" ? "high" : "auto", error: null },
    });
    try {
      assert.deepEqual(
        await readOnly({ operation: "runtime_native_field", pane_id: "pane-a", field }),
        { ok: true, value: field === "thinking" ? "high" : "auto" },
      );
      assert.deepEqual(probeCalls, [["pane-a", "claude-code", field, "1:0"]]);
    } finally {
      delete globalThis.window;
    }
  }
});

test("runtime_native_field:codex 的 thinking/permission 既有闭集不受影响", async () => {
  const { readOnly, probeCalls } = await loadAgentProbeBridge({
    agentId: "codex",
    probeResult: { value: "medium", error: null },
  });
  try {
    assert.deepEqual(
      await readOnly({ operation: "runtime_native_field", pane_id: "pane-a", field: "thinking" }),
      { ok: true, value: "medium" },
    );
    assert.deepEqual(probeCalls, [["pane-a", "codex", "thinking", "1:0"]]);
  } finally {
    delete globalThis.window;
  }
});

test("runtime_native_field:未知字段 / 未知 agent 一律 read_only_rejected", async () => {
  const bogus = await loadAgentProbeBridge({ agentId: "codex", probeResult: { value: "x", error: null } });
  try {
    assert.deepEqual(
      await bogus.readOnly({ operation: "runtime_native_field", pane_id: "pane-a", field: "bogus" }),
      { ok: false, code: "read_only_rejected" },
    );
    assert.deepEqual(bogus.probeCalls, []);
  } finally {
    delete globalThis.window;
  }
  const unknownAgent = await loadAgentProbeBridge({ agentId: "some-agent", probeResult: { value: "x", error: null } });
  try {
    assert.deepEqual(
      await unknownAgent.readOnly({ operation: "runtime_native_field", pane_id: "pane-a", field: "model" }),
      { ok: false, code: "read_only_rejected" },
    );
    assert.deepEqual(unknownAgent.probeCalls, []);
  } finally {
    delete globalThis.window;
  }
});

test("runtime_native_field:opencode 实例 + model 字段放行(Task 6L)", async () => {
  const { readOnly, probeCalls } = await loadAgentProbeBridge({
    agentId: "opencode",
    probeResult: { value: "kaya/live-a", error: null },
  });
  try {
    assert.deepEqual(
      await readOnly({ operation: "runtime_native_field", pane_id: "pane-a", field: "model" }),
      { ok: true, value: "kaya/live-a" },
    );
    // 探测 IPC 必须带**实例读出的 agent 身份**与实例代号(端到端身份闸)。
    assert.deepEqual(probeCalls, [["pane-a", "opencode", "model", "1:0"]]);
  } finally {
    delete globalThis.window;
  }
});

test("runtime_native_field:opencode 实例 + 闭集外字段拒绝(Task 6L)", async () => {
  for (const field of ["thinking", "permission", "bogus"]) {
    const { readOnly, probeCalls } = await loadAgentProbeBridge({
      agentId: "opencode",
      probeResult: { value: "x", error: null },
    });
    try {
      assert.deepEqual(
        await readOnly({ operation: "runtime_native_field", pane_id: "pane-a", field }),
        { ok: false, code: "read_only_rejected" },
      );
      assert.deepEqual(probeCalls, [], "闭集外不得发出探测 IPC");
    } finally {
      delete globalThis.window;
    }
  }
});

test('observation_feed 只调用固定只读 IPC 并剥离非闭集和多余正文', async () => {
  const source = readFileSync(new URL('./verify-scope.mjs', import.meta.url), 'utf8').replace(/^import .*;\n/gm, '');
  globalThis.window = {};
  const calls = [];
  const bridge = new Function('invoke', `${source}\nreturn window.__verifyReadOnly;`)(async (name) => {
    calls.push(name);
    return {epoch: 'e-1', revision: '8', gap: false, value: {initialized: true, instances: [{pane_id: 'pane-a', agent_id: 'codex', generation: 'g-1', session_id: 'session-a', projection: {activity: {effective_value: 'active', source: 'screen', observed_at_ms:123, text: 'secret'}, turn: 'running', extra: 'secret'}}]}};
  });
  try {
    const result = await bridge({operation: 'observation_feed'});
    assert.deepEqual(calls, ['agents_observation_feed_snapshot']);
    assert.deepEqual(result, {ok: true, value: {epoch: 'e-1', revision: '8', gap: false, initialized: true, instances: [{pane_id: 'pane-a', agent_id: 'codex', generation: 'g-1', session_id: 'session-a', activity: 'active', activity_source:'screen', turn: 'running'}]}});
    assert.deepEqual(await bridge({operation: 'observation_feed', field: 'secret'}), {ok: false, code: 'read_only_rejected'});
  } finally { delete globalThis.window; }
});

test('composer_ready 只调用验收专用闭集探针，必须传完整实例身份且只返回布尔', async () => {
  const source = readFileSync(new URL('./verify-scope.mjs', import.meta.url), 'utf8').replace(/^import .*;\n/gm, '');
  globalThis.window = {};
  const calls = [];
  const bridge = new Function('invoke', `${source}\nreturn window.__verifyReadOnly;`)(async (name, args) => { calls.push({name,args}); return true; });
  try {
    assert.deepEqual(await bridge({operation:'composer_ready',pane_id:'p',agent:'codex',generation:'1:2',session_id:'s'}), {ok:true,value:true});
    assert.deepEqual(calls, [{name:'verify_composer_ready',args:{tabId:'p',agentId:'codex',expectedGeneration:'1:2',expectedSession:'s'}}]);
    assert.deepEqual(await bridge({operation:'composer_ready',pane_id:'p',agent:'codex',generation:'1:2'}), {ok:false,code:'read_only_rejected'});
    assert.deepEqual(await bridge({operation:'composer_ready',pane_id:'p',agent:'other',generation:'1:2',session_id:'s'}), {ok:false,code:'read_only_rejected'});
  } finally { delete globalThis.window; }
});

test('composer_diagnostic 严格闭集，仅返回固定原因并要求完整实例身份', async () => {
  const source = readFileSync(new URL('./verify-scope.mjs', import.meta.url), 'utf8').replace(/^import .*;\n/gm, '');
  globalThis.window = {};
  const calls = [];
  let reply = 'input_unknown';
  const bridge = new Function('invoke', `${source}\nreturn window.__verifyReadOnly;`)(async (name, args) => { calls.push({name,args}); return reply; });
  const request = {operation:'composer_diagnostic',pane_id:'p',agent:'opencode',generation:'1:2',session_id:'s'};
  try {
    assert.deepEqual(await bridge(request), {ok:true,value:'input_unknown'});
    assert.deepEqual(calls, [{name:'verify_composer_diagnostic',args:{tabId:'p',agentId:'opencode',expectedGeneration:'1:2',expectedSession:'s'}}]);
    assert.deepEqual(await bridge({...request,session_id:undefined}), {ok:false,code:'read_only_rejected'});
    assert.deepEqual(await bridge({...request,agent:'other'}), {ok:false,code:'read_only_rejected'});
    reply = 'arbitrary screen text';
    assert.notEqual((await bridge(request)).ok, true);
  } finally { delete globalThis.window; }
});


test('screen_sample_age 仅传递同一身份的闭集 activity 和有界毫秒年龄', async () => {
  const source = readFileSync(new URL('./verify-scope.mjs', import.meta.url), 'utf8').replace(/^import .*;\n/gm, '');
  globalThis.window = {};
  let reply = {activity:'active',age_ms:2,epoch:'e',revision:'3'}; const calls=[];
  const bridge = new Function('invoke', `${source}\nreturn window.__verifyReadOnly;`)(async (name,args)=>{calls.push({name,args}); return reply;});
  const request = {operation:'screen_sample_age',pane_id:'p',agent:'opencode',generation:'1:2',session_id:'s'};
  try {
    assert.deepEqual(await bridge(request),{ok:true,value:{activity:'active',age_ms:2,epoch:'e',revision:'3'}});
    assert.deepEqual(calls,[{name:'verify_screen_sample_age',args:{tabId:'p',agentId:'opencode',expectedGeneration:'1:2',expectedSession:'s'}}]);
    assert.deepEqual(await bridge({...request,generation:undefined}),{ok:false,code:'read_only_rejected'});
    reply = null; assert.deepEqual(await bridge(request),{ok:true,value:null});
    for (const invalid of [{activity:'secret',age_ms:2,epoch:'e',revision:'3'},{activity:'active',age_ms:-1,epoch:'e',revision:'3'},{activity:'active',age_ms:1.1,epoch:'e',revision:'3'},{activity:'active',age_ms:30001,epoch:'e',revision:'3'},{activity:'active',age_ms:2,epoch:'e',revision:'18446744073709551616'},{activity:'active',age_ms:2,epoch:'e',revision:'3',text:'private'}]) {
      reply=invalid; assert.notEqual((await bridge(request)).ok,true);
    }
  } finally { delete globalThis.window; }
});

test('输入态采样与合成标记探针严格身份、DTO 和 marker 闭集',async()=>{
  const source=readFileSync(new URL('./verify-scope.mjs',import.meta.url),'utf8').replace(/^import .*;\n/gm,'');
  globalThis.window={};
  let reply={input_state:'non_empty',age_ms:2,epoch:'e',revision:'3'}; const calls=[];
  const bridge=new Function('invoke',`${source}\nreturn window.__verifyReadOnly;`)(async(name,args)=>{calls.push({name,args});return reply;});
  const base={pane_id:'p',agent:'codex',generation:'1:2',session_id:'s'};
  const marker='g2-0123456789abcdef0123456789abcdef';
  try {
    assert.deepEqual(await bridge({operation:'screen_input_sample_age',...base}),{ok:true,value:reply});
    assert.equal(calls[0].name,'verify_screen_input_sample_age');
    reply=true;
    assert.deepEqual(await bridge({operation:'synthetic_marker',...base,marker}),{ok:true,value:true});
    assert.deepEqual(calls[1],{name:'verify_synthetic_marker',args:{tabId:'p',agentId:'codex',expectedGeneration:'1:2',expectedSession:'s',marker}});
    assert.deepEqual(await bridge({operation:'synthetic_marker',...base,marker:'free text'}),{ok:false,code:'read_only_rejected'});
    assert.deepEqual(await bridge({operation:'screen_input_sample_age',...base,marker}),{ok:false,code:'read_only_rejected'});
    reply={input_state:'non_empty',age_ms:2,epoch:'e',revision:'3',text:'private'};
    assert.notEqual((await bridge({operation:'screen_input_sample_age',...base})).ok,true);
  } finally {delete globalThis.window;}
});

test('复合草稿检查点仅接受固定 marker 与同帧闭集 DTO',async()=>{
 const source=readFileSync(new URL('./verify-scope.mjs',import.meta.url),'utf8').replace(/^import .*;\n/gm,'');
 globalThis.window={};let reply={epoch:'e',revision:'3',age_ms:2,input_state:'unknown',activity:'unknown',marker:true};const calls=[];
 const bridge=new Function('invoke',`${source}\nreturn window.__verifyReadOnly;`)(async(name,args)=>{calls.push({name,args});return reply;});
 const marker='g2-0123456789abcdef0123456789abcdef';const base={operation:'draft_checkpoint',pane_id:'p',agent:'codex',generation:'1:2',session_id:'s',marker};
 try {
  assert.deepEqual(await bridge(base),{ok:true,value:reply});
  assert.equal(calls[0].name,'verify_draft_checkpoint');
  assert.deepEqual(await bridge({...base,marker:'free text'}),{ok:false,code:'read_only_rejected'});
  reply={...reply,marker:false};assert.notEqual((await bridge(base)).ok,true);
  reply=null;assert.deepEqual(await bridge(base),{ok:true,value:null});
 } finally {delete globalThis.window;}
});

test('复合检查点同次拒因仅允许固定码与恰当的结果臂',async()=>{
 const source=readFileSync(new URL('./verify-scope.mjs',import.meta.url),'utf8').replace(/^import .*;\n/gm,'');globalThis.window={};
 let reply={reason:'ready',checkpoint:{epoch:'e',revision:'3',age_ms:2,input_state:'unknown',activity:'unknown',marker:true}};const calls=[];
 const bridge=new Function('invoke',`${source}\nreturn window.__verifyReadOnly;`)(async(name,args)=>{calls.push({name,args});return reply;});
 const marker='g2-0123456789abcdef0123456789abcdef';const request={operation:'draft_checkpoint_diagnostic',pane_id:'p',agent:'codex',generation:'1:2',session_id:'s',marker};
 try {
  assert.deepEqual(await bridge(request),{ok:true,value:reply});assert.equal(calls[0].name,'verify_draft_checkpoint_diagnostic');
  const checkpoint=reply.checkpoint;
  reply={reason:'ready',checkpoint,layout:'footer_missing'};
  assert.deepEqual(await bridge(request),{ok:true,value:reply});
  reply={reason:'ready',checkpoint,layout:'private screen'};
  assert.notEqual((await bridge(request)).ok,true);
  reply={reason:'screen_sample_rejected',checkpoint:null,layout:'footer_missing'};
  assert.notEqual((await bridge(request)).ok,true);
  reply={reason:'marker_geometry_mismatch',checkpoint:null};assert.deepEqual(await bridge(request),{ok:true,value:reply});
  reply={reason:'watcher_capture_missing',checkpoint:null};assert.deepEqual(await bridge(request),{ok:true,value:reply});
  for(const invalid of [{reason:'private text',checkpoint:null},{reason:'ready',checkpoint:null},{reason:'source_busy_or_changed',checkpoint:{epoch:'e'}},{reason:'ready',checkpoint:{epoch:'e',revision:'3',age_ms:2,input_state:'unknown',activity:'unknown',marker:true,body:'private'}}]){reply=invalid;assert.notEqual((await bridge(request)).ok,true);}
 } finally {delete globalThis.window;}
});

test('OpenCode 几何探针限定身份与无正文闭集且不认可 ready', async () => {
  const source=readFileSync(new URL('./verify-scope.mjs',import.meta.url),'utf8').replace(/^import .*;\n/gm,'');
  globalThis.window={}; let reply='placeholder_shape'; const calls=[];
  const bridge=new Function('invoke',`${source}\nreturn window.__verifyReadOnly;`)(async (name,args)=>{calls.push({name,args});return reply;});
  const request={operation:'opencode_composer_geometry',pane_id:'p',agent:'opencode',generation:'1:2',session_id:'s'};
  try {
    assert.deepEqual(await bridge(request),{ok:true,value:'placeholder_shape'});
    assert.deepEqual(calls,[{name:'verify_opencode_composer_geometry',args:{tabId:'p',agentId:'opencode',expectedGeneration:'1:2',expectedSession:'s'}}]);
    for (const invalid of ['ready','empty','arbitrary content',{text:'private'}]) {reply=invalid;assert.notEqual((await bridge(request)).ok,true);}
    assert.deepEqual(await bridge({...request,agent:'codex'}),{ok:false,code:'read_only_rejected'});
    assert.deepEqual(await bridge({...request,session_id:undefined}),{ok:false,code:'read_only_rejected'});
  } finally {delete globalThis.window;}
});
