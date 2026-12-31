// Task 6N:**真实 W3C executeAsync 失败契约**(controller run d79a0a862b3b 的
// 专项)——固定 native probe 错误经 `window.__verifyReadOnly` → WebDriver →
// `readBridge` → 场景/supervisor 后**不得丢码或丢 stage**。
//
// 这不是纯函数测试,也不模拟错误对象:整条链跑**真实 wdio 客户端 + 真实
// HTTP 服务器**。服务器忠实复刻本仓库唯一的 WebDriver 上游
// `tauri-plugin-wdio-webdriver` 1.5.1 **macOS 执行器**的线上契约(逐行核
// 对其源码后的形状,见 src-tauri/Cargo.lock):
//
//   - 异步脚本 promise **resolve** → **HTTP 200** `{"value": <序列化值>}`
//     (`WebDriverResponse::success` → `StatusCode::OK`;值经 WebKit JSON
//     clone,纯数据对象逐字保留);
//   - reject / 同步抛错 → HTTP 500
//     `{"value":{"error":"javascript error","message":…,"stacktrace":…}}`。
//
// 真机根因(run d79a0a862b3b 字节级取证:成功 38B = `{"value":{"ok":true,
// "value":"medium"}}`;失败 75B = `{"value":{"ok":false,error:"…",stage:"…"}}
// ` 唯一合理候选):**wdio 客户端把 HTTP 200 但 `value` 对象带 truthy
// `error` 键的响应分类为失败响应**(`webdriver` 9.x `isSuccessfulResponse`
// 的 `hasErrorResponse` 判定)——页面桥的一切失败信封 `{ok:false,
// error:…}` 到客户端都变成 WebDriverResponseError,`readBridge` 的 catch
// 再统一换成 read_only_failed/webdriver_return。固定码与阶段码全灭,
// 且只灭失败信封(成功值无 `error` 键,不受影响)——这就是 thinking 探测
// 永远成功、permission 永远 read_only_failed 的机制解释。
//
// 契约(修复后):页面桥的**预期失败是结构化正常返回**,失败码放在
// **`code`** 键(wdio 只认 `error`/`stacktrace`/`stackTrace` 三个键);
// readBridge 在 Node 侧闭集解包 `code` + `stage`。本文件逐类比较真实
// 响应形状:成功值 / DTO 错误臂(not_idle、verify_failed)/ instance_get
// 失败 / DTO 形状非法 / 页面拒绝,并钉死「旧 `error` 键信封必然丢码」
// 这条边界事实,防止任何人把 `error` 键改回来。
import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { createServer } from "node:http";
import { remote } from "webdriverio";
import { createPage } from "../webdriver-page.mjs";
import { PROBE_ERROR_CODES } from "./probe-error-codes.mjs";

const SESSION_ID = "contract-stub-session";

// —— tauri-plugin-wdio-webdriver 1.5.1 macOS 执行器的线上契约复刻 ——
//
// `done(value)` 的**单个值**原样成为 HTTP 200 的 `value`(WebKit JSON
// clone 语义);`done(value, error)` 带错误 → HTTP 500 javascript error;
// 脚本同步抛错 → 同 500。序列化同 `ns_object_to_json` 对纯数据的行为。
function webkitJsonClone(value) {
  const serialized = JSON.stringify(value === undefined ? null : value);
  return serialized === undefined ? null : JSON.parse(serialized);
}

async function startPluginContractStub({ scriptTimeoutMs = 5_000, rejectAsync = false } = {}) {
  const requests = [];
  const server = createServer((req, res) => {
    let body = "";
    req.on("data", (chunk) => { body += chunk; });
    req.on("end", () => {
      const respond = (status, payload) => {
        const text = JSON.stringify(payload);
        res.writeHead(status, { "content-type": "application/json; charset=utf-8" });
        res.end(text);
      };
      if (req.method === "POST" && req.url === "/session") {
        return respond(200, { value: { sessionId: SESSION_ID, capabilities: {} } });
      }
      // wdio 9 建会话后由 BiDi ContextManager 拉取的少量只读端点(与插件
      // 实现的完整 W3C 路由一致;固定值,无自由内容)。
      if (req.method === "GET" && req.url === `/session/${SESSION_ID}/window`) {
        return respond(200, { value: "stub-window-handle" });
      }
      if (req.method === "GET" && req.url === `/session/${SESSION_ID}/url`) {
        return respond(200, { value: "about:blank" });
      }
      if (req.method === "GET" && req.url === `/session/${SESSION_ID}/title`) {
        return respond(200, { value: "verify-stub" });
      }
      const exec = /^\/session\/[A-Za-z0-9-]+\/execute\/async$/.exec(req.url ?? "");
      if (req.method === "POST" && exec) {
        let parsed;
        try { parsed = JSON.parse(body); } catch { return respond(400, { value: { error: "invalid argument", message: "invalid argument", stacktrace: "" } }); }
        requests.push({ script: parsed.script, args: parsed.args });
        // 真实插件的脚本 reject 形态(HTTP 500 javascript error)——用于
        // 契约的「wdio 自身/协议层异常 → webdriver_return」用例。
        if (rejectAsync) {
          return respond(500, { value: { error: "javascript error", message: "stub script rejection", stacktrace: "" } });
        }
        // 与插件同款:脚本体作为函数体执行,实参 = args + done 回调。
        let fn;
        try { fn = new Function(parsed.script); } catch (error) {
          return respond(500, { value: { error: "javascript error", message: String(error?.message ?? error), stacktrace: "" } });
        }
        let settled = false;
        const timer = setTimeout(() => {
          if (settled) return;
          settled = true;
          respond(500, { value: { error: "script timeout", message: "Script execution timed out", stacktrace: "" } });
        }, scriptTimeoutMs);
        const done = (value, error) => {
          if (settled) return;
          settled = true;
          clearTimeout(timer);
          if (error !== undefined && error !== null) {
            return respond(500, { value: { error: "javascript error", message: typeof error === "string" ? error : String(error), stacktrace: "" } });
          }
          return respond(200, { value: webkitJsonClone(value) });
        };
        try {
          const result = fn(...(parsed.args ?? []), done);
          // 与插件的 callAsyncJavaScript 语义一致:函数体返回的 Promise
          // 不由服务器 await;结果只经 done 回调送达(脚本自身保证调 done)。
          void result;
        } catch (error) {
          if (!settled) {
            settled = true;
            clearTimeout(timer);
            respond(500, { value: { error: "javascript error", message: String(error?.message ?? error), stacktrace: "" } });
          }
        }
        return;
      }
      if (req.method === "DELETE" && req.url === `/session/${SESSION_ID}`) {
        return respond(200, { value: null });
      }
      return respond(404, { value: { error: "unknown command", message: "unknown command", stacktrace: "" } });
    });
  });
  await new Promise((resolve, reject) => {
    server.once("error", reject);
    server.listen(0, "127.0.0.1", resolve);
  });
  const port = server.address().port;
  return {
    port,
    requests,
    async close() { server.closeAllConnections?.(); await new Promise((resolve) => server.close(resolve)); },
  };
}

async function startWdioSession(stub) {
  return remote({
    hostname: "127.0.0.1",
    port: stub.port,
    protocol: "http",
    path: "/",
    connectionRetryCount: 0,
    logLevel: "silent",
    capabilities: { browserName: "chrome" },
  });
}

// 载入**真实页面桥模块**(verify-scope.mjs,剥 import 后注入依赖),与
// read-only-projection.test.mjs 同款装载器;探测依赖按用例注入。
function loadPageBridge({ instanceError, probeError, probeResult, appLogError } = {}) {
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
      if (appLogError === tag) throw new Error("private app log detail");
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

test("scope bridge distinguishes registration and action log rejection", async () => {
  const scope = { run_id: "abc123def456", scenario_id: "boot", revision: 1, action_seq: 1 };
  try {
    for (const [tag, error, expectedCalls] of [
      ["verify_scope", "scope_registration_failed", ["verify_scope"]],
      ["verify_action", "scope_action_log_failed", ["verify_scope", "verify_action"]],
    ]) {
      const { appLogCalls } = loadPageBridge({ appLogError: tag });
      assert.deepEqual(await window.__recordVerifyAction(scope), { ok: false, error });
      assert.deepEqual(appLogCalls.map((call) => call.tag), expectedCalls);
    }
  } finally {
    delete globalThis.window;
  }
});

async function withRealBridge(t, { pageSetup, run }) {
  const stub = await startPluginContractStub();
  const session = await startWdioSession(stub);
  const page = await createPage({ browser: session });
  try {
    pageSetup();
    await run(page, stub);
  } finally {
    try { await page.close(); } catch { /* 会话可能已被用例删除 */ }
    try { await stub.close(); } catch { /* 幂等 */ }
    delete globalThis.window;
  }
}

// —— 契约主体:真实 wdio + 真实 HTTP + 真实页面桥 + 真实 readBridge ——
//
// 每类**真实响应形状**的比较:成功值原样返回;预期失败带固定码 + 固定
// 阶段码穿过整个边界;形状非法 / 自由文本一律 read_only_failed,零正文。
const BRIDGE_CASES = [
  {
    name: "成功值 auto 作为正常值原样返回(真实 W3C 200)",
    deps: { probeResult: { value: "auto", error: null } },
    field: "permission",
    expect: { value: "auto" },
  },
  {
    name: "成功值 unknown(闭集外真实值)同样原样返回",
    deps: { probeResult: { value: "unknown", error: null } },
    field: "thinking",
    expect: { value: "unknown" },
  },
  {
    name: "DTO 错误臂 not_idle:固定码 + dto_error 阶段码穿过真实边界",
    deps: { probeResult: { value: null, error: "agent_runtime_not_idle" } },
    field: "permission",
    expect: { throws: "agent_runtime_not_idle", stage: "dto_error" },
  },
  {
    name: "DTO 错误臂 verify_failed:固定码 + dto_error 阶段码不丢",
    deps: { probeResult: { value: null, error: "agent_runtime_verify_failed" } },
    field: "thinking",
    expect: { throws: "agent_runtime_verify_failed", stage: "dto_error" },
  },
  {
    name: "instance_get 失败(自由文本):read_only_failed + instance_get 阶段",
    deps: { instanceError: new Error("read_gate_busy private detail") },
    field: "permission",
    expect: { throws: "read_only_failed", stage: "instance_get" },
  },
  {
    name: "instance_get 失败(闭集固定码):原码 + instance_get 阶段",
    deps: { instanceError: new Error("agent_runtime_instance_changed") },
    field: "thinking",
    expect: { throws: "agent_runtime_instance_changed", stage: "instance_get" },
  },
  {
    name: "ipc_invoke 残余异常(基础设施故障):固定码 + ipc_invoke 阶段",
    deps: { probeError: new Error("agent_runtime_busy") },
    field: "permission",
    expect: { throws: "agent_runtime_busy", stage: "ipc_invoke" },
  },
  {
    name: "DTO 形状非法:read_only_failed + dto_validate 阶段",
    deps: { probeResult: { value: null, error: null } },
    field: "thinking",
    expect: { throws: "read_only_failed", stage: "dto_validate" },
  },
  {
    name: "DTO 错误臂闭集外(自由文本):read_only_failed + dto_error,诊断零正文",
    deps: { probeResult: { value: null, error: "some terminal text" } },
    field: "permission",
    expect: { throws: "read_only_failed", stage: "dto_error", diagnosticStage: "dto_error" },
  },
];

for (const { name, deps, field, expect } of BRIDGE_CASES) {
  test(`executeAsync 契约:${name}`, async (t) => {
    let appLogCalls = [];
    await withRealBridge(t, {
      pageSetup() {
        const loaded = loadPageBridge(deps);
        appLogCalls = loaded.appLogCalls;
        globalThis.window.__verifyReadOnly = loaded.readOnly;
      },
      async run(page) {
        if ("value" in expect) {
          const value = await page.readOnly.nativeFieldProbe("pane-a", field);
          assert.equal(value, expect.value);
          return;
        }
        await assert.rejects(
          page.readOnly.nativeFieldProbe("pane-a", field),
          (error) => {
            assert.equal(error.message, expect.throws, "固定错误码必须原样穿过 WebDriver 边界");
            assert.equal(error.probeStage, expect.stage, "固定阶段码必须原样穿过 WebDriver 边界");
            return true;
          },
        );
        if (expect.diagnosticStage) {
          const diagnostic = appLogCalls.find((c) => c.payload?.event === "native_probe_error_shape");
          assert.ok(diagnostic, "闭集外错误码必须留零正文诊断");
          assert.equal(diagnostic.tag, "verify_probe");
          assert.equal(diagnostic.payload.stage, expect.diagnosticStage);
          assert.ok(!JSON.stringify(diagnostic.payload).includes("some terminal text"), "诊断不得含自由文本");
        }
      },
    });
  });
}

test("executeAsync 契约:页面拒绝 → read_only_failed + page_catch 阶段", async (t) => {
  await withRealBridge(t, {
    pageSetup() {
      // 页面函数自身拒绝(模拟页面桥未捕获的拒绝形态;真实页面模块有
      // 外层 catch,这里直接驱动 readBridge 的页面 catch 边界)。
      globalThis.window = {
        __verifyReadOnly: async () => { throw new Error("terminal text"); },
      };
    },
    async run(page) {
      await assert.rejects(
        page.readOnly.nativeFieldProbe("pane-a", "thinking"),
        (error) => {
          assert.equal(error.message, "read_only_failed");
          assert.equal(error.probeStage, "page_catch");
          return true;
        },
      );
    },
  });
});

test("executeAsync 契约:wdio 协议层异常(上游 500)→ read_only_failed + webdriver_return", async (t) => {
  const stub = await startPluginContractStub({ rejectAsync: true });
  const session = await startWdioSession(stub);
  const page = await createPage({ browser: session });
  try {
    globalThis.window = { __verifyReadOnly: async () => ({ ok: true, value: "medium" }) };
    await assert.rejects(
      page.readOnly.nativeFieldProbe("pane-a", "thinking"),
      (error) => {
        assert.equal(error.message, "read_only_failed");
        assert.equal(error.probeStage, "webdriver_return");
        return true;
      },
    );
  } finally {
    try { await page.close(); } catch { /* 忽略 */ }
    try { await stub.close(); } catch { /* 幂等 */ }
    delete globalThis.window;
  }
});

// —— 根因钉死:旧 `error` 键信封在真实 wdio 下必然丢码 ——
//
// wdio `isSuccessfulResponse` 把 HTTP 200 但 value 带 truthy `error` 键的
// 响应分类为**失败响应**并抛 WebDriverResponseError(run d79a0a862b3b 的
// 75 字节响应 = `{"value":{"ok":false,"error":…,"stage":…}}` 唯一合理候选;
// app_log 无任何 verify_probe 诊断,证明信封出自页面桥且未触发任何异常
// 边界)。这条测试把该边界事实钉死:任何人把失败码放回 `error` 键,这里
// 立即红。预期失败必须保持为**结构化正常返回**(`code` 键)。
test("根因钉死:旧 error 键信封过真实 wdio 变成协议异常,readBridge 只剩 read_only_failed/webdriver_return", async (t) => {
  const stub = await startPluginContractStub();
  const session = await startWdioSession(stub);
  const page = await createPage({ browser: session });
  try {
    globalThis.window = {
      __verifyReadOnly: async () => ({ ok: false, error: "agent_runtime_not_idle", stage: "dto_error" }),
    };
    // 直读真实边界形状:真实 wdio 对旧信封抛协议异常(值回不来)。
    let wireError = null;
    try {
      await session.executeAsync(function (request, done) {
        Promise.resolve(window.__verifyReadOnly(request)).then(
          (value) => done(value),
          () => done({ ok: false, code: "read_only_failed", stage: "page_catch" }),
        );
      }, { operation: "runtime_native_field", pane_id: "pane-a", field: "permission" });
    } catch (error) {
      wireError = error;
    }
    assert.ok(wireError, "旧 error 键信封在真实 wdio 下必须抛协议异常(不能作为值返回)");
    // wdio 把 value 的 error 键提升为异常名 —— 证明丢码点在**客户端分类**,
    // 不在页面桥、不在 HTTP 层。
    assert.equal(wireError.name, "agent_runtime_not_idle");
    // readBridge 路径:固定码与阶段码全丢,只剩兜底形状(这正是 run
    // d79a0a862b3b 报告的 read_only_failed / webdriver_return)。
    await assert.rejects(
      page.readOnly.nativeFieldProbe("pane-a", "permission"),
      (error) => {
        assert.equal(error.message, "read_only_failed");
        assert.equal(error.probeStage, "webdriver_return");
        return true;
      },
    );
  } finally {
    try { await page.close(); } catch { /* 忽略 */ }
    try { await stub.close(); } catch { /* 幂等 */ }
    delete globalThis.window;
  }
});
