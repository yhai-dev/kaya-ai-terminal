// Task 6H: codex model 字段场景的 Node 契约测试 + 页面 scenario 源文本
// tripwire(Node-only 边界锁死)。真实链路见 npm run dev:verify。
// Task 6I: 追加 thinking / permission 的场景闭集与基线口径契约。
import { test } from "node:test";
import assert from "node:assert/strict";
import { mkdtempSync, mkdirSync, writeFileSync, readFileSync, existsSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import {
  CODEX_THINKING_DEFAULT,
  codexIdleRequiresModel,
  codexThinkingDefaultPlan,
  normalizeModelValue,
  probeCodexNativeFields,
  probeErrorCode,
  PROBE_ERROR_CODES,
  isStatusPlaceholder,
  resolveCodexBaseline,
  resolveCodexFieldTarget,
  wrapProbeFailure,
  corroboratingProbeError,
} from "./codex.mjs";
import { SCENARIOS } from "./registry.mjs";
import { CONFIG_ALLOWLISTS, allowlistViolations, codexDefaultWrites } from "./evidence.mjs";
import { scenarioBoundaryViolations } from "./boundary.mjs";

// —— 页面场景的纯函数:模型值归一 ——
//
// codex 在网关形态下的状态值有两种形态:未核验时 watcher 的绑定兜底给
// **模型 id**(live-a),核验通过后给**网关别名**(kaya/<slug>)。两种形态
// 都必须被认成「当前就是 live-a」—— 否则「已经是目标模型」会被误判成
// 「变了」(白写一次),或反过来把无变化提交当成真变更。
test("模型值归一:别名与模型 id 都认成同一个模型的别名", () => {
  const rows = [
    { model_id: "live-a", alias: "kaya/live-a" },
    { model_id: "live-b", alias: "kaya/live-b" },
  ];
  assert.equal(normalizeModelValue("kaya/live-a", rows), "kaya/live-a");
  assert.equal(normalizeModelValue("live-a", rows), "kaya/live-a");
  assert.equal(normalizeModelValue("live-b", rows), "kaya/live-b");
  // 读不到 / 不认识的值 → null(不猜)。
  assert.equal(normalizeModelValue(null, rows), null);
  assert.equal(normalizeModelValue("", rows), null);
  assert.equal(normalizeModelValue("some-other-model", rows), null);
});

// —— 场景闭集 ——
test("codex 的 model 双向场景与 setup 相在场景闭集里", () => {
  for (const id of ["codex-instances", "codex-model", "codex-model-return", "fresh-default-codex"]) {
    assert.ok(SCENARIOS.has(id), `${id} 必须在场景闭集里`);
  }
});

// —— 配置边界:codex 的运行态白名单(收窄后)——
//
// Task 6H:`.codex/tmp/` 的宽豁免收窄到**已证明的生产者** —— codex CLI 的
// arg0 shim。其它 tmp 内容(以及没有已证明生产者的 `.codex/.tmp/`)不得
// 豁免;`config.toml` 永远不是运行态。
test("codex 白名单:只豁免 arg0 shim,其它 tmp 内容与 config.toml 都是违规", () => {
  const list = CONFIG_ALLOWLISTS.codex;
  assert.ok(list.includes(".codex/tmp/arg0-macos/codex-arg0"), "arg0 shim 必须在白名单里");
  assert.ok(!list.includes(".codex/tmp/"), "`.codex/tmp/` 宽豁免必须收窄");
  assert.ok(!list.includes(".codex/.tmp/"), "没有已证明生产者的 tmp 目录不得豁免");
  assert.ok(!list.includes(".codex/config.toml"), "config.toml 不是运行态");
  // 允许的:arg0 shim 形态。
  assert.deepEqual(
    allowlistViolations("codex", [{ path: ".codex/tmp/arg0-macos/codex-arg0abc/.lock" }]),
    [],
  );
  // 不允许的:其它 tmp 内容、config.toml、模型目录、agent profile。
  assert.deepEqual(
    allowlistViolations("codex", [
      { path: ".codex/tmp/other/whatever" },
      { path: ".codex/tmp/arg0-macos/other-thing" },
      { path: ".codex/config.toml" },
      { path: ".codex/kaya.config.toml" },
      { path: ".codex/kaya-model-catalog.json" },
    ]),
    [
      ".codex/tmp/other/whatever",
      ".codex/tmp/arg0-macos/other-thing",
      ".codex/config.toml",
      ".codex/kaya.config.toml",
      ".codex/kaya-model-catalog.json",
    ],
  );
});

// —— 全局默认模型 / 权限写入 ——
test("全局默认模型 / 权限写入进违规;模型目录生成物不算", async () => {
  const home = mkdtempSync(join(tmpdir(), "kaya-codex-default-write-"));
  mkdirSync(join(home, ".codex"), { recursive: true });
  writeFileSync(join(home, ".codex", "kaya.config.toml"), 'model = "kaya/live-a"\n');
  writeFileSync(join(home, ".codex", "config.toml"), 'approval_policy = "never"\n');
  writeFileSync(join(home, ".codex", "kaya-model-catalog.json"), '{"models":[{"slug":"kaya/live-a"}]}\n');
  writeFileSync(join(home, ".codex", "notes.txt"), "model = whatever\n");
  const hits = await codexDefaultWrites(home, [
    ".codex/kaya.config.toml",
    ".codex/config.toml",
    ".codex/kaya-model-catalog.json",
    ".codex/notes.txt",
  ]);
  assert.deepEqual(hits, [".codex/kaya.config.toml", ".codex/config.toml"]);
  // 未变化的文件不在清单里 → 不判定(读不到 / 没变都不算写入)。
  assert.deepEqual(await codexDefaultWrites(home, []), []);
});

// —— 页面 scenario 的架构边界(tripwire)——
//
// 共享件 runtime-field.mjs 与 codex.mjs 都不得读运行 HOME、不做 Node-only
// 证据裁决、不起子进程。
test("共享件与 codex 场景不读运行 HOME、不做 Node-only 证据裁决、不起子进程", () => {
  for (const name of ["runtime-field.mjs", "codex.mjs"]) {
    const url = new URL(`./${name}`, import.meta.url);
    if (!existsSync(url)) continue;
    const src = readFileSync(url, "utf8");
    for (const token of scenarioBoundaryViolations(src)) {
      assert.ok(false, `${name} must not contain boundary-violating token ${token}`);
    }
  }
});

// —— Task 6I:thinking / permission 的场景闭集 ——
//
// codex 的 thinking / permission 是**当前会话直参**,生产核验走新鲜
// `/status`;场景闭集与依赖语义与 model 字段同款(返回依赖自己的前向)。
test("codex 的 thinking / permission 双向场景在场景闭集里", () => {
  for (const id of [
    "codex-thinking", "codex-thinking-return",
    "codex-permission", "codex-permission-return",
  ]) {
    assert.ok(SCENARIOS.has(id), `${id} 必须在场景闭集里`);
  }
});

// —— 基线口径:只有当轮证据,没有历史默认档 ——
//
// codex 的思考 / 权限**不上状态栏**(watcher 的 codex status_patterns 只
// 解析 model)→ 生产投影上读不到会话里的当前值。基线只有两个当轮来源:
// 生产投影实测值、当轮只读原生探测(新鲜 `/status`)。历史默认
// (medium / auto)**不是当轮证据**,绝不冒充基线 —— 本测试同时是
// tripwire:codex.mjs 不得再出现 native_default 兜底。
test("基线口径:没有历史默认兜底(源码 tripwire)", () => {
  const src = readFileSync(new URL("./codex.mjs", import.meta.url), "utf8");
  assert.ok(!src.includes("CODEX_NATIVE_DEFAULT"), "codex.mjs 不得再有 CODEX_NATIVE_DEFAULT");
  assert.ok(!src.includes("native_default"), "codex.mjs 不得再有 native_default 基线档");
});

// —— 基线与目标的解析(纯函数)——
//
// 候选集合 = 生产弹窗的下拉候选(数据层闭集 ∩ 当前模型有效集合)。
test("目标解析:基线不在候选集合里 → 读到但不可往返(零提交)", () => {
  assert.throws(
    () => resolveCodexFieldTarget({
      requested: "xhigh",
      baseline: "medium",
      options: ["low", "high", "xhigh"],
    }),
    /verify_baseline_not_returnable/,
  );
  // 探测返回的 "unknown"(读到真实值但不在闭集)同样不可作为往返锚点。
  assert.throws(
    () => resolveCodexFieldTarget({
      requested: "auto",
      baseline: "unknown",
      options: ["auto", "read only"],
    }),
    /verify_baseline_not_returnable/,
  );
});

test("目标解析:目标不在候选集合里 → 数据层证明不在闭集(零写入)", () => {
  assert.throws(
    () => resolveCodexFieldTarget({
      requested: "ultra",
      baseline: "medium",
      options: ["low", "medium", "high", "xhigh"],
    }),
    /verify_target_not_in_closed_set/,
  );
});

test("目标解析:候选集合读不出来 → 读失败(不是闭集判定)", () => {
  assert.throws(
    () => resolveCodexFieldTarget({
      requested: "xhigh",
      baseline: "medium",
      options: [],
    }),
    /read_only_failed/,
  );
});

test("目标解析:前向允许在「目标 == 基线」时换一个候选;返回场景不替换", () => {
  const forward = resolveCodexFieldTarget({
    requested: "medium",
    baseline: "medium",
    options: ["low", "medium", "high", "xhigh"],
  });
  assert.equal(forward.target, "low");
  assert.equal(forward.baseline, "medium");
  assert.throws(
    () => resolveCodexFieldTarget({
      requested: "medium",
      baseline: "medium",
      options: ["low", "medium", "high", "xhigh"],
      allowSubstitute: false,
    }),
    /verify_no_change_target/,
  );
});

test("目标解析:目标 ≠ 基线时原样取目标(不替换)", () => {
  const plan = resolveCodexFieldTarget({
    requested: "xhigh",
    baseline: "medium",
    options: ["low", "medium", "high", "xhigh"],
  });
  assert.equal(plan.target, "xhigh");
  assert.equal(plan.baseline, "medium");
  // Permission 的闭集同理(auto ⇔ read only)。
  const permission = resolveCodexFieldTarget({
    requested: "read only",
    baseline: "auto",
    options: ["auto", "read only"],
  });
  assert.equal(permission.target, "read only");
  assert.equal(permission.baseline, "auto");
});

// —— 基线解析(纯函数)——
//
// codex 的思考 / 权限不上状态栏 → 投影常常读不到会话里的当前值;基线按
// 证据强度取:生产投影实测值 → 当轮只读原生探测值。两个都拿不到才叫
// 不可知(不猜;**没有历史默认档**)。
test("基线解析:生产投影实测值优先", () => {
  const plan = resolveCodexBaseline({
    observed: "xhigh",
    probed: "high",
  });
  assert.equal(plan.baseline, "xhigh");
  assert.equal(plan.baselineSource, "projection");
});

test("基线解析:投影读不到时用当轮只读原生探测值", () => {
  const plan = resolveCodexBaseline({
    observed: null,
    probed: "xhigh",
  });
  assert.equal(plan.baseline, "xhigh");
  assert.equal(plan.baselineSource, "native_probe");
});

test("基线解析:两个都拿不到 → 基线不可知(不猜,没有历史默认档)", () => {
  assert.throws(() => resolveCodexBaseline({ observed: null, probed: null }), /verify_baseline_unknown/);
  assert.throws(() => resolveCodexBaseline({}), /verify_baseline_unknown/);
});

// 2026-11-14 #185:非空**占位**投影值(如 `-`)不是当轮证据,但旧实现只
// 判「非空字符串」—— 占位值会挡住只读原生探测的 fallback,把一个可恢复
// 的读失败变成 verify_baseline_not_returnable。占位按「没读到」处理;
// 仍然没有任何基线时照旧 not_proven,绝不把占位当值。
test("基线解析:非空占位投影值(如 '-')不挡原生探测 fallback", () => {
  for (const placeholder of ["-", "–", "—", "n/a", "N/A", " - ", "  "]) {
    assert.equal(isStatusPlaceholder(placeholder), true, `${placeholder} 是占位`);
    const plan = resolveCodexBaseline({ observed: placeholder, probed: "xhigh" });
    assert.equal(plan.baseline, "xhigh", `${placeholder} 不得挡住 native_probe`);
    assert.equal(plan.baselineSource, "native_probe");
    // 探测也拿不到 → 仍然 not_proven(占位本身不是基线)。
    assert.throws(
      () => resolveCodexBaseline({ observed: placeholder, probed: null }),
      /verify_baseline_unknown/,
    );
  }
  // 真实值不受影响(占位白名单不得吞掉合法闭集值)。
  for (const real of ["medium", "xhigh", "auto", "read only", "unknown"]) {
    assert.equal(isStatusPlaceholder(real), false, `${real} 不是占位`);
  }
});

// —— 探测失败的可观测性(fix round 1):固定错误码不得被吞 ——
//
// controller run 08f237729e72 的教训:probeCodexBaseline 的 catch 把桥返回的
// 固定错误码吞成 verify_baseline_unknown,报告无法分辨 read_only_failed /
// verify_failed / identity / idle。契约:固定码经 probeError 原样带出;
// 自由文本绝不外泄(一律归 read_only_failed)。
test("探测失败:固定错误码原样带出,自由文本不外泄", () => {
  // 固定码(闭集)原样保留。
  for (const code of [
    "agent_runtime_verify_failed",
    "agent_runtime_unsupported",
    "agent_runtime_invalid_value",
    "agent_runtime_instance_changed",
    "agent_runtime_not_idle",
    "agent_runtime_waiting",
    "agent_runtime_busy",
    "read_only_failed",
    "read_only_rejected",
  ]) {
    assert.equal(probeErrorCode(new Error(code)), code, `${code} 必须原样带出`);
  }
  // 自由文本 / 非 Error / 空 → 一律归 read_only_failed,不外泄。
  assert.equal(probeErrorCode(new Error("some terminal text with /status")), "read_only_failed");
  assert.equal(probeErrorCode(new Error("Model: isolated mock (live-a)")), "read_only_failed");
  assert.equal(probeErrorCode("agent_runtime_verify_failed"), "read_only_failed");
  assert.equal(probeErrorCode(null), "read_only_failed");
  assert.equal(probeErrorCode(undefined), "read_only_failed");
});

test("探测失败:wrapProbeFailure 挂固定码,场景失败码不变", () => {
  const wrapped = wrapProbeFailure(new Error("agent_runtime_verify_failed"));
  assert.equal(wrapped.message, "verify_baseline_unknown");
  assert.equal(wrapped.probeError, "agent_runtime_verify_failed");
  const free = wrapProbeFailure(new Error("terminal text"));
  assert.equal(free.probeError, "read_only_failed");
});

test("返回模式佐证:corroboratingProbeError 优先 probeError,不丢真实固定码", () => {
  // wrapProbeFailure 挂上的 probeError 优先(真实固定码)。
  const wrapped = wrapProbeFailure(new Error("agent_runtime_verify_failed"));
  assert.equal(corroboratingProbeError(wrapped), "agent_runtime_verify_failed");
  // probeError 分支也过闭集:闭集外的 probeError 不得直接采用(fix round 3)。
  const badProbe = new Error("verify_baseline_unknown");
  badProbe.probeError = "not_a_fixed_code";
  assert.equal(corroboratingProbeError(badProbe), "verify_baseline_unknown");
  // 没有 probeError 时取场景自报固定 message(throw 点全是固定码)。
  assert.equal(
    corroboratingProbeError(new Error("verify_baseline_not_returnable")),
    "verify_baseline_not_returnable",
  );
  // 非 Error / 空 message → 归 read_only_failed。
  assert.equal(corroboratingProbeError(null), "read_only_failed");
  assert.equal(corroboratingProbeError(new Error("")), "read_only_failed");
});

// 闭集的**单一来源**对账断言(2026-11-14 #185):页面桥与场景侧此前各存
// 一份字面量,漂移会把真机失败静默降级成 read_only_failed。现在两边都从
// `probe-error-codes.mjs` 取,且场景侧 = 后端探测码 + 桥兜底码。
test("探测错误码闭集:页面桥与场景侧共用同一来源,无第二份字面量", async () => {
  const shared = await import("./probe-error-codes.mjs");
  assert.deepEqual(
    [...PROBE_ERROR_CODES].sort(),
    [...shared.PROBE_ERROR_CODES_WITH_BRIDGE].sort(),
    "场景侧闭集必须逐字等于共享来源(后端探测码 + 桥兜底码)",
  );
  assert.deepEqual(
    [...shared.PROBE_ERROR_CODES],
    [
      "agent_runtime_verify_failed",
      "agent_runtime_unsupported",
      "agent_runtime_invalid_value",
      "agent_runtime_instance_changed",
      "agent_runtime_not_idle",
      "agent_runtime_waiting",
      "agent_runtime_busy",
    ],
    "页面桥闭集仍是后端 isolated-test 探测的那 7 个码(不得顺手放宽)",
  );
  const scopeSrc = readFileSync(new URL("./verify-scope.mjs", import.meta.url), "utf8");
  assert.match(scopeSrc, /from "\.\/probe-error-codes\.mjs"/, "页面桥必须从共享来源导入");
  assert.ok(
    !/new Set\(\[\s*"agent_runtime_/.test(scopeSrc),
    "页面桥不得再自带一份字面量闭集",
  );
  assert.ok(
    !/PROBE_ERROR_CODES\s*=\s*Object\.freeze\(\[\s*"agent_runtime_/.test(
      readFileSync(new URL("./codex.mjs", import.meta.url), "utf8"),
    ),
    "场景侧不得再自带一份字面量闭集",
  );
});

// —— fix round 3:受控初始状态(fixture setup,controller 书面裁决)——
//
// 为测产品 session-only 往返,在 A/B/C 启动前与配置快照前显式建立共享的
// 受控初始状态 thinking=medium、permission=auto(controller 裁决)。这不
// 证明厂商出厂默认(报告披露该覆盖边界)。probe 必须当轮真实读到
// medium/auto,不得把 medium/auto 写进 probe 返回值或跳过真实探测。
test("受控初始状态:codexThinkingDefaultPlan 只给 codex 绑定模型设 medium,幂等", () => {
  // live-a 未设默认 → 计划给它设 medium(live-b 不动)。
  const plan = codexThinkingDefaultPlan([
    { id: "live-a", thinking_default: null },
    { id: "live-b", thinking_default: null },
  ]);
  assert.deepEqual(plan, [{ id: "live-a", thinkingDefault: "medium" }]);
  // live-a 已是 medium → 空计划(幂等,零写入)。
  assert.deepEqual(
    codexThinkingDefaultPlan([{ id: "live-a", thinking_default: "medium" }]),
    [],
  );
  // live-a 不在 → 空计划(不猜)。
  assert.deepEqual(codexThinkingDefaultPlan([{ id: "live-b" }]), []);
});

test("受控初始状态:CODEX_THINKING_DEFAULT 固定 medium(闭集内)", () => {
  assert.equal(CODEX_THINKING_DEFAULT, "medium");
});

// —— fix round 4:fresh C 逐字段独立探测(controller run 9d5c9ee2e623 的教训)——
//
// C 的 thinking / permission 探测此前串行包在一个 try 里:thinking 探测失败
// 会把 permission 一起吞掉(nativeFieldValues 整个 null),报告完全看不到
// 每个字段的实际值或固定错误码。契约:两个字段**独立**探测,一个失败不阻断
// 另一个的证据;逐字段记实际值或固定码(过闭集,自由文本不外泄)。
test("fresh C 逐字段独立探测:一个字段失败不吞另一个字段的证据与固定码", async () => {
  const calls = [];
  const probe = async (field) => {
    calls.push(field);
    if (field === "thinking") throw new Error("agent_runtime_verify_failed");
    return "auto";
  };
  const { values, errors } = await probeCodexNativeFields(probe);
  assert.deepEqual(calls, ["thinking", "permission"]);
  assert.deepEqual(values, { thinking: null, permission: "auto" });
  assert.deepEqual(errors, { thinking: "agent_runtime_verify_failed", permission: null });
});

test("fresh C 逐字段探测:固定码过闭集,自由文本不外泄;成功值原样带出", async () => {
  const probe = async (field) => {
    if (field === "thinking") throw new Error("some terminal text");
    throw new Error("agent_runtime_not_idle");
  };
  const { values, errors } = await probeCodexNativeFields(probe);
  assert.deepEqual(values, { thinking: null, permission: null });
  assert.deepEqual(errors, { thinking: "read_only_failed", permission: "agent_runtime_not_idle" });
  // 成功值原样带出(含 "unknown" token —— 读到但不可往返由 supervisor 判,
  // 这里不猜、不换档)。
  const ok = await probeCodexNativeFields(async () => "unknown");
  assert.deepEqual(ok.values, { thinking: "unknown", permission: "unknown" });
  assert.deepEqual(ok.errors, { thinking: null, permission: null });
});

// —— fix round 5:探测失败的固定阶段码(controller run 714ea563c775 的教训)——
//
// A 的 permission 探测与 C 的 permission 探测 outward 都只剩
// read_only_failed —— 报告分不出失败落在哪个边界。契约:wrapProbeFailure
// 把 error.probeStage(闭集校验过)挂到 wrapped error 上随证据带出;
// probeCodexNativeFields 逐字段收集阶段码,并在两个字段之间 await settle
// (C 的实测根因:第一个探测的 /status 渲染让 pane 离开 idle,第二个探测
// 被空闲闸正确拒成 not_idle —— 探测之间必须等 pane 回到 idle)。
test("wrapProbeFailure 挂固定阶段码,闭集外阶段码不带出", () => {
  const staged = new Error("agent_runtime_not_idle");
  staged.probeStage = "dto_error";
  const wrapped = wrapProbeFailure(staged);
  assert.equal(wrapped.probeError, "agent_runtime_not_idle");
  assert.equal(wrapped.probeStage, "dto_error");
  // 没有 probeStage → null(不臆造)。
  const plain = wrapProbeFailure(new Error("agent_runtime_not_idle"));
  assert.equal(plain.probeStage, null);
  // 闭集外的 probeStage → null(不依赖页面自觉)。
  const bad = new Error("agent_runtime_not_idle");
  bad.probeStage = "not_a_stage";
  assert.equal(wrapProbeFailure(bad).probeStage, null);
});

test("fresh C 逐字段探测:字段间 await settle,逐字段收集阶段码", async () => {
  const order = [];
  const probe = async (field) => {
    order.push(`probe:${field}`);
    if (field === "thinking") {
      const error = new Error("agent_runtime_verify_failed");
      error.probeStage = "ipc_invoke";
      throw error;
    }
    return "auto";
  };
  const { values, errors, stages } = await probeCodexNativeFields(probe, {
    settle: async () => { order.push("settle"); },
  });
  assert.deepEqual(order, ["probe:thinking", "settle", "probe:permission"]);
  assert.deepEqual(values, { thinking: null, permission: "auto" });
  assert.deepEqual(errors, { thinking: "agent_runtime_verify_failed", permission: null });
  assert.deepEqual(stages, { thinking: "ipc_invoke", permission: null });
  // 最后一个字段之后不再 settle(无意义等待)。
  const order2 = [];
  await probeCodexNativeFields(async (field) => { order2.push(`probe:${field}`); return "auto"; }, {
    settle: async () => { order2.push("settle"); },
  });
  assert.deepEqual(order2, ["probe:thinking", "settle", "probe:permission"]);
});

test("fresh C 逐字段探测:阶段码闭集外归 null;无 settle 时行为不变", async () => {
  const probe = async (field) => {
    const error = new Error("read_only_failed");
    error.probeStage = field === "thinking" ? "not_a_stage" : "page_catch";
    throw error;
  };
  const { errors, stages } = await probeCodexNativeFields(probe);
  assert.deepEqual(errors, { thinking: "read_only_failed", permission: "read_only_failed" });
  assert.deepEqual(stages, { thinking: null, permission: "page_catch" });
});

// —— Task 6N:探测前的「真实新 idle 边沿」等待(controller run
// d79a0a862b3b 实证)——
//
// A 与 C 的 permission 探测 outward 都是 read_only_failed /
// webdriver_return(75B = 旧 error 键信封被 wdio 客户端分类吞掉,见
// execute-async-contract.test.mjs);解码真实码后两者都是
// `agent_runtime_not_idle`(C:90ms 快速失败、无 Rust 标记;A:busy emit
// 43.938 在探测 43.952 前 14ms 到达)。时序根因:
//
// - A:上一字段场景 apply 后 codex 后台工作使 pane 在场景级 waitIdle
//   **之后**转 busy(投影有 busy emit,waitIdle 能等,但场景没在取证前
//   再等一次);
// - C:thinking 探测的 /status 块留在屏上,projection 仍报**旧** idle
//   (watcher 无新 emit),生产注册表的 Idle 证明因帧尾不匹配已判 Busy
//   —— 投影轮询(waitIdle)在 41.040 看到旧 idle 立刻返回,3ms 后探测
//   撞闸。等待必须锚在「**晚于最后一次 output-flush 的 interaction_watch
//   idle emit**」= watcher 已按当前帧重新签发 Idle 证明(与生产空闲闸
//   同源),零墙钟、零闸放宽。
test("waitProbeIdleEdge:静止 idle(emit 后无 flush)立即放行,零等待", async () => {
  const { waitProbeIdleEdge } = await import("./codex.mjs");
  const lines = [
    { tag: "interaction_watch", payload: { event: "emit", kind: "idle", tab_id: "pane-a" } },
  ];
  let sleeps = 0;
  await waitProbeIdleEdge({
    logsDir: "/logs", paneId: "pane-a", timeoutMs: 5_000,
    listDir: () => ["app-2026-11-12.jsonl"],
    readLog: () => lines.map((l) => JSON.stringify(l)).join("\n"),
    sleep: async () => { sleeps += 1; },
  });
  assert.equal(sleeps, 0, "静止 idle 不得空等");
});

test("waitProbeIdleEdge:晚于最后 flush 的新 idle emit 才放行(C 的实证形态)", async () => {
  const { waitProbeIdleEdge } = await import("./codex.mjs");
  const base = [
    { tag: "interaction_watch", payload: { event: "emit", kind: "idle", tab_id: "pane-a" } },
    // thinking 探测的 /status 渲染:flush 晚于旧 idle emit → 旧证明作废。
    { tag: "output-flush", payload: { tabId: "pane-a", bytes: 1200 } },
  ];
  const freshIdle = { tag: "interaction_watch", payload: { event: "emit", kind: "idle", tab_id: "pane-a" } };
  let content = base.map((l) => JSON.stringify(l)).join("\n");
  let sleeps = 0;
  const done = waitProbeIdleEdge({
    logsDir: "/logs", paneId: "pane-a", timeoutMs: 5_000,
    listDir: () => ["app-2026-11-12.jsonl"],
    readLog: () => content,
    sleep: async () => {
      sleeps += 1;
      if (sleeps === 3) content += `\n${JSON.stringify(freshIdle)}`;
    },
  });
  await done;
  assert.ok(sleeps >= 3, "旧 idle emit + 后续 flush 必须等到新边沿(实际等待)");
});

test("waitProbeIdleEdge:最后 emit 是 busy(即使晚于 flush)不放行,等到新 idle", async () => {
  const { waitProbeIdleEdge } = await import("./codex.mjs");
  const base = [
    { tag: "output-flush", payload: { tabId: "pane-a", bytes: 33 } },
    { tag: "interaction_watch", payload: { event: "emit", kind: "busy", tab_id: "pane-a" } },
  ];
  const freshIdle = { tag: "interaction_watch", payload: { event: "emit", kind: "idle", tab_id: "pane-a" } };
  let content = base.map((l) => JSON.stringify(l)).join("\n");
  let sleeps = 0;
  await waitProbeIdleEdge({
    logsDir: "/logs", paneId: "pane-a", timeoutMs: 5_000,
    listDir: () => ["app-2026-11-12.jsonl"],
    readLog: () => content,
    sleep: async () => {
      sleeps += 1;
      if (sleeps === 2) content += `\n${JSON.stringify(freshIdle)}`;
    },
  });
  assert.ok(sleeps >= 2, "busy 边沿不得当 idle 放行");
});

test("waitProbeIdleEdge:其它 pane 的 emit/flush 不计入", async () => {
  const { waitProbeIdleEdge } = await import("./codex.mjs");
  const lines = [
    { tag: "interaction_watch", payload: { event: "emit", kind: "idle", tab_id: "pane-b" } },
    { tag: "output-flush", payload: { tabId: "pane-b", bytes: 99 } },
    // 本 pane:旧 idle 之后无 flush → 静止 idle。
    { tag: "interaction_watch", payload: { event: "emit", kind: "idle", tab_id: "pane-a" } },
  ];
  let sleeps = 0;
  await waitProbeIdleEdge({
    logsDir: "/logs", paneId: "pane-a", timeoutMs: 5_000,
    listDir: () => ["app-2026-11-12.jsonl"],
    readLog: () => lines.map((l) => JSON.stringify(l)).join("\n"),
    sleep: async () => { sleeps += 1; },
  });
  assert.equal(sleeps, 0, "其它 pane 的活动不得让本 pane 空等");
});

test("waitProbeIdleEdge:一直 busy → 超时 fail-closed 固定码 verify_probe_idle_edge_timeout", async () => {
  const { waitProbeIdleEdge } = await import("./codex.mjs");
  const lines = [
    { tag: "interaction_watch", payload: { event: "emit", kind: "busy", tab_id: "pane-a" } },
  ];
  let virtualNow = 0;
  await assert.rejects(
    waitProbeIdleEdge({
      logsDir: "/logs", paneId: "pane-a", timeoutMs: 1_000,
      listDir: () => ["app-2026-11-12.jsonl"],
      readLog: () => lines.map((l) => JSON.stringify(l)).join("\n"),
      sleep: async () => { virtualNow += 500; },
      now: () => virtualNow,
    }),
    // 台账 248:idle 边沿等待的专属固定码 —— 与探测本身的失败分类分开。
    /verify_probe_idle_edge_timeout/,
  );
});

test("waitProbeIdleEdge:事件跨日期文件按文件名序拼接判定", async () => {
  const { waitProbeIdleEdge } = await import("./codex.mjs");
  const day1 = [
    { tag: "interaction_watch", payload: { event: "emit", kind: "idle", tab_id: "pane-a" } },
  ];
  const day2 = [
    { tag: "output-flush", payload: { tabId: "pane-a", bytes: 7 } },
    { tag: "interaction_watch", payload: { event: "emit", kind: "idle", tab_id: "pane-a" } },
  ];
  const files = {
    "app-2026-11-11.jsonl": day1.map((l) => JSON.stringify(l)).join("\n"),
    "app-2026-11-12.jsonl": day2.map((l) => JSON.stringify(l)).join("\n"),
  };
  let sleeps = 0;
  await waitProbeIdleEdge({
    logsDir: "/logs", paneId: "pane-a", timeoutMs: 5_000,
    listDir: () => ["app-2026-11-12.jsonl", "app-2026-11-11.jsonl"], // 乱序返回也要按名字排
    readLog: (path) => files[path.split("/").pop()],
    sleep: async () => { sleeps += 1; },
  });
  assert.equal(sleeps, 0, "跨文件拼接后已是新 idle 边沿,不得空等");
});

// —— Task 6N fix round 4:探测后的「同源 runtime idle proof 重签」等待 ——
//
// controller run eddaf8fb8c4c 字节级时间线:permission 探测(40.995 标记,
// 41.236/41.483 两次 flush,43.482 driver gate 收尾)全程落在 watcher 轮询
// 间隙;40.788 的 idle emit 是**探测前**最后一次迁移 → round 3 的
// IdleStore settle 首轮查询(43.521)读到的是 40.788 的旧入列,立即放行;
// 而 42.8 轮 poll 已因探测活动把稳定性计数清零、注册表证明被清除
// (replace_runtime_idle_proofs 缺失即清除)→ 43.655 dispatch
// `watcher_reports_idle` 帧闸不过 → agent_runtime_not_idle 拒写 → 队列
// 等一条永不来的 store 边沿 → 240s 超时(config-queue-settled)。
// 根因:IdleStore 入列是迁移事件驱动、无采样时刻/序号;dispatch 帧闸消费
// 的是注册表 proof(每轮 poll 静默重签)——两者不同源,探测后保存前
// 必须等**与 dispatch 完全同源**的新证明:注册表 proof 的全局单调签发
// 序号 sample_seq 晚于探测后首次查询锚到的序号。零墙钟、零闸放宽、
// 不碰队列、单次保存不变。

test("codexIdleProofSettle:proof 在锚点后重签(序号变大) → 放行", async () => {
  const { codexIdleProofSettle } = await import("./codex.mjs");
  let polls = 0;
  let sleeps = 0;
  await codexIdleProofSettle({
    paneId: "pane-a",
    idleProof: async () => {
      polls += 1;
      // 锚点(探测后首次查询)= 旧证明序号 41;第 3 轮 poll 才重签为 42。
      return { present: polls >= 3, sample_seq: polls >= 3 ? 42 : 41 };
    },
    sleep: async () => { sleeps += 1; },
  });
  assert.equal(polls, 3);
  assert.equal(sleeps, 2, "两次未重签之间各睡一次");
});

test("codexIdleProofSettle:RED 复现形态 —— 锚点后序号不变(陈旧证明)绝不放行", async () => {
  const { codexIdleProofSettle } = await import("./codex.mjs");
  let virtualNow = 0;
  let polls = 0;
  // 真机 eddaf8fb8c4c 的形态:探测后查询永远返回探测前签发的旧序号
  // (41)——round 3 的 IdleStore 入列会立即放行并撞 dispatch not_idle;
  // 新 settle 必须 fail-closed 等到超时。
  await assert.rejects(
    codexIdleProofSettle({
      paneId: "pane-a",
      idleProof: async () => { polls += 1; return { present: true, sample_seq: 41 }; },
      timeoutMs: 1_000,
      sleep: async () => { virtualNow += 500; },
      now: () => virtualNow,
    }),
    /wait_for_timeout:codex-idle-proof/,
  );
  assert.ok(polls > 1, "陈旧证明形态下必须持续轮询而不是首轮放行");
});

test("codexIdleProofSettle:锚点无证明(present=false) → 任一新证明放行", async () => {
  const { codexIdleProofSettle } = await import("./codex.mjs");
  let polls = 0;
  await codexIdleProofSettle({
    paneId: "pane-a",
    idleProof: async () => {
      polls += 1;
      return polls === 1 ? { present: false, sample_seq: null } : { present: true, sample_seq: 9 };
    },
    sleep: async () => {},
  });
  assert.equal(polls, 2);
});

test("codexIdleProofSettle:idleProof 读失败按「未取得证据」继续轮询(不臆造)", async () => {
  const { codexIdleProofSettle } = await import("./codex.mjs");
  let polls = 0;
  await codexIdleProofSettle({
    paneId: "pane-a",
    idleProof: async () => {
      polls += 1;
      if (polls === 1) throw new Error("read_only_failed");
      return { present: true, sample_seq: polls };
    },
    sleep: async () => {},
  });
  // 第 1 次读失败未锚定;第 2 次读到序号 2 → 锚点=2;第 3 次序号 3 → 放行。
  assert.equal(polls, 3);
});

test("codexIdleProofSettle:始终无新证明 → 超时 fail-closed 固定码", async () => {
  const { codexIdleProofSettle } = await import("./codex.mjs");
  let virtualNow = 0;
  await assert.rejects(
    codexIdleProofSettle({
      paneId: "pane-a",
      idleProof: async () => ({ present: false, sample_seq: null }),
      timeoutMs: 1_000,
      sleep: async () => { virtualNow += 500; },
      now: () => virtualNow,
    }),
    /wait_for_timeout:codex-idle-proof/,
  );
});

test("codexIdleProofSettle:其它 pane 的证明不算(按 paneId 精确查询)", async () => {
  const { codexIdleProofSettle } = await import("./codex.mjs");
  let virtualNow = 0;
  let polls = 0;
  await assert.rejects(
    codexIdleProofSettle({
      paneId: "pane-a",
      // 桥层按 paneId 查询:这里模拟「别的 pane 证明在刷新、本 pane 没有」。
      idleProof: async () => { polls += 1; return { present: false, sample_seq: null }; },
      timeoutMs: 1_000,
      sleep: async () => { virtualNow += 500; },
      now: () => virtualNow,
    }),
    /wait_for_timeout:codex-idle-proof/,
  );
  assert.ok(polls > 1);
});

test("codexIdleProofSettle:参数校验(paneId / idleProof 必给)", async () => {
  const { codexIdleProofSettle } = await import("./codex.mjs");
  await assert.rejects(codexIdleProofSettle({ paneId: "", idleProof: async () => ({ present: true, sample_seq: 1 }) }), TypeError);
  await assert.rejects(codexIdleProofSettle({ paneId: "pane-a", idleProof: null }), TypeError);
});

test("codexIdleProofSettle:中途 abort → AbortError(不伪报放行)", async () => {
  const { codexIdleProofSettle } = await import("./codex.mjs");
  const controller = new AbortController();
  let polls = 0;
  await assert.rejects(
    codexIdleProofSettle({
      paneId: "pane-a",
      idleProof: async () => {
        polls += 1;
        if (polls === 2) controller.abort();
        return { present: true, sample_seq: 1 };
      },
      signal: controller.signal,
      sleep: async () => {},
    }),
    (err) => err?.name === "AbortError",
  );
});


// ─── Task 6P fix round 2(reviewer)───
//
// codex-thinking 前向后 A pane 等不到 agent-idle 的根因(controller run
// 84f3bc85db0a 实证):thinking apply 的核验记录发现实例代号变化/读取失败
// → spec §7 把旧核验事实(含模型段)整体作废(正确 fail-closed);此后投
// 影的模型段只剩两条路 —— 屏幕解析(fixture 显示名 `isolated mock
// (live-a)` 是多词带括号,codex 正则只认单/双词 token,恒解析不到)与
// 模型库绑定兜底补发(只在**模型库变更**时触发,run 内不再变更)——
// 双双落空,`waitIdle(requireModel)` 空等 120s。单跑 e67cde50f43b 同
// 流程通过只是因为负载低、代号读取未失败,verified 模型段存活。
// 与 claude 的 fix round 1 同口径:thinking / permission 的字段证据是
// 当轮只读原生探测(/status),投影模型段(绑定兜底)不是当轮真实证据;
// model 字段 / fresh-default / B 实例 / setup 相的闸不变。
test("6P fix round 2:codex 非 model 字段的 A pane idle 闸不要求模型段", () => {
  assert.equal(codexIdleRequiresModel("model"), true);
  assert.equal(codexIdleRequiresModel("thinking"), false);
  assert.equal(codexIdleRequiresModel("permission"), false);
  const src = readFileSync(new URL("./codex.mjs", import.meta.url), "utf8");
  // 字段场景的 A 闸走纯函数;B 闸与 setup 相(runCodexInstances)不变。
  assert.ok(
    src.includes("waitIdle(aPane, { signal, requireModel: codexIdleRequiresModel(field), code: \"codex-agent-idle\" })"),
    "runCodexField 的 A 闸必须按字段区分",
  );
  assert.equal(
    (src.match(/waitIdle\(bPane, \{ signal, requireModel: true, code: "codex-agent-idle" \}\)/g) ?? []).length,
    2,
    "B 闸(runCodexInstances + runCodexField)必须保持 requireModel: true",
  );
});
