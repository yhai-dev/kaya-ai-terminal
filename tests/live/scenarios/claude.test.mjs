// Task 6J: claude model 字段场景的 Node 契约测试 + 页面 scenario 源文本
// tripwire(Node-only 边界锁死)。真实链路见 npm run dev:verify。
//
// Claude 的状态栏**没有模型段**(catalog:模型由模型库绑定兜底)—— 绑定
// 兜底不是当轮真实证据。前向基线 / fresh C 的「默认未变」只认**当轮只读
// 原生探测**(重开 `/model` picker 读「当前模型」行的 ✔,反查目录行得
// 别名);apply 后状态栏的已核验运行时状态(verified)是第二顺位证据。
import { test } from "node:test";
import assert from "node:assert/strict";
import { appendFileSync, existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import {
  AGENT_ID,
  CLAUDE_FIELDS,
  CLAUDE_PERMISSION_LEVELS,
  CLAUDE_THINKING_LEVELS,
  claudeIdleRequiresModel,
  claudeModelGoal,
  claudeReturnGoal,
  probeClaudeNativeFields,
  resolveClaudeBaseline,
  resolveClaudeFieldTarget,
  resolveClaudePermissionBaseline,
} from "./claude.mjs";
import { SCENARIOS } from "./registry.mjs";
import { CONFIG_ALLOWLISTS, allowlistViolations, claudeDefaultWrites } from "./evidence.mjs";
import { scenarioBoundaryViolations } from "./boundary.mjs";

// —— 配置边界:claude 的运行态白名单(逐条来自 controller run
// 6a35487d58d7 字段窗口差异的已证明生产者)——
// settings.json(env / modelPicker / model / effortLevel 等 kaya 受管键)
// 永远不是运行态:字段窗口内出现变化即违规。
test("claude 白名单:运行态通过,settings.json 与未知路径都是违规", () => {
  const list = CONFIG_ALLOWLISTS.claude;
  assert.ok(list.includes(".claude/.claude.json"), "全局配置运行态计数必须在白名单里");
  assert.ok(list.includes(".claude/projects/"), "会话 transcript 必须在白名单里");
  assert.ok(!list.includes(".claude/settings.json"), "settings.json 是配置,不是运行态");
  // 允许的:实证运行态路径。
  assert.deepEqual(
    allowlistViolations("claude", [
      { path: ".claude/.claude.json" },
      { path: ".claude/history.jsonl" },
      { path: ".claude/projects/-home-work/session.jsonl" },
      { path: ".claude/sessions/78652.json" },
      { path: ".claude/telemetry/1p_failed_events.x.json" },
    ]),
    [],
  );
  // 不允许的:settings.json、未知路径、模型目录。
  assert.deepEqual(
    allowlistViolations("claude", [
      { path: ".claude/settings.json" },
      { path: ".claude/unknown.json" },
    ]),
    [".claude/settings.json", ".claude/unknown.json"],
  );
});

// —— 全局默认模型 / 权限写入 ——
// 只扫**精确配置路径**(.claude/settings.json 与 .claude/.claude.json):
// telemetry / history / transcript 是已登记的**运行态**(白名单内),其
// .json 内容合法携带 model 等运行字段(controller run a6f71233f78c 实
// 证 telemetry 的 1p_failed_events.*.json 被误扫成 default_write)——
// 运行态不按扩展名粗扫,真实配置里的默认键仍必须检出。
test("全局默认模型 / 权限写入:只扫精确配置路径;telemetry 运行态不算", async () => {
  const home = mkdtempSync(join(tmpdir(), "kaya-claude-default-write-"));
  mkdirSync(join(home, ".claude"), { recursive: true });
  mkdirSync(join(home, ".claude", "telemetry"), { recursive: true });
  mkdirSync(join(home, ".claude", "projects"), { recursive: true });
  writeFileSync(join(home, ".claude", ".claude.json"), JSON.stringify({ numStartups: 2, theme: "Dark" }));
  writeFileSync(join(home, ".claude", "settings.json"), JSON.stringify({ env: { ANTHROPIC_MODEL: "kaya/live-b[1m]" } }));
  writeFileSync(join(home, ".claude", "history.jsonl"), '{"message":{"model":"claude-opus-5-5"}}\n');
  // telemetry / transcript 携带 model 字段也是运行态,不是默认配置写入
  // (run a6f71233f78c 的两条误报就是它们)。
  writeFileSync(join(home, ".claude", "telemetry", "1p_failed_events.s.json"), JSON.stringify({ event: { model: "kaya/live-a[1m]" } }));
  writeFileSync(join(home, ".claude", "projects", "-x.json"), JSON.stringify({ model: "claude-opus-5-5" }));
  // 运行态 .claude.json(无默认键)与 .jsonl 不算;settings.json 含
  // ANTHROPIC_MODEL → 算。
  const hits = await claudeDefaultWrites(home, [
    ".claude/.claude.json",
    ".claude/settings.json",
    ".claude/history.jsonl",
    ".claude/telemetry/1p_failed_events.s.json",
    ".claude/projects/-x.json",
  ]);
  assert.deepEqual(hits, [".claude/settings.json"]);
  // 未变化的文件不在清单里 → 不判定。
  assert.deepEqual(await claudeDefaultWrites(home, []), []);
  // 含 "model" 键的运行态 .claude.json → 算(默认模型写入的信号)。
  writeFileSync(join(home, ".claude", ".claude.json"), JSON.stringify({ numStartups: 3, "model": "kaya/live-b[1m]" }));
  assert.deepEqual(await claudeDefaultWrites(home, [".claude/.claude.json"]), [".claude/.claude.json"]);
  // telemetry 出现默认键也不算(运行态,精确路径之外一律不扫)。
  writeFileSync(join(home, ".claude", "telemetry", "1p_failed_events.s.json"), JSON.stringify({ model: "kaya/live-b[1m]" }));
  assert.deepEqual(await claudeDefaultWrites(home, [".claude/telemetry/1p_failed_events.s.json"]), []);
});

// —— 场景闭集 ——
test("claude 的 model / thinking / permission 双向场景与 setup 相在场景闭集里", () => {
  for (const id of [
    "claude-instances",
    "claude-model", "claude-model-return",
    "claude-thinking", "claude-thinking-return",
    "claude-permission", "claude-permission-return",
    "fresh-default-claude",
  ]) {
    assert.ok(SCENARIOS.has(id), `${id} 必须在场景闭集里`);
  }
});

test("claude 场景覆盖 model / thinking / permission 三个字段(与生产 RuntimeConfigField 同名)", () => {
  assert.equal(AGENT_ID, "claude-code");
  assert.deepEqual(CLAUDE_FIELDS, ["model", "thinking", "permission"]);
  // 数据层闭集:thinking 走 `/effort` slider 刻度;permission 走 Shift+Tab
  // 循环 —— 两个闭集都来自 runtime_field_options.json 的同一来源。
  assert.deepEqual(CLAUDE_THINKING_LEVELS, ["low", "medium", "high", "xhigh", "max", "auto"]);
  assert.deepEqual(CLAUDE_PERMISSION_LEVELS, ["manual", "accept edits", "plan", "auto"]);
});

// —— 基线解析(纯函数)——
//
// 基线只有一个来源:当轮只读原生探测(✔ 行反查目录行得别名)。
// **没有第二档**:绑定兜底(状态栏模型段)不是当轮真实证据,绝不冒充。
test("基线解析:探测值即基线,来源如实标 native_probe", () => {
  const plan = resolveClaudeBaseline({ probed: "kaya/live-a" });
  assert.equal(plan.baseline, "kaya/live-a");
  assert.equal(plan.baselineSource, "native_probe");
});

test("基线解析:探测不到 → 基线不可知(不猜、不用绑定兜底)", () => {
  assert.throws(() => resolveClaudeBaseline({ probed: null }), /verify_baseline_unknown/);
  assert.throws(() => resolveClaudeBaseline({}), /verify_baseline_unknown/);
});

test("基线解析:探测返回 unknown(读到真实值但不在闭集)→ 不可作为往返锚点", () => {
  assert.throws(
    () => resolveClaudeBaseline({ probed: "unknown" }),
    /verify_baseline_not_returnable/,
  );
});

// —— 目标解析(纯函数)——
//
// 候选集合 = 生产弹窗的下拉候选(credential-ready 目录行别名)。
test("目标解析:基线缺失 → 基线不可知(零提交)", () => {
  assert.throws(
    () => claudeModelGoal({
      requested: "kaya/live-b",
      baseline: null,
      options: ["kaya/live-a", "kaya/live-b"],
    }),
    /verify_baseline_unknown/,
  );
});

test("目标解析:目标不在候选集合里 → 数据层证明不在闭集(零写入)", () => {
  assert.throws(
    () => claudeModelGoal({
      requested: "kaya/live-c",
      baseline: "kaya/live-a",
      options: ["kaya/live-a", "kaya/live-b"],
    }),
    /verify_target_not_in_closed_set/,
  );
});

test("目标解析:候选集合读不出来 → 读失败(不是闭集判定)", () => {
  assert.throws(
    () => claudeModelGoal({
      requested: "kaya/live-b",
      baseline: "kaya/live-a",
      options: [],
    }),
    /read_only_failed/,
  );
});

test("目标解析:前向允许在「目标 == 基线」时换一个候选;返回场景不替换", () => {
  const forward = claudeModelGoal({
    requested: "kaya/live-a",
    baseline: "kaya/live-a",
    options: ["kaya/live-a", "kaya/live-b"],
  });
  assert.equal(forward, "kaya/live-b");
  assert.throws(
    () => claudeModelGoal({
      requested: "kaya/live-a",
      baseline: "kaya/live-a",
      options: ["kaya/live-a", "kaya/live-b"],
      allowSubstitute: false,
    }),
    /verify_no_change_target/,
  );
});

test("目标解析:目标 ≠ 基线时原样取目标(不替换)", () => {
  assert.equal(
    claudeModelGoal({
      requested: "kaya/live-b",
      baseline: "kaya/live-a",
      options: ["kaya/live-a", "kaya/live-b"],
    }),
    "kaya/live-b",
  );
});

// —— 返回目标闸(fix round 1,controller 升级 Important)——
//
// brief:返回目标必须来自**当轮前向**的真实 baseline;本轮没有前向 →
// not_proven。standalone return( supervisor 依赖闸放行:本轮没跑前向)
// 不得回退到场景声明目标自证 proven —— 缺 returnTarget 一律零提交
// `verify_baseline_unknown`(not_proven 语义,不是 unsupported)。
test("返回目标闸:缺 returnTarget(standalone return)→ 零提交 not_proven", () => {
  assert.throws(
    () => claudeReturnGoal({ returnTarget: null, candidates: ["kaya/live-a", "kaya/live-b"] }),
    /verify_baseline_unknown/,
  );
  assert.throws(
    () => claudeReturnGoal({ returnTarget: "", candidates: ["kaya/live-a", "kaya/live-b"] }),
    /verify_baseline_unknown/,
  );
  assert.throws(
    () => claudeReturnGoal({ candidates: ["kaya/live-a", "kaya/live-b"] }),
    /verify_baseline_unknown/,
  );
});

test("返回目标闸:returnTarget 不在候选集合 → 数据层证明不可选(零写入)", () => {
  assert.throws(
    () => claudeReturnGoal({ returnTarget: "kaya/live-c", candidates: ["kaya/live-a", "kaya/live-b"] }),
    /verify_target_not_in_closed_set/,
  );
});

test("返回目标闸:有当轮前向 baseline 且仍在候选集合里才允许(原样返回,不替换)", () => {
  assert.equal(
    claudeReturnGoal({ returnTarget: "kaya/live-a", candidates: ["kaya/live-a", "kaya/live-b"] }),
    "kaya/live-a",
  );
});

// —— thinking / permission 的字段目标解析(纯函数;Task 6K)——
//
// 候选集合 = 生产弹窗给出的下拉候选(数据层闭集 ∩ 当前模型有效集合的
// 生产投影)。纪律与 codex 的 resolveCodexFieldTarget 同款:
// - 基线必须在候选集合里(基线是「要恢复成什么」的锚点;不在 = 读到但
//   不可作为返回目标,不猜);
// - 目标不在候选集合 = 数据层明确证明不在闭集(unsupported 语义,零写入);
// - 前向允许「目标 == 基线」时换一个候选集合里的别的值(避免无变化提交);
//   返回场景不替换(替换等于没返回)。
test("thinking/permission 目标解析:基线不在生产候选集合 → 不可作为往返锚点(零提交)", () => {
  assert.throws(
    () => resolveClaudeFieldTarget({
      requested: "xhigh",
      baseline: "max",
      options: ["low", "medium", "high", "xhigh"],
    }),
    /verify_baseline_not_returnable/,
  );
});

test("thinking/permission 目标解析:目标不在候选集合 → 数据层证明不在闭集(零写入)", () => {
  assert.throws(
    () => resolveClaudeFieldTarget({
      requested: "ultra",
      baseline: "high",
      options: ["low", "medium", "high", "xhigh"],
    }),
    /verify_target_not_in_closed_set/,
  );
});

test("thinking/permission 目标解析:候选集合读不出来 → 读失败(不是闭集判定)", () => {
  assert.throws(
    () => resolveClaudeFieldTarget({ requested: "high", baseline: "high", options: [] }),
    /read_only_failed/,
  );
});

test("thinking/permission 目标解析:前向允许在「目标 == 基线」时替换;返回不替换", () => {
  const forward = resolveClaudeFieldTarget({
    requested: "high",
    baseline: "high",
    options: ["low", "medium", "high", "xhigh"],
  });
  assert.equal(forward.target, "low");
  assert.throws(
    () => resolveClaudeFieldTarget({
      requested: "high",
      baseline: "high",
      options: ["low", "medium", "high", "xhigh"],
      allowSubstitute: false,
    }),
    /verify_no_change_target/,
  );
  const permission = resolveClaudeFieldTarget({
    requested: "accept edits",
    baseline: "auto",
    options: ["manual", "accept edits", "plan", "auto"],
  });
  assert.equal(permission.target, "accept edits");
});

// —— Permission 基线口径(brief:可用生产 watcher 的新鲜状态栏精确值)——
//
// claude 状态栏的权限段是**真实屏幕解析**(catalog status_patterns),不是
// 绑定兜底 —— 这是「当轮真实证据」;状态栏读不到时才回落到只读原生探测
// (零按键的 verified_status 投影,同一解析口径)。
test("Permission 基线:状态栏新鲜精确值即基线(来源如实标 status_bar)", () => {
  const plan = resolveClaudePermissionBaseline({ observed: "auto" });
  assert.equal(plan.baseline, "auto");
  assert.equal(plan.baselineSource, "status_bar");
});

test("Permission 基线:状态栏读不到 → 回落只读原生探测;两侧都缺 → 基线不可知", () => {
  const probed = resolveClaudePermissionBaseline({ observed: null, probed: "manual" });
  assert.equal(probed.baseline, "manual");
  assert.equal(probed.baselineSource, "native_probe");
  assert.throws(
    () => resolveClaudePermissionBaseline({ observed: "", probed: null }),
    /verify_baseline_unknown/,
  );
  // 探测返回 unknown(读到真实值但不在闭集)→ 不可作为往返锚点。
  assert.throws(
    () => resolveClaudePermissionBaseline({ observed: null, probed: "unknown" }),
    /verify_baseline_not_returnable/,
  );
});

// —— fresh C 的逐字段只读探测(与 codex 的逐字段收集同款纪律)——
test("fresh C 探测:成功值原样带出(含 unknown token)", async () => {
  const { values, errors, stages } = await probeClaudeNativeFields(async () => "kaya/live-a");
  assert.deepEqual(values, { model: "kaya/live-a", thinking: "kaya/live-a", permission: "kaya/live-a" });
  assert.deepEqual(errors, { model: null, thinking: null, permission: null });
  assert.deepEqual(stages, { model: null, thinking: null, permission: null });
  const unknown = await probeClaudeNativeFields(async () => "unknown");
  assert.deepEqual(unknown.values, { model: "unknown", thinking: "unknown", permission: "unknown" });
});

test("fresh C 探测:逐字段独立,一个字段失败不吞其它字段;探测之间等待 settle", async () => {
  const calls = [];
  const settled = [];
  const { values, errors } = await probeClaudeNativeFields(
    async (field) => {
      calls.push(field);
      if (field === "thinking") throw new Error("agent_runtime_not_idle");
      return field === "model" ? "kaya/live-a" : "auto";
    },
    { settle: async () => { settled.push(calls.length); } },
  );
  assert.deepEqual(calls, ["model", "thinking", "permission"]);
  // settle 只发生在**相邻探测之间**(两个间隔),不在最后一个之后。
  assert.deepEqual(settled, [1, 2]);
  assert.deepEqual(values, { model: "kaya/live-a", thinking: null, permission: "auto" });
  assert.deepEqual(errors, { model: null, thinking: "agent_runtime_not_idle", permission: null });
});

// ─── fix round 1(controller run 2ed865aea22c):C 的 Permission 不再做多余
// 原生 probe —— A 的 Permission 基线本来就来自生产 watcher 状态栏,C 用
// **同一来源同一口径**的状态栏读数(`status_bar`,真实屏幕解析,不是绑定
// 兜底),不触发 nativeFieldProbe(C 实测:上一探测后空闲闸 not_idle 在
// marker 前拒绝,WebDriver 链把真实码丢成 read_only_failed —— 公共问题
// 不在本任务伪称定位,也不用探测去赌时序)。model / thinking 仍按现有
// 原生 probe 并 settle;缺失 / unknown / 与 A 基线不同仍由 supervisor
// 判不 proven,这里不伪填。
test("fresh C 探测:permission 用状态栏读数(不触发 probe),来源标 status_bar", async () => {
  const calls = [];
  const { values, errors, sources } = await probeClaudeNativeFields(
    async (field) => {
      calls.push(field);
      return field === "model" ? "kaya/live-a" : "high";
    },
    { observed: { permission: "auto" } },
  );
  // permission 走了状态栏读数:probe 只被 model / thinking 调用。
  assert.deepEqual(calls, ["model", "thinking"]);
  assert.deepEqual(values, { model: "kaya/live-a", thinking: "high", permission: "auto" });
  assert.deepEqual(errors, { model: null, thinking: null, permission: null });
  assert.deepEqual(sources, { model: "native_probe", thinking: "native_probe", permission: "status_bar" });
});

test("fresh C 探测:状态栏读数缺失/空串 → permission 回落原生 probe(不伪填)", async () => {
  const calls = [];
  const { values, sources } = await probeClaudeNativeFields(
    async (field) => {
      calls.push(field);
      return field === "permission" ? "plan" : "x";
    },
    { observed: { permission: "" } },
  );
  assert.deepEqual(calls, ["model", "thinking", "permission"], "状态栏读不到时 permission 仍走原生 probe");
  assert.equal(values.permission, "plan");
  assert.equal(sources.permission, "native_probe");
  const missing = await probeClaudeNativeFields(async () => "auto");
  assert.equal(missing.values.permission, "auto");
  assert.equal(missing.sources.permission, "native_probe");
});

test("fresh C 探测:固定错误码过闭集,自由文本不外泄;阶段码闭集外归 null", async () => {
  const fixed = new Error("agent_runtime_not_idle");
  fixed.probeStage = "dto_error";
  const { values, errors, stages } = await probeClaudeNativeFields(async (field) => {
    if (field === "permission") return "auto";
    throw fixed;
  });
  assert.deepEqual(values, { model: null, thinking: null, permission: "auto" });
  assert.deepEqual(errors, { model: "agent_runtime_not_idle", thinking: "agent_runtime_not_idle", permission: null });
  assert.deepEqual(stages, { model: "dto_error", thinking: "dto_error", permission: null });
  const free = new Error("some terminal text");
  free.probeStage = "not_a_stage";
  const outcome = await probeClaudeNativeFields(async () => {
    throw free;
  });
  assert.deepEqual(outcome.errors, { model: "read_only_failed", thinking: "read_only_failed", permission: "read_only_failed" });
  assert.deepEqual(outcome.stages, { model: null, thinking: null, permission: null });
});

// —— 页面 scenario 的架构边界(tripwire)——
test("claude 场景不读运行 HOME、不做 Node-only 证据裁决、不起子进程", () => {
  const url = new URL("./claude.mjs", import.meta.url);
  if (!existsSync(url)) return;
  const src = readFileSync(url, "utf8");
  for (const token of scenarioBoundaryViolations(src)) {
    assert.ok(false, `claude.mjs must not contain boundary-violating token ${token}`);
  }
});

// —— 基线诚实性(tripwire)——
//
// 绑定兜底(状态栏模型段)不是当轮真实证据:claude.mjs 不得把基线标成
// projection / binding_fallback,也不得出现绑定兜底字样(基线只来自
// 当轮只读原生探测)。
test("基线诚实性:不得用绑定兜底/投影冒充当轮证据(源码 tripwire)", () => {
  const src = readFileSync(new URL("./claude.mjs", import.meta.url), "utf8");
  assert.ok(!src.includes("binding_fallback"), "claude.mjs 不得出现 binding_fallback 基线");
  assert.ok(
    !src.includes('baselineSource: "projection"'),
    "claude.mjs 不得把基线标成 projection(状态栏模型段是绑定兜底,不是实测)",
  );
  assert.ok(!src.includes("bound_model_display"), "claude.mjs 不得读绑定兜底显示名");
});


// —— Task 6P:Claude 的 idle 闸与共享受控 fixture(源码 tripwire + 纯函数)——
//
// 1. A pane 的非 model 字段 idle 闸不要求状态栏模型段:Claude 无模型段,
//    绑定兜底不是当轮真实证据(项目证据层级),A 自己 apply 后 verified
//    可能按实例代号被作废(controller run c470966f96e8 实证:permission
//    场景在 requireModel 上空等超时,权限段「auto」一直在屏上)。model
//    字段 / fresh-default / B 实例 / setup 相的闸不变。
// 2. fresh-default 的 claude C 与 codex C 同口径:绑定前先建共享
//    fixture 行的 thinking_default=medium(绑定 sync 投影成 claude
//    settings.json 的 effortLevel)——否则 C 读厂商内置默认,A/C 不可比。
test("6P claude 非 model 字段的 A pane idle 闸不要求模型段,model 字段仍要求", () => {
  assert.equal(claudeIdleRequiresModel("model"), true);
  assert.equal(claudeIdleRequiresModel("thinking"), false);
  assert.equal(claudeIdleRequiresModel("permission"), false);
  const src = readFileSync(new URL("./claude.mjs", import.meta.url), "utf8");
  // 字段场景的 A 闸走纯函数;B 闸 / setup 相 / fresh-default 仍要求模型段。
  assert.ok(
    src.includes("waitIdle(aPane, { signal, requireModel: claudeIdleRequiresModel(field), code: \"claude-agent-idle\" })"),
    "runClaudeField 的 A 闸必须按字段区分",
  );
  assert.equal(
    (src.match(/waitIdle\(bPane, \{ signal, requireModel: true, code: "claude-agent-idle" \}\)/g) ?? []).length,
    2,
    "B 闸(runClaudeInstances + runClaudeField)必须保持 requireModel: true",
  );
  const fresh = readFileSync(new URL("./fresh-default.mjs", import.meta.url), "utf8");
  assert.ok(
    fresh.includes('waitIdle(paneId, { signal, requireModel: true, code: "claude-agent-idle" })'),
    "fresh-default 的 claude C 仍要求模型段(默认态比对的就是模型)",
  );
});

test("6P claude 的 fresh C 与 A 同口径:绑定前先建共享受控 thinking 默认档", () => {
  const fresh = readFileSync(new URL("./fresh-default.mjs", import.meta.url), "utf8");
  const claudeBlock = fresh.match(/async function claudeDefaultNativeState\(ctx\) \{[\s\S]*?\n\}/)?.[0] ?? "";
  assert.ok(claudeBlock.length > 0, "claudeDefaultNativeState 必须存在");
  const defaultIdx = claudeBlock.indexOf("ensureFixtureThinkingDefault(ctx)");
  const bindIdx = claudeBlock.indexOf("ensureClaudeBinding(ctx)");
  assert.ok(defaultIdx >= 0, "claude C 必须建立共享受控 thinking 默认档");
  assert.ok(bindIdx >= 0 && defaultIdx < bindIdx, "必须先建默认档再绑定(sync 才能投影 effortLevel)");
  // codex C 同口径(既有行为不回归)。
  const codexBlock = fresh.match(/async function codexDefaultNativeState\(ctx\) \{[\s\S]*?\n\}/)?.[0] ?? "";
  assert.ok(
    codexBlock.indexOf("ensureFixtureThinkingDefault(ctx)") >= 0 &&
      codexBlock.indexOf("ensureFixtureThinkingDefault(ctx)") < codexBlock.indexOf("ensureCodexBinding(ctx)"),
    "codex C 的先默认档后绑定顺序不得回归",
  );
});


// ─── Task 6P fix round 1(reviewer agent-37 Important)───
//
// claude 单跑回归:round 1 给 fresh C 加了共享受控 thinking 默认档
// (medium),但 runClaudeInstances(setup 相)没有同口径建立 —— 单跑
// `--scenario claude-*` 时 A 仍是厂商内置默认档(high),C=medium →
// fresh_default_unchanged 假。setup 相必须在 ensureFixtureProvider 后、
// ensureClaudeBinding 前加入同一幂等步骤(codexDefaultNativeState 同款
// 顺序);全矩阵下 codex 场景已建 → 空计划零写入,字段场景顺序不变。
test("6P fix round 1:runClaudeInstances 与 fresh C 同口径建立共享 thinking 默认档", () => {
  const src = readFileSync(new URL("./claude.mjs", import.meta.url), "utf8");
  const block = src.match(/export async function runClaudeInstances\(ctx\) \{[\s\S]*?\n\}/)?.[0] ?? "";
  assert.ok(block.length > 0, "runClaudeInstances 必须存在");
  const providerIdx = block.indexOf("ensureFixtureProvider(ctx)");
  const defaultIdx = block.indexOf("ensureFixtureThinkingDefault(ctx)");
  const bindIdx = block.indexOf("ensureClaudeBinding(ctx)");
  assert.ok(providerIdx >= 0, "setup 相必须先建 fixture provider");
  assert.ok(
    defaultIdx > providerIdx && bindIdx > defaultIdx,
    "setup 相必须 ensureFixtureProvider → ensureFixtureThinkingDefault → ensureClaudeBinding",
  );
  // 幂等性由 codexThinkingDefaultPlan 锁死(round 1 既有测试);此处钉
  // 全矩阵零写入的前提:字段场景(runClaudeField)不加该步骤,顺序不变。
  const fieldBlock = src.match(/export async function runClaudeField\(ctx, \{ field, target, mode = "forward" \}\) \{[\s\S]*?\n\}/)?.[0] ?? "";
  assert.ok(
    !fieldBlock.includes("ensureFixtureThinkingDefault"),
    "字段场景不重复建默认档(setup 相已建,空计划幂等由 plan 保证)",
  );
});


// ─── Task 6P fix round 4(Secondary;controller run 4d615b56896e)───
//
// claude 的 fresh C 与 codex 6N 同型失败:C run d7410298a2ab 的 app_log
// 字节级时间线 —— 20:16:32.426 watcher 发 idle emit,**298ms 后**
// (20:16:32.724)同一 pane 又有 output-flush(claude TUI 渲染)。投影轮询
// (waitIdle)只看「最后 emit 是 idle」,32.4x 就返回;model 探测在 flush
// 之后撞生产空闲闸 agent_runtime_not_idle(dto_error)—— 生产闸要的是
// 「晚于最后 output-flush 的新 idle emit」,旧边沿不放行。旧 settle
// (waitIdle,首探测前与探测间都没有边沿锚)两次都站在旧边沿上 → C 的
// model/thinking 双双 not_idle,permission 走状态栏读数不受影响。
test("fix round 4:run 4d615b56896e 的 C 时间线 —— 旧投影语义误放行,waitProbeIdleEdge 等新边沿", async () => {
  const { waitProbeIdleEdge } = await import("./idle-edge.mjs");
  const paneId = "a44037f2-b8d9-47c1-9679-25722e6e21ed"; // 实证 C pane
  // 实证序列(idle emit → 298ms 后同 pane flush,flush tabId 为前缀形态)。
  const idleEmit = { tag: "interaction_watch", payload: { event: "emit", kind: "idle", tab_id: paneId, agent_id: "claude-code" } };
  const lateFlush = { tag: "output-flush", payload: { tabId: paneId.slice(0, 8), bytes: 94, chunks: 2 } };
  // RED 侧复现:旧 settle(waitIdle 投影语义)只看「最后 emit 是 idle」,
  // 不看 flush 次序 —— 在实证序列上**零等待放行**,把探测送进 not_idle。
  const projectionStyleSettle = (lines) => {
    const emits = lines.filter((l) => l.tag === "interaction_watch" && l.payload?.event === "emit" && l.payload?.tab_id === paneId);
    return emits.at(-1)?.payload?.kind === "idle";
  };
  let content = [idleEmit, lateFlush].map((l) => JSON.stringify(l)).join("\n");
  assert.equal(projectionStyleSettle([idleEmit, lateFlush]), true, "旧投影语义在实证时间线上立即放行(=误放行复现)");
  // GREEN 侧:同一条时间线上,waitProbeIdleEdge 必须等到 flush 之后的新
  // idle emit(静止 idle 判定:最后 emit 是 idle 且晚于最后 flush)。
  let sleeps = 0;
  await waitProbeIdleEdge({
    logsDir: "/logs", paneId, timeoutMs: 5_000,
    listDir: () => ["app-2026-11-12.jsonl"],
    readLog: () => content,
    sleep: async () => {
      sleeps += 1;
      if (sleeps === 2) content += `\n${JSON.stringify(idleEmit)}`;
    },
  });
  assert.ok(sleeps >= 2, "旧 idle emit + 后续 flush 必须等到新边沿才放行");
});

test("fix round 4:claude fresh C 探测 settle 锚 waitProbeIdleEdge(首探测前 + 探测间)", () => {
  const fresh = readFileSync(new URL("./fresh-default.mjs", import.meta.url), "utf8");
  const block = fresh.match(/if \(agentId === "claude-code"\) \{[\s\S]*?\n    \}\n(?=    \/\/ Task 6L)/)?.[0] ?? "";
  assert.ok(block.length > 0, "fresh-default.mjs 的 claude C 分支必须存在");
  assert.ok(block.includes("waitProbeIdleEdge"), "claude C 探测 settle 必须锚 idle 边沿(waitProbeIdleEdge)");
  const probeIdx = block.indexOf("probeClaudeNativeFields(");
  assert.ok(probeIdx > 0, "probeClaudeNativeFields 调用必须存在");
  // 首探测前 settle:实证首探测(model)就撞闸 —— probeClaudeNativeFields
  // 调用之前必须有一次 settle 等待。
  assert.ok(
    block.lastIndexOf("await probeSettle", probeIdx) > 0,
    "首探测前必须等真实新 idle 边沿(实证:model 首探测即 not_idle)",
  );
  // 探测间 settle 注入 probeClaudeNativeFields;裸 waitIdle 不得再作探测 settle。
  assert.ok(/settle:\s*probeSettle/.test(block), "探测间 settle 必须接 probeSettle");
  const settleClause = block.match(/settle:\s*\(\)\s*=>\s*waitIdle/) ?? null;
  assert.equal(settleClause, null, "claude C 探测间不得再使用投影 waitIdle(旧边沿误放行)");
});


// ─── Task 6P fix round 5(Secondary;controller run 4fd33afac360)───
//
// C run dcd9286dff63(t0 = 20:36:29.486)字节级时间线,实证 round 4 的
// waitProbeIdleEdge 仍挡不住「preamble 期自发重画」竞态:
//   +19.562s  idle emit 20:36:49.048(watcher 签发注册表证明 seq=41)
//   +19.915s  waitProbeIdleEdge 返回(emit 晚于最后 flush)→ 首个 model
//             探测 invoke(WebDriver → 页面桥 → Rust)
//   +19.967s  C TUI 自发重画 flush 94B(2 chunks)—— **Rust 前置期间**
//             (写域 / 协调权威 / 目录 / 模型库读 / 帧读)到达,证明被清
//   +20.028s  探测空闲闸采样 → agent_runtime_not_idle(dto_error,113ms 快败)
//   +21.561s  busy emit;+29.560s 新 idle emit(证明重签 seq=42)
//   +29.574s  第二个探测(thinking)一次成功 —— 同一 idle 窗口 model 败
//             thinking 过;实证 claude C 的 idle 窗口仅 ~0.4s(idle emit
//             后 405ms/259ms 即有重画),而探测前置 + IPC 要吃 ~100ms+。
// 根因:waitProbeIdleEdge 只能保证「返回那一刻」边沿新鲜,管不到 Rust
// 闸真正采样帧之前的自发重画;日志边沿与注册表证明仍是两个源。修复:
// 探测被 not_idle 拒后,等 **dispatch 同源**的注册表证明重签
// (agent_runtime_idle_proof_now 的 sample_seq 晚于失败后锚点,
// codexIdleProofSettle 同款语义)再有界重试;agent 闭集扩 codex +
// claude-code(固定 model/thinking 证据用途)。
test("fix round 5:run 4fd33afac360 的 C 竞态时间线 —— 单次探测在 preamble 期 flush 后必败(RED 复现)", async () => {
  const { claudeIdleRetryProbe } = await import("./claude.mjs");
  assert.equal(typeof claudeIdleRetryProbe, "function", "claude.mjs 必须导出 claudeIdleRetryProbe(先 RED:当前不存在)");
  // 实证状态机:settle 返回后、preamble 期间到达自发重画 → 闸采样 not_idle。
  let flushed = false;
  let gateSampled = false;
  const singleShotProbe = async () => {
    // Rust 前置期间(模拟 ~50ms)flush 到达;闸采样时证明已被清。
    gateSampled = true;
    if (flushed) {
      const error = new Error("agent_runtime_not_idle");
      error.probeStage = "dto_error";
      throw error;
    }
    return "live-a";
  };
  flushed = true; // C TUI 自发重画已在 preamble 期落座(实证 +19.967s)
  gateSampled = false;
  await assert.rejects(singleShotProbe(), /agent_runtime_not_idle/, "RED:实证时间线上单次探测必败(= run 的 model=null/not_idle)");
  assert.equal(gateSampled, true);
});

test("fix round 5:claudeIdleRetryProbe —— not_idle 后等注册表证明重签(seq 前进)再重试成功", async () => {
  const { claudeIdleRetryProbe } = await import("./claude.mjs");
  const { codexIdleProofSettle } = await import("./codex.mjs");
  // 实证状态机复演:首探测撞 preamble 期 flush(证明被清),watcher 重签
  // (seq 41 → 42)后重试成功。settle 锚点 = 失败后首次成功读(此时无证明,
  // 锚 null),重签后任一新证明即放行 —— codexIdleProofSettle 同款语义。
  let phase = "flushed"; // preamble 期 flush 已打掉证明
  let seq = 41;          // 探测前旧证明序号(实证:emit 49.048 签发)
  let probeCalls = 0;
  const value = await claudeIdleRetryProbe({
    probe: async () => {
      probeCalls += 1;
      if (phase === "flushed") {
        const error = new Error("agent_runtime_not_idle");
        error.probeStage = "dto_error";
        throw error;
      }
      return "live-a";
    },
    idleProofSettle: () => codexIdleProofSettle({
      paneId: "pane-c",
      idleProof: async () => {
        if (phase === "flushed") {
          // 失败后首轮:证明已被清(实测形态)→ 锚 null。
          phase = "awaiting-resign";
          return { present: false, sample_seq: null };
        }
        // watcher 重签(实测:新 idle emit 时 seq 前进)。
        phase = "resigned";
        seq += 1;
        return { present: true, sample_seq: seq };
      },
      sleep: async () => {},
    }),
  });
  assert.equal(value, "live-a");
  assert.equal(probeCalls, 2, "首个 not_idle 后必须等 proof 重签再重试一次");
  assert.equal(seq, 42, "重试必须等「晚于失败后锚点」的新签发序号");
});

test("fix round 5:claudeIdleRetryProbe —— 非 not_idle 固定码零重试原样上抛", async () => {
  const { claudeIdleRetryProbe } = await import("./claude.mjs");
  let probeCalls = 0;
  let settleCalls = 0;
  await assert.rejects(
    claudeIdleRetryProbe({
      probe: async () => {
        probeCalls += 1;
        const error = new Error("agent_runtime_verify_failed");
        error.probeStage = "dto_error";
        throw error;
      },
      idleProofSettle: async () => { settleCalls += 1; },
    }),
    /agent_runtime_verify_failed/,
  );
  assert.equal(probeCalls, 1, "非 not_idle 固定码不得重试");
  assert.equal(settleCalls, 0, "非 not_idle 失败不得触发证明等待");
});

test("fix round 5:claudeIdleRetryProbe —— 有界:重试耗尽后把最后的 not_idle 原样上抛", async () => {
  const { claudeIdleRetryProbe } = await import("./claude.mjs");
  let probeCalls = 0;
  let settleCalls = 0;
  await assert.rejects(
    claudeIdleRetryProbe({
      probe: async () => {
        probeCalls += 1;
        const error = new Error("agent_runtime_not_idle");
        error.probeStage = "dto_error";
        throw error;
      },
      idleProofSettle: async () => { settleCalls += 1; },
      attempts: 2,
    }),
    /agent_runtime_not_idle/,
  );
  assert.equal(probeCalls, 2, "attempts=2 → 恰好两次探测(不无限重试)");
  assert.equal(settleCalls, 1, "每次失败(除最后一次)各等一次证明重签");
});

test("fix round 5:claudeIdleRetryProbe —— 参数校验(probe / idleProofSettle 必给)", async () => {
  const { claudeIdleRetryProbe } = await import("./claude.mjs");
  await assert.rejects(claudeIdleRetryProbe({ probe: null, idleProofSettle: async () => {} }), TypeError);
  await assert.rejects(claudeIdleRetryProbe({ probe: async () => "x", idleProofSettle: null }), TypeError);
});

test("fix round 5:fresh-default claude C 探测接线 —— not_idle 有界重试锚注册表证明重签(claude-code 闭集)", () => {
  const fresh = readFileSync(new URL("./fresh-default.mjs", import.meta.url), "utf8");
  const block = fresh.match(/if \(agentId === "claude-code"\) \{[\s\S]*?\n    \}\n(?=    \/\/ Task 6L)/)?.[0] ?? "";
  assert.ok(block.length > 0, "fresh-default.mjs 的 claude C 分支必须存在");
  // 重试接线:首个 model 探测的 preamble 期 flush 竞态(run 4fd33afac360)
  // 由「not_idle → 等注册表证明重签 → 有界重试」兜住;单次 UI apply、C
  // 每字段独立、waitProbeIdleEdge 的首探测前/探测间 settle 不变。
  assert.ok(block.includes("claudeIdleRetryProbe"), "claude C 探测必须接 not_idle 有界重试(claudeIdleRetryProbe)");
  assert.ok(block.includes("codexIdleProofSettle"), "重试等待必须锚注册表证明重签(codexIdleProofSettle)");
  assert.ok(
    block.includes('readOnly.idleProof(paneId, "claude-code")'),
    "claude C 的 idle proof 查询必须显式走 claude-code 闭集",
  );
  // round 4 的边沿 settle 保持原位(首探测前 + 探测间),语义不回退。
  const probeIdx = block.indexOf("probeClaudeNativeFields(");
  assert.ok(probeIdx > 0, "probeClaudeNativeFields 调用必须存在");
  assert.ok(block.lastIndexOf("await probeSettle", probeIdx) > 0, "首探测前 settle 必须保持");
  assert.ok(/settle:\s*probeSettle/.test(block), "探测间 settle 必须保持 probeSettle");
});

test("fix round 5:idle_proof 页面桥 —— agent 白名单恰好 {codex, claude-code},透传后端闭集", () => {
  const source = readFileSync(new URL("./verify-scope.mjs", import.meta.url), "utf8");
  const block = source.match(/case "idle_proof": \{[\s\S]*?\n      \}/)?.[0] ?? "";
  assert.ok(block.length > 0, "verify-scope.mjs 的 idle_proof 分支必须存在");
  assert.ok(/request\.agent \?\? "codex"/.test(block), "idle_proof 必须支持显式 agent(缺省 codex,兼容既有 codex 调用)");
  assert.ok(
    /agent !== "codex" && agent !== "claude-code"/.test(block),
    "idle_proof 页面桥白名单必须恰好 {codex, claude-code}(其余一律 read_only_rejected)",
  );
  assert.ok(/agentRuntimeIdleProofNow\(request\.pane_id, agent\)/.test(block), "agent 必须透传后端闭集校验");
});


// ─── Task 6Q(Secondary;run 2dae2227adcd)───
//
// 全矩阵收尾只剩 claude-thinking not_proven:A 的当轮基线探测撞
// `agent_runtime_not_idle`(阶段 dto_error,113ms 快败、零正文)→
// baseline=null → 前向零提交、返回 not_run(open_sequence=0);同 run 的
// fresh C(model/thinking/permission)与 claude 其它字段全部成功。
// 竞态与 6P fix round 5 的 C 完全同型:探测前置期间 pane 自发重画 flush
// 清掉注册表 Idle 证明,空闲闸采样 not_idle —— C 侧已由
// claudeIdleRetryProbe(仅 not_idle、最多 3 次、每次等 dispatch 同源的
// 注册表证明重签 sample_seq 前进)证明可恢复,但只接了 C。
// 本任务把同一套只读恢复复用到 A 的 model/thinking/permission 基线探测
// (probeClaudeBaseline —— runClaudeField / runClaudeSessionField 的
// 唯一基线入口,前向/返回两模式共用);不重试 UI apply、不放宽生产
// not_idle、返回目标与 C 比较口径不变。

/** 假只读桥:按 operation 分发,记录调用序列(端到端复演 readBridge 信封)。 */
function fakeReadBridge(handlers) {
  const calls = { operations: [] };
  const browser = {
    executeAsync: async (_fn, request) => {
      calls.operations.push(request.operation);
      const handler = handlers[request.operation];
      if (!handler) return { ok: false, code: "read_only_rejected", stage: "page_catch" };
      return handler(request);
    },
  };
  return { browser, calls };
}

test("6Q:probeClaudeBaseline 接线 —— not_idle 有界重试(model 走帧闸同源日志边沿,其余锚注册表证明)", () => {
  const source = readFileSync(new URL("./claude.mjs", import.meta.url), "utf8");
  const block = source.match(/export async function probeClaudeBaseline\(ctx, paneId, field = "model"\) \{[\s\S]*?\n\}/)?.[0] ?? "";
  assert.ok(block.length > 0, "claude.mjs 的 probeClaudeBaseline 必须存在");
  assert.ok(block.includes("claudeIdleRetryProbe"), "A 基线探测必须接 not_idle 有界重试(claudeIdleRetryProbe)");
  assert.ok(block.includes("codexIdleProofSettle"), "thinking/permission 的重试仍锚注册表证明重签(codexIdleProofSettle)");
  // b5c7f9667b30:model 在 Claude 启动后的重绘窗口里「证明重签了、现读 tail
  // 却已变」→ 三次 not_idle 耗尽。model 改用**与生产帧闸同源**的日志边沿
  // (idle emit 晚于最后一次 output-flush),复用 idle-edge.mjs,不是第三套
  // 等待逻辑;thinking/permission 的既有不变量不变。
  assert.ok(block.includes("waitProbeIdleEdge"), "model 的重试等待必须复用帧闸同源日志边沿(idle-edge.mjs)");
  assert.ok(block.includes("readProbeIdleEdge"), "重试必须锚定失败时刻之后的新 idle 边沿");
  assert.ok(/field === "model"[\s\S]{0,200}edgeSettle|edgeSettle[\s\S]{0,200}field === "model"/.test(block),
    "日志边沿等待只作用于 model(thinking/permission 保持 6Q 不变量)");
  assert.ok(
    block.includes("readOnly.idleProof(paneId, AGENT_ID)"),
    "A 的 idle proof 查询必须显式走 claude-code 闭集(与 C 同源)",
  );
  // 只读恢复只包原生探测本身:permission 的状态栏直读路径与
  // wrapProbeFailure 定案语义不得被重试改动。
  assert.ok(block.includes("readOnly.nativeFieldProbe(paneId, field)"), "重试必须包住当轮只读原生探测");
  assert.ok(block.includes("wrapProbeFailure(error)"), "重试耗尽后仍走 wrapProbeFailure 定案(not_proven 语义)");
});

test("6Q:A baseline not_idle 走有限恢复 —— 首探测撞闸,证明重签后重试成功(端到端假桥)", async () => {
  const { probeClaudeBaseline } = await import("./claude.mjs");
  const { ui } = await import("../webdriver-page.mjs");
  // run 2dae2227adcd 的 A 时间线形态:首个 thinking 探测 invoke 后 pane
  // 自发重画 flush → 证明被清 → not_idle;watcher 重签(present=true,
  // seq 前进)后同窗口第二次探测成功(C 侧实证同款)。
  let probeCalls = 0;
  let proofReads = 0;
  const { browser, calls } = fakeReadBridge({
    runtime_native_field: () => {
      probeCalls += 1;
      if (probeCalls === 1) return { ok: false, code: "agent_runtime_not_idle", stage: "dto_error" };
      return { ok: true, value: "medium" };
    },
    idle_proof: () => {
      proofReads += 1;
      // 失败后首轮:证明已被清(锚 null);次轮:watcher 重签 seq 前进。
      return proofReads === 1
        ? { ok: true, value: { present: false, sample_seq: null } }
        : { ok: true, value: { present: true, sample_seq: 42 } };
    },
  });
  const previous = ui.browser;
  ui.browser = browser;
  try {
    const result = await probeClaudeBaseline({ signal: undefined }, "pane-a", "thinking");
    assert.deepEqual(result, { baseline: "medium", baselineSource: "native_probe" });
    assert.equal(probeCalls, 2, "首个 not_idle 后必须等证明重签再重试一次(有限恢复)");
    assert.ok(proofReads >= 2, "重试前必须等 dispatch 同源的注册表证明重签(sample_seq 前进)");
    assert.deepEqual(
      calls.operations.filter((op) => op === "runtime_native_field").length,
      2,
      "恰好两次探测,不无限重试",
    );
  } finally {
    ui.browser = previous;
  }
});

test("6Q:A baseline 其它固定码零重试 —— verify_failed 原样定案,不触发证明等待", async () => {
  const { probeClaudeBaseline } = await import("./claude.mjs");
  const { ui } = await import("../webdriver-page.mjs");
  let probeCalls = 0;
  let proofReads = 0;
  const { browser } = fakeReadBridge({
    runtime_native_field: () => {
      probeCalls += 1;
      return { ok: false, code: "agent_runtime_verify_failed", stage: "dto_error" };
    },
    idle_proof: () => {
      proofReads += 1;
      return { ok: true, value: { present: true, sample_seq: 42 } };
    },
  });
  const previous = ui.browser;
  ui.browser = browser;
  try {
    await assert.rejects(
      probeClaudeBaseline({ signal: undefined }, "pane-a", "thinking"),
      (error) => {
        assert.equal(error.message, "verify_baseline_unknown", "探测失败定案语义不变(not_proven)");
        assert.equal(error.probeError, "agent_runtime_verify_failed", "原始固定码如实带出");
        return true;
      },
    );
    assert.equal(probeCalls, 1, "非 not_idle 固定码不得重试");
    assert.equal(proofReads, 0, "非 not_idle 失败不得触发证明等待");
  } finally {
    ui.browser = previous;
  }
});

test("87d3:claude model 基线对瞬时 verify_failed 有界重试(thinking 保持零重试)", async () => {
  // 真实 run 87d344afc694:只读 `/model` 探测撞上写闸身份观察窗口
  // (verify_failed / identity_observation_window_exceeded),一个 picker 帧
  // 都没读到(不是 20 模型首屏外)。只读探测有界重试一次/两次是安全的;
  // 重试只等短延迟,不臆造 idle 边沿。
  const { probeClaudeBaseline } = await import("./claude.mjs");
  const { ui } = await import("../webdriver-page.mjs");
  let probeCalls = 0;
  let proofReads = 0;
  const { browser, calls } = fakeReadBridge({
    runtime_native_field: () => {
      probeCalls += 1;
      if (probeCalls <= 2) return { ok: false, code: "agent_runtime_verify_failed", stage: "dto_error" };
      return { ok: true, value: "kaya/live-a" };
    },
    idle_proof: () => {
      proofReads += 1;
      return { ok: true, value: { present: true, sample_seq: 42 } };
    },
  });
  const previous = ui.browser;
  ui.browser = browser;
  try {
    const result = await probeClaudeBaseline({ signal: undefined }, "pane-a", "model");
    assert.deepEqual(result, { baseline: "kaya/live-a", baselineSource: "native_probe" });
    assert.equal(probeCalls, 3, "瞬时 verify_failed 后有限重试(共 3 次)");
    assert.equal(proofReads, 0, "verify_failed 重试只等短延迟,不读 idle 证明");
    assert.equal(
      calls.operations.filter((op) => op === "runtime_native_field").length,
      3,
      "重试次数有界,不无限重试",
    );
  } finally {
    ui.browser = previous;
  }
});

// 真实 run b5c7f9667b30:claude-model 的三次重试全部败在 not_idle(注册表
// 证明重签了,但「帧指纹签名的 proof + 现读 tail」在 Claude 启动后的延迟
// tip / warmup 重绘窗口里反复错位);同一 pane 稍后的 thinking 往返 3 次内
// 成功。C 侧早已用 **帧闸同源**的日志边沿(idle emit 晚于最后一次
// output-flush)做探测前置,这里给 A 的 model 补上同一条锚点。
function tempClaudeLogDir(t) {
  const root = mkdtempSync(join(tmpdir(), "kaya-claude-edge-"));
  const logs = join(root, ".kaya", "logs");
  mkdirSync(logs, { recursive: true });
  t.after(() => rmSync(root, { recursive: true, force: true }));
  return { root, logs };
}

function appendClaudeLog(logs, tag, payload) {
  const now = new Date();
  const name = `app-${now.toISOString().slice(0, 10)}.jsonl`;
  appendFileSync(join(logs, name), `${JSON.stringify({ ts: now.toISOString(), tag, level: "info", payload })}\n`);
}

function countIdleEmits(logs, paneId) {
  let n = 0;
  for (const name of readdirSync(logs)) {
    for (const line of readFileSync(join(logs, name), "utf8").split("\n")) {
      if (!line) continue;
      let parsed;
      try { parsed = JSON.parse(line); } catch { continue; }
      if (parsed.tag === "interaction_watch" && parsed.payload?.tab_id === paneId && parsed.payload?.kind === "idle") n += 1;
    }
  }
  return n;
}

test("b5c7:claude model 探测前等帧闸同源的静默 idle 边沿(不再首探即撞 not_idle)", async (t) => {
  const { probeClaudeBaseline } = await import("./claude.mjs");
  const { ui } = await import("../webdriver-page.mjs");
  const { root, logs } = tempClaudeLogDir(t);
  const paneId = "pane-a";
  // 先只有 flush(帧还在动),idle emit 150ms 后才到 —— 代表 Claude 启动后
  // 的延迟重绘。
  appendClaudeLog(logs, "output-flush", { tabId: paneId });
  setTimeout(() => appendClaudeLog(logs, "interaction_watch", { event: "emit", tab_id: paneId, kind: "idle" }), 150);
  let probeCalls = 0;
  let proofReads = 0;
  const { browser } = fakeReadBridge({
    runtime_native_field: () => {
      probeCalls += 1;
      return countIdleEmits(logs, paneId) > 0
        ? { ok: true, value: "kaya/live-a" }
        : { ok: false, code: "agent_runtime_not_idle", stage: "dto_error" };
    },
    idle_proof: () => {
      proofReads += 1;
      return { ok: true, value: { present: true, sample_seq: 100 + proofReads } };
    },
  });
  const previous = ui.browser;
  ui.browser = browser;
  try {
    const result = await probeClaudeBaseline({ signal: AbortSignal.timeout(5_000), runHome: root }, paneId, "model");
    assert.deepEqual(result, { baseline: "kaya/live-a", baselineSource: "native_probe" });
    assert.equal(probeCalls, 1, "必须先等 idle 边沿再探测(旧实现首探就撞 not_idle)");
  } finally {
    ui.browser = previous;
  }
});

test("b5c7:claude model 的 not_idle 重试等新的日志边沿,不靠注册表证明快跑", async (t) => {
  const { probeClaudeBaseline } = await import("./claude.mjs");
  const { ui } = await import("../webdriver-page.mjs");
  const { root, logs } = tempClaudeLogDir(t);
  const paneId = "pane-a";
  appendClaudeLog(logs, "output-flush", { tabId: paneId });
  appendClaudeLog(logs, "interaction_watch", { event: "emit", tab_id: paneId, kind: "idle" });
  // 第一次探测时只有 1 条 idle 边沿;第二次边沿在 200ms 后追加,探测只有
  // 见到第二条边沿才成功。
  setTimeout(() => appendClaudeLog(logs, "interaction_watch", { event: "emit", tab_id: paneId, kind: "idle" }), 200);
  let probeCalls = 0;
  let proofReads = 0;
  const { browser } = fakeReadBridge({
    runtime_native_field: () => {
      probeCalls += 1;
      return countIdleEmits(logs, paneId) >= 2
        ? { ok: true, value: "kaya/live-a" }
        : { ok: false, code: "agent_runtime_not_idle", stage: "dto_error" };
    },
    idle_proof: () => {
      proofReads += 1;
      return { ok: true, value: { present: true, sample_seq: 200 + proofReads } };
    },
  });
  const previous = ui.browser;
  ui.browser = browser;
  try {
    const result = await probeClaudeBaseline({ signal: AbortSignal.timeout(5_000), runHome: root }, paneId, "model");
    assert.deepEqual(result, { baseline: "kaya/live-a", baselineSource: "native_probe" });
    assert.equal(probeCalls, 2, "第二次探测必须等新的 idle 边沿");
    assert.equal(proofReads, 0, "model 的 not_idle 重试不再靠注册表证明重签(与 C 同源的日志边沿)");
  } finally {
    ui.browser = previous;
  }
});

test("6Q:A 三字段基线共用同一恢复 —— runClaudeField / runClaudeSessionField 仍只走 probeClaudeBaseline", () => {
  const source = readFileSync(new URL("./claude.mjs", import.meta.url), "utf8");
  const sessionBlock = source.match(/async function runClaudeSessionField\([\s\S]*?\n\}/)?.[0] ?? "";
  assert.ok(sessionBlock.length > 0, "runClaudeSessionField 必须存在");
  assert.ok(
    sessionBlock.includes("probeClaudeBaseline(ctx, aPane, field)"),
    "thinking/permission 的基线必须仍只经 probeClaudeBaseline(恢复在入口内,调用点不变)",
  );
  const fieldBlock = source.match(/export async function runClaudeField\(ctx, \{ field, target, mode = "forward" \}\) \{[\s\S]*?\n\}/)?.[0] ?? "";
  assert.ok(fieldBlock.length > 0, "runClaudeField 必须存在");
  const probeCalls = fieldBlock.match(/probeClaudeBaseline\(ctx, aPane\)/g) ?? [];
  assert.equal(probeCalls.length, 2, "model 的前向/返回基线都必须仍走 probeClaudeBaseline(前向一次、返回佐证一次)");
  // 红线:不得重试 UI apply、不得改返回目标闸。
  assert.ok(!sessionBlock.includes("claudeIdleRetryProbe"), "恢复不得外溢到 UI apply(apply 仍单次、不重试)");
  assert.ok(fieldBlock.includes("claudeReturnGoal({ returnTarget: ctx.returnTarget, candidates })"), "model 返回目标闸逐字不变");
});


// ─── 台账 248(2026-11-21)───
//
// Claude 首次 model 探测的 idle 边沿等待(固定 60s)此前超时抛通用的
// `wait_for_timeout:codex-probe-idle`,与探测本身的失败(写闸 / 区域缺失)
// 在错误分类上混在一起,场景报告分不出「60s 内没见到边沿」与「探测败了」。
// 修复:等待抛专属固定码 `verify_probe_idle_edge_timeout`(60s 上限、有界
// 轮询、abort 与重试纪律全部不变);等待不通过时原生 probe 零调用。
test("248:claude 首探测未过 idle 边沿 —— 专属固定码、not_proven、probe 零调用", async () => {
  // (a) 等待本身:虚拟时钟下一直 busy → 超时抛专属固定码。
  const { waitProbeIdleEdge } = await import("./idle-edge.mjs");
  const busyLine = { tag: "interaction_watch", payload: { event: "emit", kind: "busy", tab_id: "pane-a" } };
  let virtualNow = 0;
  await assert.rejects(
    waitProbeIdleEdge({
      logsDir: "/logs", paneId: "pane-a", timeoutMs: 1_000,
      listDir: () => ["app-2026-11-12.jsonl"],
      readLog: () => JSON.stringify(busyLine),
      sleep: async () => { virtualNow += 500; },
      now: () => virtualNow,
    }),
    /verify_probe_idle_edge_timeout/,
  );

  // (b) 接线:model 首探测前先等边沿,原生 probe 调用排在其后 —
  // 等待抛错时 probe 一次都不会发生(源码顺序锁定,与 6Q 同风格)。
  const source = readFileSync(new URL("./claude.mjs", import.meta.url), "utf8");
  const block = source.match(/export async function probeClaudeBaseline\(ctx, paneId, field = "model"\) \{[\s\S]*?\n\}/)?.[0] ?? "";
  assert.ok(block.length > 0, "claude.mjs 的 probeClaudeBaseline 必须存在");
  const waitIdx = block.indexOf("await waitProbeIdleEdge({ logsDir, paneId, signal: ctx.signal })");
  const probeIdx = block.indexOf("readOnly.nativeFieldProbe(paneId, field)");
  assert.ok(waitIdx > 0, "model 首探测前必须等 idle 边沿(waitProbeIdleEdge)");
  assert.ok(
    probeIdx > waitIdx,
    "原生 probe 必须排在首探测边沿等待之后(等待失败 = probe 零调用)",
  );

  // (c) 报告分类:固定码逐字带出;字段判定链里只有「数据层明确证明目标在
  // 闭集外」才是 unsupported —— 边沿等待超时是 not_proven,与探测失败的
  // 固定码在报告里可区分。
  const { scenarioFailure, kimiFieldResult } = await import("../../../scripts/dev-verify.mjs");
  assert.equal(
    scenarioFailure(new Error("verify_probe_idle_edge_timeout")),
    "verify_probe_idle_edge_timeout",
  );
  const result = kimiFieldResult("kimi-model", { ok: false, failure: "verify_probe_idle_edge_timeout" }, {
    diffCount: 0,
    violations: [],
    verifyEvents: { counts: new Map([["runtime_open_sequence", 1]]), rejected: [] },
    freshDefault: { default_native_state: "default" },
  });
  assert.equal(result.result, "not_proven");
  assert.equal(result.error, "verify_probe_idle_edge_timeout");
});
