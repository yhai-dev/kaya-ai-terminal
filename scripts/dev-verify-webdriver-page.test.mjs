import { test } from "node:test";
import assert from "node:assert/strict";
import { mkdirSync, mkdtempSync, readFileSync, renameSync, rmSync, unlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { createPage, terminalType, terminalInputChunk } from "../tests/live/webdriver-page.mjs";
import { fixtureModelIds } from "../tests/live/scenarios/runtime-field.mjs";
import { ensureFixtureProvider as ensureSharedFixtureProvider } from "../tests/live/scenarios/runtime-field.mjs";

globalThis.KeyboardEvent ??= class {
  constructor(type, init) { this.type = type; this.key = init?.key; }
};
globalThis.InputEvent ??= class {
  constructor(type, init) { this.type = type; this.data = init?.data; this.inputType = init?.inputType; }
};

test("scenario diagnostics retain only stable testids, never free selectors", async () => {
  const browser = { $: () => ({}) };
  const page = await createPage({ browser });
  page.ui.byTestId("settings-model-enabled-0");
  assert.equal(page.ui.lastOperation, "settings-model-enabled-0");
  page.ui.markOperation("[data-secret]");
  assert.equal(page.ui.lastOperation, "invalid_operation");
});

test("terminal input failure identifies its fixed step without exposing response text", async () => {
  const browser = {
    $: () => ({ click: async () => { throw new TypeError("private driver detail"); } }),
  };
  await createPage({ browser });
  await assert.rejects(
    terminalType("pane-a", "cd ~\n", { signal: new AbortController().signal }),
    /verify_terminal_type_failed/,
  );
});
import { runKimiField, ensureFixtureProvider, prepareWorkspaceTab } from "../tests/live/scenarios/kimi.mjs";

test("workspace setup requires the actual isolated HOME instead of an arbitrary delay", async () => {
  const control = {
    isDisplayed: async () => true,
    click: async () => {},
    dispatchEvent: () => {},
    execute: async (script, value) => script(control, value),
  };
  let activeReads = 0;
  const browser = {
    $: () => control,
    $$: async () => [],
    performActions: async () => {},
    execute: async (script, overlay, value) => script(overlay, value),
    async executeAsync(script, request) {
      let result;
      await script(request, (value) => { result = value; });
      return result;
    },
  };
  globalThis.window = {
    __verifyReadOnly: async (request) => ({
      ok: true,
      value: request.operation === "active_pane"
        ? (++activeReads === 1 ? "pane-old" : "pane-new")
        : request.operation === "pane_session" ? true : "/checkout-not-home",
    }),
  };
  try {
    await createPage({ browser });
    await assert.rejects(
      prepareWorkspaceTab({ signal: new AbortController().signal, runHome: "/run/home", cwdTimeoutMs: 1 }),
      /wait_for_timeout/,
    );
  } finally {
    delete globalThis.window;
  }
});

test("workspace setup retries a transient driver's active-pane read without clicking twice", async () => {
  let clicks = 0;
  let beforeReads = 0;
  let afterReads = 0;
  const control = { isDisplayed: async () => true, click: async () => {} };
  const browser = {
    $: (selector) => selector.includes('tab-strip-new')
      ? {...control, click: async () => { clicks++; }}
      : control,
    $$: async () => [],
    async executeAsync(_script, request) {
      if (request.operation !== "active_pane") {
        return {ok: true, value: request.operation === "pane_session" ? true : "/run/home/work"};
      }
      const reads = clicks === 0 ? ++beforeReads : ++afterReads;
      if (reads === 1) throw new Error("verify_trace_rejected");
      return {ok: true, value: clicks === 0 ? null : "pane-new"};
    },
  };
  await createPage({browser});
  assert.equal(await prepareWorkspaceTab({runHome: "/run/home", workspaceCwd: "/run/home/work"}), "pane-new");
  assert.equal(clicks, 1);
  assert.equal(beforeReads, 2);
  assert.equal(afterReads, 2);
});

test("first fixture provider reaches the real add control with no existing model", async () => {
  const control = {
    isDisplayed: async () => true,
    click: async () => {},
  };
  const browser = {
    $: (selector) => selector.includes("settings-profile-add")
      ? { ...control, click: async () => { throw new Error("verify_test_add_reached"); } }
      : control,
    async executeAsync(script, request) {
      let result;
      await script(request, (value) => { result = value; });
      return result;
    },
  };
  globalThis.window = { __verifyReadOnly: async () => ({ ok: true, value: [] }) };
  try {
    await createPage({ browser });
    await assert.rejects(
      ensureFixtureProvider({
        signal: new AbortController().signal,
        fixtureOrigin: "http://127.0.0.1:4321",
        fixtureApiKey: "synthetic",
        fixtureModelCount: 20,
      }),
      /verify_test_add_reached/,
    );
  } finally {
    delete globalThis.window;
  }
});

test("fixture 的 20 模型按 catalog 排序让目标 live-b 落在最后", async () => {
  const ids = fixtureModelIds(20);
  assert.equal(ids.length, 20);
  assert.equal(new Set(ids).size, 20);
  assert.equal(ids[0], "live-a");
  assert.equal(ids.at(-1), "live-b");
  // I-1:目录 / alias 排序下 `live-a < live-a-filler-NN < live-b`;
  // 数组顺序必须**已经**是排序顺序(不是靠数组位置冒充目录证据)。
  assert.deepEqual([...ids].sort(), ids);
  assert.equal(ids.filter((id) => id.startsWith("live-a-filler-")).length, 18);
});

// —— I-1:目录顺序断言(库 ready ≠ 目标在末尾)——
//
// 旧实现只检查库里的 20 条都 ready 就返回,目录里 `live-b` 排在第二也
// 仍然「绿」。这条用 ready 的库 + **错误顺序**的 gateway catalog 复现:
// 旧实现直接 resolve,新实现必须 `verify_fixture_catalog_order`。
function readyFixtureModels() {
  return fixtureModelIds(20).map((id) => ({
    id,
    enabled: true,
    thinking: true,
    thinking_efforts: ["low", "medium", "high", "xhigh"],
  }));
}

function fixtureLibrary() {
  return [{
    id: "p_c3145c4d",
    name: "isolated mock",
    chat: { base_url: "http://127.0.0.1:4321/v1" },
    models: readyFixtureModels(),
  }];
}

function catalogRows(ids) {
  return ids.map((id) => ({ provider_id: "p_c3145c4d", model_id: id, alias: `kaya/${id}`, credential_ready: true }));
}

async function runSharedFixture(count, catalog) {
  const browser = {
    $: () => ({}),
    async executeAsync(script, request) {
      let result;
      await script(request, (value) => { result = value; });
      return result;
    },
  };
  globalThis.window = {
    __verifyReadOnly: async (request) => {
      if (request.operation === "model_library") return { ok: true, value: fixtureLibrary() };
      if (request.operation === "gateway_status") {
        if (catalog instanceof Error) throw catalog;
        return { ok: true, value: { catalog } };
      }
      return { ok: true, value: null };
    },
  };
  try {
    await createPage({ browser });
    await ensureSharedFixtureProvider({
      signal: new AbortController().signal,
      fixtureOrigin: "http://127.0.0.1:4321",
      fixtureApiKey: "synthetic",
      fixtureModelCount: count,
      fixtureCatalogTimeoutMs: 250,
    });
  } finally {
    delete globalThis.window;
  }
}

test("共享 fixture 的目录断言拒绝「库 ready 但目标不在末尾」(旧实现假绿)", async () => {
  const expected = fixtureModelIds(20);
  // 旧命名顺序:live-b 第二 —— 目标在首屏,不满足验收条件。
  const wrong = [expected[0], "live-b", ...expected.slice(1, -1)];
  await assert.rejects(runSharedFixture(20, catalogRows(wrong)), /verify_fixture_catalog_order/);
});

test("共享 fixture 的目录断言接受 live-a-filler-NN 的正确顺序(20 / 2)", async () => {
  await runSharedFixture(20, catalogRows(fixtureModelIds(20)));
  await runSharedFixture(2, catalogRows(fixtureModelIds(2)));
});

test("目录读失败保持 read_only_failed,不并成顺序失败", async () => {
  await assert.rejects(runSharedFixture(20, new Error("read_only_failed")), /read_only_failed/);
});

test("fixtureModelIds 对无效数量显式拒绝,不静默返回错误条数", async () => {
  // 旧实现 `Array.from({length: total - 2})` 把 total=1 / 2.5 / "20" 全部
  // 静默折成 2 条 —— 20 模型的验收条件会被悄悄缩回 2 条却仍然「绿」。
  for (const invalid of [undefined, 1, 0, -3, 2.5, "20", null]) {
    assert.throws(
      () => fixtureModelIds(invalid),
      /verify_fixture_model_count_invalid/,
      `fixtureModelIds(${JSON.stringify(invalid)}) 必须显式拒绝`,
    );
  }
  assert.deepEqual(fixtureModelIds(2), ["live-a", "live-b"]);
  assert.equal(fixtureModelIds(3).length, 3);
});

test("--all-agents 的共享 fixture 对四家都是显式 20 模型验收契约", async () => {
  const {
    ALL_AGENTS_FIELD_SCENARIOS,
    ACCEPTANCE_FIXTURE_MODEL_COUNT,
    BASELINE_FIXTURE_MODEL_COUNT,
    scenarioFixtureModelCount,
  } = await import("./dev-verify.mjs");
  assert.equal(ACCEPTANCE_FIXTURE_MODEL_COUNT, 20);
  // C 的基线必须**精确**是 2(两个目标模型);否则 C 的库形态会悄悄改变。
  assert.equal(BASELINE_FIXTURE_MODEL_COUNT, 2);
  assert.ok(BASELINE_FIXTURE_MODEL_COUNT < ACCEPTANCE_FIXTURE_MODEL_COUNT);
  // 24 个字段方向(四家 × 三字段 × 前向/返回)全部拿到同一个 20 模型条件。
  assert.equal(ALL_AGENTS_FIELD_SCENARIOS.length, 24);
  for (const id of ALL_AGENTS_FIELD_SCENARIOS) {
    assert.equal(scenarioFixtureModelCount(id), ACCEPTANCE_FIXTURE_MODEL_COUNT, id);
  }
  // setup 相(instances)同样显式 20:它们在字段场景之前就把库建好,
  // 漏掉任何一家都会让后面的字段场景静默复用一个「别家建的」库。
  for (const id of ["kimi-instances", "codex-instances", "claude-instances", "opencode-instances"]) {
    assert.equal(scenarioFixtureModelCount(id), ACCEPTANCE_FIXTURE_MODEL_COUNT, id);
  }
  // fresh-default(C)只比默认基线,不继承首屏外压力(明确的基线契约)。
  for (const id of ["fresh-default-kimi", "fresh-default-codex", "fresh-default-claude", "fresh-default-opencode"]) {
    assert.equal(scenarioFixtureModelCount(id), BASELINE_FIXTURE_MODEL_COUNT, id);
  }
  // 契约落到真正的模型表上:目标仍在最后(首屏外)。
  const ids = fixtureModelIds(scenarioFixtureModelCount("codex-model"));
  assert.equal(ids.length, 20);
  assert.equal(ids.at(-1), "live-b");
});

test("fixture provider 缺少显式模型数量时拒绝,不静默退回 2 模型", async () => {
  const control = {
    isDisplayed: async () => true,
    click: async () => { throw new Error("verify_test_add_reached"); },
  };
  const browser = {
    $: () => control,
    async executeAsync(script, request) {
      let result;
      await script(request, (value) => { result = value; });
      return result;
    },
  };
  globalThis.window = { __verifyReadOnly: async () => ({ ok: true, value: [] }) };
  try {
    await createPage({ browser });
    await assert.rejects(
      ensureFixtureProvider({ signal: new AbortController().signal, fixtureOrigin: "http://127.0.0.1:4321", fixtureApiKey: "synthetic" }),
      /verify_fixture_model_count_invalid/,
    );
    for (const invalid of [1, 2.5, "20", null]) {
      await assert.rejects(
        ensureFixtureProvider({
          signal: new AbortController().signal,
          fixtureOrigin: "http://127.0.0.1:4321",
          fixtureApiKey: "synthetic",
          fixtureModelCount: invalid,
        }),
        /verify_fixture_model_count_invalid/,
        `fixtureModelCount=${JSON.stringify(invalid)} 必须显式拒绝`,
      );
    }
  } finally {
    delete globalThis.window;
  }
});

test("provider setup clicks the visible add control in the narrow layout", async () => {
  const clicked = [];
  const browser = {
    $: (selector) => ({
      isDisplayed: async () => selector.includes("settings-profile-add-mobile"),
      click: async () => clicked.push(selector),
    }),
  };
  await createPage({ browser });
  const { ui } = await import("../tests/live/webdriver-page.mjs");
  await ui.clickFirstVisibleTestId(["settings-profile-add", "settings-profile-add-mobile"]);
  assert.deepEqual(clicked, ['[data-testid="settings-profile-add-mobile"]']);
});

test("provider setup selects an existing provider through the narrow picker", async () => {
  let selected = null;
  const clicked = [];
  const option = { getAttribute: async () => "provider-1" };
  const browser = {
    $: (selector) => ({
      isDisplayed: async () => selector.includes("settings-profile-picker-mobile"),
      click: async () => clicked.push(selector),
      $$: async (selector) => selector === "option" ? [option] : [],
      execute: async (_script, value) => { selected = value; },
    }),
  };
  await createPage({ browser });
  const { ui } = await import("../tests/live/webdriver-page.mjs");
  await ui.openProviderEditor("provider-1");
  assert.equal(selected, "provider-1");
  assert.deepEqual(clicked, []);
});

test("workspace waits for a real PTY session before sending input", async () => {
  const control = {
    isDisplayed: async () => true,
    click: async () => {},
    dispatchEvent: () => {},
    execute: async (script, value) => script(control, value),
  };
  let activeReads = 0;
  const browser = {
    $: () => control,
    $$: async () => [],
    performActions: async () => {},
    async executeAsync(script, request) {
      let result;
      await script(request, (value) => { result = value; });
      return result;
    },
  };
  globalThis.window = {
    __verifyReadOnly: async (request) => ({
      ok: true,
      value: request.operation === "active_pane"
        ? (++activeReads === 1 ? "pane-old" : "pane-new")
        : request.operation === "pane_session" ? false : "/run/home",
    }),
  };
  try {
    await createPage({ browser });
    await assert.rejects(
      prepareWorkspaceTab({ signal: new AbortController().signal, runHome: "/run/home", sessionTimeoutMs: 1 }),
      /wait_for_timeout/,
    );
  } finally {
    delete globalThis.window;
  }
});

test("Kimi model selection settles before the production save control is clicked", async () => {
  const order = [];
  // 保存后的输入检查只认**写结算**(见 terminal-write-log.mjs):假按键
  // 模拟 writeToShell 结算之后的生产诊断 input-settled。
  const runHome = mkdtempSync(join(tmpdir(), "kaya-kimi-input-"));
  mkdirSync(join(runHome, ".kaya", "logs"), { recursive: true });
  let selected = false;
  const option = { getAttribute: async () => "kaya/live-b" };
  const select = {
    isDisplayed: async () => true,
    $$: async () => [option],
    execute: async (script, value) => {
      // 原生 setter + change 事件:与用户点选同路径。
      await new Promise((resolve) => setTimeout(resolve, 20));
      selected = true;
      order.push("selected");
      return value;
    },
  };
  const save = {
    isDisplayed: async () => true,
    execute: async () => false,
    click: async () => { order.push("save"); },
  };
  const control = {
    isDisplayed: async () => true,
    click: async () => {},
    dispatchEvent: (event) => {
      if (event.type !== "beforeinput") return;
      writeAppLogLine(join(runHome, ".kaya", "logs"), "input-settled", "info", { pane_id: "pane-a", chars: 1, ok: true });
    },
    execute: async (script, value) => script(control, value),
  };
  const codingToggle = {
    isDisplayed: async () => true,
    getAttribute: async (name) => (name === "aria-pressed" ? "true" : null),
    click: async () => {},
  };
  const browser = {
    $: (selector) => {
      if (selector.includes("toast-warning")) return { isDisplayed: async () => false };
      if (selector.includes("-model-")) return select;
      if (selector.includes("-save-")) return save;
      if (selector.includes("coding-mode-toggle")) return codingToggle;
      return control;
    },
    performActions: async (actions) => {
      if (actions[0]?.actions?.[0]?.value !== "\uE003") return;
      writeAppLogLine(join(runHome, ".kaya", "logs"), "input-settled", "info", { pane_id: "pane-a", chars: 1, ok: true });
    },
    async executeAsync(script, request) {
      let result;
      await script(request, (value) => { result = value; });
      return result;
    },
  };
  let queueReads = 0;
  const models = fixtureModelIds(20).map((id) => ({
    id, enabled: true, thinking: true, thinking_efforts: ["low", "medium", "high", "xhigh"],
  }));
  globalThis.window = {
    __verifyReadOnly: async (request) => {
      const values = {
        auth_snapshot: { has_access: true },
        model_library: [{ id: "p_c3145c4d", name: "isolated mock", chat: { base_url: "http://127.0.0.1:4321/v1" }, models }],
        gateway_status: { catalog: catalogRows(fixtureModelIds(20)) },
        running_list: [
          { agentId: "kimi-code", paneId: "pane-a", seq: 1 },
          { agentId: "kimi-code", paneId: "pane-b", seq: 2 },
        ],
        running_get: {
          state: "idle",
          status: { model: `isolated mock (${selected ? "live-b" : "live-a"})`, thinking: "high", permission: "manual" },
        },
        runtime_config: null,
        model_overview: { bindings: { "kimi-code": { via_gateway: true, provider_id: "p1", model_id: "live-a" } } },
        agents_list: { agents: [{ id: "kimi-code", version: "fixture-version" }] },
      };
      if (request.operation === "runtime_config") {
        // 队列:先出现(pending),再消失(结算)。
        queueReads += 1;
        values.runtime_config = queueReads <= 2 ? { phase: "pending" } : null;
      }
      return { ok: true, value: values[request.operation] ?? null };
    },
  };
  try {
    await createPage({ browser });
    const evidence = await runKimiField(
      { signal: new AbortController().signal, fixtureModelCount: 20, runHome, inputObserveTimeoutMs: 200, inputFailureDrainMs: 80 },
      { field: "model", target: "live-b" },
    );
    assert.equal(evidence.applied, true);
    assert.deepEqual(order, ["selected", "save"]);
  } finally {
    delete globalThis.window;
    rmSync(runHome, { recursive: true, force: true });
  }
});

test("提交没有生效时不做保存后输入检查,保留 applyFirstError 证据", async () => {
  // 提交失败可能已隔离写域:这时再敲一次只会得到 verify_terminal_input_rejected,
  // 把真正的 applyFirstError 顶成笼统失败。契约:只在 outcome=applied 时做
  // 保存后输入检查,失败相位如实返回提交证据并显式标 skipped。
  let typed = 0;
  const option = { getAttribute: async () => "kaya/live-b" };
  const select = {
    isDisplayed: async () => true,
    $$: async () => [option],
    // 生产路径是「原生 setter + change 事件」;这里只记一次选择,
    // 提交结局由 runtime_config 的 error 相位决定。
    execute: async (_script, value) => value,
  };
  const save = { isDisplayed: async () => true, execute: async () => false, click: async () => {} };
  const control = {
    isDisplayed: async () => true,
    click: async () => {},
    dispatchEvent: (event) => { if (event.type === "beforeinput") typed += 1; },
    execute: async (script, value) => script(control, value),
  };
  const codingToggle = {
    isDisplayed: async () => true,
    getAttribute: async (name) => (name === "aria-pressed" ? "true" : null),
    click: async () => {},
  };
  const browser = {
    $: (selector) => {
      if (selector.includes("toast-warning")) return { isDisplayed: async () => false };
      if (selector.includes("-model-")) return select;
      if (selector.includes("-save-")) return save;
      if (selector.includes("coding-mode-toggle")) return codingToggle;
      return control;
    },
    performActions: async () => {},
    async executeAsync(script, request) {
      let result;
      await script(request, (value) => { result = value; });
      return result;
    },
  };
  const models = fixtureModelIds(20).map((id) => ({
    id, enabled: true, thinking: true, thinking_efforts: ["low", "medium", "high", "xhigh"],
  }));
  globalThis.window = {
    __verifyReadOnly: async (request) => {
      const values = {
        auth_snapshot: { has_access: true },
        model_library: [{ id: "p_c3145c4d", name: "isolated mock", chat: { base_url: "http://127.0.0.1:4321/v1" }, models }],
        gateway_status: { catalog: catalogRows(fixtureModelIds(20)) },
        running_list: [
          { agentId: "kimi-code", paneId: "pane-a", seq: 1 },
          { agentId: "kimi-code", paneId: "pane-b", seq: 2 },
        ],
        running_get: {
          state: "idle",
          status: { model: "isolated mock (live-a)", thinking: "high", permission: "manual" },
        },
        runtime_config: { phase: "error", error: "agent_runtime_verify_failed" },
        model_overview: { bindings: { "kimi-code": { via_gateway: true, provider_id: "p1", model_id: "live-a" } } },
        agents_list: { agents: [{ id: "kimi-code", version: "fixture-version" }] },
      };
      return { ok: true, value: values[request.operation] ?? null };
    },
  };
  try {
    await createPage({ browser });
    const evidence = await runKimiField(
      { signal: new AbortController().signal, fixtureModelCount: 20, runHome: "/run/home", inputObserveTimeoutMs: 150 },
      { field: "model", target: "live-b" },
    );
    assert.equal(evidence.applyOutcome, "error");
    assert.equal(evidence.applyFirstError, "agent_runtime_verify_failed");
    assert.deepEqual(evidence.inputCheck, { skipped: "apply_not_applied" });
    assert.equal(typed, 0, "提交失败后不得再往 agent 里敲字");
  } finally {
    delete globalThis.window;
  }
});

test("数据层读取失败不得变成 unsupported(读取失败 ≠ 目标不在闭集)", async () => {
  // 回归(scoped re-review N1):`gatewayStatus().catch(() => null)` 把**瞬时读取
  // 失败**与「目标确实不在闭集」合并成同一个 null → 场景抛
  // verify_target_not_in_closed_set → supervisor 报 unsupported(把一次读失败
  // 说成「字段不支持」)。只有**读成功**且确实没有 credential-ready 目标,
  // 才允许 unsupported;读失败必须保持 read_only_failed → not_proven。
  const control = { isDisplayed: async () => true, click: async () => {} };
  const codingToggle = {
    isDisplayed: async () => true,
    getAttribute: async (name) => (name === "aria-pressed" ? "true" : null),
    click: async () => {},
  };
  const browser = {
    $: (selector) => (selector.includes("coding-mode-toggle") ? codingToggle : control),
    async executeAsync(script, request) {
      let result;
      await script(request, (value) => { result = value; });
      return result;
    },
  };
  const models = fixtureModelIds(20).map((id) => ({
    id, enabled: true, thinking: true, thinking_efforts: ["low", "medium", "high", "xhigh"],
  }));
  let gatewayReads = 0;
  globalThis.window = {
    __verifyReadOnly: async (request) => {
      if (request.operation === "gateway_status") {
        gatewayReads += 1;
        // 第一次是 fixture 目录顺序断言(必须成功);之后的
        // `credentialReadyRows` 读取瞬时失败:bridge 把 {ok:false} 变成
        // read_only_failed 抛出。
        if (gatewayReads === 1) return { ok: true, value: { catalog: catalogRows(fixtureModelIds(20)) } };
        return { ok: false, code: "read_only_failed" };
      }
      const values = {
        auth_snapshot: { has_access: true },
        model_library: [{ id: "p_c3145c4d", name: "isolated mock", chat: { base_url: "http://127.0.0.1:4321/v1" }, models }],
        model_overview: { bindings: { "kimi-code": { via_gateway: true, provider_id: "p1", model_id: "live-a" } } },
        running_list: [
          { agentId: "kimi-code", paneId: "pane-a", seq: 1 },
          { agentId: "kimi-code", paneId: "pane-b", seq: 2 },
        ],
        running_get: {
          state: "idle",
          status: { model: "isolated mock (live-a)", thinking: "high", permission: "manual" },
        },
      };
      return { ok: true, value: values[request.operation] ?? null };
    },
  };
  try {
    await createPage({ browser });
    await assert.rejects(
      runKimiField(
        { signal: new AbortController().signal, fixtureModelCount: 20, runHome: "/run/home", inputObserveTimeoutMs: 200, inputFailureDrainMs: 80 },
        { field: "model", target: "live-b" },
      ),
      (error) => {
        assert.notEqual(
          error.message,
          "verify_target_not_in_closed_set",
          "读取失败不得被当成 unsupported(目标不在闭集)",
        );
        assert.match(error.message, /read_only_failed/);
        return true;
      },
    );
  } finally {
    delete globalThis.window;
  }
});

test("agent binding uses the visible Settings navigation instead of the hidden workspace rail", async () => {
  const clicked = [];
  const option = { getAttribute: async () => "fixture:live-a" };
  const browser = {
    $: (selector) => ({
      isDisplayed: async () => !selector.includes("confirm-dialog-ok") && !selector.includes("agent-gateway-loadfailed"),
      click: async () => {
        if (selector.includes("agents-btn")) throw new Error("hidden_workspace_rail");
        clicked.push(selector);
      },
      $$: async (selector) => selector === "option" ? [option] : [],
      execute: async () => {},
    }),
    async executeAsync(script, request) {
      let result;
      await script(request, (value) => { result = value; });
      return result;
    },
  };
  globalThis.window = {
    __verifyReadOnly: async (request) => ({
      ok: true,
      value: request.operation === "gateway_status"
        ? { catalog: [{ alias: "kaya/live-a", credential_ready: true }], port: 1234 }
        : { bindings: { "kimi-code": { via_gateway: true } } },
    }),
  };
  try {
    await createPage({ browser });
    const { bindKimiCode } = await import("../tests/live/scenarios/gateway.mjs");
    await bindKimiCode({ signal: new AbortController().signal });
    assert.deepEqual(clicked.slice(0, 3), [
      '[data-testid="settings-btn"]',
      '[data-testid="settings-nav-agents"]',
      '[data-testid="agent-card-kimi-code"]',
    ]);
  } finally {
    delete globalThis.window;
  }
});

test("Kimi launch keeps the menu open while asynchronous detection is pending", async () => {
  let menuClicks = 0;
  let launchClicks = 0;
  let menuGeneration = 0;
  let launchVisible = false;
  let launched = false;
  let activeReads = 0;
  const control = {
    isDisplayed: async () => true,
    click: async () => {},
    dispatchEvent: () => {},
    execute: async (script, value) => script(control, value),
  };
  const browser = {
    $: (selector) => selector.includes("tab-strip-launch-kimi-code") ? {
      isDisplayed: async () => launchVisible,
      click: async () => { launchClicks++; launched = true; },
    } : selector.includes("tab-strip-new-menu") ? {
      isDisplayed: async () => true,
      click: async () => {
        menuClicks++;
        const generation = ++menuGeneration;
        launchVisible = false;
        setTimeout(() => { if (generation === menuGeneration) launchVisible = true; }, 20);
      },
    } : control,
    $$: async () => [],
    performActions: async () => {},
    async executeAsync(script, request) {
      let result;
      await script(request, (value) => { result = value; });
      return result;
    },
  };
  globalThis.window = {
    __verifyReadOnly: async (request) => ({
      ok: true,
      value: request.operation === "active_pane"
        ? (++activeReads === 1 ? "pane-old" : "pane-new")
        : request.operation === "agents_list"
          ? { agents: [{ id: "kimi-code", installed: true, runtime_visible: true }], warnings: [] }
          : request.operation === "pane_session" ? true
            : request.operation === "pane_cwd" ? "/run/home"
              : request.operation === "running_list"
                ? (launched ? [{ agentId: "kimi-code", paneId: "pane-kimi", seq: 1 }] : [])
                : null,
    }),
  };
  try {
    await createPage({ browser });
    const { launchKimiTab } = await import("../tests/live/scenarios/kimi.mjs");
    const pane = await launchKimiTab({ signal: AbortSignal.timeout(1500), runHome: "/run/home" });
    assert.equal(pane, "pane-kimi");
    assert.equal(menuClicks, 1);
    assert.equal(launchClicks, 1);
  } finally {
    delete globalThis.window;
  }
});

// review（真实 run 61e868ec7039,codex-instances）:tab-strip 启动菜单必须
// **保持打开**等异步 agents 探测(生产 effect 在每次打开时清空列表并置
// loading;关闭菜单会递增 probeGeneration 作废在途结果)。旧实现「开→立刻
// 检查→关→sleep」在探测(~秒级 --version)完成前就关掉了菜单,永远看不到
// 启动项 → 90s 超时。这条契约对旧实现失败。
test("四家启动 tab 都保持菜单打开等异步探测,不再反复开关", async () => {
  const cases = [
    ["kimi.mjs", "kimi-code"],
    ["claude.mjs", "claude-code"],
    ["codex.mjs", "codex"],
    ["opencode.mjs", "opencode"],
  ];
  for (const [file, agentId] of cases) {
    const source = readFileSync(new URL(`../tests/live/scenarios/${file}`, import.meta.url), "utf8");
    assert.ok(
      source.includes("await launchAgentFromMenu(ctx, AGENT_ID);"),
      `${file}: 启动菜单必须走统一的有界保持打开入口`,
    );
    assert.ok(
      !source.includes('clickTestId("tab-strip-new-menu"'),
      `${file}: 不得在场景里自己开关菜单(关闭会作废在途探测)`,
    );
    assert.ok(
      !source.includes("tab-strip-launch-"),
      `${file}: 启动项等待必须由 launchAgentFromMenu 统一实现`,
    );
    assert.ok(
      new RegExp(`export const AGENT_ID = "${agentId}";`).test(source),
      `${file}: agent id 必须与 catalog 一致`,
    );
  }
});

// 行为回归:目标项在探测完成后才出现(菜单打开后 ~60ms),统一入口必须
// 只开一次菜单并等到它出现;旧式「开-查-关」会因为关闭作废探测而永远
// 看不到这一项。
// 真实 run 87d344afc694:kimi-model / kimi-permission / codex-model /
// opencode-model-return 与五个 return 都把「生产弹窗目录还没加载完」的空
// 候选回退读成了「没有这个目标」。证据:trace 里失败的 option 读取
// `bytes_out=90`(只有 keepCurrent 一项),成功的 kimi-thinking 是 406。
// 生产弹窗在 catalog 加载完成前就渲染空回退(model select 还处于 loading
// 禁用态),场景必须在读候选前等它真正就绪。
test("applyField 等弹窗候选真正加载后再读(不把 loading 当无候选)", async () => {
  const seen = [];
  let optionReads = 0;
  const option = (value) => ({ getAttribute: async () => value });
  const select = {
    isDisplayed: async () => true,
    $$: async () => {
      optionReads += 1;
      if (optionReads < 3) return [option("")]; // loading:只有 keepCurrent
      return [option(""), option("kaya/live-a"), option("kaya/live-b")];
    },
    execute: async (_script, value) => { seen.push(value); },
  };
  const save = {
    isDisplayed: async () => true,
    execute: async () => false,
    click: async () => {},
  };
  const codingToggle = {
    isDisplayed: async () => true,
    getAttribute: async (name) => (name === "aria-pressed" ? "true" : null),
    click: async () => {},
  };
  const control = { isDisplayed: async () => true, click: async () => {}, execute: async () => {} };
  const browser = {
    $: (selector) => {
      if (selector.includes("coding-mode-toggle")) return codingToggle;
      if (selector.includes("agent-runtime-config-model-")) return select;
      if (selector.includes("agent-runtime-config-save-")) return save;
      return control;
    },
    async executeAsync(script, request) {
      let result;
      await script(request, (value) => { result = value; });
      return result;
    },
  };
  let configReads = 0;
  globalThis.window = {
    __verifyReadOnly: async (request) => {
      if (request.operation === "runtime_config") {
        configReads += 1;
        return { ok: true, value: configReads <= 2 ? { phase: "pending" } : null };
      }
      return { ok: true, value: null };
    },
  };
  try {
    await createPage({ browser });
    const { applyField } = await import("../tests/live/scenarios/runtime-field.mjs");
    const result = await applyField({ signal: AbortSignal.timeout(10_000) }, "pane-a", "model", async (element) => {
      const values = await (await import("../tests/live/webdriver-page.mjs")).ui.optionValues(element);
      if (values.length === 0) throw new Error("verify_test_options_empty");
      seen.push(...values);
      await (await import("../tests/live/webdriver-page.mjs")).ui.selectOption(element, (candidate) => candidate.value === "kaya/live-b");
    });
    assert.equal(result.outcome, "applied");
    assert.ok(seen.includes("kaya/live-b"), `候选必须已加载:${JSON.stringify(seen)}`);
  } finally {
    delete globalThis.window;
  }
});

// 真实 run 87d344afc694:claude-model 的**只读**基线探测撞上写闸身份观察
// 窗口(agent_runtime_verify_failed + identity_transient_unavailable /
// identity_observation_window_exceeded,五次 ps 采样在 ≤1s 窗口内没完成),
// 之后才是 driver_picker_region_not_found —— 没有任何 picker 帧被读过,
// 所以不是「20 模型首屏外」问题。只读探测重试是安全的:bounded + 保留
// 最终错误。
test("claudeIdleRetryProbe:只读探测对 agent_runtime_verify_failed 有界重试", async () => {
  const { claudeIdleRetryProbe } = await import("../tests/live/scenarios/claude.mjs");
  let calls = 0;
  let settles = 0;
  let sleeps = 0;
  const result = await claudeIdleRetryProbe({
    probe: async () => {
      calls += 1;
      if (calls === 1) throw new Error("agent_runtime_verify_failed");
      return "kaya/live-a";
    },
    idleProofSettle: async () => { settles += 1; },
    retryCodes: ["agent_runtime_not_idle", "agent_runtime_verify_failed"],
    retryDelayMs: 10,
    sleep: async () => { sleeps += 1; },
  });
  assert.equal(result, "kaya/live-a");
  assert.equal(calls, 2);
  assert.equal(settles, 0, "非 not_idle 的重试不该等 idle 证明");
  assert.equal(sleeps, 1);
});

test("claudeIdleRetryProbe:不重试真实更换,且重试次数有界", async () => {
  const { claudeIdleRetryProbe } = await import("../tests/live/scenarios/claude.mjs");
  let changedCalls = 0;
  await assert.rejects(
    claudeIdleRetryProbe({
      probe: async () => { changedCalls += 1; throw new Error("agent_runtime_instance_changed"); },
      idleProofSettle: async () => {},
      retryCodes: ["agent_runtime_not_idle", "agent_runtime_verify_failed"],
    }),
    /agent_runtime_instance_changed/,
  );
  assert.equal(changedCalls, 1, "真实更换不得重试");

  let attempts = 0;
  let sleeps = 0;
  await assert.rejects(
    claudeIdleRetryProbe({
      probe: async () => { attempts += 1; throw new Error("agent_runtime_verify_failed"); },
      idleProofSettle: async () => {},
      attempts: 3,
      retryCodes: ["agent_runtime_verify_failed"],
      retryDelayMs: 10,
      sleep: async () => { sleeps += 1; },
    }),
    /agent_runtime_verify_failed/,
  );
  assert.equal(attempts, 3);
  assert.equal(sleeps, 2);
});

// 真实 run d8d9ebaf9dfd:claude 未安装时菜单项照常渲染,点击走的是生产
// 「未安装 → 打开安装页」分支(没有 agents 启动日志、没有新 pane、没有 pty),
// 场景却只能等 90s 报笼统的 claude-agent-pane 超时。启动入口必须先读
// **既有只读 agents_list**,用固定零正文码快速失败,不能把「没装」拖成超时。
function menuBrowser({ itemDelayMs = 60, hits } = {}) {
  let open = false;
  let itemVisible = false;
  let generation = 0;
  const menu = {
    isDisplayed: async () => true,
    click: async () => {
      hits.menu += 1;
      open = !open;
      const current = ++generation;
      itemVisible = false;
      if (!open) return;
      setTimeout(() => { if (current === generation) itemVisible = true; }, itemDelayMs);
    },
  };
  const launch = {
    isDisplayed: async () => open && itemVisible,
    click: async () => { hits.launch += 1; },
  };
  return { $: (selector) => (selector.includes("tab-strip-launch-") ? launch : menu) };
}

function agentsReadOnly(agents) {
  return async (request) => {
    if (request.operation === "agents_list") {
      if (agents === "reject") return { ok: false, code: "read_only_failed" };
      return { ok: true, value: { agents, warnings: [] } };
    }
    return { ok: true, value: null };
  };
}

test("launchAgentFromMenu:未安装的 agent 以固定码快速失败,不点菜单", async () => {
  const hits = { menu: 0, launch: 0 };
  const browser = { ...menuBrowser({ hits }), async executeAsync(script, request) {
    let result;
    await script(request, (value) => { result = value; });
    return result;
  } };
  globalThis.window = { __verifyReadOnly: agentsReadOnly([
    { id: "codex", installed: false, runtime_visible: null },
  ]) };
  try {
    await createPage({ browser });
    const { launchAgentFromMenu } = await import("../tests/live/scenarios/runtime-field.mjs");
    await assert.rejects(
      launchAgentFromMenu({ signal: AbortSignal.timeout(2_000) }, "codex"),
      /verify_agent_not_installed/,
    );
    assert.equal(hits.menu, 0, "未安装时不得点菜单(生产会跳转安装页)");
  } finally {
    delete globalThis.window;
  }
});

test("launchAgentFromMenu:目录里没有该 agent 时给固定码", async () => {
  const hits = { menu: 0, launch: 0 };
  const browser = { ...menuBrowser({ hits }), async executeAsync(script, request) {
    let result;
    await script(request, (value) => { result = value; });
    return result;
  } };
  globalThis.window = { __verifyReadOnly: agentsReadOnly([
    { id: "kimi-code", installed: true, runtime_visible: true },
  ]) };
  try {
    await createPage({ browser });
    const { launchAgentFromMenu } = await import("../tests/live/scenarios/runtime-field.mjs");
    await assert.rejects(
      launchAgentFromMenu({ signal: AbortSignal.timeout(2_000) }, "codex"),
      /verify_agent_not_listed/,
    );
  } finally {
    delete globalThis.window;
  }
});

test("launchAgentFromMenu:安装了但运行态 PATH 不可见时给固定码", async () => {
  const hits = { menu: 0, launch: 0 };
  const browser = { ...menuBrowser({ hits }), async executeAsync(script, request) {
    let result;
    await script(request, (value) => { result = value; });
    return result;
  } };
  globalThis.window = { __verifyReadOnly: agentsReadOnly([
    { id: "codex", installed: true, runtime_visible: false },
  ]) };
  try {
    await createPage({ browser });
    const { launchAgentFromMenu } = await import("../tests/live/scenarios/runtime-field.mjs");
    await assert.rejects(
      launchAgentFromMenu({ signal: AbortSignal.timeout(2_000) }, "codex"),
      /verify_agent_not_runtime_visible/,
    );
  } finally {
    delete globalThis.window;
  }
});

test("launchAgentFromMenu:目录读取失败保持 read_only_failed(不并成未安装)", async () => {
  const hits = { menu: 0, launch: 0 };
  const browser = { ...menuBrowser({ hits }), async executeAsync(script, request) {
    let result;
    await script(request, (value) => { result = value; });
    return result;
  } };
  globalThis.window = { __verifyReadOnly: agentsReadOnly("reject") };
  try {
    await createPage({ browser });
    const { launchAgentFromMenu } = await import("../tests/live/scenarios/runtime-field.mjs");
    await assert.rejects(
      launchAgentFromMenu({ signal: AbortSignal.timeout(2_000) }, "codex"),
      /read_only_failed/,
    );
  } finally {
    delete globalThis.window;
  }
});

test("launchAgentFromMenu 保持菜单打开直到启动项出现", async () => {
  const hits = { menu: 0, launch: 0 };
  const browser = {
    ...menuBrowser({ hits }),
    async executeAsync(script, request) {
      let result;
      await script(request, (value) => { result = value; });
      return result;
    },
  };
  globalThis.window = { __verifyReadOnly: agentsReadOnly([
    { id: "codex", installed: true, runtime_visible: true },
  ]) };
  try {
    await createPage({ browser });
    const { launchAgentFromMenu } = await import("../tests/live/scenarios/runtime-field.mjs");
    await launchAgentFromMenu({ signal: AbortSignal.timeout(5_000) }, "codex");
    assert.equal(hits.menu, 1, "只开一次菜单");
    assert.equal(hits.launch, 1, "探测完成后点真实启动项");
  } finally {
    delete globalThis.window;
  }
});

// review（真实 run fdfc11fa2bcf,codex-instances）:provider 编辑器入口不得
// 直接点 `settings-profile-item-*`。窄屏下那个列表项不可见,只有
// `ui.openProviderEditor`（桌面项可见 → 点它;否则走 mobile picker）兼容
// 两种布局。这条契约对旧实现失败（codex.mjs 第 128 行直接 clickTestId）。
test("场景不得绕过 openProviderEditor 直接点 provider 列表项", async () => {
  const files = [
    "kimi.mjs",
    "claude.mjs",
    "codex.mjs",
    "opencode.mjs",
    "fresh-default.mjs",
    "gateway.mjs",
    "runtime-field.mjs",
  ];
  for (const file of files) {
    const source = readFileSync(new URL(`../tests/live/scenarios/${file}`, import.meta.url), "utf8");
    assert.ok(
      !source.includes("settings-profile-item-${"),
      `${file}: provider 编辑器必须走 ui.openProviderEditor(窄屏 picker 兼容)`,
    );
  }
});

// 行为回归:桌面列表项不可见时,受控初始思考档必须经 mobile picker 打开
// 编辑器并完成保存;旧实现会卡在 wait_for_timeout:settings-profile-item-*。
test("ensureFixtureThinkingDefault 在窄屏下走 mobile provider picker", async () => {
  const selected = [];
  const clicked = [];
  const option = { getAttribute: async () => "p1" };
  const element = (selector) => ({
    isDisplayed: async () => true,
    click: async () => clicked.push(selector),
    execute: async () => {},
  });
  const effort = {
    isDisplayed: async () => true,
    $$: async () => [{ getAttribute: async () => "medium" }],
    execute: async (_script, value) => { selected.push(value); },
  };
  const picker = {
    isDisplayed: async () => true,
    $$: async () => [option],
    execute: async (_script, value) => { selected.push(value); },
  };
  const modelId = {
    isDisplayed: async () => true,
    getValue: async () => "live-a",
  };
  const browser = {
    $: (selector) => {
      if (selector.includes("settings-profile-item-")) return { isDisplayed: async () => false };
      if (selector.includes("settings-profile-picker-mobile")) return picker;
      if (selector.includes("settings-model-effort-default-")) return effort;
      if (selector.includes("settings-model-id-0")) return modelId;
      // 其它模型行不可见:行扫描在第一行之后停止（与真实单行 fixture 一致）。
      if (selector.includes("settings-model-id-")) return { isDisplayed: async () => false };
      // 其它 testid（settings-btn / settings-nav-models / save / 模型行）
      return element(selector);
    },
    async executeAsync(script, request) {
      let result;
      await script(request, (value) => { result = value; });
      return result;
    },
  };
  let saved = false;
  globalThis.window = {
    __verifyReadOnly: async (request) => {
      if (request.operation === "model_library") {
        return {
          ok: true,
          value: [{
            id: "p1",
            name: "isolated mock",
            chat: { base_url: "http://127.0.0.1:4321/v1" },
            models: [{ id: "live-a", thinking_default: saved ? "medium" : "high" }],
          }],
        };
      }
      return { ok: true, value: null };
    },
  };
  try {
    await createPage({ browser });
    const { ensureFixtureThinkingDefault } = await import("../tests/live/scenarios/codex.mjs");
    // 保存按钮点击即视为「已把 medium 写回库」。
    const originalClick = browser.$;
    browser.$ = (selector) => {
      const el = originalClick(selector);
      if (selector.includes("settings-detail-save")) {
        return { ...el, click: async () => { saved = true; clicked.push(selector); } };
      }
      return el;
    };
    await ensureFixtureThinkingDefault({ signal: AbortSignal.timeout(5_000) });
    assert.ok(selected.includes("p1"), "必须经 mobile picker 选中 provider");
    assert.ok(clicked.some((selector) => selector.includes("settings-detail-save")), "必须点保存");
  } finally {
    delete globalThis.window;
  }
});

// review I5:四家字段场景的保存后输入检查必须走**同一个**入口,不能各写
// 一份门禁(漏一家 / 门禁漂移都不会被发现)。表驱动按文件断言。
test("四家字段场景共用同一保存后输入检查入口(表驱动契约)", async () => {
  const cases = [
    ["kimi.mjs", 1],
    ["claude.mjs", 2],
    ["codex.mjs", 2],
    ["opencode.mjs", 2],
  ];
  for (const [file, expected] of cases) {
    const source = readFileSync(new URL(`../tests/live/scenarios/${file}`, import.meta.url), "utf8");
    const calls = source.match(/const inputCheck = await postSaveInputCheck\(ctx, aPane, apply\);/g) ?? [];
    assert.equal(calls.length, expected, `${file}: 每条字段路径都必须走统一入口`);
    assert.equal((source.match(/^  postSaveInputCheck,$/gm) ?? []).length, 1, `${file}: 只导入一次`);
    assert.ok(source.includes("inputCheck,"), `${file}: 证据必须带回 inputCheck`);
    assert.ok(!source.includes("verifyTerminalInput(ctx"), `${file}: 不得绕过统一入口`);
  }
});

// —— 保存后输入检查:以**写结算**为证(review C1) ——
//
// `input-diag` 在 `writeToShell` **调用之前**落盘(Terminal.tsx),只证明
// 按键走到了发送路径 —— 不是写完成证据。验收判据改为:
//   - 正向:生产 DEV-only 诊断 `input-settled`(只在 writeToShell 的 promise
//     resolve 之后写,payload `{pane_id, chars, ok:true}`,零正文);
//   - 负向:同一 pane 的 `pty-write-failed`;
//   - 两者都按 pane 精确归属,读不到正向证据 = fail-closed(不给绿)。
// toast 与 `input-diag` 都不再参与判定(不得靠 1.5s drain / toast 基线)。

function writeAppLogLine(logsDir, tag, level, payload) {
  const stamp = new Date().toISOString().slice(0, 10);
  writeFileSync(
    join(logsDir, `app-${stamp}.jsonl`),
    `${JSON.stringify({ ts: new Date().toISOString(), tag, level, payload })}\n`,
    { flag: "a" },
  );
}

// 假页面:把 beforeinput / Backspace 翻译成**结算之后**的生产诊断
// (input-settled 或 pty-write-failed),写盘延迟模拟异步结算。
function terminalInputHarness({
  settlePane = "pane-a",
  failPane = "pane-a",
  extraFailPane = null,
  failType = false,
  failBackspace = false,
  silent = false,
  legacyDiagOnly = false,
  toast = false,
  writeDelayMs = 10,
} = {}) {
  const dir = mkdtempSync(join(tmpdir(), "kaya-input-"));
  const logsDir = join(dir, ".kaya", "logs");
  mkdirSync(logsDir, { recursive: true });
  const phases = [];
  let toastVisible = toast;
  const settle = (failed) => {
    if (silent) return;
    if (legacyDiagOnly) {
      // 旧信号:只证明按键进了发送路径(不是写完成)。
      writeAppLogLine(logsDir, "input-diag", "info", { seq: phases.length + 1, tMs: 1, chars: 1 });
      return;
    }
    if (failed) {
      writeAppLogLine(logsDir, "pty-write-failed", "warn", {
        pane_id: failPane, chars: 1, error: "write_domain_busy:终端正忙",
      });
      return;
    }
    writeAppLogLine(logsDir, "input-settled", "info", { pane_id: settlePane, chars: 1, ok: true });
    if (extraFailPane) {
      // 另一个 pane 的失败行:用于证明归属是 pane 精确的。
      writeAppLogLine(logsDir, "pty-write-failed", "warn", {
        pane_id: extraFailPane, chars: 1, error: "write_domain_busy:终端正忙",
      });
    }
  };
  const overlay = {
    isDisplayed: async () => true,
    click: async () => {},
    dispatchEvent: (event) => {
      if (event.type !== "beforeinput") return;
      phases.push("type");
      setTimeout(() => settle(failType), writeDelayMs);
    },
    execute: async (script, value) => script(overlay, value),
  };
  const control = { isDisplayed: async () => true, click: async () => {}, execute: async () => {} };
  const browser = {
    $: (selector) => {
      if (selector.includes("textarea.terminal-overlay")) return overlay;
      if (selector.includes("toast-warning")) return { isDisplayed: async () => toastVisible };
      return control;
    },
    performActions: async (actions) => {
      if (actions[0]?.actions?.[0]?.value !== "\uE003") return;
      phases.push("backspace");
      setTimeout(() => settle(failBackspace), writeDelayMs);
    },
    async executeAsync(script, request) {
      let result;
      await script(request, (value) => { result = value; });
      return result;
    },
  };
  return {
    dir,
    logsDir,
    browser,
    phases,
    showToast: () => { toastVisible = true; },
    cleanup: () => rmSync(dir, { recursive: true, force: true }),
  };
}

test("保存后输入检查只认写结算(input-settled),不认发送前的 input-diag", async () => {
  const harness = terminalInputHarness();
  try {
    await createPage({ browser: harness.browser });
    const { verifyTerminalInput } = await import("../tests/live/scenarios/runtime-field.mjs");
    const evidence = await verifyTerminalInput({ signal: new AbortController().signal, runHome: harness.dir }, "pane-a");
    assert.deepEqual(harness.phases, ["type", "backspace"]);
    assert.deepEqual(evidence, { checks: 2, settlement: "input-settled", rejected: false });
  } finally {
    delete globalThis.window;
    harness.cleanup();
  }
});

test("只有 input-diag(没有结算行)时必须 fail-closed,不假装写成功", async () => {
  const harness = terminalInputHarness({ legacyDiagOnly: true });
  try {
    await createPage({ browser: harness.browser });
    const { verifyTerminalInput } = await import("../tests/live/scenarios/runtime-field.mjs");
    await assert.rejects(
      verifyTerminalInput({ signal: new AbortController().signal, runHome: harness.dir, inputObserveTimeoutMs: 250 }, "pane-a"),
      /verify_terminal_input_unobserved/,
    );
  } finally {
    delete globalThis.window;
    harness.cleanup();
  }
});

test("保存后输入检查:同 pane 的 pty-write-failed 判 rejected(无 toast 也算)", async () => {
  const harness = terminalInputHarness({ failType: true, toast: false });
  try {
    await createPage({ browser: harness.browser });
    const { verifyTerminalInput } = await import("../tests/live/scenarios/runtime-field.mjs");
    await assert.rejects(
      verifyTerminalInput({ signal: new AbortController().signal, runHome: harness.dir }, "pane-a"),
      /verify_terminal_input_rejected/,
    );
  } finally {
    delete globalThis.window;
    harness.cleanup();
  }
});

test("保存后输入的 Backspace 写失败同样判 rejected,不留未经观察的脏输入", async () => {
  const harness = terminalInputHarness({ failBackspace: true });
  try {
    await createPage({ browser: harness.browser });
    const { verifyTerminalInput } = await import("../tests/live/scenarios/runtime-field.mjs");
    await assert.rejects(
      verifyTerminalInput({ signal: new AbortController().signal, runHome: harness.dir }, "pane-a"),
      /verify_terminal_input_rejected/,
    );
    assert.deepEqual(harness.phases, ["type", "backspace"]);
  } finally {
    delete globalThis.window;
    harness.cleanup();
  }
});

test("保存后输入读不到写结算时 fail-closed,不把未观察当成功", async () => {
  const harness = terminalInputHarness({ silent: true });
  try {
    await createPage({ browser: harness.browser });
    const { verifyTerminalInput } = await import("../tests/live/scenarios/runtime-field.mjs");
    await assert.rejects(
      verifyTerminalInput({ signal: new AbortController().signal, runHome: harness.dir, inputObserveTimeoutMs: 250 }, "pane-a"),
      /verify_terminal_input_unobserved/,
    );
  } finally {
    delete globalThis.window;
    harness.cleanup();
  }
});

test("toast 不是写结算证据:只有 toast 时 fail-closed,不判成功也不判 rejected", async () => {
  const harness = terminalInputHarness({ silent: true, toast: true });
  try {
    await createPage({ browser: harness.browser });
    const { verifyTerminalInput } = await import("../tests/live/scenarios/runtime-field.mjs");
    await assert.rejects(
      verifyTerminalInput({ signal: new AbortController().signal, runHome: harness.dir, inputObserveTimeoutMs: 250 }, "pane-a"),
      /verify_terminal_input_unobserved/,
    );
  } finally {
    delete globalThis.window;
    harness.cleanup();
  }
});

test("写结算与失败都按 pane 精确归属(别家的行不算)", async () => {
  const harness = terminalInputHarness({ settlePane: "pane-a", extraFailPane: "pane-b" });
  try {
    await createPage({ browser: harness.browser });
    const { verifyTerminalInput } = await import("../tests/live/scenarios/runtime-field.mjs");
    const evidence = await verifyTerminalInput({ signal: new AbortController().signal, runHome: harness.dir }, "pane-a");
    assert.deepEqual(evidence, { checks: 2, settlement: "input-settled", rejected: false });
  } finally {
    delete globalThis.window;
    harness.cleanup();
  }
});

// —— 写日志读取:增量 + 截断安全(review I2) ——
//
// 旧实现每 50ms 整文件读 + 全量 JSON 解析。新契约只读**新增字节**,且
// 截断 / 同名重建时整轮标记 invalidated(fail-closed,不把重写当成新结算)。

function writeLogIo({ names = ["app-2026-11-17.jsonl"], sizes = {}, chunks = {}, listDirCalls, readFromCalls } = {}) {
  const reads = [];
  return {
    io: {
      listDir: (dir) => {
        listDirCalls?.push(dir);
        return names;
      },
      fileStat: (path) => {
        const name = path.split("/").pop();
        return { size: sizes[name] ?? 0, identity: `mock:${name}` };
      },
      readFrom: (path, offset) => {
        const name = path.split("/").pop();
        reads.push([name, offset]);
        readFromCalls?.push([name, offset]);
        const steps = chunks[name] ?? [];
        const step = steps.find((entry) => entry.from === offset) ?? steps.at(-1) ?? { text: "", offset };
        return {
          text: step.text ?? "",
          offset: step.to ?? offset,
          truncated: step.truncated === true,
          identity: step.identity ?? `mock:${name}`,
        };
      },
    },
    reads,
  };
}

test("写日志读取只消费新增字节(不重复解析整文件)", async () => {
  const { createWriteLogCursor, readTerminalWriteState } = await import("../tests/live/scenarios/terminal-write-log.mjs");
  const cursor = createWriteLogCursor();
  const name = "app-2026-11-17.jsonl";
  const { io, reads } = writeLogIo({
    names: [name],
    chunks: {
      [name]: [
        { from: 0, text: `${JSON.stringify({ tag: "input-settled", payload: { pane_id: "pane-a", chars: 1, ok: true } })}\n`, to: 90 },
        { from: 90, text: `${JSON.stringify({ tag: "input-settled", payload: { pane_id: "pane-a", chars: 1, ok: true } })}\n`, to: 180 },
      ],
    },
  });
  const first = readTerminalWriteState("/logs", "pane-a", { cursor, io });
  assert.equal(first.settled, 1);
  const second = readTerminalWriteState("/logs", "pane-a", { cursor, io });
  assert.equal(second.settled, 2);
  assert.deepEqual(reads, [[name, 0], [name, 90]]);
});

test("基线游标定位 EOF:历史结算行不计入,只统计新行", async () => {
  const { primeWriteLogCursor, readTerminalWriteState } = await import("../tests/live/scenarios/terminal-write-log.mjs");
  const name = "app-2026-11-17.jsonl";
  const line = `${JSON.stringify({ tag: "input-settled", payload: { pane_id: "pane-a", chars: 1, ok: true } })}\n`;
  const { io, reads } = writeLogIo({
    names: [name],
    sizes: { [name]: 100 },
    chunks: { [name]: [{ from: 100, text: line, to: 100 + line.length }] },
  });
  const cursor = primeWriteLogCursor("/logs", { io });
  // 历史(0..100)从未被解析 —— 基线是 O(1) 的 stat,不是整文件读。
  const state = readTerminalWriteState("/logs", "pane-a", { cursor, io });
  assert.equal(state.settled, 1);
  assert.deepEqual(reads, [[name, 100]]);
});

test("写日志轮转只读最近两个日文件", async () => {
  const { createWriteLogCursor, readTerminalWriteState } = await import("../tests/live/scenarios/terminal-write-log.mjs");
  const cursor = createWriteLogCursor();
  const names = ["app-2026-11-15.jsonl", "app-2026-11-16.jsonl", "app-2026-11-17.jsonl"];
  const { io, reads } = writeLogIo({ names });
  const state = readTerminalWriteState("/logs", "pane-a", { cursor, io });
  assert.equal(state.settled, 0);
  assert.deepEqual(reads.map(([name]) => name), names.slice(-2));
});

test("写日志截断 / 同名重建时整轮 invalidated(fail-closed)", async () => {
  const { createWriteLogCursor, readTerminalWriteState, waitTerminalWriteSettled } = await import("../tests/live/scenarios/terminal-write-log.mjs");
  const cursor = createWriteLogCursor();
  const name = "app-2026-11-17.jsonl";
  const { io } = writeLogIo({
    names: [name],
    chunks: {
      [name]: [{ from: 0, text: "", to: 500 }, { from: 0, text: "", to: 10, truncated: true }],
    },
  });
  readTerminalWriteState("/logs", "pane-a", { cursor, io });
  const state = readTerminalWriteState("/logs", "pane-a", { cursor, io });
  assert.equal(state.invalidated, true);
  // 截断轮次即便已经开始等待,也必须立刻 fail-closed(不给成功)。
  const truncated = writeLogIo({
    names: [name],
    chunks: { [name]: [{ from: 0, text: "", to: 10, truncated: true }] },
  });
  await assert.rejects(
    waitTerminalWriteSettled({
      logsDir: "/logs",
      paneId: "pane-a",
      before: { settled: 0, failed: 0 },
      timeoutMs: 500,
      io: { ...truncated.io, sleep: async () => {} },
    }),
    /verify_terminal_input_unobserved/,
  );
});

test("真实日志文件消失及同名重建必须失效,旧结算行不得冒充新成功", async () => {
  const { primeWriteLogCursor, readTerminalWriteState, waitTerminalWriteSettled } = await import("../tests/live/scenarios/terminal-write-log.mjs");
  const dir = mkdtempSync(join(tmpdir(), "kaya-write-log-replace-"));
  const name = "app-2026-11-17.jsonl";
  const path = join(dir, name);
  const oldLine = `${JSON.stringify({ tag: "input-settled", payload: { pane_id: "pane-a", chars: 1, ok: true } })}\n`;
  try {
    writeFileSync(path, oldLine);
    const cursor = primeWriteLogCursor(dir);
    unlinkSync(path);
    const missing = readTerminalWriteState(dir, "pane-a", { cursor });
    assert.equal(missing.invalidated, true, "已跟踪文件消失必须立即 fail-closed");

    writeFileSync(path, oldLine);
    const recreated = readTerminalWriteState(dir, "pane-a", { cursor });
    assert.equal(recreated.invalidated, true);
    assert.equal(recreated.settled, 0, "同名重建的旧行不得计入新结算");
    await assert.rejects(
      waitTerminalWriteSettled({
        logsDir: dir,
        paneId: "pane-a",
        before: { settled: 0, failed: 0 },
        cursor,
        timeoutMs: 500,
        io: { sleep: async () => {} },
      }),
      /verify_terminal_input_unobserved/,
    );

    const directoryCursor = primeWriteLogCursor(dir);
    rmSync(dir, { recursive: true });
    assert.equal(
      readTerminalWriteState(dir, "pane-a", { cursor: directoryCursor }).invalidated,
      true,
      "整个日志目录消失同样不得保留旧游标",
    );
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("真实日志同名原子替换即使大小不变也必须失效", async () => {
  const { primeWriteLogCursor, readTerminalWriteState } = await import("../tests/live/scenarios/terminal-write-log.mjs");
  const dir = mkdtempSync(join(tmpdir(), "kaya-write-log-identity-"));
  const path = join(dir, "app-2026-11-17.jsonl");
  const replacement = join(dir, "replacement.jsonl");
  const oldLine = `${JSON.stringify({ tag: "input-settled", payload: { pane_id: "pane-a", chars: 1, ok: true } })}\n`;
  try {
    writeFileSync(path, oldLine);
    const cursor = primeWriteLogCursor(dir);
    writeFileSync(replacement, oldLine);
    renameSync(replacement, path);
    const state = readTerminalWriteState(dir, "pane-a", { cursor });
    assert.equal(state.invalidated, true, "文件身份变化必须 fail-closed");
    assert.equal(state.settled, 0, "替换文件里的历史行不得计入新结算");
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("写日志只解析完整行(半行留到下轮)", async () => {
  const { createWriteLogCursor, readTerminalWriteState } = await import("../tests/live/scenarios/terminal-write-log.mjs");
  const cursor = createWriteLogCursor();
  const name = "app-2026-11-17.jsonl";
  const line = `${JSON.stringify({ tag: "input-settled", payload: { pane_id: "pane-a", chars: 1, ok: true } })}\n`;
  const { io } = writeLogIo({
    names: [name],
    chunks: {
      [name]: [
        { from: 0, text: line.slice(0, 20), to: 20 },
        { from: 20, text: line.slice(20), to: line.length },
      ],
    },
  });
  assert.equal(readTerminalWriteState("/logs", "pane-a", { cursor, io }).settled, 0);
  assert.equal(readTerminalWriteState("/logs", "pane-a", { cursor, io }).settled, 1);
});

test("L249: 写结算只关联游标之后的 input-diag seq 且只认 direct_ui，拒绝 xterm_reply 与游标前序号", async () => {
  const { primeWriteLogCursor, readTerminalWriteState } = await import("../tests/live/scenarios/terminal-write-log.mjs");
  const name = "app-2026-11-17.jsonl";
  const line = (tag, payload) => `${JSON.stringify({ ts: "2026-11-17T00:00:10.000Z", tag, payload })}\n`;
  // 游标前只看到 seq=1，游标后有 xterm_reply(seq=2)、pre-prime seq=1 结算、以及真正的 direct_ui(seq=3)。
  const chunk1 = [
    line("input-diag", { seq: 2, tMs: 100, chars: 3 }),
    line("input-settled", { pane_id: "pane-a", chars: 3, ok: true, source: "xterm_reply", input_diag_seq: 2 }),
    line("input-settled", { pane_id: "pane-a", chars: 1, ok: true, source: "direct_ui", input_diag_seq: 1 }),
  ].join("");
  const chunk2 = [
    line("input-diag", { seq: 3, tMs: 200, chars: 1 }),
    line("input-settled", { pane_id: "pane-a", chars: 1, ok: true, source: "direct_ui", input_diag_seq: 3 }),
  ].join("");
  const { io } = writeLogIo({
    names: [name],
    sizes: { [name]: 50 },
    chunks: {
      [name]: [
        { from: 50, text: chunk1, to: 50 + chunk1.length },
        { from: 50 + chunk1.length, text: chunk2, to: 50 + chunk1.length + chunk2.length },
      ],
    },
  });
  const cursor = primeWriteLogCursor("/logs", { io });
  assert.equal(readTerminalWriteState("/logs", "pane-a", { cursor, io }).settled, 0);
  assert.equal(readTerminalWriteState("/logs", "pane-a", { cursor, io }).settled, 1);
});

test("L250: 游标前 60s 内已有 pty-write-failed 时超时分类为 verify_terminal_input_unobserved_throttled", async () => {
  const {
    TERMINAL_INPUT_UNOBSERVED_THROTTLED,
    primeWriteLogCursor,
    waitTerminalWriteSettled,
  } = await import("../tests/live/scenarios/terminal-write-log.mjs");
  const dir = mkdtempSync(join(tmpdir(), "kaya-write-log-throttle-"));
  const logsDir = join(dir, ".kaya", "logs");
  mkdirSync(logsDir, { recursive: true });
  const stamp = "2026-11-17";
  const path = join(logsDir, `app-${stamp}.jsonl`);
  const failAt = Date.parse("2026-11-17T10:00:00.000Z");
  try {
    writeFileSync(
      path,
      `${JSON.stringify({
        ts: "2026-11-17T10:00:00.000Z",
        tag: "pty-write-failed",
        level: "warn",
        payload: { pane_id: "pane-a", chars: 1, error: "session_disconnected" },
      })}\n`,
    );
    const cursor = primeWriteLogCursor(logsDir);
    const before = { settled: 0, failed: 0 };

    // 1) 同 pane 在 60s 节流窗内超时 -> 精确分类为 throttled（仍 fail-closed）
    let tActive = failAt + 20_000;
    await assert.rejects(
      waitTerminalWriteSettled({
        logsDir,
        paneId: "pane-a",
        before,
        cursor,
        timeoutMs: 100,
        pollMs: 10,
        io: { now: () => (tActive += 60), sleep: async () => {} },
      }),
      { message: TERMINAL_INPUT_UNOBSERVED_THROTTLED },
    );

    // 2) 不同 pane 不受 pane-a 节流影响 -> 普通 verify_terminal_input_unobserved
    let tOther = failAt + 20_000;
    await assert.rejects(
      waitTerminalWriteSettled({
        logsDir,
        paneId: "pane-b",
        before,
        cursor,
        timeoutMs: 100,
        pollMs: 10,
        io: { now: () => (tOther += 60), sleep: async () => {} },
      }),
      { message: "verify_terminal_input_unobserved" },
    );

    // 3) 超过 60s 节流窗 -> 普通 verify_terminal_input_unobserved
    let tExpired = failAt + 61_000;
    await assert.rejects(
      waitTerminalWriteSettled({
        logsDir,
        paneId: "pane-a",
        before,
        cursor,
        timeoutMs: 100,
        pollMs: 10,
        io: { now: () => (tExpired += 60), sleep: async () => {} },
      }),
      { message: "verify_terminal_input_unobserved" },
    );

    // 4) 窗口内增量读到更新的 pty-write-failed 时刷新 preWindowLastFailureAtByPane，较旧或非法 ts 不回退
    const { readTerminalWriteState } = await import("../tests/live/scenarios/terminal-write-log.mjs");
    const newerFailIso = "2026-11-17T10:01:30.000Z";
    const newerFailMs = Date.parse(newerFailIso);
    writeFileSync(
      path,
      `${readFileSync(path, "utf8")}${JSON.stringify({
        ts: newerFailIso,
        tag: "pty-write-failed",
        level: "warn",
        payload: { pane_id: "pane-a", chars: 1, error: "session_disconnected" },
      })}\n${JSON.stringify({
        ts: "2026-11-17T09:59:00.000Z",
        tag: "pty-write-failed",
        level: "warn",
        payload: { pane_id: "pane-a", chars: 1, error: "session_disconnected" },
      })}\n${JSON.stringify({
        ts: "not-a-timestamp",
        tag: "pty-write-failed",
        level: "warn",
        payload: { pane_id: "pane-a", chars: 1, error: "session_disconnected" },
      })}\n`,
    );
    const afterRead = readTerminalWriteState(dir ? logsDir : "", "pane-a", { cursor });
    assert.equal(afterRead.failed, 3);
    assert.equal(cursor.preWindowLastFailureAtByPane.get("pane-a"), newerFailMs);

    // 之后新一轮 waitTerminalWriteSettled 以更新后的失败时间为准进入 60s 节流窗
    let tAfterNewFailure = newerFailMs + 10_000;
    await assert.rejects(
      waitTerminalWriteSettled({
        logsDir,
        paneId: "pane-a",
        before: { settled: 0, failed: afterRead.failed },
        cursor,
        timeoutMs: 100,
        pollMs: 10,
        io: { now: () => (tAfterNewFailure += 60), sleep: async () => {} },
      }),
      { message: TERMINAL_INPUT_UNOBSERVED_THROTTLED },
    );
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("L250: verifyTerminalInput 在 60s 节流窗内超时保留步骤后缀", async () => {
  const harness = terminalInputHarness({ silent: true });
  try {
    const stamp = new Date().toISOString().slice(0, 10);
    writeFileSync(
      join(harness.logsDir, `app-${stamp}.jsonl`),
      `${JSON.stringify({
        ts: new Date(Date.now() - 5_000).toISOString(),
        tag: "pty-write-failed",
        level: "warn",
        payload: { pane_id: "pane-a", chars: 1, error: "session_disconnected" },
      })}\n`,
    );
    await createPage({ browser: harness.browser });
    const { verifyTerminalInput } = await import("../tests/live/scenarios/runtime-field.mjs");
    await assert.rejects(
      verifyTerminalInput({ signal: new AbortController().signal, runHome: harness.dir, inputObserveTimeoutMs: 120 }, "pane-a"),
      /verify_terminal_input_unobserved_throttled:typed/,
    );
  } finally {
    delete globalThis.window;
    harness.cleanup();
  }
});

test("Node scenario reads only through the fixed WebDriver bridge", async () => {
  const calls = [];
  const browser = {
    async executeAsync(script, request) {
      calls.push(request);
      let result;
      await script(request, (value) => { result = value; });
      return result;
    },
    async deleteSession() {},
  };
  globalThis.window = {
    __verifyReadOnly: async (request) => ({
      ok: true,
      value: { has_access: request.operation === "auth_snapshot", model: request.pane_id ?? null },
    }),
  };
  try {
    const page = await createPage({ browser });
    const snapshot = await page.readOnly.authSnapshot();
    const agent = await page.running.get("pane-1");
    assert.deepEqual(snapshot, { has_access: true, model: null });
    assert.deepEqual(agent, { has_access: false, model: "pane-1" });
    assert.deepEqual(calls, [
      { operation: "auth_snapshot" },
      { operation: "running_get", pane_id: "pane-1" },
    ]);
    await page.close();
  } finally {
    delete globalThis.window;
  }
});

test("read bridge reports fixed failures without echoing backend text", async () => {
  const browser = {
    async executeAsync(script, request) {
      let result;
      await script(request, (value) => { result = value; });
      return result;
    },
    async deleteSession() {},
  };
  globalThis.window = { __verifyReadOnly: async () => ({ ok: false, code: "read_only_failed" }) };
  try {
    const page = await createPage({ browser });
    await assert.rejects(page.readOnly.authSnapshot(), /read_only_failed/);
    await page.close();
  } finally {
    delete globalThis.window;
  }
});


test("close Settings clicks the production close control", async () => {
  const calls = [];
  const browser = {
    $(selector) {
      calls.push(selector);
      return { click: async () => calls.push("click"), isDisplayed: async () => true };
    },
    $$: async () => [],
    async deleteSession() {},
  };
  const page = await createPage({ browser });
  await page.ui.closeSettings();
  assert.deepEqual(calls, [
    ".modal-mask",
    '[data-testid="settings-close"]',
    "click",
    '[data-testid="confirm-dialog-ok"]',
    "click",
  ]);
  await page.close();
});


test("close Settings returns from the settings surface when no legacy modal exists", async () => {
  let settingsOpen = true;
  const clicked = [];
  const surface = { isDisplayed: async () => settingsOpen };
  const browser = {
    $: (selector) => ({
      isDisplayed: async () => selector.includes("settings-close") ? settingsOpen : false,
      click: async () => {
        clicked.push(selector);
        if (selector.includes("settings-close")) settingsOpen = false;
      },
    }),
    $$: async (selector) => selector === ".settings-surface" && settingsOpen ? [surface] : [],
  };
  await createPage({ browser });
  const { ui } = await import("../tests/live/webdriver-page.mjs");
  await ui.closeSettings();
  assert.deepEqual(clicked, ['[data-testid="settings-close"]']);
});

test("terminalType emits production beforeinput and structural Enter", async () => {
  const calls = [];
  const element = {
    click: async () => {},
    isDisplayed: async () => true,
    dispatchEvent(event) { calls.push([event.type, event.data ?? event.key]); },
    execute: async (script, value) => script(element, value),
  };
  const browser = {
    $: () => element,
    execute: async (script, elementArg, value) => script(elementArg, value),
    performActions: async (sequence) => { calls.push(["actions", ...sequence[0].actions.map((a) => a.value)]); },
    deleteSession: async () => {},
  };
  globalThis.KeyboardEvent = class { constructor(type, init) { this.type = type; this.key = init.key; } };
  globalThis.InputEvent = class { constructor(type, init) { this.type = type; this.data = init.data; this.inputType = init.inputType; } };
  const page = await createPage({ browser });
  const { terminalType } = await import("../tests/live/webdriver-page.mjs");
  await terminalType("pane-1", "a\n", { delay: 0 });
  assert.deepEqual(calls, [
    ["keydown", "a"], ["beforeinput", "a"], ["keyup", "a"],
    ["actions", "", ""],
  ]);
  await page.close();
});

test("terminalInputChunk 单票提交文本且拒绝夹带 Enter", async () => {
  const calls=[];
  const element={click:async()=>{},isDisplayed:async()=>true,dispatchEvent:(event)=>calls.push([event.type,event.data]),execute:async(fn,value)=>fn(element,value)};
  const page=await createPage({browser:{$:()=>element,deleteSession:async()=>{}}});
  try {
    await terminalInputChunk('pane-1','fixture text');
    assert.deepEqual(calls,[['beforeinput','fixture text']]);
    await assert.rejects(terminalInputChunk('pane-1','fixture\n'),/invalid/);
  } finally {await page.close();}
});


test("agent workspace closes Settings before typing into the terminal", async () => {
  const calls = [];
  let pane = "old";
  const element = {
    click: async () => {},
    isDisplayed: async () => true,
    dispatchEvent: () => {},
    execute: async (script, value) => script(element, value),
  };
  const browser = {
    $: (selector) => {
      if (selector === '[data-testid="settings-close"]') {
        return { click: async () => calls.push("close-settings"), isDisplayed: async () => true };
      }
      if (selector === ".modal-mask") return { isDisplayed: async () => true };
      return element;
    },
    $$: async () => [],
    performActions: async () => { calls.push("key"); },
    execute: async (script, overlay, value) => script(overlay, value),
    executeAsync: async (script, request) => {
      let result;
      await script(request, (value) => { result = value; });
      return result;
    },
    deleteSession: async () => {},
  };
  let paneCwdReads = 0;
  globalThis.window = {
    __verifyReadOnly: async (request) => {
      if (request.operation === "active_pane") {
        const current = pane;
        pane = "new";
        return { ok: true, value: current };
      }
      return { ok: true, value: request.operation === "pane_session" ? true : (++paneCwdReads === 1 ? "/tmp/inherited" : "/tmp/test-home") };
    },
  };
  globalThis.KeyboardEvent = class { constructor(type, init) { this.type = type; this.key = init.key; } };
  globalThis.InputEvent = class { constructor(type, init) { this.type = type; this.data = init.data; } };
  try {
    const page = await createPage({ browser });
    const { prepareWorkspaceTab } = await import("../tests/live/scenarios/kimi.mjs");
    await prepareWorkspaceTab({ signal: new AbortController().signal, runHome: "/tmp/test-home" });
    assert.equal(calls[0], "close-settings");
    assert.ok(calls.includes("key"));
    await page.close();
  } finally {
    delete globalThis.window;
    delete globalThis.KeyboardEvent;
    delete globalThis.InputEvent;
  }
});

test("实例配置入口必须真实开启 coding 模式并展开 Agents 侧栏", async () => {
  // 回归(2026-11-10 桌面验收真实失败):Agents 侧栏只在 **coding 模式**下
  // 展开(非 coding 恒降级成 rail),侧栏收起时还要先点 rail —— 不做这两
  // 步,实例配置按钮根本不存在(实测 wait_for_timeout:
  // agent-runtime-config-open-<pane>)。
  const calls = [];
  let pressed = "false";
  let railClicked = false;
  const toggle = {
    isDisplayed: async () => true,
    getAttribute: async (name) => (name === "aria-pressed" ? pressed : null),
    click: async () => { pressed = "true"; calls.push("coding-on"); },
  };
  const rail = { isDisplayed: async () => true, click: async () => { railClicked = true; calls.push("rail"); } };
  const sidebar = { isDisplayed: async () => railClicked };
  let moreClicked = false;
  const more = { isDisplayed: async () => true, click: async () => { moreClicked = true; calls.push("more"); } };
  const configOpen = { isDisplayed: async () => moreClicked, click: async () => calls.push("config-open") };
  const browser = {
    $: (selector) => {
      if (selector.includes("coding-mode-toggle")) return toggle;
      if (selector.includes("agents-sidebar-rail")) return rail;
      if (selector.includes('data-testid="agents-sidebar"')) return sidebar;
      if (selector.includes("agents-card-more-")) return more;
      if (selector.includes("agent-runtime-config-open-")) return configOpen;
      return { isDisplayed: async () => true, click: async () => {} };
    },
    $$: async () => [],
    async executeAsync(script, request) {
      let result;
      await script(request, (value) => { result = value; });
      return result;
    },
  };
  try {
    await createPage({ browser });
    const { openAgentConfigDialog } = await import("../tests/live/scenarios/kimi.mjs");
    await openAgentConfigDialog({ signal: AbortSignal.timeout(1000) }, "pane-a");
    assert.deepEqual(calls, ["coding-on", "rail", "more", "config-open"]);
  } finally {
    delete globalThis.window;
  }
});

test("下拉选择必须走原生 setter + change 事件(React 跟踪 value setter)", async () => {
  // 回归(2026-11-10 桌面验收真实失败):插件的 selectByAttribute 只改 DOM
  // 值,React 的 onChange 不触发(React 跟踪 value setter)→ 弹窗草稿不变
  // → 保存按钮恒禁用 → 字段永远提交不出去。选择必须走原生 setter +
  // change 事件(与用户点选同路径)。
  const calls = [];
  const previousWindow = globalThis.window;
  globalThis.window = {
    HTMLSelectElement: {
      prototype: {
        get value() { return ""; },
        set value(v) { calls.push(["setter", v]); },
      },
    },
  };
  try {
    const page = await createPage({ browser: { executeAsync: async () => ({ ok: true, value: null }) } });
    const select = {
      isDisplayed: async () => true,
      getAttribute: async () => "model-select",
      $$: async () => [{ getAttribute: async () => "kaya/live-b" }],
      execute: async (fn, value) => {
        calls.push(["execute", value]);
        const node = { dispatchEvent: (event) => calls.push(["dispatch", event?.type]) };
        return fn(node, value);
      },
    };
    await page.ui.selectOption(select, (o) => o.value === "kaya/live-b");
    assert.deepEqual(calls, [["execute", "kaya/live-b"], ["setter", "kaya/live-b"], ["dispatch", "change"]]);
  } finally {
    if (previousWindow === undefined) delete globalThis.window;
    else globalThis.window = previousWindow;
  }
});

test("read-only pane projection finds session and cwd from the store tabs array", async () => {  const source = readFileSync(new URL("../tests/live/scenarios/verify-scope.mjs", import.meta.url), "utf8")
    .replace(/^import .*$/gm, "");
  const tabs = [{
    id: "tab-1",
    activePaneId: "pane-1",
    panes: { "pane-1": { sessionId: "session-1", cwd: "/run/home" } },
  }];
  const findPaneById = (items, paneId) => {
    for (const tab of items) {
      const pane = tab.panes[paneId];
      if (pane) return { tab, pane };
    }
    return undefined;
  };
  const window = {};
  const readOnly = new Function(
    "appendAppLog", "invoke", "gatewayGetStatus", "modelLibraryList", "modelLibraryOverview",
    "getRunningAgent", "listRunningAgents", "getAgentRuntimeConfigState", "useStore", "findPaneById", "window",
    `${source}\nreturn window.__verifyReadOnly;`,
  )(
    null, null, null, null, null, null, null, null,
    { getState: () => ({ terminal: { tabs } }) }, findPaneById, window,
  );
  assert.deepEqual(await readOnly({ operation: "pane_session", pane_id: "pane-1" }), { ok: true, value: true });
  assert.deepEqual(await readOnly({ operation: "pane_cwd", pane_id: "pane-1" }), { ok: true, value: "/run/home" });
  assert.deepEqual(await readOnly({ operation: "pane_session", pane_id: "missing" }), { ok: true, value: null });
});

test("gateway PTY 证据必须以 sessionId 落地为准:PTY 未就绪即失败", async () => {
  // 回归(2026-11-10 桌面验收真实失败):沙箱探针拒绝建 PTY 时,「没有
  // 重连条」这条间接证据会在横幅渲染前误判成 pty_created=true。
  // 场景必须以 pane 的 sessionId 落地为准。
  const { openFreshPty } = await import("../tests/live/scenarios/gateway.mjs");
  const control = { isDisplayed: async () => true, click: async () => {} };
  let activeReads = 0;
  let panelReads = 0;
  const browser = {
    $: (selector) => (selector === ".modal-mask"
      ? { isDisplayed: async () => false }
      : control),
    $$: async (selector) => {
      if (!selector.includes("terminal-panel")) return [];
      // 第一次是基线(新 tab 还没建),之后面板数 +1。
      panelReads += 1;
      return panelReads === 1 ? [] : [control];
    },
    async executeAsync(script, request) {
      let result;
      await script(request, (value) => { result = value; });
      return result;
    },
  };
  globalThis.window = {
    __verifyReadOnly: async (request) => ({
      ok: true,
      value: request.operation === "active_pane"
        ? (++activeReads === 1 ? "pane-old" : "pane-new")
        : request.operation === "pane_session" ? false : null,
    }),
  };
  try {
    await createPage({ browser });
    await assert.rejects(
      openFreshPty({ signal: new AbortController().signal, sessionTimeoutMs: 1 }),
      /wait_for_timeout:pane_session/,
    );
  } finally {
    delete globalThis.window;
  }
});

// —— Task 6I fix round 5:readBridge 的固定阶段码(controller run
// 714ea563c775 的教训)——
//
// A 的 permission 探测(Rust 标记在、identity 窗超)与 C 的 permission
// 探测(无 Rust 标记、88ms 快速失败)outward 都只剩 read_only_failed ——
// 报告分不出失败落在哪个边界。契约:桥的失败结果带固定阶段码(闭集),
// readBridge 把它挂到抛出的 error.probeStage 上(闭集校验,缺省/非法
// 归 webdriver_return);页面 catch 与 wdio 返回异常各有自己的阶段码。
test("readBridge:桥失败结果的阶段码挂到 error.probeStage(闭集校验)", async () => {
  const browser = {
    async executeAsync(script, request) {
      let result;
      await script(request, (value) => { result = value; });
      return result;
    },
    async deleteSession() {},
  };
  const cases = [
    [{ ok: false, code: "agent_runtime_not_idle", stage: "dto_error" }, "agent_runtime_not_idle", "dto_error"],
    [{ ok: false, code: "agent_runtime_verify_failed", stage: "ipc_invoke" }, "agent_runtime_verify_failed", "ipc_invoke"],
    [{ ok: false, code: "read_only_failed", stage: "instance_get" }, "read_only_failed", "instance_get"],
    // 缺 stage / 闭集外 stage → 归 webdriver_return(结果对象穿越的边界)。
    [{ ok: false, code: "agent_runtime_busy" }, "agent_runtime_busy", "webdriver_return"],
    [{ ok: false, code: "agent_runtime_busy", stage: "not_a_stage" }, "agent_runtime_busy", "webdriver_return"],
  ];
  for (const [result, message, stage] of cases) {
    globalThis.window = { __verifyReadOnly: async () => result };
    try {
      const page = await createPage({ browser });
      await assert.rejects(
        page.readOnly.nativeFieldProbe("pane-a", "permission"),
        (error) => {
          assert.equal(error.message, message);
          assert.equal(error.probeStage, stage);
          return true;
        },
      );
      await page.close();
    } finally {
      delete globalThis.window;
    }
  }
});

test("readBridge:页面 catch 与 wdio 返回异常各有固定阶段码", async () => {
  const rejecting = {
    async executeAsync(script, request) {
      let result;
      await script(request, (value) => { result = value; });
      return result;
    },
    async deleteSession() {},
  };
  // 页面内 __verifyReadOnly 拒绝 → page_catch(固定码,零正文)。
  globalThis.window = { __verifyReadOnly: async () => { throw new Error("terminal text"); } };
  try {
    const page = await createPage({ browser: rejecting });
    await assert.rejects(
      page.readOnly.nativeFieldProbe("pane-a", "thinking"),
      (error) => {
        assert.equal(error.message, "read_only_failed");
        assert.equal(error.probeStage, "page_catch");
        return true;
      },
    );
    await page.close();
  } finally {
    delete globalThis.window;
  }
  // 页面内同步抛出 → 同样 page_catch。
  globalThis.window = { __verifyReadOnly: () => { throw new Error("terminal text"); } };
  try {
    const page = await createPage({ browser: rejecting });
    await assert.rejects(
      page.readOnly.nativeFieldProbe("pane-a", "thinking"),
      (error) => {
        assert.equal(error.probeStage, "page_catch");
        return true;
      },
    );
    await page.close();
  } finally {
    delete globalThis.window;
  }
  // wdio 自身异常(会话/协议层)→ webdriver_return,固定码零正文。
  const broken = {
    async executeAsync() { throw new Error("private driver detail"); },
    async deleteSession() {},
  };
  globalThis.window = { __verifyReadOnly: async () => ({ ok: true, value: "medium" }) };
  try {
    const page = await createPage({ browser: broken });
    await assert.rejects(
      page.readOnly.nativeFieldProbe("pane-a", "thinking"),
      (error) => {
        assert.equal(error.message, "read_only_failed");
        assert.equal(error.probeStage, "webdriver_return");
        return true;
      },
    );
    await page.close();
  } finally {
    delete globalThis.window;
  }
});

test("PROBE_STAGES 闭集内容钉死(六个固定阶段码)", async () => {
  const { PROBE_STAGES } = await import("../tests/live/scenarios/probe-stages.mjs");
  assert.deepEqual([...PROBE_STAGES], [
    "instance_get",
    "ipc_invoke",
    "dto_error",
    "dto_validate",
    "page_catch",
    "webdriver_return",
  ]);
  const { probeStageOf } = await import("../tests/live/scenarios/probe-stages.mjs");
  assert.equal(probeStageOf("dto_error"), "dto_error");
  assert.equal(probeStageOf("not_a_stage"), null);
  assert.equal(probeStageOf(null), null);
});
