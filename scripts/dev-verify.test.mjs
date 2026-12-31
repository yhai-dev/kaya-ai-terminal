// Task 4: supervisor 纯函数助手契约测试(占位 token 解析 / 别名读取 /
// 报告有界保留)。真实冒烟见 npm run dev:verify。
import { test } from "node:test";
import assert from "node:assert/strict";
import { mkdtempSync, mkdirSync, readFileSync, readdirSync, writeFileSync, existsSync, statSync, realpathSync } from "node:fs";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { once } from "node:events";
import { join } from "node:path";
import { readPlaceholderToken, readBoundAlias, writeReport, waitAppRunning, gatewayProtocolSmoke } from "./dev-verify.mjs";
import { SECTIONS, RESULT_CODES } from "./dev-verify-report.mjs";

function tempHome() {
  return mkdtempSync(join(tmpdir(), "kaya-verify-test-"));
}

test("readPlaceholderToken:只认 kimi 网关形态 kayagw_kimi-code_ 占位 token", () => {
  const home = tempHome();
  mkdirSync(join(home, ".kimi-code"), { recursive: true });
  assert.equal(readPlaceholderToken(home), null); // 无文件
  writeFileSync(join(home, ".kimi-code", "config.toml"), "# empty\n");
  assert.equal(readPlaceholderToken(home), null); // 无 kaya-switch
  writeFileSync(join(home, ".kimi-code", "config.toml"), [
    "[providers.kaya-switch]", // 裸键形态(实测 toml crate 输出)
    'base_url = "http://127.0.0.1:41001/v1"',
    'api_key = "kayagw_kimi-code_0123456789abcdef"',
    "",
    "[models.\"kaya-switch/live-a\"]",
    'base_url = "http://127.0.0.1:41001/v1"',
  ].join("\n"));
  assert.equal(readPlaceholderToken(home), "kayagw_kimi-code_0123456789abcdef");
  // 引号键形态同样认
  writeFileSync(join(home, ".kimi-code", "config.toml"),
    '[providers."kaya-switch"]\napi_key = "kayagw_kimi-code_0123456789abcdef"\n');
  assert.equal(readPlaceholderToken(home), "kayagw_kimi-code_0123456789abcdef");
  // 真 key 形态绝不放行
  writeFileSync(join(home, ".kimi-code", "config.toml"),
    '[providers."kaya-switch"]\napi_key = "sk-real-user-key"\n');
  assert.equal(readPlaceholderToken(home), null);
});

test("readBoundAlias:只认 via_gateway=true 的 kimi-code 绑定,slug 非空", () => {
  const home = tempHome();
  mkdirSync(join(home, ".kaya"), { recursive: true });
  assert.equal(readBoundAlias(home), null);
  writeFileSync(join(home, ".kaya", "model-library.json"), JSON.stringify({
    providers: [{ id: "p_abcd1234", models: [{ id: "live-a", slug: "p_abcd1234" }] }],
    bindings: { "kimi-code": { provider_id: "p_abcd1234", model_id: "live-a", via_gateway: true } },
  }));
  assert.equal(readBoundAlias(home), "kaya/p_abcd1234");
  // via_gateway=false 旧绑定不产出别名
  writeFileSync(join(home, ".kaya", "model-library.json"), JSON.stringify({
    providers: [{ id: "p_abcd1234", models: [{ id: "live-a", slug: "p_abcd1234" }] }],
    bindings: { "kimi-code": { provider_id: "p_abcd1234", model_id: "live-a", via_gateway: false } },
  }));
  assert.equal(readBoundAlias(home), null);
});

test("gatewayProtocolSmoke:无 token models 只接受 200 的 OpenAI Chat 目录视图", async () => {
  const alias = "kaya/live-a";
  let modelsBody = {
    object: "list",
    data: [{ id: alias, object: "model", created: 0, owned_by: "fixture" }],
  };
  const server = createServer((req, res) => {
    if (req.url === "/v1/models") {
      res.writeHead(200, { "content-type": "application/json" });
      res.end(JSON.stringify(modelsBody));
      return;
    }
    const ok = ["/v1/chat/completions", "/v1/responses", "/v1/messages"].includes(req.url);
    res.writeHead(ok ? 200 : 400, { "content-type": "application/json" });
    res.end("{}");
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  try {
    const smoke = async () => gatewayProtocolSmoke({
      gatewayPort: server.address().port,
      alias,
      placeholderToken: "kayagw_kimi-code_fixture",
    });
    const chat = await smoke();
    assert.deepEqual(chat.attempts.find((attempt) => attempt.protocol === "models"), {
      protocol: "models", ok: true, status: 200,
    });

    modelsBody = {
      data: [{ type: "model", id: alias, display_name: "fixture", created_at: "1970-01-01T00:00:00Z" }],
      has_more: false,
    };
    const anthropic = await smoke();
    assert.equal(anthropic.attempts.find((attempt) => attempt.protocol === "models")?.ok, false);
  } finally {
    server.close();
    server.closeAllConnections();
    await once(server, "close");
  }
});

test("gatewayProtocolSmoke:Responses-only 绑定下无 token /v1/models 不含别名仍通过", async () => {
  const alias = "kaya/codex-responses-only";
  const token = "kayagw_codex_fixture";
  let authBody = {
    object: "list",
    data: [{ id: alias, object: "model", created: 0, owned_by: "fixture" }],
  };
  let tokenlessStatus = 200;
  let tokenlessBody = { object: "list", data: [] };
  const server = createServer((req, res) => {
    if (req.url === "/v1/models") {
      const authed = req.headers.authorization === `Bearer ${token}`;
      res.writeHead(authed ? 200 : tokenlessStatus, { "content-type": "application/json" });
      res.end(JSON.stringify(authed ? authBody : tokenlessBody));
      return;
    }
    const ok = ["/v1/chat/completions", "/v1/responses", "/v1/messages"].includes(req.url);
    res.writeHead(ok ? 200 : 400, { "content-type": "application/json" });
    res.end("{}");
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  try {
    const smoke = () => gatewayProtocolSmoke({
      gatewayPort: server.address().port,
      alias,
      placeholderToken: token,
    });
    // 1) 无 token 返回空的 OpenAI Chat 目录视图,已认证请求返回绑定别名 -> models 通过。
    const emptyCatalog = await smoke();
    assert.deepEqual(emptyCatalog.attempts.find((attempt) => attempt.protocol === "models"), {
      protocol: "models", ok: true, status: 200,
    });
    // 2) 无 token 仅含其他 Chat 模型(不含该 Responses-only 别名) -> 仍通过。
    tokenlessBody = {
      object: "list",
      data: [{ id: "kaya/other-chat", object: "model", created: 0, owned_by: "fixture" }],
    };
    const otherCatalog = await smoke();
    assert.deepEqual(otherCatalog.attempts.find((attempt) => attempt.protocol === "models"), {
      protocol: "models", ok: true, status: 200,
    });
    // 3) 已认证请求缺少绑定别名 -> 必须失败。
    authBody = { object: "list", data: [] };
    const missingAuthAlias = await smoke();
    assert.equal(missingAuthAlias.attempts.find((attempt) => attempt.protocol === "models")?.ok, false);
    // 4) 无 token 非 200 -> 必须失败。
    authBody = { object: "list", data: [{ id: alias, object: "model", created: 0, owned_by: "fixture" }] };
    tokenlessStatus = 401;
    const unauthRejected = await smoke();
    assert.equal(unauthRejected.attempts.find((attempt) => attempt.protocol === "models")?.ok, false);
  } finally {
    server.close();
    server.closeAllConnections();
    await once(server, "close");
  }
});

test("writeReport:0700/0600、有界保留最新 20 份、不碰其他文件", () => {
  const home = tempHome();
  for (let i = 0; i < 25; i++) {
    const runId = `r${String(i).padStart(11, "0")}`;
    writeReport({ home, checkoutId: "c0ffee123456", runId, report: { run: { result: "proven", run_id: runId } } });
  }
  const dir = join(home, ".kaya-dev-home", "reports", "c0ffee123456");
  assert.equal(statSync(dir).mode & 0o777, 0o700);
  const peers = readdirSync(dir).filter((n) => /^[a-z0-9]{12}\.json$/.test(n));
  assert.equal(peers.length, 20, "最多保留最新 20 份");
  // 其他文件不淘汰
  writeFileSync(join(dir, "notes.txt"), "keep me");
  writeReport({ home, checkoutId: "c0ffee123456", runId: "r99999999999", report: { run: { result: "proven" } } });
  assert.ok(existsSync(join(dir, "notes.txt")));
  assert.equal(readdirSync(dir).filter((n) => /^[a-z0-9]{12}\.json$/.test(n)).length, 20);
  const fileStat = statSync(join(dir, "r99999999999.json"));
  assert.equal(fileStat.mode & 0o777, 0o600);
  const parsed = JSON.parse(readFileSync(join(dir, "r99999999999.json"), "utf8"));
  assert.equal(parsed.run.result, "proven");
});

test("waitAppRunning:已退出的 run 立即返回 exited,不依赖轮询周期", async () => {
  // 已 settled(应用退出)且无 driver 请求、无构建错误 → 必须立刻判 exited,
  // 而不是挂到 timeout。settled 先决的 race 应在微任务内落定。
  const desktop = {
    stderrWindow: () => "some build log without error",
    stats: { driverRequests: 0 },
    run: { settled: Promise.resolve() },
  };
  const t0 = Date.now();
  const result = await waitAppRunning(desktop, { timeoutMs: 60_000 });
  assert.equal(result, "exited");
  assert.ok(Date.now() - t0 < 5_000, "exited 判定必须prompt,不得等轮询周期");
});

test("waitAppRunning:构建错误优先于其它状态", async () => {
  const desktop = {
    stderrWindow: () => "error[E0425]: cannot find function `foo`",
    stats: { driverRequests: 0 },
    run: { settled: new Promise(() => {}) },
  };
  assert.equal(await waitAppRunning(desktop, { timeoutMs: 5_000 }), "build_failed");
});

test("waitAppRunning:driver 请求信号 → running", async () => {
  const desktop = {
    stderrWindow: () => "",
    stats: { driverRequests: 1 },
    run: { settled: new Promise(() => {}) },
  };
  assert.equal(await waitAppRunning(desktop, { timeoutMs: 5_000, settleMs: 1 }), "running");
});

test("报告五段结构使用 SECTIONS/RESULT_CODES 词汇", () => {
  assert.deepEqual(SECTIONS, ["run", "isolation", "gateway", "agents", "cleanup"]);
  for (const code of RESULT_CODES) assert.equal(typeof code, "string");
});


test("前置失败时后续字段标 not_run，不继续执行", async () => {
  const { recordPreconditionHalt } = await import("./dev-verify.mjs");
  const scenarios = ["boot", "gateway", "kimi-instances", "kimi-model"];
  const results = { gateway: { result: "not_proven" } };
  assert.equal(recordPreconditionHalt("gateway", results.gateway, scenarios, 1, results), true);
  assert.deepEqual(results["kimi-instances"], { result: "not_run", error: "precondition_failed" });
  assert.deepEqual(results["kimi-model"], { result: "not_run", error: "precondition_failed" });
  assert.equal(recordPreconditionHalt("kimi-model", { result: "not_proven" }, scenarios, 3, results), false);
});


test("前向字段失败:往返场景记 not_run/precondition_failed,前向真实错误不被掩盖", async () => {
  const { recordDependencyHalt } = await import("./dev-verify.mjs");
  const scenarios = ["boot", "gateway", "kimi-instances", "kimi-model", "kimi-model-return", "kimi-thinking"];
  const results = {
    "kimi-model": {
      result: "not_proven",
      native_outcome: { field: "model", result: "failed", error: "agent_runtime_verify_failed" },
    },
  };
  assert.equal(recordDependencyHalt("kimi-model-return", scenarios, results), true);
  const halted = results["kimi-model-return"];
  assert.equal(halted.result, "not_run");
  assert.equal(halted.error, "precondition_failed");
  assert.equal(halted.blocked_by, "kimi-model");
  // 前向的真实错误原样带过来(不用往返在失败会话上等 idle 的超时盖住根因)。
  assert.equal(halted.upstream_error, "agent_runtime_verify_failed");
  // 前向自己的记录不被改写。
  assert.equal(results["kimi-model"].result, "not_proven");
  assert.equal(
    results["kimi-model"].native_outcome.error,
    "agent_runtime_verify_failed",
  );
});


test("前向字段失败不牵连其它独立字段场景", async () => {
  const { recordDependencyHalt } = await import("./dev-verify.mjs");
  const scenarios = ["boot", "gateway", "kimi-instances", "kimi-model", "kimi-model-return", "kimi-thinking", "kimi-permission"];
  const results = { "kimi-model": { result: "not_proven", error: "agent_runtime_verify_failed" } };
  // 独立字段场景没有依赖 → 不拦。
  assert.equal(recordDependencyHalt("kimi-thinking", scenarios, results), false);
  assert.equal(recordDependencyHalt("kimi-permission", scenarios, results), false);
  assert.equal(results["kimi-thinking"], undefined);
  assert.equal(results["kimi-permission"], undefined);
});


test("前向成功或本轮没跑前向时,往返场景照常执行", async () => {
  const { recordDependencyHalt } = await import("./dev-verify.mjs");
  const scenarios = ["boot", "gateway", "kimi-instances", "kimi-model", "kimi-model-return"];
  const proven = { "kimi-model": { result: "proven" } };
  assert.equal(recordDependencyHalt("kimi-model-return", scenarios, proven), false);
  assert.equal(proven["kimi-model-return"], undefined);
  // 本轮没跑前向(用户只点了往返)→ 不拦。
  const onlyReturn = ["kimi-model-return"];
  const results = {};
  assert.equal(recordDependencyHalt("kimi-model-return", onlyReturn, results), false);
  assert.equal(results["kimi-model-return"], undefined);
});


// ─── Task 6G:Kimi thinking / permission 的双向场景与依赖收口 ───────────
//
// 依赖收口按**字段**泛化:每个返回场景依赖**它自己的**前向(不是「上一
// 个」场景)。前向非 proven → 返回场景 not_run / precondition_failed,
//并保留 blocked_by 与前向真实错误;其它独立字段不受影响。

test("依赖收口按字段泛化:thinking / permission 的返回各依赖自己的前向", async () => {
  const { recordDependencyHalt, scenarioDependency } = await import("./dev-verify.mjs");
  assert.equal(scenarioDependency("kimi-model-return"), "kimi-model");
  assert.equal(scenarioDependency("kimi-thinking-return"), "kimi-thinking");
  assert.equal(scenarioDependency("kimi-permission-return"), "kimi-permission");
  // 前向场景本身没有依赖。
  assert.equal(scenarioDependency("kimi-thinking"), null);
  assert.equal(scenarioDependency("kimi-permission"), null);
});

test("thinking 前向失败:返回记 not_run/precondition_failed 并保留前向真实错误", async () => {
  const { recordDependencyHalt } = await import("./dev-verify.mjs");
  const scenarios = [
    "boot", "gateway", "kimi-instances",
    "kimi-thinking", "kimi-thinking-return",
    "kimi-permission", "kimi-permission-return",
  ];
  const results = {
    "kimi-thinking": {
      result: "not_proven",
      native_outcome: { field: "thinking", result: "failed", error: "agent_runtime_verify_failed" },
    },
  };
  assert.equal(recordDependencyHalt("kimi-thinking-return", scenarios, results), true);
  const halted = results["kimi-thinking-return"];
  assert.equal(halted.result, "not_run");
  assert.equal(halted.error, "precondition_failed");
  assert.equal(halted.blocked_by, "kimi-thinking");
  assert.equal(halted.upstream_error, "agent_runtime_verify_failed");
  // 前向自己的记录不被改写;permission 是独立字段,不受影响。
  assert.equal(results["kimi-thinking"].result, "not_proven");
  assert.equal(recordDependencyHalt("kimi-permission", scenarios, results), false);
  assert.equal(results["kimi-permission"], undefined);
  // permission 的**返回**只认**它自己的**前向:前向还没出结果 → 不放行,
  // 但阻塞原因不是 thinking 的失败。
  assert.equal(recordDependencyHalt("kimi-permission-return", scenarios, results), true);
  assert.equal(results["kimi-permission-return"].blocked_by, "kimi-permission");
  assert.equal(results["kimi-permission-return"].upstream_error, null);
});

test("permission 前向失败:返回场景记 not_run/precondition_failed,错误不被掩盖", async () => {
  const { recordDependencyHalt } = await import("./dev-verify.mjs");
  const scenarios = ["kimi-permission", "kimi-permission-return"];
  const results = { "kimi-permission": { result: "not_proven", error: "agent_runtime_unsupported" } };
  assert.equal(recordDependencyHalt("kimi-permission-return", scenarios, results), true);
  assert.equal(results["kimi-permission-return"].result, "not_run");
  assert.equal(results["kimi-permission-return"].blocked_by, "kimi-permission");
  assert.equal(results["kimi-permission-return"].upstream_error, "agent_runtime_unsupported");
});

test("前向在本轮但还没出结果(顺序未到)也不放行返回场景", async () => {
  // 「不按参数顺序碰巧正确」:依赖按**场景 id**判定,不是按位置。
  const { recordDependencyHalt } = await import("./dev-verify.mjs");
  const scenarios = ["kimi-thinking-return", "kimi-thinking"];
  const results = {};
  assert.equal(recordDependencyHalt("kimi-thinking-return", scenarios, results), true);
  assert.equal(results["kimi-thinking-return"].result, "not_run");
  assert.equal(results["kimi-thinking-return"].error, "precondition_failed");
  assert.equal(results["kimi-thinking-return"].blocked_by, "kimi-thinking");
});

test("执行顺序按依赖收敛:返回场景永远排在自己的前向之后(与参数顺序无关)", async () => {
  const { orderScenarios, scenarioDependency } = await import("./dev-verify.mjs");
  const forwardFirst = ["boot", "gateway", "kimi-instances", "kimi-thinking", "kimi-thinking-return"];
  const returnFirst = ["boot", "gateway", "kimi-instances", "kimi-thinking-return", "kimi-thinking"];
  assert.deepEqual(orderScenarios(forwardFirst), forwardFirst);
  assert.deepEqual(orderScenarios(returnFirst), forwardFirst);
  // 三个字段的返回各自跟着自己的前向。
  const mixed = ["kimi-permission-return", "kimi-thinking-return", "kimi-model-return", "kimi-permission", "kimi-thinking", "kimi-model"];
  const ordered = orderScenarios(mixed);
  assert.deepEqual(ordered, [
    "kimi-permission", "kimi-permission-return",
    "kimi-thinking", "kimi-thinking-return",
    "kimi-model", "kimi-model-return",
  ]);
  // 不变量:每个返回场景都在**它自己的**前向之后。
  for (const id of ordered) {
    const dependency = scenarioDependency(id);
    if (!dependency) continue;
    assert.ok(
      ordered.indexOf(dependency) < ordered.indexOf(id),
      `${id} 必须排在 ${dependency} 之后`,
    );
  }
});

test("Kimi 返回场景在场景闭集与超时表里(不是未登记 id)", async () => {
  const { ALL_SCENARIOS, SCENARIO_TIMEOUTS } = await import("./dev-verify.mjs");
  for (const id of ["kimi-thinking", "kimi-thinking-return", "kimi-permission", "kimi-permission-return"]) {
    assert.ok(ALL_SCENARIOS.includes(id), `${id} 必须在场景闭集里`);
    assert.equal(typeof SCENARIO_TIMEOUTS[id], "number", `${id} 必须有超时预算`);
  }
});

test("返回场景按原生字段名比对证据(不按场景 id 派生)", async () => {
  const { kimiFieldName, kimiReportKey } = await import("./dev-verify.mjs");
  assert.equal(kimiFieldName("kimi-model"), "model");
  assert.equal(kimiFieldName("kimi-model-return"), "model");
  assert.equal(kimiFieldName("kimi-thinking"), "thinking");
  assert.equal(kimiFieldName("kimi-thinking-return"), "thinking");
  assert.equal(kimiFieldName("kimi-permission"), "permission");
  assert.equal(kimiFieldName("kimi-permission-return"), "permission");
  // 报告键:往返证据不覆盖前向证据。
  assert.equal(kimiReportKey("kimi-thinking"), "thinking");
  assert.equal(kimiReportKey("kimi-thinking-return"), "thinking-return");
  assert.equal(kimiReportKey("kimi-permission-return"), "permission-return");
});

test("目标选择:依据真实 baseline 与生产候选集合,不猜替换档", async () => {
  const { selectFieldTarget } = await import("../tests/live/scenarios/kimi.mjs");
  const options = ["low", "medium", "high", "xhigh"];
  // 请求目标在候选集合内且与基线不同 → 用它。
  assert.equal(selectFieldTarget({ requested: "xhigh", baseline: "high", options }), "xhigh");
  // 请求目标 == 基线 → 无变化提交 → 取候选集合里第一个不同的值。
  assert.equal(selectFieldTarget({ requested: "xhigh", baseline: "xhigh", options }), "low");
  // 请求目标不在候选集合 → 数据层明确证明不在闭集 → unsupported 语义。
  assert.throws(
    () => selectFieldTarget({ requested: "max", baseline: "high", options }),
    /verify_target_not_in_closed_set/,
  );
  // 候选集合读不到 → **读失败**,不是「不在闭集」。
  assert.throws(
    () => selectFieldTarget({ requested: "xhigh", baseline: "high", options: [] }),
    /read_only_failed/,
  );
});

test("返回场景:目标等于基线时不替换(零写入,固定码)", async () => {
  const { selectFieldTarget } = await import("../tests/live/scenarios/kimi.mjs");
  const options = ["low", "medium", "high", "xhigh"];
  // 返回的目标就是「要恢复的那个值」——替换成别的档等于没返回。
  assert.throws(
    () => selectFieldTarget({ requested: "high", baseline: "high", options, allowSubstitute: false }),
    /verify_no_change_target/,
  );
  // 不在闭集 → 同样是 unsupported 语义,不是「换个别的」。
  assert.throws(
    () => selectFieldTarget({ requested: "max", baseline: "high", options, allowSubstitute: false }),
    /verify_target_not_in_closed_set/,
  );
});

test("字段结局带出当轮真实基线:返回场景据此恢复前向之前的值", async () => {
  const { kimiFieldResult } = await import("./dev-verify.mjs");
  const result = kimiFieldResult(
    "kimi-thinking",
    { ok: true, targetPane: "pane-1", targetValue: "xhigh", baselineValue: "high", applied: true },
    {
      diffCount: 0,
      violations: [],
      verifyEvents: { counts: new Map([["runtime_open_sequence", 2]]), rejected: [], foreign: 0 },
      freshDefault: { default_native_state: "model=x|thinking=high|permission=manual" },
      nativeOutcome: { field: "thinking", target: "xhigh", result: "applied", pane_id: "pane-1" },
      fieldOutcomes: [],
    },
  );
  // 前向的基线(thinking=high)必须原样带出 —— 返回场景的恢复目标就是它。
  assert.equal(result.baseline_value, "high");
  assert.equal(result.scenario_target.value, "xhigh");
});

test("字段报告必须带保存后输入检查证据(input_check;缺省为 null)", async () => {
  // review I1:输入检查结果必须进入最终字段报告,每个 applied 方向都能看到
  // 「保存后终端仍可写」的证据(或显式 skipped),不能只留在场景 evidence。
  const { kimiFieldResult } = await import("./dev-verify.mjs");
  const options = {
    diffCount: 0,
    violations: [],
    verifyEvents: { counts: new Map(), rejected: [], foreign: 0 },
  };
  const check = { checks: 2, settlement: "input-settled", rejected: false };
  const withCheck = kimiFieldResult(
    "kimi-model",
    { ok: true, targetPane: "pane-1", targetValue: "kaya/live-b", applyOutcome: "applied", applyAttempts: 1, inputCheck: check },
    options,
  );
  assert.deepEqual(withCheck.input_check, check);
  const missing = kimiFieldResult(
    "kimi-model",
    { ok: true, targetPane: "pane-1", targetValue: "kaya/live-b" },
    options,
  );
  assert.equal(missing.input_check, null, "缺省必须是显式 null,不是 undefined");
});

test("setGatewayPort 把真实端口写回本运行 manifest", async () => {
  const { mkdtempSync, mkdirSync, rmSync } = await import("node:fs");
  const { tmpdir } = await import("node:os");
  const { join, resolve } = await import("node:path");
  const { runProfile, writeRuntimeManifest, readRuntimeManifest } = await import("./dev-profiles.mjs");
  const { publishGatewayPort } = await import("./dev-verify.mjs");
  const home = mkdtempSync(join(tmpdir(), "kaya-gateway-port-"));
  try {
    const profile = runProfile(home, resolve("."));
    mkdirSync(profile.home, { recursive: true, mode: 0o700 });
    writeRuntimeManifest(profile, { ports: { vite: 12345, fixture: 12346, gateway: 0 } });
    await publishGatewayPort(profile, 54321);
    assert.equal(readRuntimeManifest(profile.env.KAYA_VERIFY_MANIFEST).ports.gateway, 54321);
    await assert.rejects(publishGatewayPort(profile, 0), /verify_gateway_port_invalid/);
  } finally {
    rmSync(home, { recursive: true, force: true });
  }
});


// ─── Task 6H:Codex model 双向场景、依赖收口与配置边界 ──────────────────
//
// Task 6G 的语义原样沿用(每个字段的返回依赖**它自己的**前向;前向非
// proven → 返回 not_run / precondition_failed,前向真实错误不被掩盖),
// 差别只在 agent 与字段:这里只做 codex 的 model。

test("codex 的 model 双向场景在场景闭集与超时表里", async () => {
  const { ALL_SCENARIOS, SCENARIO_TIMEOUTS } = await import("./dev-verify.mjs");
  for (const id of ["codex-instances", "codex-model", "codex-model-return"]) {
    assert.ok(ALL_SCENARIOS.includes(id), `${id} 必须在场景闭集里`);
    assert.equal(typeof SCENARIO_TIMEOUTS[id], "number", `${id} 必须有超时预算`);
  }
  // fresh-default-codex 是**内部驱动**的 C(与 fresh-default-kimi 同款):
  // 它在场景 registry 里,但不在用户可选的 --scenario 矩阵里。
  assert.equal(typeof SCENARIO_TIMEOUTS["fresh-default-codex"], "number");
  assert.ok(!ALL_SCENARIOS.includes("fresh-default-codex"));
  assert.ok(!ALL_SCENARIOS.includes("fresh-default-kimi"));
});

test("依赖收口按字段泛化:codex 的返回依赖它自己的前向", async () => {
  const { recordDependencyHalt, scenarioDependency } = await import("./dev-verify.mjs");
  assert.equal(scenarioDependency("codex-model-return"), "codex-model");
  assert.equal(scenarioDependency("codex-model"), null);
  // 前向失败 → 返回记 not_run / precondition_failed,前向真实错误原样带过。
  const scenarios = ["codex-instances", "codex-model", "codex-model-return"];
  const results = {
    "codex-model": {
      result: "not_proven",
      native_outcome: { field: "model", result: "failed", error: "agent_runtime_verify_failed" },
    },
  };
  assert.equal(recordDependencyHalt("codex-model-return", scenarios, results), true);
  const halted = results["codex-model-return"];
  assert.equal(halted.result, "not_run");
  assert.equal(halted.error, "precondition_failed");
  assert.equal(halted.blocked_by, "codex-model");
  assert.equal(halted.upstream_error, "agent_runtime_verify_failed");
  // 前向自己的记录不被改写。
  assert.equal(results["codex-model"].result, "not_proven");
});

test("执行顺序按依赖收敛:codex 的返回排在自己的前向之后", async () => {
  const { orderScenarios, scenarioDependency } = await import("./dev-verify.mjs");
  const forwardFirst = ["boot", "gateway", "codex-instances", "codex-model", "codex-model-return"];
  const returnFirst = ["boot", "gateway", "codex-instances", "codex-model-return", "codex-model"];
  assert.deepEqual(orderScenarios(forwardFirst), forwardFirst);
  assert.deepEqual(orderScenarios(returnFirst), forwardFirst);
  for (const id of orderScenarios(returnFirst)) {
    const dependency = scenarioDependency(id);
    if (!dependency) continue;
    assert.ok(orderScenarios(returnFirst).indexOf(dependency) < orderScenarios(returnFirst).indexOf(id));
  }
});

test("codex 的返回场景按原生字段名比对证据(不按场景 id 派生)", async () => {
  const { codexFieldName, codexReportKey } = await import("./dev-verify.mjs");
  assert.equal(codexFieldName("codex-model"), "model");
  assert.equal(codexFieldName("codex-model-return"), "model");
  // 报告键:往返证据不覆盖前向证据。
  assert.equal(codexReportKey("codex-model"), "model");
  assert.equal(codexReportKey("codex-model-return"), "model-return");
});

test("codex 字段结局:applied 只认**目标 pane 的精确原生 applied**", async () => {
  const { codexFieldResult } = await import("./dev-verify.mjs");
  const evidence = {
    ok: true,
    targetPane: "pane-1",
    targetValue: "kaya/live-b",
    baselineValue: "kaya/live-a",
    applied: true,
    // 并发 B 的当轮状态摘要(字段操作前后逐字相同才叫「B 不变」)。
    secondInstanceBefore: "model=live-a|thinking=-|permission=-",
    secondInstanceAfter: "model=live-a|thinking=-|permission=-",
  };
  const base = {
    diffCount: 0,
    violations: [],
    verifyEvents: { counts: new Map([["runtime_open_sequence", 2]]), rejected: [], foreign: 0 },
    freshDefault: { default_native_state: "model=live-a|thinking=-|permission=-" },
    fieldOutcomes: [],
  };
  const proven = codexFieldResult("codex-model", evidence, {
    ...base,
    nativeOutcome: { field: "model", target: "kaya/live-b", result: "applied", pane_id: "pane-1" },
  });
  assert.equal(proven.applied, true);
  assert.equal(proven.result, "proven");
  // 前向的基线(别名)必须原样带出 —— 返回场景的恢复目标就是它。
  assert.equal(proven.baseline_value, "kaya/live-a");
  // 目标别名不匹配的原生结局**不算** applied。
  const wrongTarget = codexFieldResult("codex-model", evidence, {
    ...base,
    nativeOutcome: { field: "model", target: "kaya/live-a", result: "applied", pane_id: "pane-1" },
  });
  assert.equal(wrongTarget.applied, false);
  // pane 不匹配的原生结局也不算。
  const wrongPane = codexFieldResult("codex-model", evidence, {
    ...base,
    nativeOutcome: { field: "model", target: "kaya/live-b", result: "applied", pane_id: "pane-2" },
  });
  assert.equal(wrongPane.applied, false);
  // 失败(而不是 applied)的原生结局不算。
  const failed = codexFieldResult("codex-model", evidence, {
    ...base,
    nativeOutcome: { field: "model", target: "kaya/live-b", result: "failed", error: "agent_runtime_verify_failed", pane_id: "pane-1" },
  });
  assert.equal(failed.applied, false);
  assert.equal(failed.result, "not_proven");
});

test("codex 配置边界:config.toml / 其它 tmp / 模型库写入都是违规,arg0 shim 不是", async () => {
  const { agentConfigViolations, AGENT_CONFIG_ROOTS } = await import("./dev-verify.mjs");
  assert.equal(AGENT_CONFIG_ROOTS.codex, ".codex");
  const diff = [
    { path: ".codex/tmp/arg0-macos/codex-arg0abc/.lock" },
    { path: ".codex/tmp/other/file" },
    { path: ".codex/config.toml" },
    { path: ".codex/kaya.config.toml" },
    { path: ".kaya/model-library.json" },
    { path: ".codex/sessions/rollout.jsonl" },
  ];
  const { violations } = await agentConfigViolations("codex", diff, { home: "/nonexistent-home" });
  // arg0 shim 与会话文件在白名单里;其余全部是违规。
  assert.ok(!violations.includes(".codex/tmp/arg0-macos/codex-arg0abc/.lock"));
  assert.ok(!violations.includes(".codex/sessions/rollout.jsonl"));
  assert.ok(violations.includes(".codex/tmp/other/file"));
  assert.ok(violations.includes(".codex/config.toml"));
  assert.ok(violations.includes(".codex/kaya.config.toml"));
  // 模型库写入 = 越界写(operator 侧豁免里显式排除模型库)。
  assert.ok(violations.includes("outside:.kaya/model-library.json"));
});

test("codex 的占位 token 与绑定别名只认网关形态", async () => {
  const { readCodexPlaceholderToken, readBoundAliasFor } = await import("./dev-verify.mjs");
  const home = mkdtempSync(join(tmpdir(), "kaya-codex-token-"));
  mkdirSync(join(home, ".codex"), { recursive: true });
  mkdirSync(join(home, ".kaya"), { recursive: true });
  assert.equal(readCodexPlaceholderToken(home), null); // 无文件
  writeFileSync(join(home, ".codex", "kaya.config.toml"), '# empty\n');
  assert.equal(readCodexPlaceholderToken(home), null);
  writeFileSync(join(home, ".codex", "kaya.config.toml"), [
    '[model_providers."kaya"]',
    'base_url = "http://127.0.0.1:41001/v1"',
    'experimental_bearer_token = "kayagw_codex_0123456789abcdef"',
    "",
  ].join("\n"));
  assert.equal(readCodexPlaceholderToken(home), "kayagw_codex_0123456789abcdef");
  // 真 key 形态绝不放行。
  writeFileSync(join(home, ".codex", "kaya.config.toml"), '[model_providers."kaya"]\nexperimental_bearer_token = "sk-real-user-key"\n');
  assert.equal(readCodexPlaceholderToken(home), null);
  // 绑定别名:via_gateway 才有;slug 缺失回落 provider_id。
  writeFileSync(join(home, ".kaya", "model-library.json"), JSON.stringify({
    providers: [{ id: "p_abcd1234", models: [{ id: "live-a", slug: "p_abcd1234" }] }],
    bindings: { codex: { provider_id: "p_abcd1234", model_id: "live-a", via_gateway: true } },
  }));
  assert.equal(readBoundAliasFor(home, "codex"), "kaya/p_abcd1234");
  writeFileSync(join(home, ".kaya", "model-library.json"), JSON.stringify({
    providers: [{ id: "p_abcd1234", models: [{ id: "live-a", slug: "p_abcd1234" }] }],
    bindings: { codex: { provider_id: "p_abcd1234", model_id: "live-a", via_gateway: false } },
  }));
  assert.equal(readBoundAliasFor(home, "codex"), null);
});


// ─── Task 6H fix round 1:独立审查 C1 / I1 ──────────────────────────────
//
// C1:`agentConfigViolations` 用 **agent id**(`kimi-code`)查 `CONFIG_ALLOWLISTS`
// (键是 `kimi`)—— 查不到就 fail-closed 成「全部违规」,于是 Kimi 窗口内任何
// `.kimi-code/**` 变化都判违规(改坏 Task 6G 已验收路径)。
// I1:验收场景的**第二次 UI 重试**会把「写闸零字节拒写」与「已写但核验失败」
// 两种错误混成同一类,可能拼出半份重试许可;裁决是**不再重试**,error 相位
// 直接返回真实失败证据。

test("C1 配置边界走 supervisor 路径:agent id → 白名单键的显式映射", async () => {
  const { agentConfigViolations, AGENT_CONFIG_ROOTS, AGENT_ALLOWLIST_KEYS } =
    await import("./dev-verify.mjs");
  // agent id 与白名单键**不是同一个字符串**,必须显式映射。
  assert.equal(AGENT_CONFIG_ROOTS["kimi-code"], ".kimi-code");
  assert.equal(AGENT_ALLOWLIST_KEYS["kimi-code"], "kimi");
  assert.equal(AGENT_ALLOWLIST_KEYS.codex, "codex");
  // Kimi:合法运行态通过(过白名单),配置变化违规。
  const runtime = await agentConfigViolations("kimi-code", [
    { path: ".kimi-code/logs/x.log" },
    { path: ".kimi-code/cache/y.bin" },
    { path: ".kimi-code/sessions/.index-cache/z" },
  ]);
  assert.deepEqual(runtime.violations, [], "Kimi 的合法运行态变化不得被判违规");
  const config = await agentConfigViolations("kimi-code", [
    { path: ".kimi-code/config.toml" },
  ]);
  assert.deepEqual(config.violations, [".kimi-code/config.toml"], "Kimi 的配置变化必须是违规");
  // Codex:arg0 shim(已证明的生产者)通过,config.toml 违规。
  const codexRuntime = await agentConfigViolations("codex", [
    { path: ".codex/tmp/arg0-macos/codex-arg0abc/.lock" },
    { path: ".codex/sessions/rollout.jsonl" },
  ]);
  assert.deepEqual(codexRuntime.violations, []);
  const codexConfig = await agentConfigViolations("codex", [
    { path: ".codex/config.toml" },
  ]);
  assert.ok(codexConfig.violations.includes(".codex/config.toml"));
  // 模型库写入 = 越界写(操作者侧豁免显式排除模型库)。
  const library = await agentConfigViolations("codex", [
    { path: ".kaya/model-library.json" },
  ]);
  assert.ok(library.violations.includes("outside:.kaya/model-library.json"));
  // 未知 agent → fail-closed(变化都算违规),不得静默放行:它没有配置根,
  // 任何变化都算「配置根之外」的越界写。
  const unknown = await agentConfigViolations("some-other-agent", [
    { path: ".whatever/x" },
  ]);
  assert.deepEqual(unknown.violations, ["outside:.whatever/x"]);
});

test("6P 跨 Agent 运行态归属:并发其它 agent 的已证明运行态不是本字段越界写", async () => {
  // 回归(controller run c470966f96e8):--all-agents 全矩阵下四家 A/B
  // 实例并发存活,kimi/codex 的字段窗口里出现**别的 agent**的已证明
  // 运行态(claude 的 telemetry 缓存、codex 的 logs_2.sqlite-shm、
  // opencode 的 .local 锁 / 日志),被「配置根之外一律越界」误杀。
  // 归属规则:只豁免**其它 agent 各家精确运行态白名单**(evidence.mjs
  // CONFIG_ALLOWLISTS,逐条来自各家单独验收的真实 run)与登记过的配置根
  // 外运行态例外;活动配置 / 模型库 / 全局默认 / 未知路径不在任何白名单,
  // 照常违规 —— 绝不按 `.claude/` / `.codex/` / `.local/` 整目录宽豁免。
  const { agentConfigViolations } = await import("./dev-verify.mjs");
  // kimi 窗口:claude telemetry / codex sqlite sidecar / opencode 锁与日志。
  const kimiWindow = await agentConfigViolations("kimi-code", [
    { path: ".claude/telemetry/1p_failed_events.aaaaaaaa-bbbb.cccccccc.json" },
    { path: ".codex/logs_2.sqlite-shm" },
    { path: ".local/state/opencode/locks/abcd1234.lock/meta.json" },
    { path: ".local/share/opencode/log/opencode.log" },
  ], { home: "/nonexistent-home" });
  assert.deepEqual(kimiWindow.violations, []);
  // codex 窗口:opencode 运行态。
  const codexWindow = await agentConfigViolations("codex", [
    { path: ".local/share/opencode/log/opencode.log" },
    { path: ".local/state/opencode/locks/abcd1234.lock/heartbeat" },
  ], { home: "/nonexistent-home" });
  assert.deepEqual(codexWindow.violations, []);
  // 本 agent 自己的白名单口径不变(kimi 合法运行态通过,配置违规)。
  const own = await agentConfigViolations("kimi-code", [
    { path: ".kimi-code/logs/x.log" },
    { path: ".kimi-code/config.toml" },
  ]);
  assert.deepEqual(own.violations, [".kimi-code/config.toml"]);
  // 反面:活动配置 / 未知路径 / 模型库仍然违规(没有整目录豁免)。
  const hostile = await agentConfigViolations("kimi-code", [
    { path: ".claude/settings.json" },
    { path: ".codex/config.toml" },
    { path: ".config/opencode/opencode.json" },
    { path: ".local/state/other-app/x.json" },
    { path: ".claude/unknown-dir/x.json" },
    { path: ".kaya/model-library.json" },
  ], { home: "/nonexistent-home" });
  for (const p of [
    ".claude/settings.json",
    ".codex/config.toml",
    ".config/opencode/opencode.json",
    ".local/state/other-app/x.json",
    ".claude/unknown-dir/x.json",
    ".kaya/model-library.json",
  ]) {
    assert.ok(
      hostile.violations.some((v) => v === p || v === `outside:${p}`),
      `${p} 必须仍是违规`,
    );
  }
});

test("I1 验收场景不做第二次 UI 重试(error 相位直接返回真实失败证据)", async () => {
  const { readFileSync } = await import("node:fs");
  const runtimeField = readFileSync(
    new URL("../tests/live/scenarios/runtime-field.mjs", import.meta.url), "utf8");
  const codex = readFileSync(
    new URL("../tests/live/scenarios/codex.mjs", import.meta.url), "utf8");
  for (const [name, src] of [["runtime-field.mjs", runtimeField], ["codex.mjs", codex]]) {
    assert.ok(!src.includes("maxAttempts"), `${name} 不得有第二次尝试的口子`);
    assert.ok(
      !src.includes("agent-runtime-config-retry"),
      `${name} 不得点生产的重试入口(零写入证据缺失时重试会拼出半份许可)`,
    );
  }
});

test("I1 error 相位如实报告,且永远不被拼成成功", async () => {
  const { codexFieldResult } = await import("./dev-verify.mjs");
  const base = {
    diffCount: 0,
    violations: [],
    verifyEvents: { counts: new Map([["runtime_open_sequence", 1]]), rejected: [], foreign: 0 },
    freshDefault: { default_native_state: "model=live-a|thinking=-|permission=-" },
    fieldOutcomes: [],
  };
  const evidence = {
    ok: true,
    targetPane: "pane-1",
    targetValue: "kaya/live-b",
    baselineValue: "kaya/live-a",
    applied: false,
    secondInstanceBefore: "model=live-a|thinking=-|permission=-",
    secondInstanceAfter: "model=live-a|thinking=-|permission=-",
    // error 相位:一次尝试、真实错误码。
    applyOutcome: "error",
    applyAttempts: 1,
    applyFirstError: "agent_runtime_verify_failed",
  };
  const result = codexFieldResult("codex-model", evidence, {
    ...base,
    nativeOutcome: { field: "model", target: "kaya/live-b", result: "failed", error: "agent_runtime_verify_failed", pane_id: "pane-1" },
  });
  assert.equal(result.result, "not_proven");
  assert.equal(result.applied, false);
  assert.equal(result.apply_outcome, "error");
  assert.equal(result.apply_attempts, 1);
  assert.equal(result.apply_first_error, "agent_runtime_verify_failed");
  // 就算原生结局写着 applied,**页面观察到 error 相位**也不得判成功。
  const mismatched = codexFieldResult("codex-model", evidence, {
    ...base,
    nativeOutcome: { field: "model", target: "kaya/live-b", result: "applied", pane_id: "pane-1" },
  });
  assert.equal(mismatched.applied, false, "error 相位不得被拼成 applied");
  assert.equal(mismatched.result, "not_proven");
});

test("I1 抛错路径不丢提交信息(尝试次数 / 第一次的固定错误码)", async () => {
  const { scenarioFailureEvidence } = await import("./dev-verify.mjs");
  const error = new Error("verify_config_not_applied");
  error.applyAttempts = 1;
  error.applyFirstError = "agent_runtime_not_idle";
  const evidence = scenarioFailureEvidence(error, { operation: "read:op", cause_site: "tests/live/x.mjs:1:1" });
  assert.equal(evidence.ok, false);
  assert.equal(evidence.failure, "verify_config_not_applied");
  assert.equal(evidence.applyAttempts, 1);
  assert.equal(evidence.applyFirstError, "agent_runtime_not_idle");
  // 没有附带的字段 → 不臆造(仍是 null 语义:字段缺省即缺省)。
  const plain = scenarioFailureEvidence(new Error("scenario_error"));
  assert.equal(plain.applyAttempts, undefined);
  assert.equal(plain.applyFirstError, undefined);
});

test("探测失败码随证据带出(fix round 1:固定码不再被吞,自由文本不外泄)", async () => {
  const { scenarioFailureEvidence } = await import("./dev-verify.mjs");
  // 场景抛错时附带的探测固定码 → 证据里原样带出(报告据此分辨
  // verify_failed / instance_changed / not_idle / read_only_failed …)。
  const error = new Error("verify_baseline_unknown");
  error.probeError = "agent_runtime_verify_failed";
  const evidence = scenarioFailureEvidence(error, { operation: "read:runtime_native_field", cause_site: "tests/live/scenarios/codex.mjs:1:1" });
  assert.equal(evidence.failure, "verify_baseline_unknown");
  assert.equal(evidence.baselineProbeError, "agent_runtime_verify_failed");
  // 闭集外的值(自由文本)一律不带出 —— 零正文纪律在 supervisor 侧再收一道。
  const free = new Error("verify_baseline_unknown");
  free.probeError = "some terminal text";
  assert.equal(scenarioFailureEvidence(free).baselineProbeError, undefined);
  // 没有附带 → 不臆造。
  assert.equal(scenarioFailureEvidence(new Error("verify_baseline_unknown")).baselineProbeError, undefined);
});


// ─── Task 6I:Codex thinking / permission 双向场景、依赖与基线口径 ────────
//
// Task 6H 的语义原样沿用(每个字段的返回依赖**它自己的**前向;前向非
// proven → 返回 not_run / precondition_failed,前向真实错误不被掩盖;
// 独立字段的前向不互相阻断),差别只在 agent 与字段:这里是 codex 的
// thinking / permission。

test("codex 的 thinking / permission 双向场景在场景闭集与超时表里", async () => {
  const { ALL_SCENARIOS, SCENARIO_TIMEOUTS } = await import("./dev-verify.mjs");
  for (const id of [
    "codex-thinking", "codex-thinking-return",
    "codex-permission", "codex-permission-return",
  ]) {
    assert.ok(ALL_SCENARIOS.includes(id), `${id} 必须在场景闭集里`);
    assert.equal(typeof SCENARIO_TIMEOUTS[id], "number", `${id} 必须有超时预算`);
  }
});

test("依赖按字段泛化:codex 的 thinking / permission 返回各依赖自己的前向", async () => {
  const { recordDependencyHalt, scenarioDependency } = await import("./dev-verify.mjs");
  assert.equal(scenarioDependency("codex-thinking-return"), "codex-thinking");
  assert.equal(scenarioDependency("codex-permission-return"), "codex-permission");
  assert.equal(scenarioDependency("codex-thinking"), null);
  assert.equal(scenarioDependency("codex-permission"), null);
  const scenarios = [
    "codex-thinking", "codex-thinking-return",
    "codex-permission", "codex-permission-return",
  ];
  const results = {
    "codex-thinking": {
      result: "not_proven",
      error: "verify_baseline_unknown",
      native_outcome: { field: "thinking", result: "failed", error: "agent_runtime_unsupported" },
    },
  };
  // 思考的前向失败 → 思考的返回不跑(not_run / precondition_failed)。
  assert.equal(recordDependencyHalt("codex-thinking-return", scenarios, results), true);
  const halted = results["codex-thinking-return"];
  assert.equal(halted.result, "not_run");
  assert.equal(halted.error, "precondition_failed");
  assert.equal(halted.blocked_by, "codex-thinking");
  assert.equal(halted.upstream_error, "verify_baseline_unknown");
  // **独立字段不互相阻断**:权限的前向照常跑(思考失败不牵连它)。
  assert.equal(recordDependencyHalt("codex-permission", scenarios, results), false);
  assert.equal(results["codex-permission"], undefined);
  // 权限的前向失败 → 权限的返回不跑;思考的返回不被改写。
  results["codex-permission"] = { result: "not_proven", error: "agent_runtime_verify_failed" };
  assert.equal(recordDependencyHalt("codex-permission-return", scenarios, results), true);
  assert.equal(results["codex-permission-return"].result, "not_run");
  assert.equal(results["codex-permission-return"].blocked_by, "codex-permission");
  assert.equal(results["codex-thinking-return"].blocked_by, "codex-thinking");
});

test("执行顺序按依赖收敛:codex 的 thinking / permission 返回排在自己的前向之后", async () => {
  const { orderScenarios, scenarioDependency } = await import("./dev-verify.mjs");
  const forwardFirst = [
    "boot", "gateway", "codex-instances",
    "codex-thinking", "codex-thinking-return",
    "codex-permission", "codex-permission-return",
  ];
  const returnFirst = [
    "boot", "gateway", "codex-instances",
    "codex-permission-return", "codex-permission",
    "codex-thinking-return", "codex-thinking",
  ];
  assert.deepEqual(orderScenarios(forwardFirst), forwardFirst);
  // 顺序**只**按依赖收敛(返回排在自己的前向之后);字段之间的相对顺序
  // 保持用户给出的顺序 —— 判定不依赖参数顺序,但也不改写它。
  const ordered = orderScenarios(returnFirst);
  assert.deepEqual(ordered, [
    "boot", "gateway", "codex-instances",
    "codex-permission", "codex-permission-return",
    "codex-thinking", "codex-thinking-return",
  ]);
  for (const id of ordered) {
    const dependency = scenarioDependency(id);
    if (!dependency) continue;
    assert.ok(
      ordered.indexOf(dependency) < ordered.indexOf(id),
      `${id} 必须排在自己的前向之后`,
    );
  }
});

test("codex 的 thinking / permission 返回场景按原生字段名比对证据", async () => {
  const { codexFieldName, codexReportKey } = await import("./dev-verify.mjs");
  assert.equal(codexFieldName("codex-thinking"), "thinking");
  assert.equal(codexFieldName("codex-thinking-return"), "thinking");
  assert.equal(codexFieldName("codex-permission"), "permission");
  assert.equal(codexFieldName("codex-permission-return"), "permission");
  // 报告键:往返证据不覆盖前向证据。
  assert.equal(codexReportKey("codex-thinking"), "thinking");
  assert.equal(codexReportKey("codex-thinking-return"), "thinking-return");
  assert.equal(codexReportKey("codex-permission"), "permission");
  assert.equal(codexReportKey("codex-permission-return"), "permission-return");
});

test("codex 字段结局:thinking / permission 的 applied 只认目标 pane 的精确原生 applied", async () => {
  const { codexFieldResult } = await import("./dev-verify.mjs");
  const evidence = {
    ok: true,
    targetPane: "pane-1",
    targetValue: "xhigh",
    baselineValue: "medium",
    baselineSource: "native_probe",
    applied: true,
    secondInstanceBefore: "model=live-a|thinking=-|permission=-",
    secondInstanceAfter: "model=live-a|thinking=-|permission=-",
  };
  const base = {
    diffCount: 0,
    violations: [],
    verifyEvents: { counts: new Map([["runtime_open_sequence", 1]]), rejected: [], foreign: 0 },
    freshDefault: {
      agent: "codex",
      default_native_state: "model=live-a|thinking=-|permission=-",
      // C 的当轮只读原生探测值:thinking 与 A 的前向基线逐字相等 →
      // 「默认不变」成立(两个 `-` 的比较不构成证明)。
      native_field_values: { thinking: "medium", permission: "auto" },
    },
    fieldOutcomes: [],
  };
  const proven = codexFieldResult("codex-thinking", evidence, {
    ...base,
    nativeOutcome: { field: "thinking", target: "xhigh", result: "applied", pane_id: "pane-1" },
  });
  assert.equal(proven.applied, true);
  assert.equal(proven.result, "proven");
  // 基线与基线来源原样带出(返回场景的恢复目标就是它)。
  assert.equal(proven.baseline_value, "medium");
  assert.equal(proven.baseline_source, "native_probe");
  // 字段名对不上(拿 model 的原生结局冒充 thinking)→ 不算 applied。
  const wrongField = codexFieldResult("codex-thinking", evidence, {
    ...base,
    nativeOutcome: { field: "model", target: "xhigh", result: "applied", pane_id: "pane-1" },
  });
  assert.equal(wrongField.applied, false);
  assert.equal(wrongField.result, "not_proven");
  // 目标不匹配的原生结局也不算。
  const wrongTarget = codexFieldResult("codex-thinking", evidence, {
    ...base,
    nativeOutcome: { field: "thinking", target: "high", result: "applied", pane_id: "pane-1" },
  });
  assert.equal(wrongTarget.applied, false);
  // open_sequence 缺失 → 不判 proven(原生序列没发生过)。
  const noSequence = codexFieldResult("codex-thinking", evidence, {
    ...base,
    verifyEvents: { counts: new Map(), rejected: [], foreign: 0 },
    nativeOutcome: { field: "thinking", target: "xhigh", result: "applied", pane_id: "pane-1" },
  });
  assert.equal(noSequence.applied, true);
  assert.equal(noSequence.result, "not_proven");
});

test("codex thinking / permission 的「C 默认不变」只认当轮探测值与前向基线的逐字相等", async () => {
  const { codexFieldResult } = await import("./dev-verify.mjs");
  const evidence = {
    ok: true,
    targetPane: "pane-1",
    targetValue: "xhigh",
    baselineValue: "medium",
    baselineSource: "native_probe",
    applied: true,
    secondInstanceBefore: "model=live-a|thinking=-|permission=-",
    secondInstanceAfter: "model=live-a|thinking=-|permission=-",
  };
  const nativeOutcome = { field: "thinking", target: "xhigh", result: "applied", pane_id: "pane-1" };
  const base = {
    diffCount: 0,
    violations: [],
    verifyEvents: { counts: new Map([["runtime_open_sequence", 1]]), rejected: [], foreign: 0 },
    fieldOutcomes: [],
    nativeOutcome,
  };
  const freshDefault = (nativeFieldValues) => ({
    agent: "codex",
    default_native_state: "model=live-a|thinking=-|permission=-",
    native_field_values: nativeFieldValues,
  });
  // C 探测缺失(探测失败)→ 不得拿两个 `-` 的比较冒充证明。
  const missing = codexFieldResult("codex-thinking", evidence, {
    ...base, freshDefault: freshDefault(null),
  });
  assert.equal(missing.fresh_default_unchanged, false);
  assert.equal(missing.result, "not_proven");
  // C 的探测值与 A 的前向基线不一致 → C 变了(真实结论)。
  const drifted = codexFieldResult("codex-thinking", evidence, {
    ...base, freshDefault: freshDefault({ thinking: "high", permission: "auto" }),
  });
  assert.equal(drifted.fresh_default_unchanged, false);
  // 任一侧为 "unknown"(读到真实值但不在闭集)→ 不构成证明。
  const unknownC = codexFieldResult("codex-thinking", evidence, {
    ...base, freshDefault: freshDefault({ thinking: "unknown", permission: "auto" }),
  });
  assert.equal(unknownC.fresh_default_unchanged, false);
  const unknownAnchor = codexFieldResult("codex-thinking", {
    ...evidence, baselineValue: "unknown",
  }, {
    ...base, freshDefault: freshDefault({ thinking: "unknown", permission: "auto" }),
  });
  assert.equal(unknownAnchor.fresh_default_unchanged, false);
  // 返回场景:C 必须仍等于**前向**的基线(supervisor 传入的
  // forwardBaseline),不是返回场景自己的当前值(前向目标 xhigh)。
  const returned = codexFieldResult("codex-thinking-return", {
    ...evidence, targetValue: "medium", baselineValue: "xhigh",
  }, {
    ...base,
    freshDefault: freshDefault({ thinking: "medium", permission: "auto" }),
    forwardBaseline: "medium",
  });
  assert.equal(returned.fresh_default_unchanged, true);
  // C 的探测值与前向基线不一致 → 不成立(即使返回场景自己的当前值
  // 恰好等于 C 也不算 —— 锚点必须是前向基线)。
  const wrongAnchor = codexFieldResult("codex-thinking-return", {
    ...evidence, targetValue: "medium", baselineValue: "xhigh",
  }, {
    ...base,
    freshDefault: freshDefault({ thinking: "xhigh", permission: "auto" }),
    forwardBaseline: "medium",
  });
  assert.equal(wrongAnchor.fresh_default_unchanged, false);
});

test("受控初始状态:codex 初始 profile 只写 approval_policy=on-request(fix round 3)", async () => {
  const { codexInitialProfileToml } = await import("./dev-verify.mjs");
  const toml = codexInitialProfileToml();
  // 只写 approval_policy = "on-request"(reviewer 默认 user → auto preset);
  // 不写 model / provider / catalog(那些由绑定 sync 写),不写任何默认档位 /
  // 默认权限之外的东西。
  assert.equal(toml, 'approval_policy = "on-request"\n');
});


// ─── Task 6I fix round 4:C 探测逐字段独立 + 报告逐字段带出 ──────────────
//
// controller run 9d5c9ee2e623 的教训:C 的 thinking 探测失败把 permission
// 一起吞掉(supervisor 只收到整个 null),且 native_field_error 不进最终
// 报告,c_error 为 null —— 报告完全看不到每字段的实际值或固定错误码。
// 契约:页面证据逐字段形状校验(值缺省记 null、错误码过闭集),报告逐字段
// 带出 `c_native_field_values` / `c_native_field_errors`;一个字段的失败
// 不阻断另一个字段的「默认不变」判定。

test("C 页面证据逐字段形状校验:值缺省记 null,错误码过闭集,自由文本不外泄", async () => {
  const { codexNativeFieldOutcome } = await import("./dev-verify.mjs");
  // 逐字段独立:thinking 缺省不吞 permission 的值;错误码逐字段过闭集。
  assert.deepEqual(
    codexNativeFieldOutcome({
      nativeFieldValues: { permission: "auto" },
      nativeFieldErrors: { thinking: "agent_runtime_verify_failed" },
    }),
    {
      native_field_values: { thinking: null, permission: "auto" },
      native_field_errors: { thinking: "agent_runtime_verify_failed", permission: null },
      native_field_stages: null,
    },
  );
  // 自由文本错误码不外泄;非对象形状拒绝(不臆造字段)。
  assert.deepEqual(
    codexNativeFieldOutcome({ nativeFieldValues: "x", nativeFieldErrors: { thinking: "terminal text" } }),
    { native_field_values: null, native_field_errors: { thinking: null, permission: null }, native_field_stages: null },
  );
  assert.deepEqual(
    codexNativeFieldOutcome({ nativeFieldValues: ["medium"], nativeFieldErrors: null }),
    { native_field_values: null, native_field_errors: null, native_field_stages: null },
  );
  assert.deepEqual(codexNativeFieldOutcome({}), { native_field_values: null, native_field_errors: null, native_field_stages: null });
  // "unknown" token 原样带出(读到但不可往返,由判定层处理,不在此猜)。
  assert.deepEqual(
    codexNativeFieldOutcome({ nativeFieldValues: { thinking: "unknown", permission: "auto" } }).native_field_values,
    { thinking: "unknown", permission: "auto" },
  );
});

test("C 的探测结果逐字段进报告:实际值或固定错误码,一个字段失败不吞另一个", async () => {
  const { codexFieldResult } = await import("./dev-verify.mjs");
  const evidence = {
    ok: true,
    targetPane: "pane-1",
    targetValue: "xhigh",
    baselineValue: "medium",
    baselineSource: "native_probe",
    applied: true,
    secondInstanceBefore: "model=live-a|thinking=-|permission=-",
    secondInstanceAfter: "model=live-a|thinking=-|permission=-",
  };
  const base = {
    diffCount: 0,
    violations: [],
    verifyEvents: { counts: new Map([["runtime_open_sequence", 1]]), rejected: [], foreign: 0 },
    fieldOutcomes: [],
  };
  // C:thinking 探测失败(固定码)、permission 探测成功 —— 同一 C 结果。
  const freshDefault = {
    agent: "codex",
    default_native_state: "model=live-a|thinking=-|permission=-",
    native_field_values: { thinking: null, permission: "auto" },
    native_field_errors: { thinking: "agent_runtime_verify_failed", permission: null },
  };
  // thinking 场景:探测缺失 → 不 proven,但报告必须带出逐字段值与固定码。
  const thinking = codexFieldResult("codex-thinking", evidence, {
    ...base,
    freshDefault,
    nativeOutcome: { field: "thinking", target: "xhigh", result: "applied", pane_id: "pane-1" },
  });
  assert.deepEqual(thinking.c_native_field_values, { thinking: null, permission: "auto" });
  assert.deepEqual(thinking.c_native_field_errors, { thinking: "agent_runtime_verify_failed", permission: null });
  assert.equal(thinking.fresh_default_unchanged, false);
  assert.equal(thinking.result, "not_proven");
  // permission 场景:同一 C 结果里 permission=auto == 前向基线 → 该字段
  // 的「默认不变」成立(thinking 的失败不阻断 permission 的证据)。
  const permission = codexFieldResult("codex-permission", {
    ...evidence, targetValue: "read only", baselineValue: "auto",
  }, {
    ...base,
    freshDefault,
    nativeOutcome: { field: "permission", target: "read only", result: "applied", pane_id: "pane-1" },
  });
  assert.equal(permission.fresh_default_unchanged, true);
  assert.deepEqual(permission.c_native_field_errors, { thinking: "agent_runtime_verify_failed", permission: null });
});

// ─── Task 6I fix round 5:固定阶段码随证据与报告带出 ─────────────────────
//
// controller run 714ea563c775 的教训:A 的 permission 探测(有 Rust 标记、
// identity 窗超)与 C 的 permission 探测(无 Rust 标记、88ms 快速失败)
// outward 都只剩 read_only_failed —— 报告分不出失败落在哪个桥边界。
// 契约:阶段码(闭集)与固定错误码一样随证据/报告带出;闭集外一律不带出。

test("探测失败阶段码随证据带出(闭集校验,自由文本不外泄)", async () => {
  const { scenarioFailureEvidence } = await import("./dev-verify.mjs");
  const error = new Error("verify_baseline_unknown");
  error.probeError = "agent_runtime_verify_failed";
  error.probeStage = "ipc_invoke";
  const evidence = scenarioFailureEvidence(error, { operation: "read:runtime_native_field" });
  assert.equal(evidence.baselineProbeError, "agent_runtime_verify_failed");
  assert.equal(evidence.baselineProbeStage, "ipc_invoke");
  // 闭集外的阶段码一律不带出。
  const free = new Error("verify_baseline_unknown");
  free.probeStage = "not_a_stage";
  assert.equal(scenarioFailureEvidence(free).baselineProbeStage, undefined);
  // 没有附带 → 不臆造。
  assert.equal(scenarioFailureEvidence(new Error("verify_baseline_unknown")).baselineProbeStage, undefined);
});

test("C 页面证据逐字段阶段码形状校验:闭集外归 null,缺省记 null", async () => {
  const { codexNativeFieldOutcome } = await import("./dev-verify.mjs");
  assert.deepEqual(
    codexNativeFieldOutcome({
      nativeFieldStages: { thinking: "instance_get", permission: "not_a_stage" },
    }).native_field_stages,
    { thinking: "instance_get", permission: null },
  );
  assert.equal(codexNativeFieldOutcome({ nativeFieldStages: "x" }).native_field_stages, null);
  assert.equal(codexNativeFieldOutcome({}).native_field_stages, null);
  // 缺单个键 → 该字段记 null(不臆造)。
  assert.deepEqual(
    codexNativeFieldOutcome({ nativeFieldStages: { permission: "page_catch" } }).native_field_stages,
    { thinking: null, permission: "page_catch" },
  );
});

test("报告带出前向探测阶段码与 C 逐字段阶段码", async () => {
  const { codexFieldResult, scenarioFailureEvidence } = await import("./dev-verify.mjs");
  // 前向失败:阶段码随证据进报告(baseline_probe_stage)。
  const error = new Error("verify_baseline_unknown");
  error.probeError = "agent_runtime_verify_failed";
  error.probeStage = "dto_error";
  const failed = codexFieldResult("codex-permission", scenarioFailureEvidence(error, {
    operation: "read:runtime_native_field",
    cause_site: "tests/live/scenarios/codex.mjs:1:1",
  }), {
    diffCount: 0,
    violations: [],
    verifyEvents: { counts: new Map(), rejected: [], foreign: 0 },
    fieldOutcomes: [],
  });
  assert.equal(failed.baseline_probe_error, "agent_runtime_verify_failed");
  assert.equal(failed.baseline_probe_stage, "dto_error");
  assert.equal(failed.result, "not_proven");
  // C 逐字段阶段码进报告(c_native_field_stages)。
  const freshDefault = {
    agent: "codex",
    default_native_state: "model=live-a|thinking=-|permission=-",
    native_field_values: { thinking: "medium", permission: null },
    native_field_errors: { thinking: null, permission: "agent_runtime_not_idle" },
    native_field_stages: { thinking: null, permission: "dto_error" },
  };
  const permission = codexFieldResult("codex-permission", {
    ok: true,
    targetPane: "pane-1",
    targetValue: "read only",
    baselineValue: "auto",
    baselineSource: "native_probe",
    applied: true,
    secondInstanceBefore: "model=live-a|thinking=-|permission=-",
    secondInstanceAfter: "model=live-a|thinking=-|permission=-",
  }, {
    diffCount: 0,
    violations: [],
    verifyEvents: { counts: new Map([["runtime_open_sequence", 1]]), rejected: [], foreign: 0 },
    fieldOutcomes: [],
    freshDefault,
    nativeOutcome: { field: "permission", target: "read only", result: "applied", pane_id: "pane-1" },
  });
  assert.deepEqual(permission.c_native_field_stages, { thinking: null, permission: "dto_error" });
});

// ─── Task 6J:Claude Code model 双向(前向 live-a → live-b,返回) ──────────
//
// Claude 的状态栏**没有模型段**(模型由模型库绑定兜底)—— 绑定兜底不是
// 当轮真实证据。前向基线与 fresh C 的「默认不变」只认**当轮只读原生
// 探测**(重开 /model picker 读 ✔ 行反查目录别名);apply 后的已核验
// 运行时状态(verified alias)是状态栏上的第二顺位证据。

test("claude 的 model / thinking / permission 双向场景在场景闭集与超时表里", async () => {
  const { ALL_SCENARIOS, SCENARIO_TIMEOUTS } = await import("./dev-verify.mjs");
  for (const id of [
    "claude-instances",
    "claude-model", "claude-model-return",
    "claude-thinking", "claude-thinking-return",
    "claude-permission", "claude-permission-return",
  ]) {
    assert.ok(ALL_SCENARIOS.includes(id), `${id} 必须在场景闭集里`);
    assert.equal(typeof SCENARIO_TIMEOUTS[id], "number", `${id} 必须有超时预算`);
  }
  // fresh-default-claude 是**内部驱动**的 C(与 kimi / codex 同款):
  // 它在场景 registry 里,但不在用户可选的 --scenario 矩阵里。
  assert.equal(typeof SCENARIO_TIMEOUTS["fresh-default-claude"], "number");
  assert.ok(!ALL_SCENARIOS.includes("fresh-default-claude"));
});

test("依赖收口:claude 的返回依赖它自己的前向(按字段,互不牵连)", async () => {
  const { recordDependencyHalt, scenarioDependency } = await import("./dev-verify.mjs");
  assert.equal(scenarioDependency("claude-model-return"), "claude-model");
  assert.equal(scenarioDependency("claude-thinking-return"), "claude-thinking");
  assert.equal(scenarioDependency("claude-permission-return"), "claude-permission");
  assert.equal(scenarioDependency("claude-model"), null);
  assert.equal(scenarioDependency("claude-thinking"), null);
  assert.equal(scenarioDependency("claude-permission"), null);
  const scenarios = ["claude-instances", "claude-thinking", "claude-thinking-return", "claude-permission", "claude-permission-return"];
  const results = {
    "claude-thinking": {
      result: "not_proven",
      native_outcome: { field: "thinking", result: "failed", error: "agent_runtime_verify_failed" },
    },
    "claude-permission": { result: "proven", baseline_value: "auto" },
  };
  assert.equal(recordDependencyHalt("claude-thinking-return", scenarios, results), true);
  const halted = results["claude-thinking-return"];
  assert.equal(halted.result, "not_run");
  assert.equal(halted.error, "precondition_failed");
  assert.equal(halted.blocked_by, "claude-thinking");
  assert.equal(halted.upstream_error, "agent_runtime_verify_failed");
  // 前向 proven 的字段照常放行:permission 的前向不替 thinking 的前向背锅。
  assert.equal(recordDependencyHalt("claude-permission-return", scenarios, results), false);
});

test("执行顺序按依赖收敛:claude 的返回排在自己的前向之后(与参数顺序无关)", async () => {
  const { orderScenarios } = await import("./dev-verify.mjs");
  const forwardFirst = ["boot", "gateway", "claude-instances", "claude-model", "claude-model-return"];
  const returnFirst = ["boot", "gateway", "claude-instances", "claude-model-return", "claude-model"];
  assert.deepEqual(orderScenarios(returnFirst), forwardFirst);
  // 参数顺序无关:三个字段混排,返回永远在自己的前向之后。
  const mixed = ["claude-permission-return", "claude-thinking", "claude-permission", "claude-thinking-return"];
  const ordered = orderScenarios(mixed);
  assert.ok(ordered.indexOf("claude-thinking-return") > ordered.indexOf("claude-thinking"));
  assert.ok(ordered.indexOf("claude-permission-return") > ordered.indexOf("claude-permission"));
});

test("claude 的返回场景按原生字段名比对证据(不按场景 id 派生)", async () => {
  const { claudeFieldName, claudeReportKey } = await import("./dev-verify.mjs");
  assert.equal(claudeFieldName("claude-model"), "model");
  assert.equal(claudeFieldName("claude-model-return"), "model");
  assert.equal(claudeFieldName("claude-thinking"), "thinking");
  assert.equal(claudeFieldName("claude-thinking-return"), "thinking");
  assert.equal(claudeFieldName("claude-permission"), "permission");
  assert.equal(claudeFieldName("claude-permission-return"), "permission");
  assert.equal(claudeReportKey("claude-model"), "model");
  assert.equal(claudeReportKey("claude-model-return"), "model-return");
  assert.equal(claudeReportKey("claude-thinking"), "thinking");
  assert.equal(claudeReportKey("claude-thinking-return"), "thinking-return");
  assert.equal(claudeReportKey("claude-permission"), "permission");
  assert.equal(claudeReportKey("claude-permission-return"), "permission-return");
});

test("claude 配置边界:.claude 根与白名单键显式登记,settings.json 是配置不是运行态", async () => {
  const { agentConfigViolations, AGENT_CONFIG_ROOTS, AGENT_ALLOWLIST_KEYS, isAgentRuntimeOutsidePath } =
    await import("./dev-verify.mjs");
  assert.equal(AGENT_CONFIG_ROOTS["claude-code"], ".claude");
  assert.equal(AGENT_ALLOWLIST_KEYS["claude-code"], "claude");
  // URL handler 是 agent CLI 自己产生的运行态(run 6a35487d58d7 实证)。
  assert.equal(isAgentRuntimeOutsidePath("claude-code", "Applications/Claude Code URL Handler.app/Contents/Info.plist"), true);
  assert.equal(isAgentRuntimeOutsidePath("claude-code", "Applications/Other.app/x"), false);
  assert.equal(isAgentRuntimeOutsidePath("codex", "Applications/Claude Code URL Handler.app/Contents/Info.plist"), false);
  const { violations } = await agentConfigViolations("claude-code", [
    { path: ".claude/settings.json" },
    { path: ".claude/unknown.json" },
    { path: ".claude.json" },
    { path: ".kaya/model-library.json" },
    { path: "Applications/Claude Code URL Handler.app/Contents/Info.plist" },
  ], { home: "/nonexistent-home" });
  // settings.json(网关形态写入的模型默认/凭据占位)与未知路径是违规;
  // .claude.json 与模型库是越界写(operator 侧豁免显式排除模型库);
  // URL handler 是 agent 运行态,不算违规。
  assert.ok(violations.includes(".claude/settings.json"));
  assert.ok(violations.includes(".claude/unknown.json"));
  assert.ok(violations.includes("outside:.claude.json"));
  assert.ok(violations.includes("outside:.kaya/model-library.json"));
  assert.ok(!violations.some((v) => v.includes("Claude Code URL Handler")));
});

test("claude 的占位 token 与绑定别名只认网关形态", async () => {
  const { readClaudePlaceholderToken, readBoundAliasFor } = await import("./dev-verify.mjs");
  const home = mkdtempSync(join(tmpdir(), "kaya-claude-token-"));
  mkdirSync(join(home, ".claude"), { recursive: true });
  mkdirSync(join(home, ".kaya"), { recursive: true });
  assert.equal(readClaudePlaceholderToken(home), null); // 无文件
  writeFileSync(join(home, ".claude", "settings.json"), '{}\n');
  assert.equal(readClaudePlaceholderToken(home), null);
  writeFileSync(join(home, ".claude", "settings.json"), JSON.stringify({
    env: { ANTHROPIC_AUTH_TOKEN: "kayagw_claude-code_0123456789abcdef" },
  }));
  assert.equal(readClaudePlaceholderToken(home), "kayagw_claude-code_0123456789abcdef");
  // 真 key 形态绝不放行。
  writeFileSync(join(home, ".claude", "settings.json"), JSON.stringify({
    env: { ANTHROPIC_AUTH_TOKEN: "sk-real-user-key" },
  }));
  assert.equal(readClaudePlaceholderToken(home), null);
  // 绑定别名:via_gateway 才有;slug 缺失回落 provider_id。
  writeFileSync(join(home, ".kaya", "model-library.json"), JSON.stringify({
    providers: [{ id: "p_abcd1234", models: [{ id: "live-a", slug: "p_abcd1234" }] }],
    bindings: { "claude-code": { provider_id: "p_abcd1234", model_id: "live-a", via_gateway: true } },
  }));
  assert.equal(readBoundAliasFor(home, "claude-code"), "kaya/p_abcd1234");
  writeFileSync(join(home, ".kaya", "model-library.json"), JSON.stringify({
    providers: [{ id: "p_abcd1234", models: [{ id: "live-a", slug: "p_abcd1234" }] }],
    bindings: { "claude-code": { provider_id: "p_abcd1234", model_id: "live-a", via_gateway: false } },
  }));
  assert.equal(readBoundAliasFor(home, "claude-code"), null);
});

test("claude 字段结局:applied 只认**目标 pane 的精确原生 applied**", async () => {
  const { claudeFieldResult } = await import("./dev-verify.mjs");
  const evidence = {
    ok: true,
    targetPane: "pane-1",
    targetValue: "kaya/live-b",
    baselineValue: "kaya/live-a",
    baselineSource: "native_probe",
    applied: true,
    secondInstanceBefore: "model=live-a|thinking=-|permission=auto",
    secondInstanceAfter: "model=live-a|thinking=-|permission=auto",
  };
  const base = {
    diffCount: 0,
    violations: [],
    verifyEvents: { counts: new Map([["runtime_open_sequence", 2]]), rejected: [], foreign: 0 },
    freshDefault: {
      agent: "claude-code",
      default_native_state: "model=live-a|thinking=-|permission=auto",
      // C 的当轮只读原生探测值(✔ 行反查目录别名):与 A 的前向基线
      // 逐字相等 → 「默认不变」成立。
      native_field_values: { model: "kaya/live-a" },
    },
    fieldOutcomes: [],
  };
  const proven = claudeFieldResult("claude-model", evidence, {
    ...base,
    nativeOutcome: { field: "model", target: "kaya/live-b", result: "applied", pane_id: "pane-1" },
  });
  assert.equal(proven.applied, true);
  assert.equal(proven.result, "proven");
  assert.equal(proven.baseline_value, "kaya/live-a");
  assert.equal(proven.baseline_source, "native_probe");
  // 目标别名不匹配的原生结局**不算** applied。
  const wrongTarget = claudeFieldResult("claude-model", evidence, {
    ...base,
    nativeOutcome: { field: "model", target: "kaya/live-a", result: "applied", pane_id: "pane-1" },
  });
  assert.equal(wrongTarget.applied, false);
  // pane 不匹配的原生结局也不算。
  const wrongPane = claudeFieldResult("claude-model", evidence, {
    ...base,
    nativeOutcome: { field: "model", target: "kaya/live-b", result: "applied", pane_id: "pane-2" },
  });
  assert.equal(wrongPane.applied, false);
  // 失败(而不是 applied)的原生结局不算。
  const failed = claudeFieldResult("claude-model", evidence, {
    ...base,
    nativeOutcome: { field: "model", target: "kaya/live-b", result: "failed", error: "agent_runtime_verify_failed", pane_id: "pane-1" },
  });
  assert.equal(failed.applied, false);
  assert.equal(failed.result, "not_proven");
});

test("claude model 的「C 默认不变」只认当轮探测值与前向基线的逐字相等(不比状态栏摘要)", async () => {
  const { claudeFieldResult } = await import("./dev-verify.mjs");
  const evidence = {
    ok: true,
    targetPane: "pane-1",
    targetValue: "kaya/live-b",
    baselineValue: "kaya/live-a",
    baselineSource: "native_probe",
    applied: true,
    secondInstanceBefore: "model=live-a|thinking=-|permission=auto",
    secondInstanceAfter: "model=live-a|thinking=-|permission=auto",
  };
  const nativeOutcome = { field: "model", target: "kaya/live-b", result: "applied", pane_id: "pane-1" };
  const base = {
    diffCount: 0,
    violations: [],
    verifyEvents: { counts: new Map([["runtime_open_sequence", 2]]), rejected: [], foreign: 0 },
    fieldOutcomes: [],
    nativeOutcome,
  };
  const freshDefault = (nativeFieldValues) => ({
    agent: "claude-code",
    // 状态栏摘要里 model 段是绑定兜底 —— 即使它与 B 逐字相同,没有
    // 当轮探测值也**不构成**证明。
    default_native_state: "model=live-a|thinking=-|permission=auto",
    native_field_values: nativeFieldValues,
  });
  // C 探测缺失(探测失败)→ 不得拿绑定兜底的摘要比较冒充证明。
  const missing = claudeFieldResult("claude-model", evidence, {
    ...base, freshDefault: freshDefault(null),
  });
  assert.equal(missing.fresh_default_unchanged, false);
  assert.equal(missing.result, "not_proven");
  // C 的探测值与 A 的前向基线不一致 → C 变了(真实结论)。
  const drifted = claudeFieldResult("claude-model", evidence, {
    ...base, freshDefault: freshDefault({ model: "kaya/live-b" }),
  });
  assert.equal(drifted.fresh_default_unchanged, false);
  // 任一侧为 "unknown"(读到真实值但不在闭集)→ 不构成证明。
  const unknownC = claudeFieldResult("claude-model", evidence, {
    ...base, freshDefault: freshDefault({ model: "unknown" }),
  });
  assert.equal(unknownC.fresh_default_unchanged, false);
  // 返回场景:C 必须仍等于**前向**的基线(supervisor 传入的
  // forwardBaseline),不是返回场景自己的当前值(前向目标)。
  const returned = claudeFieldResult("claude-model-return", {
    ...evidence, targetValue: "kaya/live-a", baselineValue: "kaya/live-b",
  }, {
    ...base,
    freshDefault: freshDefault({ model: "kaya/live-a" }),
    forwardBaseline: "kaya/live-a",
  });
  assert.equal(returned.fresh_default_unchanged, true);
  // C 的探测值与前向基线不一致 → 不成立(即使返回场景自己的当前值
  // 恰好等于 C 也不算 —— 锚点必须是前向基线)。
  const wrongAnchor = claudeFieldResult("claude-model-return", {
    ...evidence, targetValue: "kaya/live-a", baselineValue: "kaya/live-b",
  }, {
    ...base,
    freshDefault: freshDefault({ model: "kaya/live-b" }),
    forwardBaseline: "kaya/live-a",
  });
  assert.equal(wrongAnchor.fresh_default_unchanged, false);
});

test("C 页面证据形状校验(claude):值缺省记 null,错误码过闭集,自由文本不外泄", async () => {
  const { claudeNativeFieldOutcome } = await import("./dev-verify.mjs");
  assert.deepEqual(
    claudeNativeFieldOutcome({ nativeFieldValues: { model: "kaya/live-a", thinking: "high", permission: "auto" } }),
    { native_field_values: { model: "kaya/live-a", thinking: "high", permission: "auto" }, native_field_errors: null, native_field_stages: null, native_field_sources: null },
  );
  assert.deepEqual(
    claudeNativeFieldOutcome({ nativeFieldErrors: { model: "agent_runtime_verify_failed" } }),
    { native_field_values: null, native_field_errors: { model: "agent_runtime_verify_failed", thinking: null, permission: null }, native_field_stages: null, native_field_sources: null },
  );
  // 自由文本错误码不外泄;非对象形状拒绝(不臆造字段)。
  assert.deepEqual(
    claudeNativeFieldOutcome({ nativeFieldValues: "x", nativeFieldErrors: { thinking: "terminal text" } }),
    { native_field_values: null, native_field_errors: { model: null, thinking: null, permission: null }, native_field_stages: null, native_field_sources: null },
  );
  assert.deepEqual(claudeNativeFieldOutcome({}), {
    native_field_values: null, native_field_errors: null, native_field_stages: null, native_field_sources: null,
  });
  // "unknown" token 原样带出(读到但不可往返,由判定层处理,不在此猜)。
  assert.deepEqual(
    claudeNativeFieldOutcome({ nativeFieldValues: { thinking: "unknown" } }).native_field_values,
    { model: null, thinking: "unknown", permission: null },
  );
  // 逐字段阶段码(fix round 5 同款):闭集内带出,闭集外归 null。
  assert.deepEqual(
    claudeNativeFieldOutcome({ nativeFieldStages: { permission: "dto_error" } }).native_field_stages,
    { model: null, thinking: null, permission: "dto_error" },
  );
  assert.deepEqual(
    claudeNativeFieldOutcome({ nativeFieldStages: { model: "not_a_stage" } }).native_field_stages,
    { model: null, thinking: null, permission: null },
  );
});

// ─── Task 6K fix round 1:C 的逐字段证据来源(status_bar / native_probe)──
test("C 页面证据来源标注(fix round 1):闭集内带出,缺省/闭集外归 null", async () => {
  const { claudeNativeFieldOutcome } = await import("./dev-verify.mjs");
  assert.deepEqual(
    claudeNativeFieldOutcome({
      nativeFieldValues: { model: "kaya/live-a", thinking: "high", permission: "auto" },
      nativeFieldSources: { model: "native_probe", thinking: "native_probe", permission: "status_bar" },
    }).native_field_sources,
    { model: "native_probe", thinking: "native_probe", permission: "status_bar" },
  );
  // 来源只认闭集 {status_bar, native_probe};自由文本 → 全 null;缺省与
  // 其它字段同款保持 null(不臆造形状)。
  assert.deepEqual(
    claudeNativeFieldOutcome({ nativeFieldSources: { permission: "some source" } }).native_field_sources,
    { model: null, thinking: null, permission: null },
  );
  assert.equal(claudeNativeFieldOutcome({}).native_field_sources, null);
});

// ─── Task 6K:claude thinking / permission 的 C 比对(逐字段,与 model 同款)──
test("claude thinking/permission:C 的当轮探测值必须逐字等于前向真实基线", async () => {
  const { claudeFieldResult } = await import("./dev-verify.mjs");
  const evidence = {
    ok: true,
    targetPane: "pane-1",
    targetValue: "xhigh",
    baselineValue: "high",
    baselineSource: "native_probe",
    applied: true,
    secondInstanceBefore: "model=live-a|thinking=-|permission=auto",
    secondInstanceAfter: "model=live-a|thinking=-|permission=auto",
  };
  const nativeOutcome = { field: "thinking", target: "xhigh", result: "applied", pane_id: "pane-1" };
  const base = {
    diffCount: 0,
    violations: [],
    verifyEvents: { counts: new Map([["runtime_open_sequence", 2]]), rejected: [], foreign: 0 },
    fieldOutcomes: [],
    nativeOutcome,
  };
  const freshDefault = (nativeFieldValues) => ({
    agent: "claude-code",
    default_native_state: "model=live-a|thinking=-|permission=auto",
    native_field_values: nativeFieldValues,
  });
  // thinking:C 探测值 == 前向基线 → 默认未变成立。
  const okThinking = claudeFieldResult("claude-thinking", evidence, {
    ...base, freshDefault: freshDefault({ thinking: "high" }),
  });
  assert.equal(okThinking.fresh_default_unchanged, true);
  // thinking:C 探测缺失 → 不拿绑定兜底/摘要比较冒充。
  const missing = claudeFieldResult("claude-thinking", evidence, {
    ...base, freshDefault: freshDefault({ thinking: null }),
  });
  assert.equal(missing.fresh_default_unchanged, false);
  // 逐字段独立:thinking 缺失不吞 permission 的证据。
  const okPermission = claudeFieldResult("claude-permission", {
    ...evidence, targetValue: "accept edits", baselineValue: "auto", baselineSource: "status_bar",
  }, {
    ...base,
    nativeOutcome: { field: "permission", target: "accept edits", result: "applied", pane_id: "pane-1" },
    freshDefault: freshDefault({ thinking: null, permission: "auto" }),
  });
  assert.equal(okPermission.fresh_default_unchanged, true);
  // permission:C 探测值 ≠ 前向基线 → 不成立。
  const drifted = claudeFieldResult("claude-permission", {
    ...evidence, targetValue: "accept edits", baselineValue: "auto",
  }, {
    ...base,
    nativeOutcome: { field: "permission", target: "accept edits", result: "applied", pane_id: "pane-1" },
    freshDefault: freshDefault({ permission: "plan" }),
  });
  assert.equal(drifted.fresh_default_unchanged, false);
  // 返回场景:锚点 = 前向基线(supervisor 传入 forwardBaseline)。
  const returned = claudeFieldResult("claude-thinking-return", {
    ...evidence, targetValue: "high", baselineValue: "xhigh",
  }, {
    ...base,
    nativeOutcome: { field: "thinking", target: "high", result: "applied", pane_id: "pane-1" },
    freshDefault: freshDefault({ thinking: "high" }),
    forwardBaseline: "high",
  });
  assert.equal(returned.fresh_default_unchanged, true);
  // 任一侧 "unknown" → 不构成证明。
  const unknownC = claudeFieldResult("claude-thinking", evidence, {
    ...base, freshDefault: freshDefault({ thinking: "unknown" }),
  });
  assert.equal(unknownC.fresh_default_unchanged, false);
});

test("claude 首跑预置:全局配置落在 .claude/.claude.json,含 onboarding/主题/工作目录信任", async () => {
  const { ensureRunClaudeOnboarding } = await import("./dev-verify.mjs");
  const home = mkdtempSync(join(tmpdir(), "kaya-claude-onboarding-"));
  const profile = { home };
  const work = ensureRunClaudeOnboarding(profile);
  // 工作目录创建且返回。
  assert.equal(work, join(home, "work"));
  assert.ok(existsSync(work));
  // 全局配置在 **配置目录**里(CLAUDE_CONFIG_DIR 设置后根文件不被读)。
  const path = join(home, ".claude", ".claude.json");
  assert.ok(existsSync(path));
  const seed = JSON.parse(readFileSync(path, "utf8"));
  assert.equal(seed.hasCompletedOnboarding, true);
  assert.equal(seed.theme, "Dark");
  const realWork = realpathSync(work);
  assert.deepEqual(seed.projects, { [realWork]: { hasTrustDialogAccepted: true } });
  // 幂等:已存在不覆盖(C run HOME 复用时保留既有文件)。
  writeFileSync(path, JSON.stringify({ hasCompletedOnboarding: true, theme: "Dark", projects: {}, marker: "keep" }));
  ensureRunClaudeOnboarding(profile);
  assert.equal(JSON.parse(readFileSync(path, "utf8")).marker, "keep");
});

// ─── Task 6J fix round 1:standalone return 缺前向基线 → 零提交 not_proven ──
//
// controller 升级 Important:brief 要求返回目标来自当轮前向真实 baseline,
// 本轮没有前向 → not_proven。页面闸(claudeReturnGoal)零提交抛
// `verify_baseline_unknown`;supervisor 必须把它判成 **not_proven**
// (不是 unsupported —— 只有数据层明确证明目标在闭集外才 unsupported)。
test("claude standalone return 缺前向基线:verify_baseline_unknown → not_proven(不是 unsupported)", async () => {
  const { claudeFieldResult, scenarioFailureEvidence } = await import("./dev-verify.mjs");
  const failed = claudeFieldResult("claude-model-return", scenarioFailureEvidence(new Error("verify_baseline_unknown"), {
    operation: "read:runtime_native_field",
    cause_site: "tests/live/scenarios/claude.mjs:1:1",
  }), {
    diffCount: 0,
    violations: [],
    verifyEvents: { counts: new Map(), rejected: [], foreign: 0 },
    fieldOutcomes: [],
  });
  assert.equal(failed.result, "not_proven");
  assert.equal(failed.error, "verify_baseline_unknown");
  // 零提交:没有原生 applied 结局,没有 open_sequence 证据。
  assert.equal(failed.applied, null);
  assert.equal(failed.open_sequence_count, 0);
});

// ─── Task 6J fix round 3:claude 运行时配置备份的精确形态豁免 ──────────────
//
// controller run f6cef4dd2483:前向完整 proven;返回唯一 violation 是
// `.claude/backups/.claude.json.backup.1794451794979`。证据链(run 私有
// 证据内分析,正文不进报告):
// - 两份备份的 name 内嵌 epoch 毫秒分别是 10:48:24.571(前向字段快照
//   **之前**,所以前向 diff 无它)与 10:49:54.979(返回窗口内、返回
//   probe 后 1s,所以返回 diff 有它)—— ~90s 间隔,与 claude 周期性
//   flush 全局配置(写前备份)一致;
// - 第一份的内容键集合与 fixture 种子逐字同形(hasCompletedOnboarding /
//   theme / projects),第二份是运行态配置(numStartups / tipsHistory /
//   每项目用量统计),活动配置 = 第二份 + 后续 tipsHistoryByCommand ——
//   生产者是 claude 的 saveConfigWithLock 备份路径;
// - 三份(活动 + 两份备份)的默认键扫描全部为零 —— 备份是**时间点
//   副本**,不能掩盖活动默认写入(真实默认写入落在活动 .claude.json,
//   必被 claudeDefaultWrites 检出)。
// 豁免**只有毫秒时间戳结尾的精确形态**;前缀相似但非精确形态仍违规。
test("claude 配置备份:精确毫秒时间戳形态豁免,相似非精确形态仍违规", async () => {
  const { agentConfigViolations, isClaudeConfigBackupPath } = await import("./dev-verify.mjs");
  // 精确形态(run 实证文件名)。
  assert.equal(isClaudeConfigBackupPath(".claude/backups/.claude.json.backup.1794451794979"), true);
  assert.equal(isClaudeConfigBackupPath(".claude/backups/.claude.json.backup.1794451704571"), true);
  // 相似但非精确:非数字尾、空尾、无点、其它备份名、目录外的同名文件。
  for (const bad of [
    ".claude/backups/.claude.json.backup.evil",
    ".claude/backups/.claude.json.backup.",
    ".claude/backups/.claude.json.backup.123x",
    ".claude/backups/.claude.json.backup.1794451794979.extra",
    ".claude/backups/other.json",
    ".claude/backups/.settings.json.backup.1794451794979",
    ".claude/.claude.json.backup.1794451794979",
    ".claude/backups/.claude.json.backup 1794451794979",
  ]) {
    assert.equal(isClaudeConfigBackupPath(bad), false, `${bad} 不得豁免`);
  }
  // 端到端:精确形态过,非精确形态违规;活动配置照旧。
  const { violations } = await agentConfigViolations("claude-code", [
    { path: ".claude/backups/.claude.json.backup.1794451794979" },
    { path: ".claude/backups/.claude.json.backup.evil" },
    { path: ".claude/backups/other.json" },
    { path: ".claude/settings.json" },
    { path: ".claude/unknown.json" },
  ], { home: "/nonexistent-home" });
  assert.ok(!violations.includes(".claude/backups/.claude.json.backup.1794451794979"));
  assert.ok(violations.includes(".claude/backups/.claude.json.backup.evil"));
  assert.ok(violations.includes(".claude/backups/other.json"));
  assert.ok(violations.includes(".claude/settings.json"));
  assert.ok(violations.includes(".claude/unknown.json"));
});


// ─── Task 6L + 6M:OpenCode model / thinking / Permission 双向场景、依赖
// 收口与配置边界 ──────────────────────────────────────────────────────────
//
// Task 6G 的语义原样沿用(每个字段的返回依赖**它自己的**前向;前向非
// proven → 返回 not_run / precondition_failed;字段依赖相互独立,参数
// 顺序无关),差别只在 agent 与字段。OpenCode 状态栏**有**模型段(完整
// 行锚点形态)—— 基线优先状态栏,`/models` 的 `●` 只读探测是兜底证据;
// thinking / Permission 段也在状态栏上(thinking 未选 variant 时用生产
// 默认首项的结构化证据,来源 default_first;Permission 当前模式未知不盲按)。

test("opencode 的 model / thinking / Permission 双向场景在场景闭集与超时表里", async () => {
  const { ALL_SCENARIOS, SCENARIO_TIMEOUTS } = await import("./dev-verify.mjs");
  for (const id of [
    "opencode-instances",
    "opencode-model", "opencode-model-return",
    "opencode-thinking", "opencode-thinking-return",
    "opencode-permission", "opencode-permission-return",
  ]) {
    assert.ok(ALL_SCENARIOS.includes(id), `${id} 必须在场景闭集里`);
    assert.equal(typeof SCENARIO_TIMEOUTS[id], "number", `${id} 必须有超时预算`);
  }
  // fresh-default-opencode 是**内部驱动**的 C(与 kimi / codex / claude 同款)。
  assert.equal(typeof SCENARIO_TIMEOUTS["fresh-default-opencode"], "number");
  assert.ok(!ALL_SCENARIOS.includes("fresh-default-opencode"));
});

test("依赖收口按字段泛化:opencode 的返回依赖它自己的前向(字段间相互独立)", async () => {
  const { recordDependencyHalt, scenarioDependency } = await import("./dev-verify.mjs");
  assert.equal(scenarioDependency("opencode-model-return"), "opencode-model");
  assert.equal(scenarioDependency("opencode-thinking-return"), "opencode-thinking");
  assert.equal(scenarioDependency("opencode-permission-return"), "opencode-permission");
  assert.equal(scenarioDependency("opencode-model"), null);
  assert.equal(scenarioDependency("opencode-thinking"), null);
  assert.equal(scenarioDependency("opencode-permission"), null);
  const scenarios = [
    "opencode-instances",
    "opencode-model", "opencode-model-return",
    "opencode-thinking", "opencode-thinking-return",
    "opencode-permission", "opencode-permission-return",
  ];
  const results = {
    "opencode-model": {
      result: "not_proven",
      native_outcome: { field: "model", result: "failed", error: "agent_runtime_verify_failed" },
    },
  };
  assert.equal(recordDependencyHalt("opencode-model-return", scenarios, results), true);
  const halted = results["opencode-model-return"];
  assert.equal(halted.result, "not_run");
  assert.equal(halted.error, "precondition_failed");
  assert.equal(halted.blocked_by, "opencode-model");
  assert.equal(halted.upstream_error, "agent_runtime_verify_failed");
  // 字段间相互独立:model 的前向失败不拦 thinking / Permission 的前向,
  // 也不拦它们的返回(各自的前向还没出结果 → 返回不跑)。
  assert.equal(recordDependencyHalt("opencode-thinking", scenarios, results), false);
  assert.equal(recordDependencyHalt("opencode-permission", scenarios, results), false);
  assert.equal(recordDependencyHalt("opencode-thinking-return", scenarios, results), true);
  assert.equal(results["opencode-thinking-return"].blocked_by, "opencode-thinking");
  assert.equal(recordDependencyHalt("opencode-permission-return", scenarios, results), true);
  assert.equal(results["opencode-permission-return"].blocked_by, "opencode-permission");
});

test("执行顺序按依赖收敛:opencode 的返回排在自己的前向之后(参数顺序无关)", async () => {
  const { orderScenarios } = await import("./dev-verify.mjs");
  const forwardFirst = [
    "boot", "gateway", "opencode-instances",
    "opencode-model", "opencode-model-return",
    "opencode-thinking", "opencode-thinking-return",
    "opencode-permission", "opencode-permission-return",
  ];
  const shuffled = [
    "opencode-permission-return", "boot", "opencode-thinking-return",
    "gateway", "opencode-instances", "opencode-model-return",
    "opencode-permission", "opencode-model", "opencode-thinking",
  ];
  assert.deepEqual(orderScenarios(forwardFirst), forwardFirst);
  // 顺序收敛只保证「返回在自己的前向之后」;未阻塞项保持输入相对顺序
  // (字段间相互独立,谁的顺序在前都一样合法)。
  const fromShuffled = [
    "boot", "gateway", "opencode-instances",
    "opencode-permission", "opencode-permission-return",
    "opencode-model", "opencode-model-return",
    "opencode-thinking", "opencode-thinking-return",
  ];
  assert.deepEqual(orderScenarios(shuffled), fromShuffled);
  // 不变量:每个返回都排在自己的前向之后。
  const ordered = orderScenarios(shuffled);
  for (const [index, id] of ordered.entries()) {
    const dep = scenarioDependencyOf(id);
    if (dep) assert.ok(ordered.indexOf(dep) < index, `${dep} 必须在 ${id} 之前`);
  }
  function scenarioDependencyOf(id) {
    return {
      "opencode-model-return": "opencode-model",
      "opencode-thinking-return": "opencode-thinking",
      "opencode-permission-return": "opencode-permission",
    }[id] ?? null;
  }
});

test("opencode 配置边界:opencode.json / 配置根内未知路径都是违规,XDG 运行态不是", async () => {
  const { agentConfigViolations, AGENT_CONFIG_ROOTS } = await import("./dev-verify.mjs");
  assert.equal(AGENT_CONFIG_ROOTS.opencode, ".config/opencode");
  const diff = [
    { path: ".config/opencode/opencode.json" },
    { path: ".config/opencode/unknown.json" },
    { path: ".config/opencode/project/x.json" },
    { path: ".config/opencode/log/debug.log" },
    { path: ".local/share/opencode/storage/project/y.json" },
    { path: ".local/state/opencode/state.json" },
    { path: ".cache/opencode/blob/z" },
    { path: ".local/share/other-app/x.json" },
    { path: ".kaya/model-library.json" },
  ];
  const { violations } = await agentConfigViolations("opencode", diff, { home: "/nonexistent-home" });
  // 运行态(log / storage / state / cache)在白名单或 XDG 例外里。
  assert.ok(!violations.includes(".config/opencode/log/debug.log"));
  assert.ok(!violations.includes(".local/share/opencode/storage/project/y.json"));
  assert.ok(!violations.includes(".local/state/opencode/state.json"));
  assert.ok(!violations.includes(".cache/opencode/blob/z"));
  // 配置与未知路径全部违规。
  assert.ok(violations.includes(".config/opencode/opencode.json"));
  assert.ok(violations.includes(".config/opencode/unknown.json"));
  assert.ok(violations.includes(".config/opencode/project/x.json"));
  assert.ok(violations.includes("outside:.local/share/other-app/x.json"));
  // 模型库写入 = 越界写。
  assert.ok(violations.includes("outside:.kaya/model-library.json"));
});

test("opencode 的占位 token 与绑定别名只认网关形态", async () => {
  const { readOpencodePlaceholderToken, readBoundAliasFor } = await import("./dev-verify.mjs");
  const home = mkdtempSync(join(tmpdir(), "kaya-opencode-token-"));
  mkdirSync(join(home, ".config", "opencode"), { recursive: true });
  mkdirSync(join(home, ".kaya"), { recursive: true });
  assert.equal(readOpencodePlaceholderToken(home), null); // 无文件
  writeFileSync(join(home, ".config", "opencode", "opencode.json"), '{}\n');
  assert.equal(readOpencodePlaceholderToken(home), null);
  writeFileSync(join(home, ".config", "opencode", "opencode.json"), JSON.stringify({
    provider: { kaya: { options: { apiKey: "kayagw_opencode_0123456789abcdef" } } },
  }));
  assert.equal(readOpencodePlaceholderToken(home), "kayagw_opencode_0123456789abcdef");
  // 真 key 形态绝不放行。
  writeFileSync(join(home, ".config", "opencode", "opencode.json"), JSON.stringify({
    provider: { kaya: { options: { apiKey: "sk-real-user-key" } } },
  }));
  assert.equal(readOpencodePlaceholderToken(home), null);
  // 绑定别名:via_gateway 才有;slug 缺失回落 provider_id。
  writeFileSync(join(home, ".kaya", "model-library.json"), JSON.stringify({
    providers: [{ id: "p_abcd1234", models: [{ id: "live-a", slug: "p_abcd1234" }] }],
    bindings: { opencode: { provider_id: "p_abcd1234", model_id: "live-a", via_gateway: true } },
  }));
  assert.equal(readBoundAliasFor(home, "opencode"), "kaya/p_abcd1234");
  writeFileSync(join(home, ".kaya", "model-library.json"), JSON.stringify({
    providers: [{ id: "p_abcd1234", models: [{ id: "live-a", slug: "p_abcd1234" }] }],
    bindings: { opencode: { provider_id: "p_abcd1234", model_id: "live-a", via_gateway: false } },
  }));
  assert.equal(readBoundAliasFor(home, "opencode"), null);
});

test("opencode 字段结局:applied 只认**目标 pane 的精确原生 applied**", async () => {
  const { opencodeFieldResult } = await import("./dev-verify.mjs");
  const evidence = {
    ok: true,
    targetPane: "pane-1",
    targetValue: "kaya/live-b",
    baselineValue: "kaya/live-a",
    baselineSource: "status_bar",
    applied: true,
    secondInstanceBefore: "model=isolated mock (live-a) isolated mock|thinking=-|permission=build",
    secondInstanceAfter: "model=isolated mock (live-a) isolated mock|thinking=-|permission=build",
  };
  const base = {
    diffCount: 0,
    violations: [],
    verifyEvents: { counts: new Map([["runtime_open_sequence", 2]]), rejected: [], foreign: 0 },
    freshDefault: {
      agent: "opencode",
      default_native_state: "model=isolated mock (live-a) isolated mock|thinking=-|permission=build",
      // C 的当轮真实证据(状态栏锚点段 → 别名):与 A 的前向基线逐字相等。
      native_field_values: { model: "kaya/live-a" },
      native_field_sources: { model: "status_bar" },
    },
    fieldOutcomes: [],
  };
  const proven = opencodeFieldResult("opencode-model", evidence, {
    ...base,
    nativeOutcome: { field: "model", target: "kaya/live-b", result: "applied", pane_id: "pane-1" },
  });
  assert.equal(proven.applied, true);
  assert.equal(proven.result, "proven");
  assert.equal(proven.baseline_value, "kaya/live-a");
  assert.equal(proven.baseline_source, "status_bar");
  // 目标别名不匹配 / pane 不匹配 / 失败结局都不算 applied。
  const wrongTarget = opencodeFieldResult("opencode-model", evidence, {
    ...base,
    nativeOutcome: { field: "model", target: "kaya/live-a", result: "applied", pane_id: "pane-1" },
  });
  assert.equal(wrongTarget.applied, false);
  const wrongPane = opencodeFieldResult("opencode-model", evidence, {
    ...base,
    nativeOutcome: { field: "model", target: "kaya/live-b", result: "applied", pane_id: "pane-2" },
  });
  assert.equal(wrongPane.applied, false);
  const failed = opencodeFieldResult("opencode-model", evidence, {
    ...base,
    nativeOutcome: { field: "model", target: "kaya/live-b", result: "failed", error: "agent_runtime_verify_failed", pane_id: "pane-1" },
  });
  assert.equal(failed.applied, false);
  assert.equal(failed.result, "not_proven");
});

test("opencode model 的「C 默认不变」只认当轮证据与前向基线的逐字相等(不比绑定兜底摘要)", async () => {
  const { opencodeFieldResult } = await import("./dev-verify.mjs");
  const evidence = {
    ok: true,
    targetPane: "pane-1",
    targetValue: "kaya/live-b",
    baselineValue: "kaya/live-a",
    baselineSource: "status_bar",
    applied: true,
    secondInstanceBefore: "model=isolated mock (live-a) isolated mock|thinking=-|permission=build",
    secondInstanceAfter: "model=isolated mock (live-a) isolated mock|thinking=-|permission=build",
  };
  const nativeOutcome = { field: "model", target: "kaya/live-b", result: "applied", pane_id: "pane-1" };
  const base = {
    diffCount: 0,
    violations: [],
    verifyEvents: { counts: new Map([["runtime_open_sequence", 2]]), rejected: [], foreign: 0 },
    fieldOutcomes: [],
    nativeOutcome,
  };
  const freshDefault = (nativeFieldValues) => ({
    agent: "opencode",
    default_native_state: "model=isolated mock (live-a) isolated mock|thinking=-|permission=build",
    native_field_values: nativeFieldValues,
  });
  // C 证据缺失 → 不得拿状态栏摘要比较冒充证明。
  const missing = opencodeFieldResult("opencode-model", evidence, {
    ...base, freshDefault: freshDefault(null),
  });
  assert.equal(missing.fresh_default_unchanged, false);
  assert.equal(missing.result, "not_proven");
  // C 的探测值与 A 的前向基线不一致 → C 变了(真实结论)。
  const drifted = opencodeFieldResult("opencode-model", evidence, {
    ...base, freshDefault: freshDefault({ model: "kaya/live-b" }),
  });
  assert.equal(drifted.fresh_default_unchanged, false);
  // 任一侧为 "unknown" → 不构成证明。
  const unknownC = opencodeFieldResult("opencode-model", evidence, {
    ...base, freshDefault: freshDefault({ model: "unknown" }),
  });
  assert.equal(unknownC.fresh_default_unchanged, false);
  // 返回场景:C 必须仍等于**前向**的基线(supervisor 传入的 forwardBaseline)。
  const returned = opencodeFieldResult("opencode-model-return", {
    ...evidence, targetValue: "kaya/live-a", baselineValue: "kaya/live-b",
  }, {
    ...base,
    freshDefault: freshDefault({ model: "kaya/live-a" }),
    forwardBaseline: "kaya/live-a",
  });
  assert.equal(returned.fresh_default_unchanged, true);
  const wrongAnchor = opencodeFieldResult("opencode-model-return", {
    ...evidence, targetValue: "kaya/live-a", baselineValue: "kaya/live-b",
  }, {
    ...base,
    freshDefault: freshDefault({ model: "kaya/live-b" }),
    forwardBaseline: "kaya/live-a",
  });
  assert.equal(wrongAnchor.fresh_default_unchanged, false);
});

test("C 页面证据形状校验(opencode):值缺省记 null,错误码过闭集,来源过闭集", async () => {
  const { opencodeNativeFieldOutcome } = await import("./dev-verify.mjs");
  assert.deepEqual(
    opencodeNativeFieldOutcome({
      nativeFieldValues: { model: "kaya/live-a", thinking: "high", permission: "build" },
      nativeFieldSources: { model: "status_bar", thinking: "status_bar", permission: "status_bar" },
    }),
    {
      native_field_values: { model: "kaya/live-a", thinking: "high", permission: "build" },
      native_field_errors: null,
      native_field_stages: null,
      native_field_sources: { model: "status_bar", thinking: "status_bar", permission: "status_bar" },
    },
  );
  // thinking 未选 variant 的生产默认首项证据:来源 default_first 合法。
  assert.deepEqual(
    opencodeNativeFieldOutcome({
      nativeFieldValues: { model: "kaya/live-a", thinking: "high", permission: "build" },
      nativeFieldSources: { model: "status_bar", thinking: "default_first", permission: "status_bar" },
    }).native_field_sources,
    { model: "status_bar", thinking: "default_first", permission: "status_bar" },
  );
  assert.deepEqual(
    opencodeNativeFieldOutcome({ nativeFieldErrors: { model: "agent_runtime_verify_failed" } }),
    {
      native_field_values: null,
      native_field_errors: { model: "agent_runtime_verify_failed", thinking: null, permission: null },
      native_field_stages: null,
      native_field_sources: null,
    },
  );
  // 自由文本错误码 / 非对象形状 / 闭集外来源一律不外泄。
  assert.deepEqual(
    opencodeNativeFieldOutcome({
      nativeFieldValues: "x",
      nativeFieldErrors: { model: "terminal text" },
      nativeFieldSources: { model: "some source", thinking: "guessed_default" },
    }),
    {
      native_field_values: null,
      native_field_errors: { model: null, thinking: null, permission: null },
      native_field_stages: null,
      native_field_sources: { model: null, thinking: null, permission: null },
    },
  );
  assert.deepEqual(opencodeNativeFieldOutcome({}), {
    native_field_values: null, native_field_errors: null, native_field_stages: null, native_field_sources: null,
  });
});

test("opencode thinking / Permission 的字段结局:applied 只认精确 pane/field/target", async () => {
  const { opencodeFieldResult } = await import("./dev-verify.mjs");
  const base = {
    diffCount: 0,
    violations: [],
    verifyEvents: { counts: new Map([["runtime_open_sequence", 1]]), rejected: [], foreign: 0 },
    freshDefault: {
      agent: "opencode",
      default_native_state: "model=isolated mock (live-a) isolated mock|thinking=-|permission=build",
      native_field_values: { model: "kaya/live-a", thinking: "high", permission: "build" },
      native_field_sources: { model: "status_bar", thinking: "default_first", permission: "status_bar" },
    },
    fieldOutcomes: [],
  };
  const thinkingForward = opencodeFieldResult("opencode-thinking", {
    ok: true,
    targetPane: "pane-1",
    targetValue: "xhigh",
    baselineValue: "high",
    baselineSource: "default_first",
    applied: true,
    secondInstanceBefore: "model=isolated mock (live-a) isolated mock|thinking=-|permission=build",
    secondInstanceAfter: "model=isolated mock (live-a) isolated mock|thinking=-|permission=build",
  }, {
    ...base,
    nativeOutcome: { field: "thinking", target: "xhigh", result: "applied", pane_id: "pane-1" },
  });
  assert.equal(thinkingForward.applied, true);
  assert.equal(thinkingForward.result, "proven");
  assert.equal(thinkingForward.baseline_value, "high");
  assert.equal(thinkingForward.baseline_source, "default_first");
  assert.equal(thinkingForward.fresh_default_unchanged, true, "C 的默认首项 == A 的前向基线");
  const permissionForward = opencodeFieldResult("opencode-permission", {
    ok: true,
    targetPane: "pane-1",
    targetValue: "plan",
    baselineValue: "build",
    baselineSource: "status_bar",
    applied: true,
    secondInstanceBefore: "model=isolated mock (live-a) isolated mock|thinking=-|permission=build",
    secondInstanceAfter: "model=isolated mock (live-a) isolated mock|thinking=-|permission=build",
  }, {
    ...base,
    nativeOutcome: { field: "permission", target: "plan", result: "applied", pane_id: "pane-1" },
  });
  assert.equal(permissionForward.applied, true);
  assert.equal(permissionForward.result, "proven");
  assert.equal(permissionForward.fresh_default_unchanged, true, "C 的模式 == A 的前向基线");
  // 返回场景:C 必须仍等于**前向**的基线(不是返回场景的当前值)。
  const thinkingReturn = opencodeFieldResult("opencode-thinking-return", {
    ok: true,
    targetPane: "pane-1",
    targetValue: "high",
    baselineValue: "xhigh",
    baselineSource: "status_bar",
    applied: true,
    secondInstanceBefore: "model=isolated mock (live-a) isolated mock|thinking=xhigh|permission=build",
    secondInstanceAfter: "model=isolated mock (live-a) isolated mock|thinking=xhigh|permission=build",
  }, {
    ...base,
    freshDefault: {
      ...base.freshDefault,
      native_field_values: { model: "kaya/live-a", thinking: "high", permission: "build" },
    },
    nativeOutcome: { field: "thinking", target: "high", result: "applied", pane_id: "pane-1" },
    forwardBaseline: "high",
  });
  assert.equal(thinkingReturn.applied, true);
  assert.equal(thinkingReturn.result, "proven");
  assert.equal(thinkingReturn.fresh_default_unchanged, true);
  // C 证据缺失 / 与前向基线不一致 → 不 proven。
  const missingC = opencodeFieldResult("opencode-permission", {
    ok: true,
    targetPane: "pane-1",
    targetValue: "plan",
    baselineValue: "build",
    baselineSource: "status_bar",
    applied: true,
    secondInstanceBefore: "m|thinking=-|permission=build",
    secondInstanceAfter: "m|thinking=-|permission=build",
  }, {
    ...base,
    freshDefault: { agent: "opencode", default_native_state: null, native_field_values: null },
    nativeOutcome: { field: "permission", target: "plan", result: "applied", pane_id: "pane-1" },
  });
  assert.equal(missingC.fresh_default_unchanged, false);
  assert.equal(missingC.result, "not_proven");
  const driftedC = opencodeFieldResult("opencode-thinking", {
    ok: true,
    targetPane: "pane-1",
    targetValue: "xhigh",
    baselineValue: "high",
    baselineSource: "default_first",
    applied: true,
    secondInstanceBefore: "m|thinking=-|permission=build",
    secondInstanceAfter: "m|thinking=-|permission=build",
  }, {
    ...base,
    freshDefault: {
      ...base.freshDefault,
      native_field_values: { model: "kaya/live-a", thinking: "low", permission: "build" },
    },
    nativeOutcome: { field: "thinking", target: "xhigh", result: "applied", pane_id: "pane-1" },
  });
  assert.equal(driftedC.fresh_default_unchanged, false);
});

test("standalone opencode return 缺前向 → 零提交 verify_baseline_unknown 判 not_proven", async () => {
  const { opencodeFieldResult, scenarioFailureEvidence } = await import("./dev-verify.mjs");
  const failed = opencodeFieldResult("opencode-model-return", scenarioFailureEvidence(new Error("verify_baseline_unknown"), {
    operation: "read:native_probe",
    cause_site: "tests/live/scenarios/opencode.mjs:1:1",
  }), {
    diffCount: 0,
    violations: [],
    verifyEvents: { counts: new Map(), rejected: [], foreign: 0 },
    fieldOutcomes: [],
    nativeOutcome: null,
  });
  assert.equal(failed.result, "not_proven");
  assert.equal(failed.error, "verify_baseline_unknown");
  assert.equal(failed.applied, null);
  assert.equal(failed.open_sequence_count, 0, "standalone return 零提交");
});


// ─── Task 6O:`--all-agents` 全矩阵聚合入口 ────────────────────────────────
//
// 只补统一入口,不重验各字段判定:聚合的 24 个字段方向(四家 ×
// model/thinking/permission × 前向/返回)从 supervisor 已跟踪的
// KIMI/CODEX/CLAUDE/OPENCODE_SCENARIOS 派生(刻意不依赖未跟踪的
// tests/live/agent-fields.mjs,fix round 1),复用现有
// setup / 依赖排序 / 每 agent fresh C / 报告段 / 清理,不重复运行已显式
// 指定的场景。`--all-agents` 不得与 `--scenario` 混用,也不得悄悄降级成
// 默认 boot/gateway 子集。

test("--all-agents 聚合恰好枚举 24 个字段方向(顺序 = kimi→codex→claude→opencode,前向在返回前)", async () => {
  const { ALL_AGENTS_FIELD_SCENARIOS, resolveRequestedScenarios } = await import("./dev-verify.mjs");
  const expected = [
    "kimi-model", "kimi-model-return",
    "kimi-thinking", "kimi-thinking-return",
    "kimi-permission", "kimi-permission-return",
    "codex-model", "codex-model-return",
    "codex-thinking", "codex-thinking-return",
    "codex-permission", "codex-permission-return",
    "claude-model", "claude-model-return",
    "claude-thinking", "claude-thinking-return",
    "claude-permission", "claude-permission-return",
    "opencode-model", "opencode-model-return",
    "opencode-thinking", "opencode-thinking-return",
    "opencode-permission", "opencode-permission-return",
  ];
  assert.deepEqual(ALL_AGENTS_FIELD_SCENARIOS, expected);
  assert.deepEqual(resolveRequestedScenarios({ allAgents: true, scenarios: [] }), expected);
});

test("--all-agents 闭集完整性:缺项/重复为零,全部在场景闭集与超时表里", async () => {
  const { ALL_AGENTS_FIELD_SCENARIOS, ALL_SCENARIOS, SCENARIO_TIMEOUTS } = await import("./dev-verify.mjs");
  assert.equal(ALL_AGENTS_FIELD_SCENARIOS.length, 24);
  assert.equal(new Set(ALL_AGENTS_FIELD_SCENARIOS).size, 24, "重复为零");
  for (const id of ALL_AGENTS_FIELD_SCENARIOS) {
    assert.ok(ALL_SCENARIOS.includes(id), `${id} 必须在场景闭集里`);
    assert.equal(typeof SCENARIO_TIMEOUTS[id], "number", `${id} 必须有超时预算`);
  }
  // 不夹带 setup / 冒烟场景:24 个方向全部是字段场景。
  for (const id of ["boot", "gateway", "webdriver-smoke", "kimi-instances"]) {
    assert.ok(!ALL_AGENTS_FIELD_SCENARIOS.includes(id), `${id} 不属于 --all-agents 的请求集`);
  }
});

test("--all-agents 不得与 --scenario 混用(固定用法错误)", async () => {
  const { resolveRequestedScenarios } = await import("./dev-verify.mjs");
  for (const scenarios of [["boot"], ["kimi-model"], ["boot", "gateway"]]) {
    assert.throws(
      () => resolveRequestedScenarios({ allAgents: true, scenarios }),
      /verify_usage_error: all_agents_mutually_exclusive_with_scenario/,
      `--all-agents + --scenario ${scenarios.join(",")} 必须拒绝`,
    );
  }
});

test("--all-agents 不悄悄降级:默认 boot/gateway 子集与无参默认行为不变", async () => {
  const { resolveRequestedScenarios } = await import("./dev-verify.mjs");
  const requested = resolveRequestedScenarios({ allAgents: true, scenarios: [] });
  assert.ok(!requested.includes("boot"), "--all-agents 不得降级成默认子集");
  assert.ok(!requested.includes("gateway"));
  assert.ok(!requested.includes("webdriver-smoke"));
  // 无参默认仍是 boot + gateway(既有行为不被 --all-agents 改动)。
  assert.deepEqual(resolveRequestedScenarios({ allAgents: false, scenarios: [] }), ["boot", "gateway"]);
  // 显式 --scenario 路径不变。
  assert.deepEqual(
    resolveRequestedScenarios({ allAgents: false, scenarios: ["kimi-model"] }),
    ["kimi-model"],
  );
});

test("G2 发布校准只与静默任务及其前置场景共享同一运行", async () => {
  const { resolveRequestedScenarios } = await import("./dev-verify.mjs");
  const scenarios = ["boot", "gateway", "g2-setup", "g2-sample"];
  assert.deepEqual(resolveRequestedScenarios({ allAgents: false, scenarios, quietCalibration: true }), scenarios);
  for (const rejected of [[], ["g2-setup"], ["g2-sample", "g2-sample"],
    ["g2-sample", "boot", "boot"], ["g2-sample", "g2-input-edit"], ["g2-sample", "g2-slow-start"]]) {
    assert.throws(() => resolveRequestedScenarios({ allAgents: false, scenarios: rejected, quietCalibration: true }),
      /verify_usage_error: quiet_calibration_standalone/);
  }
  assert.throws(() => resolveRequestedScenarios({ allAgents: true, scenarios: [], quietCalibration: true }),
    /verify_usage_error: quiet_calibration_standalone/);
  assert.deepEqual(resolveRequestedScenarios({ allAgents: false, scenarios: ["g2-sample", "g2-input-edit"] }),
    ["g2-sample", "g2-input-edit"]);
});

test("--all-agents 的 setup 去重:boot/gateway 与四家 instances 各只出现一次", async () => {
  const { resolveRequestedScenarios, resolveSetupScenarios } = await import("./dev-verify.mjs");
  const requested = resolveRequestedScenarios({ allAgents: true, scenarios: [] });
  const setup = resolveSetupScenarios(requested);
  assert.deepEqual(setup, [
    "boot", "gateway",
    "kimi-instances", "codex-instances", "claude-instances", "opencode-instances",
  ]);
  // 合并后零重复(setup 去重 + 请求集互不重叠)。
  const combined = [...setup, ...requested];
  assert.equal(new Set(combined).size, combined.length, "缺项/重复为零");
  // 显式指定过的前置不重复跑。
  assert.deepEqual(resolveSetupScenarios(["boot", "kimi-model"]), ["gateway", "kimi-instances"]);
});

test("--all-agents 顺序与依赖:setup 在前,每家返回在自己的前向之后,Agent 块不交错", async () => {
  const {
    resolveRequestedScenarios, resolveSetupScenarios, orderScenarios, scenarioDependency,
  } = await import("./dev-verify.mjs");
  const requested = resolveRequestedScenarios({ allAgents: true, scenarios: [] });
  const setup = resolveSetupScenarios(requested);
  const ordered = orderScenarios([...setup, ...requested]);
  assert.equal(ordered.length, 30, "6 setup + 24 字段方向");
  // setup 相保持相对顺序且全部在字段场景之前。
  assert.deepEqual(ordered.slice(0, setup.length), setup);
  // 依赖不变量:每个返回场景都排在自己的前向之后。
  for (const [index, id] of ordered.entries()) {
    const dependency = scenarioDependency(id);
    if (dependency) {
      assert.ok(ordered.indexOf(dependency) < index, `${id} 必须排在 ${dependency} 之后`);
    }
  }
  // Agent 证据隔离的前置:同一家 Agent 的 6 个场景在序列里连续(块不交错,
  // 不同 Agent 不共享 pending / native 证据窗口)。
  for (const prefix of ["kimi", "codex", "claude", "opencode"]) {
    const agentScenarios = ordered.filter((id) =>
      id.startsWith(`${prefix}-`) && !id.endsWith("-instances"));
    assert.equal(agentScenarios.length, 6);
    const first = ordered.indexOf(agentScenarios[0]);
    const slice = ordered.slice(first, first + agentScenarios.length);
    assert.deepEqual(slice, agentScenarios, `${prefix} 的场景块必须连续`);
  }
});

test("报告骨架枚举四家,每家的报告键从 24 闭集唯一派生(往返与前向分开)", async () => {
  const {
    REPORT_AGENT_IDS, ALL_AGENTS_FIELD_SCENARIOS,
    kimiReportKey, codexReportKey, claudeReportKey, opencodeReportKey,
  } = await import("./dev-verify.mjs");
  assert.deepEqual(REPORT_AGENT_IDS, ["kimi-code", "codex", "claude-code", "opencode"]);
  const reportKeyOf = {
    kimi: kimiReportKey, codex: codexReportKey, claude: claudeReportKey, opencode: opencodeReportKey,
  };
  for (const [prefix, agentId] of [["kimi", "kimi-code"], ["codex", "codex"], ["claude", "claude-code"], ["opencode", "opencode"]]) {
    assert.ok(REPORT_AGENT_IDS.includes(agentId), `${agentId} 必须在报告骨架里`);
    const keys = ALL_AGENTS_FIELD_SCENARIOS
      .filter((id) => id.startsWith(`${prefix}-`))
      .map((id) => reportKeyOf[prefix](id));
    assert.deepEqual(new Set(keys).size, 6, `${agentId} 的 6 个字段报告键必须唯一`);
    for (const field of ["model", "thinking", "permission"]) {
      assert.ok(keys.includes(field), `${agentId} 缺 ${field} 前向报告键`);
      assert.ok(keys.includes(`${field}-return`), `${agentId} 缺 ${field} 往返报告键`);
    }
  }
});

test("帮助文案必须列出 --all-agents 入口", async () => {
  const { main } = await import("./dev-verify.mjs");
  const logs = [];
  const original = console.log;
  console.log = (line) => logs.push(String(line));
  try {
    assert.equal(await main(["--help"]), 0);
  } finally {
    console.log = original;
  }
  assert.ok(logs.some((line) => line.includes("--all-agents")), "帮助文案必须列出 --all-agents");
});


// ─── Task 6O fix round 1:去掉对未跟踪 tests/live/agent-fields.mjs 的依赖 ──
//
// 独立审查 Important:被跟踪的 scripts/dev-verify.mjs 静态 import 未跟踪的
// tests/live/agent-fields.mjs —— 干净 checkout / CI 会 ERR_MODULE_NOT_FOUND。
// 24 方向改从本文件已跟踪的 KIMI/CODEX/CLAUDE/OPENCODE_SCENARIOS 派生,
// 并在 resolveRequestedScenarios 对聚合结果做 length===24 + 闭集硬校验
// (方向被静删/夹带/重复时 fail-closed,不静默跑出缺项矩阵)。

test("fix round 1:--all-agents 不依赖未跟踪的 tests/live/agent-fields.mjs(干净 checkout 可加载)", async () => {
  // 源码级契约:被跟踪的 supervisor 不得 import 未跟踪文件。
  const src = readFileSync(new URL("./dev-verify.mjs", import.meta.url), "utf8");
  assert.ok(!src.includes('from "../tests/live/agent-fields.mjs"'), "不得静态 import 未跟踪的 agent-fields.mjs");
  assert.ok(!src.includes("AGENT_FIELD_CASES"), "不得引用未跟踪文件的导出");
  // 聚合仍恰好枚举 24 个方向(派生来源变了,结果不变)。
  const { ALL_AGENTS_FIELD_SCENARIOS } = await import("./dev-verify.mjs");
  assert.equal(ALL_AGENTS_FIELD_SCENARIOS.length, 24);
  assert.equal(new Set(ALL_AGENTS_FIELD_SCENARIOS).size, 24);
});

test("fix round 1:聚合硬校验 —— 方向被静删/夹带/重复时 fail-closed(固定码)", async () => {
  const { validateAllAgentsClosedSet, ALL_AGENTS_FIELD_SCENARIOS } = await import("./dev-verify.mjs");
  // 合法集合原样通过(返回传入的同一个引用)。
  const valid = [...ALL_AGENTS_FIELD_SCENARIOS];
  assert.equal(validateAllAgentsClosedSet(valid), valid);
  // 静删一项(23)→ fail-closed。
  assert.throws(() => validateAllAgentsClosedSet(ALL_AGENTS_FIELD_SCENARIOS.slice(1)),
    /verify_all_agents_closed_set_drift/);
  // 夹带未知方向(25)→ fail-closed。
  assert.throws(() => validateAllAgentsClosedSet([...ALL_AGENTS_FIELD_SCENARIOS, "boot"]),
    /verify_all_agents_closed_set_drift/);
  // 重复 → fail-closed(静删一项换成另一个已有方向:长度仍 24,但集合去重后 23)。
  assert.throws(() => validateAllAgentsClosedSet([...ALL_AGENTS_FIELD_SCENARIOS.slice(1), "kimi-thinking"]),
    /verify_all_agents_closed_set_drift/);
  // 非数组 → fail-closed。
  assert.throws(() => validateAllAgentsClosedSet(null), /verify_all_agents_closed_set_drift/);
});

test("fix round 1:resolveRequestedScenarios 的 all-agents 路径过硬校验(静删后抛固定码,不静默返回缺项)", async () => {
  const mod = await import("./dev-verify.mjs");
  // 直接复用导出校验:all-agents 路径必须返回过校验的 24 方向。
  const requested = mod.resolveRequestedScenarios({ allAgents: true, scenarios: [] });
  assert.equal(requested.length, 24);
  assert.doesNotThrow(() => mod.validateAllAgentsClosedSet(requested));
});


test("6P fix round 1:外国归属的 claude 双角色活动配置仍过默认键内容检查", async () => {
  // reviewer Minor-1:`.claude/.claude.json` 是**双角色**文件 —— 它在
  // claude 的运行态白名单(已证明的运行态计数生产者:numStartups /
  // tipsHistory / 每项目用量)里,同时又是 claudeDefaultWrites 的默认键
  // 扫描面(`"model"` / modelPicker / ANTHROPIC_MODEL / effortLevel /
  // defaultModel = 会话级选择落成全局默认的信号)。外国归属豁免它之前
  // 必须过内容检查:无默认键 → 运行态,豁免;有默认键 → 仍违规。不得
  // 全豁免或全拒绝;其它活动配置 / 未知路径口径不变。
  const { agentConfigViolations } = await import("./dev-verify.mjs");
  const { mkdtempSync, mkdirSync, writeFileSync } = await import("node:fs");
  const { tmpdir } = await import("node:os");
  const { join } = await import("node:path");
  const home = mkdtempSync(join(tmpdir(), "kaya-dual-role-"));
  mkdirSync(join(home, ".claude"), { recursive: true });
  // 正向:纯运行态计数(无默认键)→ 外国归属豁免成立。
  writeFileSync(
    join(home, ".claude", ".claude.json"),
    JSON.stringify({ numStartups: 7, tipsHistory: ["t1"] }),
  );
  const clean = await agentConfigViolations("kimi-code", [
    { path: ".claude/.claude.json" },
  ], { home });
  assert.deepEqual(clean.violations, [], "无默认键的运行态计数不得误报");
  // 负向:含默认键(effortLevel 被写进活动配置)→ 仍违规。
  writeFileSync(
    join(home, ".claude", ".claude.json"),
    JSON.stringify({ numStartups: 7, effortLevel: "high" }),
  );
  const dirty = await agentConfigViolations("kimi-code", [
    { path: ".claude/.claude.json" },
  ], { home });
  assert.deepEqual(dirty.violations, ["default_write:.claude/.claude.json"]);
  // 运行态白名单内的其它路径不受内容检查影响(只有
  // CLAUDE_CONFIG_SCAN_PATHS 是双角色扫描面)。
  writeFileSync(join(home, ".claude", "history.jsonl"), "{}\n");
  const otherRuntime = await agentConfigViolations("kimi-code", [
    { path: ".claude/history.jsonl" },
  ], { home });
  assert.deepEqual(otherRuntime.violations, []);
  // 其它活动配置 / 未知路径口径不变:不在运行态白名单 → 仍 outside 违规。
  const activeConfig = await agentConfigViolations("kimi-code", [
    { path: ".claude/settings.json" },
    { path: ".claude/unknown-dir/x.json" },
  ], { home });
  assert.ok(activeConfig.violations.includes("outside:.claude/settings.json"));
  assert.ok(activeConfig.violations.includes("outside:.claude/unknown-dir/x.json"));
  // claude 自己的窗口:该文件走自己的白名单 + 默认键双闸,不因外国
  // 归属检查改变(无重复扫描、口径不漂移)。
  const ownDirty = await agentConfigViolations("claude-code", [
    { path: ".claude/.claude.json" },
  ], { home });
  assert.deepEqual(ownDirty.violations, ["default_write:.claude/.claude.json"]);
});

test("页面关闭失败保留主场景证据并阻止后续场景", async () => {
  const { runPageScenario, recordPageScenarioResult } = await import("./dev-verify.mjs");
  const { SCENARIOS } = await import("../tests/live/scenarios/registry.mjs");
  const { ui } = await import("../tests/live/webdriver-page.mjs");
  let deletes = 0;
  let detached = 0;
  let rejectDelete = true;
  let rejectDetach = true;
  let deleteCode = "verify_trace_rejected";
  const server = createServer((req, res) => {
    res.setHeader("content-type", "application/json");
    if (req.method === "POST" && req.url === "/session") {
      res.end(JSON.stringify({ value: { sessionId: "test-session", capabilities: { browserName: "chrome" } } }));
    } else if (req.method === "GET" && req.url === "/session/test-session/window") {
      res.end(JSON.stringify({ value: "test-window" }));
    } else if (req.method === "POST" && req.url === "/session/test-session/execute/sync") {
      res.statusCode = 500;
      res.end(JSON.stringify({ value: { error: "unknown error", message: "verify_action_unknown", stacktrace: "" } }));
    } else if (req.method === "DELETE" && req.url === "/session/test-session") {
      deletes++;
      if (rejectDelete) {
        res.statusCode = 500;
        res.end(JSON.stringify({ value: { error: "unknown error", message: deleteCode, stacktrace: "" } }));
      } else res.end(JSON.stringify({ value: null }));
    } else {
      res.statusCode = 404;
      res.end(JSON.stringify({ value: { error: "unknown command", message: "unexpected", stacktrace: "" } }));
    }
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  SCENARIOS.set("test-cleanup", async () => { await ui.browser.execute(() => null); });
  try {
    const result = await runPageScenario({
      desktop: { webdriver: { proxyPort: server.address().port, port: 12345, token: "test-token",
        proxy: { updateScope() {} }, forwarder: { async attachSession() {}, detachSession() { detached++; if (rejectDetach) throw new Error("secret"); } } } },
      profile: { id: "test", home: "/tmp" }, scenarioId: "test-cleanup", fixture: { origin: "http://127.0.0.1" }, revision: 1,
    });
    assert.equal(result.evidence.failure, "verify_action_unknown");
    assert.deepEqual(result.cleanupWarnings, ["page_close_failed:verify_trace_rejected", "scope_detach_failed"]);
    assert.equal(deletes, 1);
    assert.equal(detached, 1);
    const results = {};
    const report = { cleanup: {} };
    let laterRan = false;
    assert.throws(() => {
      recordPageScenarioResult("test-cleanup", result, results, report);
      laterRan = true;
    }, /verify_page_close_failed/);
    assert.equal(laterRan, false);
    assert.equal(results["test-cleanup"].evidence.failure, "verify_action_unknown");
    assert.deepEqual(report.cleanup.warnings, ["test-cleanup:page_close_failed:verify_trace_rejected", "test-cleanup:scope_detach_failed"]);
    assert.equal(report.cleanup.page_close_failed, true);
    rejectDetach = false;
    SCENARIOS.set("test-cleanup", async () => ({ ok: true }));
    const options = { desktop: { webdriver: { proxyPort: server.address().port, port: 12345, token: "test-token",
      proxy: { updateScope() {} }, forwarder: { async attachSession() {}, detachSession() { detached++; } } } },
    profile: { id: "test", home: "/tmp" }, scenarioId: "test-cleanup", fixture: { origin: "http://127.0.0.1" }, revision: 2 };
    const closeOnly = await runPageScenario(options);
    assert.equal(closeOnly.evidence.ok, true);
    assert.deepEqual(closeOnly.cleanupWarnings, ["page_close_failed:verify_trace_rejected"]);
    assert.throws(() => recordPageScenarioResult("test-cleanup", closeOnly, {}, { cleanup: {} }), /verify_page_close_failed/);
    deleteCode = "verify_secret_dom_content";
    const unknownClose = await runPageScenario(options);
    assert.deepEqual(unknownClose.cleanupWarnings, ["page_close_failed:unknown"]);
    rejectDelete = false;
    const clean = await runPageScenario(options);
    assert.equal(clean.evidence.ok, true);
    assert.deepEqual(clean.cleanupWarnings, []);
    assert.doesNotThrow(() => recordPageScenarioResult("test-cleanup", clean, {}, { cleanup: {} }));
    assert.equal(deletes, 4);
    assert.equal(detached, 4);
  } finally {
    SCENARIOS.delete("test-cleanup");
    server.close();
    server.closeAllConnections();
    await once(server, "close");
  }
});

test("fresh-default 页面关闭失败保留独立结果并停止主 runner", async () => {
  const { recordFreshDefaultResult, freshDefaultFailureEvidence } = await import("./dev-verify.mjs");
  const results = { "codex-model": { result: "not_proven", evidence: { failure: "read_only_failed" } } };
  const report = { cleanup: {} };
  const fresh = { error: "verify_trace_rejected", failure_evidence: freshDefaultFailureEvidence({ ok: false, failure: "verify_trace_rejected",
    operation: "read:runtime_native_field", cause_site: "tests/live/scenarios/codex.mjs:12:34", raw: "secret" }),
    default_native_state: "secret", cleanupWarnings: ["page_close_failed:verify_trace_rejected"] };
  assert.throws(() => recordFreshDefaultResult("codex-model", "fresh-default-codex", fresh, results, report), /verify_page_close_failed/);
  assert.equal(results["codex-model"].evidence.failure, "read_only_failed");
  assert.equal(results["codex-model"].fresh_default.error, "verify_trace_rejected");
  assert.deepEqual(results["codex-model"].fresh_default.failure_evidence, { ok: false, failure: "verify_trace_rejected", operation: "read:runtime_native_field", cause_site: "tests/live/scenarios/codex.mjs:12:34" });
  assert.equal(JSON.stringify(results).includes("secret"), false);
  assert.deepEqual(freshDefaultFailureEvidence({ ok: false, failure: "verify_private_value", operation: "private-value", cause_site: "tests/live/scenarios/secret.mjs:1:1" }),
    { ok: false, failure: "scenario_error", operation: null, cause_site: null });
  assert.deepEqual(report.cleanup.warnings, ["fresh-default-codex:page_close_failed:verify_trace_rejected"]);
  assert.equal(report.cleanup.page_close_failed, true);
  assert.throws(() => recordFreshDefaultResult("codex-model", "fresh-default-codex", {
    error: null, cleanupWarnings: ["page_close_failed:unknown"],
  }, results, report), /verify_page_close_failed/);
  assert.deepEqual(results["codex-model"].fresh_default, { error: null });
});

test("fresh-default C 退出未确认时保留字段结果，总裁决失败", async () => {
  const { recordFreshDefaultResult, finalizeCleanupExitCode } = await import("./dev-verify.mjs");
  const results = { "codex-model": { result: "proven" } };
  const report = { run: { result: "proven" }, cleanup: {} };
  recordFreshDefaultResult("codex-model", "fresh-default-codex", {
    error: null, resourceExitError: "stop_failed",
  }, results, report);
  assert.equal(finalizeCleanupExitCode({ report, exitCode: 0 }), 1);
  assert.equal(report.run.result, "not_proven");
  assert.equal(results["codex-model"].result, "proven");
  assert.equal(report.cleanup.error, "fresh_default_exit_unconfirmed");
});

test("WebDriver 包装未知 verify 值不输出自由码", async () => {
  const { scenarioFailure } = await import("./dev-verify.mjs");
  assert.equal(scenarioFailure(new Error("WebDriverError: verify_secret_dom_content when running URL")), "scenario_error");
  assert.equal(scenarioFailure(new Error("WebDriverError: verify_action_unknown when running URL")), "verify_action_unknown");
});

test("G2-3: runPageScenario 默认接入 SCENARIO_TIMEOUTS 并在超时或 SIGINT/SIGTERM 时中止并走统一清理", async () => {
  const { EventEmitter } = await import("node:events");
  const { once } = await import("node:events");
  const { createServer } = await import("node:http");
  const { installRunSignalHandlers, runPageScenario, SCENARIO_TIMEOUTS } = await import("./dev-verify.mjs");
  const { SCENARIOS } = await import("../tests/live/scenarios/registry.mjs");

  const src = readFileSync(new URL("./dev-verify.mjs", import.meta.url), "utf8");
  assert.match(src, /scenarioTimeoutMs\s*=\s*SCENARIO_TIMEOUTS\[scenarioId\]/);
  assert.equal(typeof SCENARIO_TIMEOUTS["g2-sample"], "number");

  let closedSessions = 0;
  let detachedSessions = 0;
  const server = createServer((req, res) => {
    res.setHeader("content-type", "application/json");
    if (req.method === "POST" && req.url === "/session") {
      res.end(JSON.stringify({ value: { sessionId: "timeout-session", capabilities: { browserName: "chrome" } } }));
    } else if (req.method === "GET" && req.url === "/session/timeout-session/window") {
      res.end(JSON.stringify({ value: "timeout-window" }));
    } else if (req.method === "DELETE" && req.url === "/session/timeout-session") {
      closedSessions += 1;
      res.end(JSON.stringify({ value: null }));
    } else {
      res.statusCode = 404;
      res.end(JSON.stringify({ value: { error: "unknown command", message: "unexpected" } }));
    }
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");

  const desktop = {
    webdriver: {
      proxyPort: server.address().port,
      port: 12345,
      token: "test-token",
      proxy: { updateScope() {} },
      forwarder: {
        async attachSession() {},
        detachSession() { detachedSessions += 1; },
      },
    },
  };

  try {
    // 1) 协作式场景超时触发 controller.abort，等待原场景结算后再执行 page.close + detachSession。
    SCENARIOS.set("test-hang", ({ signal }) => new Promise((_, reject) => {
      signal.addEventListener("abort", () => reject(signal.reason), { once: true });
    }));
    const timedOut = await runPageScenario({
      desktop,
      profile: { id: "test", home: "/tmp" },
      scenarioId: "test-hang",
      fixture: { origin: "http://127.0.0.1" },
      revision: 1,
      scenarioTimeoutMs: 25,
    });
    assert.equal(timedOut.result, "not_proven");
    assert.equal(timedOut.evidence.failure, "aborted");
    assert.equal(timedOut.aborted, true);
    assert.equal(timedOut.cleanupConfirmed, true);
    assert.deepEqual(timedOut.cleanupWarnings, []);
    assert.equal(closedSessions, 1);
    assert.equal(detachedSessions, 1);

    // 2) SIGINT 与 SIGTERM 均能通过 installRunSignalHandlers 中断在途场景并进入 finally 清理。
    for (const sig of ["SIGINT", "SIGTERM"]) {
      const fakeProcess = new EventEmitter();
      const runAbort = new AbortController();
      let signalSeen = null;
      let finallyCleaned = false;
      const removeHandlers = installRunSignalHandlers({
        target: fakeProcess,
        onAbort: (received) => {
          signalSeen = received;
          if (!runAbort.signal.aborted) runAbort.abort(new Error(`verify_interrupted:${received}`));
        },
      });
      let sawSignalInScenario = false;
      let markStarted;
      const started = new Promise((r) => { markStarted = r; });
      SCENARIOS.set("test-hang", ({ signal }) => new Promise((_, reject) => {
        markStarted();
        const onAbort = () => { sawSignalInScenario = true; reject(signal.reason); };
        if (signal.aborted) onAbort();
        else signal.addEventListener("abort", onAbort, { once: true });
      }));
      try {
        const running = runPageScenario({
          desktop,
          profile: { id: "test", home: "/tmp" },
          scenarioId: "test-hang",
          fixture: { origin: "http://127.0.0.1" },
          revision: 2,
          scenarioTimeoutMs: 60_000,
          abortSignal: runAbort.signal,
        });
        await started;
        fakeProcess.emit(sig, sig);
        const interrupted = await running;
        assert.equal(signalSeen, sig);
        assert.equal(sawSignalInScenario, true);
        assert.equal(interrupted.result, "not_proven");
        assert.equal(interrupted.evidence.failure, "verify_interrupted");
        assert.equal(interrupted.aborted, true);
        assert.equal(interrupted.cleanupConfirmed, true);
      } finally {
        removeHandlers();
        finallyCleaned = true;
      }
      assert.equal(finallyCleaned, true);
      assert.equal(fakeProcess.listenerCount("SIGINT"), 0);
      assert.equal(fakeProcess.listenerCount("SIGTERM"), 0);
    }
    assert.equal(closedSessions, 3);
    assert.equal(detachedSessions, 3);
  } finally {
    SCENARIOS.delete("test-hang");
    server.close();
    server.closeAllConnections();
    await once(server, "close");
  }
});

test("G2-R2-1: waitAppRunning 立即响应 signal 中止并解绑监听（轮询期与 settleMs 期）", async () => {
  const { waitAppRunning } = await import("./dev-verify.mjs");

  // 1) 轮询期（sleep 永不 resolve，模拟 15 分钟启动等待）收到 signal 后立即中止并清理监听。
  {
    const controller = new AbortController();
    let listeners = 0;
    const origAdd = controller.signal.addEventListener.bind(controller.signal);
    const origRem = controller.signal.removeEventListener.bind(controller.signal);
    controller.signal.addEventListener = (...args) => { listeners += 1; return origAdd(...args); };
    controller.signal.removeEventListener = (...args) => { listeners -= 1; return origRem(...args); };
    const desktop = {
      stderrWindow: () => "",
      stats: { driverRequests: 0 },
      run: { settled: new Promise(() => {}) },
    };
    const waiting = waitAppRunning(desktop, {
      timeoutMs: 900_000,
      sleep: () => new Promise(() => {}),
      signal: controller.signal,
    });
    await new Promise((r) => setTimeout(r, 10));
    controller.abort(new Error("verify_interrupted:SIGINT"));
    await assert.rejects(waiting, /verify_interrupted:SIGINT/);
    assert.equal(listeners, 0);
  }

  // 2) driverRequests > 0 后进入 settleMs 窗口期间收到 signal 同样立即中止并清理监听。
  {
    const controller = new AbortController();
    let listeners = 0;
    const origAdd = controller.signal.addEventListener.bind(controller.signal);
    const origRem = controller.signal.removeEventListener.bind(controller.signal);
    controller.signal.addEventListener = (...args) => { listeners += 1; return origAdd(...args); };
    controller.signal.removeEventListener = (...args) => { listeners -= 1; return origRem(...args); };
    const desktop = {
      stderrWindow: () => "",
      stats: { driverRequests: 1 },
      run: { settled: new Promise(() => {}) },
    };
    const waiting = waitAppRunning(desktop, {
      timeoutMs: 900_000,
      settleMs: 60_000,
      sleep: () => new Promise(() => {}),
      signal: controller.signal,
    });
    await new Promise((r) => setTimeout(r, 10));
    controller.abort(new Error("verify_interrupted:SIGTERM"));
    await assert.rejects(waiting, /verify_interrupted:SIGTERM/);
    assert.equal(listeners, 0);
  }

  // 3) 正常就绪返回 "running" 后不遗留任何 abort 监听。
  {
    const controller = new AbortController();
    let listeners = 0;
    const origAdd = controller.signal.addEventListener.bind(controller.signal);
    const origRem = controller.signal.removeEventListener.bind(controller.signal);
    controller.signal.addEventListener = (...args) => { listeners += 1; return origAdd(...args); };
    controller.signal.removeEventListener = (...args) => { listeners -= 1; return origRem(...args); };
    const desktop = {
      stderrWindow: () => "",
      stats: { driverRequests: 1 },
      run: { settled: Promise.resolve() },
    };
    const state = await waitAppRunning(desktop, {
      settleMs: 1,
      sleep: (ms) => new Promise((r) => setTimeout(r, ms)),
      signal: controller.signal,
    });
    assert.equal(state, "running");
    assert.equal(listeners, 0);
  }
});

test("G2-R3-1: runSmokeScenario 在超时或 signal 中止时立即退出并关闭 automation/evidence", async (t) => {
  const { mkdtempSync, rmSync } = await import("node:fs");
  const { tmpdir } = await import("node:os");
  const { join } = await import("node:path");
  const { runSmokeScenario, SCENARIO_TIMEOUTS } = await import("./dev-verify.mjs");

  const src = readFileSync(new URL("./dev-verify.mjs", import.meta.url), "utf8");
  assert.match(src, /timeoutMs\s*=\s*SCENARIO_TIMEOUTS\["webdriver-smoke"\]/);
  assert.equal(typeof SCENARIO_TIMEOUTS["webdriver-smoke"], "number");

  const root = mkdtempSync(join(tmpdir(), "kaya-smoke-abort-"));
  const trackSignal = () => {
    const controller = new AbortController();
    let listeners = 0;
    const origAdd = controller.signal.addEventListener.bind(controller.signal);
    const origRem = controller.signal.removeEventListener.bind(controller.signal);
    controller.signal.addEventListener = (...args) => { listeners += 1; return origAdd(...args); };
    controller.signal.removeEventListener = (...args) => { listeners -= 1; return origRem(...args); };
    return { controller, listenerCount: () => listeners };
  };

  try {
    // 1) timeoutMs 超时时，立即退出、清理 automation/evidence/detachSession，且被竞速的迟到 reject 不触发 unhandledRejection。
    let autoClosed = 0;
    let evClosed = 0;
    let detached = 0;
    let rejectLateSmoke;
    const s1 = trackSignal();
    const desktop = {
      origin: "http://127.0.0.1:40000",
      webdriver: {
        port: 40001,
        proxyPort: 40002,
        proxyOrigin: "http://127.0.0.1:40002",
        token: "AbCdEfGhIjKlMnOpQrStUvWx",
        proxy: { updateScope() {} },
        forwarder: { detachSession() { detached += 1; } },
      },
    };
    await assert.rejects(
      runSmokeScenario({
        desktop,
        profile: { root, home: root, checkoutId: "0123456789ab" },
        runId: "abcdef012345",
        evidenceRoot: join(root, "evidence"),
        reportPath: join(root, "report.json"),
        revision: 1,
        signal: s1.controller.signal,
        timeoutMs: 25,
        startMcpClient: async ({ serverPath }) => ({
          call: async () => ({}),
          close: async () => {
            if (serverPath.includes("evidence")) evClosed += 1;
            else autoClosed += 1;
          },
        }),
        runSmoke: () => new Promise((_, reject) => {
          // 场景超时定时器已 unref。模拟任务没有真实连接，需要自己保持事件循环存活。
          // 若 25ms 中止逻辑失效，以不同错误失败，不能让挂起的 Promise 取消后续测试。
          const guard = setTimeout(() => reject(new Error("smoke_abort_missing")), 5_000);
          t.after(() => clearTimeout(guard));
          rejectLateSmoke = reject;
        }),
      }),
      (err) => err?.name === "AbortError",
    );
    assert.equal(typeof rejectLateSmoke, "function");
    rejectLateSmoke(new Error("late_smoke_boom"));
    await new Promise((r) => setTimeout(r, 10));
    assert.equal(autoClosed, 1);
    assert.equal(evClosed, 1);
    assert.equal(detached, 1);
    assert.equal(s1.listenerCount(), 0);

    // 2) signal 在第二个 MCP client 启动挂起期间触发中止：关闭首个 automation、解绑监听、迟到返回的 client 也自清理。
    const s2 = trackSignal();
    let auto2Closed = 0;
    let lateEvidenceClosed = 0;
    let resolveLateEvidence;
    const pendingSmoke = runSmokeScenario({
      desktop,
      profile: { root, home: root, checkoutId: "0123456789ab" },
      runId: "abcdef012345",
      evidenceRoot: join(root, "evidence"),
      reportPath: join(root, "report.json"),
      revision: 2,
      signal: s2.controller.signal,
      timeoutMs: 60_000,
      startMcpClient: ({ serverPath }) => {
        if (serverPath.includes("evidence")) {
          return new Promise((resolveClient) => { resolveLateEvidence = resolveClient; });
        }
        return Promise.resolve({
          call: async () => ({}),
          close: async () => { auto2Closed += 1; },
        });
      },
    });
    for (let i = 0; i < 100 && !resolveLateEvidence; i += 1) {
      await new Promise((r) => setTimeout(r, 5));
    }
    s2.controller.abort(new Error("verify_interrupted:SIGINT"));
    await assert.rejects(pendingSmoke, /verify_interrupted:SIGINT/);
    assert.equal(auto2Closed, 1);
    assert.equal(detached, 2);
    assert.equal(s2.listenerCount(), 0);
    resolveLateEvidence({ call: async () => ({}), close: async () => { lateEvidenceClosed += 1; } });
    await new Promise((r) => setTimeout(r, 10));
    assert.equal(lateEvidenceClosed, 1);
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});

test("G2-R3-1: 中断信号置位后终态判定绝不产出 exitCode = 0", async () => {
  const { finalizeRunVerdict, finalizeCleanupExitCode } = await import("./dev-verify.mjs");
  const scenarios = ["boot", "gateway", "webdriver-smoke"];
  const scenarioResults = {
    boot: { result: "proven" },
    gateway: { result: "proven" },
    "webdriver-smoke": { result: "proven" },
  };
  assert.throws(
    () => finalizeRunVerdict({
      aborted: true,
      abortReason: new Error("verify_interrupted:SIGTERM"),
      scenarios,
      scenarioResults,
      gatewayResult: "proven",
    }),
    /verify_interrupted:SIGTERM/,
  );
  assert.deepEqual(
    finalizeRunVerdict({ aborted: false, scenarios, scenarioResults, gatewayResult: "proven" }),
    { result: "proven", exitCode: 0 },
  );
  assert.equal(
    finalizeCleanupExitCode({
      report: { cleanup: { listeners_released: true, fixture_closed: true, run_root_removed: true } },
      exitCode: 0,
      interruptedSignal: "SIGINT",
    }),
    1,
  );
  assert.equal(
    finalizeCleanupExitCode({
      report: { cleanup: { listeners_released: true, fixture_closed: true, run_root_removed: true } },
      exitCode: 0,
      interruptedSignal: null,
    }),
    0,
  );
});

test("G2-37: dev-verify 主循环与 runPageScenario 放行已接守卫的 g2-fixture-probe / g2-cold-start 并在排除或失守时阻断", async () => {
  const { admitG2Scenario, runPageScenario, ALL_SCENARIOS } = await import("./dev-verify.mjs");
  const { createG2RunContext } = await import("../tests/live/scenarios/g2-pane-guard.mjs");
  const { SCENARIOS } = await import("../tests/live/scenarios/registry.mjs");

  assert.ok(ALL_SCENARIOS.includes("g2-fixture-probe"));
  assert.ok(ALL_SCENARIOS.includes("g2-cold-start"));

  // 1) Clean context: main-loop admission admits BOTH scenarios
  const cleanCtx = createG2RunContext();
  const cleanResults = {};
  const plan = ["boot", "gateway", "g2-setup", "g2-fixture-probe", "g2-cold-start"];
  assert.deepEqual(admitG2Scenario(cleanCtx, "g2-fixture-probe", plan, 3, cleanResults), { allowed: true, halted: false });
  assert.deepEqual(admitG2Scenario(cleanCtx, "g2-cold-start", plan, 4, cleanResults), { allowed: true, halted: false });
  assert.deepEqual(cleanResults, {});

  // 2) Real runPageScenario dispatches BOTH scenarios with g2PaneGuard injected (not verify_g2_guard_unwired)
  const server = createServer((req, res) => {
    res.setHeader("content-type", "application/json");
    if (req.method === "POST" && req.url === "/session") {
      res.end(JSON.stringify({ value: { sessionId: "g2-37-session", capabilities: { browserName: "chrome" } } }));
    } else if (req.method === "GET" && req.url === "/session/g2-37-session/window") {
      res.end(JSON.stringify({ value: "g2-37-window" }));
    } else if (req.method === "DELETE" && req.url === "/session/g2-37-session") {
      res.end(JSON.stringify({ value: null }));
    } else {
      res.statusCode = 404;
      res.end(JSON.stringify({ value: { error: "unknown command", message: "unexpected", stacktrace: "" } }));
    }
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");

  const origProbe = SCENARIOS.get("g2-fixture-probe");
  const origCold = SCENARIOS.get("g2-cold-start");
  const seenGuards = {};
  try {
    SCENARIOS.set("g2-fixture-probe", async (ctx) => {
      seenGuards["g2-fixture-probe"] = ctx.g2PaneGuard;
      return { ok: true, scope: "protocol_probe_only", records: [] };
    });
    SCENARIOS.set("g2-cold-start", async (ctx) => {
      seenGuards["g2-cold-start"] = ctx.g2PaneGuard;
      return { ok: false, scope: "launch_discovery_scheduler_unverified", eligibility: "excluded_from_frozen_cold", rows: [], blocked: [] };
    });

    const makeOpts = (scenarioId, g2RunContext) => ({
      desktop: {
        webdriver: {
          proxyPort: server.address().port,
          port: 12345,
          token: "test-token",
          proxy: { updateScope() {} },
          forwarder: { async attachSession() {}, detachSession() {} },
        },
      },
      profile: { id: "abcdef012345", home: "/tmp" },
      scenarioId,
      fixture: { origin: "http://127.0.0.1", observations: () => [] },
      fixtureApiKey: "sk-test",
      g2RunContext,
      revision: 1,
    });

    // Missing g2RunContext must fail closed for both
    const noGuardProbe = await runPageScenario(makeOpts("g2-fixture-probe", null));
    assert.equal(noGuardProbe.result, "not_proven");
    assert.equal(noGuardProbe.evidence.failure, "verify_g2_guard_unwired");
    const noGuardCold = await runPageScenario(makeOpts("g2-cold-start", null));
    assert.equal(noGuardCold.result, "not_proven");
    assert.equal(noGuardCold.evidence.failure, "verify_g2_guard_unwired");

    // Clean g2RunContext admits both and wires the shared g2PaneGuard
    const probeRes = await runPageScenario(makeOpts("g2-fixture-probe", cleanCtx));
    assert.equal(probeRes.result, "proven");
    assert.equal(probeRes.evidence.failure, undefined);
    assert.equal(seenGuards["g2-fixture-probe"], cleanCtx.forScenario("g2-fixture-probe").g2PaneGuard);

    const coldRes = await runPageScenario(makeOpts("g2-cold-start", cleanCtx));
    assert.notEqual(coldRes.evidence.failure, "verify_g2_guard_unwired");
    assert.equal(seenGuards["g2-cold-start"], cleanCtx.forScenario("g2-cold-start").g2PaneGuard);

    // 3) Once guard excludes a pane, main-loop & runPageScenario reject g2-cold-start and halt dependent g2-setup
    const guard = cleanCtx.forScenario("g2-fixture-probe").g2PaneGuard;
    const lease = guard.acquire({ pane_id: "pane-bad", agent_id: "codex", session_id: "s1", generation: "1:2" });
    guard.exclude(lease, "cleanup_failed");

    const blockedResults = {};
    assert.deepEqual(admitG2Scenario(cleanCtx, "g2-cold-start", plan, 4, blockedResults), { allowed: false, halted: false });
    assert.equal(blockedResults["g2-cold-start"].evidence.failure, "verify_g2_guard_unwired");
    const blockedColdRun = await runPageScenario(makeOpts("g2-cold-start", cleanCtx));
    assert.equal(blockedColdRun.result, "not_proven");
    assert.equal(blockedColdRun.evidence.failure, "verify_g2_guard_unwired");

    // Precondition scenario (g2-setup) rejected when excluded halts remaining scenarios
    const haltedResults = {};
    assert.deepEqual(admitG2Scenario(cleanCtx, "g2-setup", plan, 2, haltedResults), { allowed: false, halted: true });
    assert.equal(haltedResults["g2-setup"].evidence.failure, "verify_g2_guard_unwired");
    assert.deepEqual(haltedResults["g2-fixture-probe"], { result: "not_run", error: "precondition_failed" });
    assert.deepEqual(haltedResults["g2-cold-start"], { result: "not_run", error: "precondition_failed" });
  } finally {
    SCENARIOS.set("g2-fixture-probe", origProbe);
    SCENARIOS.set("g2-cold-start", origCold);
    server.close();
    server.closeAllConnections();
    await once(server, "close");
  }
});

test("PR224-#10: 协作超时先等原场景清理落定再 page.close/detach，并阻断后续场景", async () => {
  const { runPageScenario, recordAbortOrTimeoutHalt, recordPageScenarioResult } = await import("./dev-verify.mjs");
  const { SCENARIOS } = await import("../tests/live/scenarios/registry.mjs");
  const { ui } = await import("../tests/live/webdriver-page.mjs");

  const events = [];
  const server = createServer((req, res) => {
    res.setHeader("content-type", "application/json");
    if (req.method === "POST" && req.url === "/session") {
      res.end(JSON.stringify({ value: { sessionId: "coop-session", capabilities: { browserName: "chrome" } } }));
    } else if (req.method === "GET" && req.url === "/session/coop-session/window") {
      res.end(JSON.stringify({ value: "coop-window" }));
    } else if (req.method === "DELETE" && req.url === "/session/coop-session") {
      events.push("page_close");
      res.end(JSON.stringify({ value: null }));
    } else {
      res.statusCode = 404;
      res.end(JSON.stringify({ value: { error: "unknown command", message: "unexpected", stacktrace: "" } }));
    }
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");

  const desktop = {
    webdriver: {
      proxyPort: server.address().port,
      port: 12345,
      token: "test-token",
      proxy: { updateScope() {} },
      forwarder: {
        async attachSession() {},
        detachSession() { events.push("detach_session"); },
      },
    },
  };

  SCENARIOS.set("test-coop-timeout", async ({ signal }) => {
    try {
      await new Promise((_, reject) => {
        signal.addEventListener("abort", () => {
          events.push("abort_received");
          reject(signal.reason);
        }, { once: true });
      });
    } finally {
      events.push("cleanup_started");
      await new Promise((r) => setTimeout(r, 30));
      events.push("cleanup_finished");
    }
  });

  try {
    const result = await runPageScenario({
      desktop,
      profile: { id: "abcdef012345", home: "/tmp" },
      scenarioId: "test-coop-timeout",
      fixture: { origin: "http://127.0.0.1" },
      revision: 1,
      scenarioTimeoutMs: 20,
      cleanupGraceMs: 500,
    });
    assert.equal(result.result, "not_proven");
    assert.equal(result.aborted, true);
    assert.equal(result.cleanupConfirmed, true);
    assert.equal(result.evidence.failure, "aborted");
    assert.deepEqual(result.cleanupWarnings, []);
    assert.equal(ui.browser, null);
    assert.deepEqual(events, [
      "abort_received",
      "cleanup_started",
      "cleanup_finished",
      "page_close",
      "detach_session",
    ]);

    const scenarios = ["boot", "test-coop-timeout", "g2-sample", "g2-slow-start"];
    const scenarioResults = { boot: { result: "proven" } };
    const report = { cleanup: {} };
    assert.equal(recordAbortOrTimeoutHalt(result, scenarios, 1, scenarioResults), true);
    assert.doesNotThrow(() => recordPageScenarioResult("test-coop-timeout", result, scenarioResults, report));
    assert.deepEqual(scenarioResults["g2-sample"], { result: "not_run", error: "scenario_aborted" });
    assert.deepEqual(scenarioResults["g2-slow-start"], { result: "not_run", error: "scenario_aborted" });
    assert.equal(recordAbortOrTimeoutHalt({ result: "not_proven" }, scenarios, 1, {}), false);
  } finally {
    SCENARIOS.delete("test-coop-timeout");
    server.close();
    server.closeAllConnections();
    await once(server, "close");
  }
});

test("PR224-#10: 不配合挂死场景超 grace 后隔离租约、清空 ui.browser、记未确认清理并退出非零，迟到写入被阻断", async () => {
  const {
    runPageScenario,
    recordPageScenarioResult,
    recordAbortOrTimeoutHalt,
    finalizeCleanupExitCode,
    freshDefaultFailureEvidence,
  } = await import("./dev-verify.mjs");
  const { createG2RunContext } = await import("../tests/live/scenarios/g2-pane-guard.mjs");
  const { createQuietKeys } = await import("../tests/live/scenarios/g2-sample.mjs");
  const { createInputEditWrites } = await import("../tests/live/scenarios/g2-input-edit.mjs");
  const { SCENARIOS } = await import("../tests/live/scenarios/registry.mjs");
  const { ui, readOnly } = await import("../tests/live/webdriver-page.mjs");

  const server = createServer((req, res) => {
    res.setHeader("content-type", "application/json");
    if (req.method === "POST" && req.url === "/session") {
      res.end(JSON.stringify({ value: { sessionId: "uncoop-session", capabilities: { browserName: "chrome" } } }));
    } else if (req.method === "GET" && req.url === "/session/uncoop-session/window") {
      res.end(JSON.stringify({ value: "uncoop-window" }));
    } else if (req.method === "DELETE" && req.url === "/session/uncoop-session") {
      res.end(JSON.stringify({ value: null }));
    } else {
      res.statusCode = 404;
      res.end(JSON.stringify({ value: { error: "unknown command", message: "unexpected", stacktrace: "" } }));
    }
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");

  const desktop = {
    webdriver: {
      proxyPort: server.address().port,
      port: 12345,
      token: "test-token",
      proxy: { updateScope() {} },
      forwarder: { async attachSession() {}, detachSession() {} },
    },
  };

  const identity = { pane_id: "pane-1", agent_id: "codex", session_id: "session-1", generation: "1:2" };
  const origInputEdit = SCENARIOS.get("g2-input-edit");

  try {
    // 1) 超时触发 + 不配合挂死（持租约不结算）
    const runCtx1 = createG2RunContext();
    let heldLease = null;
    SCENARIOS.set("g2-input-edit", async (ctx) => {
      heldLease = ctx.g2PaneGuard.acquire(identity);
      await new Promise(() => {});
    });

    const t0 = Date.now();
    const res1 = await runPageScenario({
      desktop,
      profile: { id: "abcdef012345", home: "/tmp" },
      scenarioId: "g2-input-edit",
      fixture: { origin: "http://127.0.0.1" },
      g2RunContext: runCtx1,
      revision: 1,
      scenarioTimeoutMs: 20,
      cleanupGraceMs: 40,
    });
    assert.ok(Date.now() - t0 >= 45, "必须等待 scenarioTimeoutMs + cleanupGraceMs");
    assert.equal(res1.result, "not_proven");
    assert.equal(res1.aborted, true);
    assert.equal(res1.cleanupConfirmed, false);
    assert.equal(res1.evidence.failure, "cleanup_unconfirmed");
    assert.ok(res1.cleanupWarnings.includes("scenario_cleanup_unconfirmed"));

    // 隔离租约与清空 ui.browser 验证
    const guard1 = runCtx1.forScenario("g2-input-edit").g2PaneGuard;
    assert.ok(heldLease);
    assert.equal(guard1.owns(heldLease, identity), false);
    assert.equal(guard1.available("pane-1"), false);
    assert.equal(guard1.acquire({ ...identity, pane_id: "pane-2" }), null);
    assert.equal(runCtx1.allows("g2-sample"), false);
    assert.equal(runCtx1.allows("boot"), false);
    assert.deepEqual(runCtx1.counts(), { excluded: 1, reasons: { cleanup_unconfirmed: 1 }, quarantined: true });
    assert.equal(ui.browser, null);

    // 交错负向验证：
    // (a) ui.browser 已清空，迟到的读桥与按键尝试全部被阻断（零写入）；
    let lateWrites = 0;
    const lateKeys = createQuietKeys({ guard: guard1, lease: () => heldLease, identity, verify: async () => true });
    const lateInput = createInputEditWrites({ keys: lateKeys, pane: identity.pane_id, settled: async (fn) => { const r = await fn(); lateWrites++; return r; } });
    await assert.rejects(readOnly.observationFeed(), /read_only_bridge_unavailable/);
    await assert.rejects(lateInput.backspace());
    await assert.rejects(lateInput.type("g2-0123456789abcdef0123456789abcdef"));
    assert.equal(lateWrites, 0);
    // (b) 即使后续存在新的 ui.browser，隔离后的旧租约仍以 scope_changed 阻止一切迟到按键写入。
    let browserWrites = 0;
    ui.browser = {
      $: () => ({ isDisplayed: async () => true, click: async () => {}, execute: async () => { browserWrites++; } }),
      performActions: async () => { browserWrites++; },
    };
    try {
      await assert.rejects(lateInput.backspace(), /scope_changed/);
      await assert.rejects(lateInput.type("g2-0123456789abcdef0123456789abcdef"), /scope_changed/);
      assert.equal(browserWrites, 0);
      assert.equal(lateWrites, 0);
    } finally {
      ui.browser = null;
    }

    // supervisor 收口：标记后续 not_run、写 report.cleanup.unconfirmed_cleanup、抛错且退出码必为 1
    const results1 = {};
    const report1 = { cleanup: {} };
    assert.equal(recordAbortOrTimeoutHalt(res1, ["g2-input-edit", "g2-sample"], 0, results1), true);
    assert.deepEqual(results1["g2-sample"], { result: "not_run", error: "scenario_aborted" });
    assert.throws(
      () => recordPageScenarioResult("g2-input-edit", res1, results1, report1),
      /verify_scenario_cleanup_unconfirmed/,
    );
    assert.equal(report1.cleanup.unconfirmed_cleanup, true);
    assert.equal(report1.cleanup.error, "scenario_cleanup_unconfirmed");
    assert.ok(report1.cleanup.warnings.includes("g2-input-edit:scenario_cleanup_unconfirmed"));
    assert.equal(
      finalizeCleanupExitCode({
        report: { cleanup: { unconfirmed_cleanup: true, listeners_released: true, fixture_closed: true, run_root_removed: true } },
        exitCode: 0,
      }),
      1,
    );
    assert.equal(freshDefaultFailureEvidence({ ok: false, failure: "cleanup_unconfirmed" }).failure, "cleanup_unconfirmed");

    // 2) 外部 abortSignal 中断 + 不配合挂死，同样隔离并报 cleanup_unconfirmed
    const runCtx2 = createG2RunContext();
    const outerAbort = new AbortController();
    let markStarted2;
    const started2 = new Promise((r) => { markStarted2 = r; });
    SCENARIOS.set("g2-input-edit", async () => {
      markStarted2();
      await new Promise(() => {});
    });
    const pending2 = runPageScenario({
      desktop,
      profile: { id: "abcdef012345", home: "/tmp" },
      scenarioId: "g2-input-edit",
      fixture: { origin: "http://127.0.0.1" },
      g2RunContext: runCtx2,
      revision: 2,
      scenarioTimeoutMs: 60_000,
      abortSignal: outerAbort.signal,
      cleanupGraceMs: 30,
    });
    await started2;
    outerAbort.abort(new Error("verify_interrupted:SIGTERM"));
    const res2 = await pending2;
    assert.equal(res2.aborted, true);
    assert.equal(res2.cleanupConfirmed, false);
    assert.equal(res2.evidence.failure, "cleanup_unconfirmed");
    assert.ok(res2.cleanupWarnings.includes("scenario_cleanup_unconfirmed"));
    assert.equal(runCtx2.counts().quarantined, true);
    assert.equal(runCtx2.allows("g2-input-edit"), false);
    assert.equal(ui.browser, null);
  } finally {
    SCENARIOS.set("g2-input-edit", origInputEdit);
    server.close();
    server.closeAllConnections();
    await once(server, "close");
  }
});

for (const [name, phase, keep] of [
  ["C 移交前启动清理失败", "startup", false],
  ["C 移交后停止失败", "fresh", false],
  ["主实例停止失败", "main", false],
  ["确认回收后删除", "confirmed", false],
  ["确认回收后遵循 --keep", "confirmed", true],
]) {
  test(`Task 13 桌面根与最终 JSON: ${name}`, async () => {
    const { rmSync } = await import("node:fs");
    const { finishVerifyRun, recordFreshDefaultResult, runFreshDefaultAgent } = await import("./dev-verify.mjs");
    const { runProfile } = await import("./dev-profiles.mjs");
    const { startDesktopRun } = await import("./dev-verify-desktop.mjs");
    const { basename, resolve } = await import("node:path");
    const realHome = tempHome();
    const projectRoot = resolve(".");
    const profile = runProfile(realHome, projectRoot);
    const reportPath = join(realHome, "final-report.json");
    const result = { result: "proven", evidence: { fixture_requests: 1 } };
    const report = { run: { result: "proven", scenario_results: { "codex-model": result } }, gateway: {}, cleanup: {} };
    const released = [];
    let cRoot;
    const desktopFor = (label) => ({
      origin: "http://127.0.0.1",
      run: { async stop() {
        released.push(`${label}:stop`);
        if (phase === label) throw new Error("fixture_stop_unconfirmed");
      } },
      async closeVite() { released.push(`${label}:vite`); },
    });
    // 真实本地 listener，独立验证即使桌面失败 fixture 也收尾。
    const server = createServer((_req, res) => res.end());
    server.listen(0, "127.0.0.1");
    await once(server, "listening");
    const fixture = {
      port: server.address().port,
      async close() {
        released.push("fixture");
        await new Promise((resolve, reject) => server.close((e) => e ? reject(e) : resolve()));
      },
    };
    try {
      mkdirSync(profile.root, { recursive: true });
      writeFileSync(join(profile.root, "main-measurement"), "measured");
      const freshId = "fresh-default-codex";
      const fresh = await runFreshDefaultAgent({
        realHome, projectRoot, fixture, fixtureApiKey: "synthetic", installRoots: [], keep,
        agentId: "codex", scenarioId: freshId,
        startDesktop: async (cProfile) => {
          cRoot = cProfile.root;
          writeFileSync(join(cRoot, "fresh-measurement"), "measured");
          if (phase === "startup") return startDesktopRun(cProfile, {
            runChildImpl: async () => { throw new Error("fixture_group_cleanup_unconfirmed"); },
            waitForWebDriverImpl: () => new Promise(() => {}),
          });
          return desktopFor("fresh");
        },
        waitRunning: async () => "running",
        runScenario: async () => ({ evidence: { ok: true, defaultNativeState: "idle", version: "0.172.0" } }),
      });
      recordFreshDefaultResult("codex-model", freshId, fresh, report.run.scenario_results, report);
      const exit = await finishVerifyRun({ profile, desktop: desktopFor("main"), fixture, keep, reportPath, report, exitCode: 0 });
      const saved = JSON.parse(readFileSync(reportPath, "utf8"));
      const confirmed = phase === "confirmed";
      assert.equal(exit, confirmed ? 0 : 1);
      assert.equal(saved.run.result, confirmed ? "proven" : "not_proven");
      assert.deepEqual(saved.run.scenario_results["codex-model"].evidence, { fixture_requests: 1 });
      assert.equal(saved.cleanup.listeners_released, true);
      assert.equal(saved.cleanup.fixture_closed, true);
      const mainRetained = phase === "main" || keep;
      const freshRetained = phase === "startup" || phase === "fresh" || keep;
      assert.equal(existsSync(profile.root), mainRetained);
      assert.equal(existsSync(cRoot), freshRetained);
      if (mainRetained) assert.equal(readFileSync(join(profile.root, "main-measurement"), "utf8"), "measured");
      if (freshRetained) assert.equal(readFileSync(join(cRoot, "fresh-measurement"), "utf8"), "measured");
      assert.deepEqual(released, [
        ...(phase === "startup" ? [] : ["fresh:stop", "fresh:vite"]), "main:stop", "main:vite", "fixture",
      ]);
      assert.equal(saved.cleanup.main_cleanup_error ?? null, phase === "main" ? "stop_failed" : null);
      assert.equal(saved.cleanup.fresh_defaults[freshId].run_id, basename(cRoot));
      assert.equal(saved.cleanup.fresh_defaults[freshId].error,
        phase === "startup" ? "startup_cleanup_failed" : phase === "fresh" ? "stop_failed" : null);
      assert.equal(saved.cleanup.run_root_retained, phase === "main" ? "cleanup_unconfirmed" : keep ? "keep" : null);
      assert.equal(saved.cleanup.fresh_defaults[freshId].run_root_retained,
        freshRetained && !keep ? "cleanup_unconfirmed" : keep ? "keep" : null);
      if (phase === "fresh") assert.equal(fresh.default_native_state, "idle");
    } finally {
      if (server.listening) server.close();
      rmSync(realHome, { recursive: true, force: true });
    }
  });
}
