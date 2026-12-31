// Task 5: parseVerifyEvents 契约测试 —— 只认逐字 `^\[kaya-verify\] event=[a-z_]+$`
// 行;带任何附加正文的 [kaya-verify] 行进 rejected,不静默丢弃。窗口隔离由
// supervisor 按 offset 切片保证(窗口外历史行不进 window 文本,天然不计)。
import { test } from "node:test";
import assert from "node:assert/strict";
import { parseVerifyEvents, scenarioFailure, scenarioCallsite, publishGatewayPort, overallRunResult } from "./dev-verify.mjs";

test("scenarioCallsite retains source coordinates but never error text", () => {
  const error = new Error("sensitive selector and typed value");
  error.stack = "sensitive selector and typed value\n    at prepare (/tmp/tests/live/scenarios/kimi.mjs:157:25)\n    at run (/tmp/scripts/dev-verify.mjs:360:9)";
  assert.equal(scenarioCallsite(error), "tests/live/scenarios/kimi.mjs:157:25");
});

test("overallRunResult includes explicitly requested setup scenarios", () => {
  assert.equal(overallRunResult({
    scenarios: ["kimi-instances"],
    scenarioResults: { "kimi-instances": { result: "not_proven" } },
    gatewayResult: "not_run",
  }), "not_proven");
  assert.equal(overallRunResult({
    scenarios: ["kimi-instances"],
    scenarioResults: { "kimi-instances": { result: "proven" } },
    gatewayResult: "not_run",
  }), "proven");
});

test("publishGatewayPort 只更新显式 profile 的实际网关端口，保留其它运行事实", async () => {
  const { mkdtempSync } = await import("node:fs");
  const { tmpdir } = await import("node:os");
  const { join } = await import("node:path");
  const { runProfile, writeRuntimeManifest, readRuntimeManifest } = await import("./dev-profiles.mjs");
  const profile = runProfile(mkdtempSync(join(tmpdir(), "kaya-port-")), process.cwd());
  writeRuntimeManifest(profile, { ports: { fixture: 4321, gateway: 0 }, scenarios: ["gateway"] });
  await publishGatewayPort(profile, 45678);
  const manifest = readRuntimeManifest(profile.env.KAYA_VERIFY_MANIFEST);
  assert.equal(manifest.ports.gateway, 45678);
  assert.equal(manifest.ports.fixture, 4321);
  assert.deepEqual(manifest.scenarios, ["gateway"]);
  await assert.rejects(publishGatewayPort(profile, null), /verify_gateway_port_invalid/);
});

test("scenarioFailure 保留固定 W3C 错误名，不回显上游正文", () => {
  const error = new Error('no such element: selector must not reach report sk-secret');
  error.name = "no such element";
  assert.equal(scenarioFailure(error), "no_such_element");
  assert.equal(scenarioFailure(new Error("element click intercepted: private response")), "element_click_intercepted");
  assert.equal(scenarioFailure(new Error("unknown private response")), "scenario_error");
  assert.equal(scenarioFailure(new Error("read_only_failed")), "read_only_failed");
});

test("parseVerifyEvents:重复行计数、窗口隔离历史行、其他事件分开计数", () => {
  const window = [
    "[kaya-verify] event=runtime_open_sequence",
    "普通 stderr 噪音",
    "[kaya-verify] event=runtime_open_sequence",
    "[kaya-verify] event=picker_open_registered",
  ].join("\n");
  const { counts, rejected } = parseVerifyEvents(window);
  assert.equal(counts.get("runtime_open_sequence"), 2);
  assert.equal(counts.get("picker_open_registered"), 1);
  assert.deepEqual(rejected, []);
  // 场景窗口外的历史行不进入 window 文本,天然不计(由 supervisor 按 offset 切片保证)
});

test("parseVerifyEvents:带附加正文的 [kaya-verify] 行拒绝,不静默丢弃", () => {
  const { counts, rejected } = parseVerifyEvents(
    "[kaya-verify] event=runtime_open_sequence pane=p1\n[kaya-verify] event=field_submit /model\n[kaya-verify] something else",
  );
  assert.equal(counts.get("runtime_open_sequence"), undefined);
  assert.equal(rejected.length, 3, "任何非精确形态的行都必须进 rejected 而不是被静默忽略");
});

test("ensureRunWorkspaceTrust:kimi 2.5.2 实测命名 wd_<basename>_<sha256(realpath)[:12]>", async () => {
  const { ensureRunWorkspaceTrust } = await import("./dev-verify.mjs");
  const { mkdtempSync, mkdirSync, readFileSync, realpathSync } = await import("node:fs");
  const { tmpdir } = await import("node:os");
  const { join, basename } = await import("node:path");
  const { createHash } = await import("node:crypto");
  const home = mkdtempSync(join(tmpdir(), "kaya-trust-"));
  const profile = { home };
  ensureRunWorkspaceTrust(profile);
  const rp = realpathSync(home);
  const name = `wd_${basename(rp)}_${createHash("sha256").update(rp).digest("hex").slice(0, 12)}`;
  const parsed = JSON.parse(readFileSync(join(home, ".kimi-code", "workspace-trust", name), "utf8"));
  assert.equal(parsed.root, rp);
  assert.equal(typeof parsed.trustedAt, "number");
  const defaultCwd = `${rp}/.kaya`;
  const defaultName = `wd_.kaya_${createHash("sha256").update(defaultCwd).digest("hex").slice(0, 12)}`;
  const defaultTrust = JSON.parse(readFileSync(join(home, ".kimi-code", "workspace-trust", defaultName), "utf8"));
  assert.equal(defaultTrust.root, defaultCwd);
});


test("runtime_open_sequence 从隔离 app_log 按场景取证", async () => {
  const { collectRuntimeOpenEvents } = await import("./dev-verify.mjs");
  const { mkdtempSync, mkdirSync, writeFileSync, appendFileSync } = await import("node:fs");
  const { tmpdir } = await import("node:os");
  const { join } = await import("node:path");
  const home = mkdtempSync(join(tmpdir(), "kaya-runtime-events-"));
  mkdirSync(join(home, ".kaya", "logs"), { recursive: true });
  const log = join(home, ".kaya", "logs", "app-2026-11-10.jsonl");
  writeFileSync(log, `${JSON.stringify({
    ts: "2026-11-10T12:00:00+08:00", tag: "agent_runtime", level: "info",
    payload: { event: "runtime_open_sequence", verify: { run_id: "abc123def456", scenario_id: "kimi-model", revision: 4, action_seq: 41 } },
  })}\n`);
  const args = { home, evidenceRoot: join(home, "evidence"), reportRoot: join(home, "reports"), runId: "abc123def456" };
  const found = await collectRuntimeOpenEvents({ ...args, scenarioId: "kimi-model" });
  assert.equal(found.counts.get("runtime_open_sequence"), 1);
  assert.deepEqual(found.rejected, []);
  const other = await collectRuntimeOpenEvents({ ...args, scenarioId: "kimi-thinking" });
  assert.equal(other.counts.get("runtime_open_sequence"), undefined);
  appendFileSync(log, "not-json\n");
  const degraded = await collectRuntimeOpenEvents({ ...args, scenarioId: "kimi-model" });
  assert.ok(degraded.rejected.length > 0);
});

test("option_not_found 不得直接当 unsupported:只有数据层证明在闭集外才允许", async () => {
  // 回归(独立审查 I2):Kimi model 的目标是 **live credential-ready** 的
  // 目录行 —— 生产弹窗没提供它就是生产缺陷,不能按 unsupported 交付。
  // 只有数据层**明确证明**目标在闭集外,才允许 unsupported。
  const { kimiFieldResult } = await import("./dev-verify.mjs");
  const input = {
    diffCount: 0,
    violations: [],
    verifyEvents: { counts: new Map([["runtime_open_sequence", 1]]), rejected: [] },
    freshDefault: { default_native_state: "default" },
  };
  const failed = (failure) => kimiFieldResult("kimi-model", { ok: false, failure }, input);
  // 数据层明确证明在闭集外 → unsupported。
  assert.equal(failed("verify_target_not_in_closed_set").result, "unsupported");
  // 生产弹窗没提供 credential-ready 目标 → not_proven(生产缺陷)。
  assert.equal(failed("verify_model_option_missing").result, "not_proven");
  // 旧的直接映射必须去掉:option_not_found 现在是生产缺陷信号。
  assert.equal(failed("option_not_found").result, "not_proven");
  // 数据层**读取失败**同样不是 unsupported(独立审查 N1):读失败是现场不可读。
  assert.equal(failed("read_only_failed").result, "not_proven");
});

test("配置边界:全局默认文件必须进 verdict;codex 噪声只豁免已证明的精确形态", async () => {
  // 回归(独立审查 I7):
  // - `.kaya/` 整体豁免会漏掉字段操作对**模型库**(全局默认)的写;
  // - `.codex/tmp/` 整体豁免没有生产者证据。
  const { isOperatorOwnedPath } = await import("./dev-verify.mjs");
  // 全局默认文件:字段操作写了就是越界写 → 必须进 verdict。
  assert.equal(isOperatorOwnedPath(".kaya/model-library.json"), false);
  assert.equal(isOperatorOwnedPath(".kaya/model-library.json.bak"), false);
  // 应用自己的运行态(审计/日志/协调库/控制面 sidecar):操作者侧。
  assert.equal(isOperatorOwnedPath(".kaya/audit/x/events.jsonl"), true);
  assert.equal(isOperatorOwnedPath(".kaya/logs/app-2026-11-10.jsonl"), true);
  // codex CLI 的 arg0 shim:生产者已证明(`codex --version` 在 CODEX_HOME 下
  // 建 tmp/arg0-macos/codex-arg0XXXX/{.lock,applypatch,apply_patch})——
  // 只豁免这个**精确形态**。
  assert.equal(isOperatorOwnedPath(".codex/tmp/arg0-macos/codex-arg0AbC/.lock"), true);
  assert.equal(isOperatorOwnedPath(".codex/tmp/arg0-macos/codex-arg0AbC/apply_patch"), true);
  // 同目录的其它形态、以及 codex 自己的配置,一律不豁免。
  assert.equal(isOperatorOwnedPath(".codex/tmp/other/x"), false);
  assert.equal(isOperatorOwnedPath(".codex/tmp/arg0-macos/other/x"), false);
  assert.equal(isOperatorOwnedPath(".codex/config.toml"), false);
  assert.equal(isOperatorOwnedPath(".kimi-code/config.toml"), false);
});

test("清理路径不得因 late scope 抛异常把整轮结果顶掉", async () => {
  // 回归(独立审查 I6):scope 转发器在「还有未 flush 的 scope」时 detach 会抛;
  // 清理路径直接调它 → 异常从 finally 逃出去 → 整轮已经收集的字段结果
  // 全部丢失。清理失败必须记成固定短码,由报告的清理段承载。
  const { detachSessionSafely } = await import("./dev-verify.mjs");
  const throwing = { detachSession() { throw new Error("verify_scope_rejected: detach_with_unflushed_scope"); } };
  const note = detachSessionSafely(throwing);
  assert.equal(note, "scope_detach_failed");
  // 正常路径不产生噪音。
  let detached = false;
  assert.equal(detachSessionSafely({ detachSession() { detached = true; } }), null);
  assert.equal(detached, true);
});

test("验收场景契约测试必须在 npm test 的门禁里(不能只靠手工跑)", async () => {
  // 回归:tests/live/scenarios/*.test.mjs 既被 Vitest 排除,又不在
  // `node --test scripts/*.test.mjs` 里 —— CI 完全没有门禁,坏掉的场景
  // 契约要等手工跑才发现。
  const { readFileSync } = await import("node:fs");
  const pkg = JSON.parse(readFileSync(new URL("../package.json", import.meta.url), "utf8"));
  assert.match(
    pkg.scripts["test:unlocked"],
    /tests\/live\/scenarios\/\*\.test\.mjs/,
    "验收场景契约测试必须进 npm test 门禁",
  );
});

test("kimiFieldResult requires the exact native outcome, not only a status string", async () => {
  const { kimiFieldResult } = await import("./dev-verify.mjs");
  const evidence = {
    applied: true,
    secondInstanceBefore: "default",
    secondInstanceAfter: "default",
    targetPane: "pane-a",
    targetValue: "kaya/live-b",
  };
  const input = {
    diffCount: 0,
    violations: [],
    verifyEvents: { counts: new Map([["runtime_open_sequence", 1]]), rejected: [] },
    freshDefault: { default_native_state: "default" },
  };
  const withoutNative = kimiFieldResult("kimi-model", evidence, input);
  assert.equal(withoutNative.result, "not_proven");
  assert.equal(withoutNative.applied, null);
  const proven = kimiFieldResult("kimi-model", evidence, {
    ...input,
    nativeOutcome: { field: "model", target: "kaya/live-b", result: "applied", pane_id: "pane-a" },
  });
  assert.equal(proven.result, "proven");
  assert.equal(proven.applied, true);
});

test("其它场景的 runtime 证据不算 unscoped,不得拉低本场景判定", async () => {
  // 回归:取证读的是整份 app_log。往返场景取证时,前向场景的
  // runtime_apply_field 仍在同一份日志里 —— 它属于别的 scenario_id,
  // 不是「无归属」,不得进 rejected(否则 open_sequence 判定永远为假)。
  const { collectRuntimeOpenEvents } = await import("./dev-verify.mjs");
  const { mkdtempSync, mkdirSync, writeFileSync } = await import("node:fs");
  const { tmpdir } = await import("node:os");
  const { join } = await import("node:path");
  const home = mkdtempSync(join(tmpdir(), "kaya-foreign-events-"));
  mkdirSync(join(home, ".kaya", "logs"), { recursive: true });
  const log = join(home, ".kaya", "logs", "app-2026-11-10.jsonl");
  const line = (scenarioId, field, target) => JSON.stringify({
    ts: "2026-11-10T12:00:00+08:00", tag: "agent_runtime_config", level: "info",
    payload: {
      event: "runtime_apply_field", tab_id: "pane-a", agent_id: "kimi-code",
      field, target, result: "applied",
      verify: { run_id: "abc123def456", scenario_id: scenarioId, revision: 1, action_seq: 41 },
    },
  });
  writeFileSync(log, [
    line("kimi-model", "model", "kaya/live-b"),
    line("kimi-model-return", "model", "kaya/live-a"),
  ].join("\n") + "\n");
  const args = { home, evidenceRoot: join(home, "evidence"), reportRoot: join(home, "reports"), runId: "abc123def456" };
  const found = await collectRuntimeOpenEvents({ ...args, scenarioId: "kimi-model-return" });
  assert.deepEqual(found.rejected, [], "别的场景的证据不是无归属");
  // Task 6P:取证改为按 scenario scope 行级过滤 —— 其它场景的 runtime 行
  // 在服务端被过滤,不再进入客户端计数(归属在过滤层完成);语义不变:
  // 不进 rejected、不拉低本场景判定。
  assert.equal(found.foreign, 0);
  assert.deepEqual(found.fieldOutcomes, [
    { field: "model", target: "kaya/live-a", result: "applied", pane_id: "pane-a" },
  ]);
});

test("6P runtime 取证按场景过滤:全矩阵大日志(超 32 页)尾部的场景事件预算内可取", async () => {
  // 回归(controller run c470966f96e8):--all-agents 同 run 的 app_log
  // 6602 行 > 32 页 × 200 行取证预算,尾部的 opencode runtime 事件扫不到
  // → open_sequence=0 / fieldOutcomes 缺失 / rejected 进
  // pagination_budget_exceeded → 字段永远 not_proven。按场景过滤后单页
  // 即达 EOF,预算不变、判定语义不变。
  const { collectRuntimeOpenEvents } = await import("./dev-verify.mjs");
  const { mkdtempSync, mkdirSync, writeFileSync } = await import("node:fs");
  const { tmpdir } = await import("node:os");
  const { join } = await import("node:path");
  const home = mkdtempSync(join(tmpdir(), "kaya-big-log-"));
  mkdirSync(join(home, ".kaya", "logs"), { recursive: true });
  const noise = JSON.stringify({ ts: "2026-11-12T10:00:00+08:00", tag: "pty", level: "info", payload: {} });
  const tail = [
    JSON.stringify({
      ts: "2026-11-12T11:00:00+08:00", tag: "agent_runtime", level: "info",
      payload: { event: "runtime_open_sequence", verify: { run_id: "abc123def456", scenario_id: "opencode-permission", revision: 30, action_seq: 6901 } },
    }),
    JSON.stringify({
      ts: "2026-11-12T11:00:01+08:00", tag: "agent_runtime_config", level: "info",
      payload: {
        event: "runtime_apply_field", tab_id: "pane-z", agent_id: "opencode",
        field: "permission", target: "plan", result: "applied",
        verify: { run_id: "abc123def456", scenario_id: "opencode-permission", revision: 30, action_seq: 6902 },
      },
    }),
  ];
  // 7000 行:场景事件落在 6400 行预算之后(与真实 run 同形)。
  writeFileSync(
    join(home, ".kaya", "logs", "app-2026-11-12.jsonl"),
    Array.from({ length: 6998 }, () => noise).concat(tail).join("\n") + "\n",
  );
  const args = { home, evidenceRoot: join(home, "evidence"), reportRoot: join(home, "reports"), runId: "abc123def456" };
  const found = await collectRuntimeOpenEvents({ ...args, scenarioId: "opencode-permission" });
  assert.equal(found.counts.get("runtime_open_sequence"), 1);
  assert.deepEqual(found.fieldOutcomes, [
    { field: "permission", target: "plan", result: "applied", pane_id: "pane-z" },
  ]);
  assert.deepEqual(found.rejected, [], "按场景过滤后预算内可达 EOF,不得再进 pagination_budget_exceeded");
});

test("fresh-default(C)实例必须拿到 fixture 端口,否则沙箱闸拒绝建 PTY", async () => {
  // 回归(2026-11-10 桌面验收真实失败):C 实例的 profile 是另建的,没带
  // KAYA_VERIFY_FIXTURE_PORT → 沙箱闸取不到「网关端口 + fixture 端口」→
  // current_runtime_ports 返回 None → sandbox_unavailable:
  // gateway_not_ready → C 实例零 PTY,fresh-default 只能超时。
  const { freshDefaultProfile } = await import("./dev-verify.mjs");
  const { mkdtempSync } = await import("node:fs");
  const { tmpdir } = await import("node:os");
  const { join } = await import("node:path");
  const home = mkdtempSync(join(tmpdir(), "kaya-c-profile-"));
  const profile = freshDefaultProfile(home, process.cwd(), 4321);
  assert.equal(profile.env.KAYA_VERIFY_FIXTURE_PORT, "4321");
  assert.equal(profile.env.KAYA_VERIFY_MANIFEST.startsWith(profile.root), true);
});

test("往返场景与前向同字段,报告键分开:前向证据不被往返覆盖", async () => {  const { kimiFieldResult, kimiReportKey } = await import("./dev-verify.mjs");
  assert.equal(kimiReportKey("kimi-model"), "model");
  assert.equal(kimiReportKey("kimi-model-return"), "model-return");
  const evidence = {
    applied: true,
    secondInstanceBefore: "default",
    secondInstanceAfter: "default",
    targetPane: "pane-a",
    targetValue: "kaya/live-a",
  };
  const input = {
    diffCount: 0,
    violations: [],
    verifyEvents: { counts: new Map([["runtime_open_sequence", 1]]), rejected: [] },
    freshDefault: { default_native_state: "default" },
  };
  const proven = kimiFieldResult("kimi-model-return", evidence, {
    ...input,
    nativeOutcome: { field: "model", target: "kaya/live-a", result: "applied", pane_id: "pane-a" },
  });
  assert.equal(proven.result, "proven");
  assert.equal(proven.applied, true);
});
