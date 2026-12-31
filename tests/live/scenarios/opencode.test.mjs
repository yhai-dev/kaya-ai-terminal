// Task 6L: opencode model 字段场景的 Node 契约测试 + 页面 scenario 源文本
// tripwire(Node-only 边界锁死)。真实链路见 npm run dev:verify。
// Task 6M:追加 thinking / Permission 的基线 / 目标 / 有效集合契约测试。
//
// OpenCode 状态栏**有**模型段(完整行锚点形态,`provider 名 (模型 id)`
// 后跟 provider 名)—— 前向基线 / fresh C 的「默认未变」优先取生产
// watcher 的新鲜状态栏;状态栏读不到(窄终端紧凑布局 / 首页视图状态行
// 不在尾部窗口)时回落当轮只读原生探测(重开 `/models` 对话框读「当前
// 模型」行的 `●`,反查目录行得别名)。绑定兜底(裸模型 id)**不是**当轮
// 真实证据:锚点形态映射天然拒收裸 id。
// thinking / Permission 段也在状态栏上(catalog status_patterns 的真实屏
// 幕解析):thinking 有已选 variant 时直接用状态栏读数;未选 variant 时
// 基线 = 「当前模型完整行锚点 + 绑定身份 + 有效集合」均可核验时的生产
// 默认首项(绝不按共享词表猜);Permission 当前模式未知不盲按。
import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync, existsSync } from "node:fs";
import {
  AGENT_ID,
  OPENCODE_FIELDS,
  OPENCODE_PERMISSION_LEVELS,
  OPENCODE_THINKING_LEVELS,
  opencodeAliasForSegment,
  opencodeEffectiveThinkingSet,
  opencodeEffortsOfModel,
  opencodeModelGoal,
  opencodePendingIsolationNeeded,
  opencodeReturnGoal,
  probeOpencodeNativeFields,
  resolveOpencodeBaseline,
  resolveOpencodeFieldTarget,
  resolveOpencodePermissionBaseline,
  resolveOpencodeThinkingBaseline,
} from "./opencode.mjs";
import { SCENARIOS } from "./registry.mjs";
import { CONFIG_ALLOWLISTS, allowlistViolations } from "./evidence.mjs";
import { scenarioBoundaryViolations } from "./boundary.mjs";

const ROWS = [
  { provider_id: "p1", model_id: "live-a", alias: "kaya/live-a", display_name: "isolated mock (live-a)" },
  { provider_id: "p1", model_id: "live-b", alias: "kaya/live-b", display_name: "isolated mock (live-b)" },
];

// —— 配置边界:opencode 的运行态白名单(逐条来自 native_harness.py 的
// OPENCODE_CONFIG_ALLOWLIST,2026-11-06 隔离环境 OpenCode 1.19.5 真机验收
// 的已证明生产者;锚定到 opencode 自己的目录,比 python 的子串口径更严)——
// `opencode.json`(全局默认模型 / provider 配置)**永远不是**运行态:字段
// 窗口内出现变化即违规;`.local/share|opencode` / `.local/state|opencode` /
// `.cache|opencode` 是 opencode 的 XDG 数据 / 状态 / 缓存目录(同源证据)。
test("opencode 白名单:运行态通过,opencode.json 与未知路径都是违规", () => {
  const list = CONFIG_ALLOWLISTS.opencode;
  for (const prefix of [
    ".config/opencode/log/",
    ".config/opencode/cache/",
    ".config/opencode/storage/",
    ".config/opencode/data/",
    ".config/opencode/sessions/",
    ".config/opencode/share/",
    ".config/opencode/state/",
    ".local/share/opencode/",
    ".local/state/opencode/",
    ".cache/opencode/",
  ]) {
    assert.ok(list.includes(prefix), `${prefix} 必须在白名单里`);
  }
  assert.ok(!list.includes(".config/opencode/opencode.json"), "opencode.json 是配置,不是运行态");
  assert.ok(!list.some((p) => p === ".config/opencode/"), "不宽免整个配置目录");
  // 允许的:实证运行态路径。
  assert.deepEqual(
    allowlistViolations("opencode", [
      { path: ".config/opencode/log/debug.log" },
      { path: ".config/opencode/storage/project/x.json" },
      { path: ".local/share/opencode/storage/session/y.json" },
      { path: ".local/state/opencode/state.json" },
      { path: ".cache/opencode/blob/z" },
    ]),
    [],
  );
  // 不允许的:opencode.json、配置根内未知路径、配置根之外未知路径。
  assert.deepEqual(
    allowlistViolations("opencode", [
      { path: ".config/opencode/opencode.json" },
      { path: ".config/opencode/unknown.json" },
      { path: ".config/opencode/project/x.json" },
      { path: ".local/share/other-app/x.json" },
    ]),
    [
      ".config/opencode/opencode.json",
      ".config/opencode/unknown.json",
      ".config/opencode/project/x.json",
      ".local/share/other-app/x.json",
    ],
  );
});

// —— 场景闭集 ——
test("opencode 的 model / thinking / Permission 双向场景与 setup 相在场景闭集里", () => {
  for (const id of [
    "opencode-instances",
    "opencode-model", "opencode-model-return",
    "opencode-thinking", "opencode-thinking-return",
    "opencode-permission", "opencode-permission-return",
    "fresh-default-opencode",
  ]) {
    assert.ok(SCENARIOS.has(id), `${id} 必须在场景闭集里`);
  }
});

test("opencode 场景覆盖 model / thinking / Permission 三个字段(Task 6M)", () => {
  assert.equal(AGENT_ID, "opencode");
  assert.deepEqual(OPENCODE_FIELDS, ["model", "thinking", "permission"]);
});

// —— 数据层闭集(唯一来源 runtime_field_options.json 的同一词表)——
test("opencode 闭集与 runtime_field_options.json 单一来源逐字一致(tripwire)", () => {
  const options = JSON.parse(readFileSync(
    new URL("../../../crates/kaya-core/data/runtime_field_options.json", import.meta.url), "utf8"));
  assert.deepEqual([...OPENCODE_THINKING_LEVELS], options.opencode.thinking);
  assert.deepEqual([...OPENCODE_PERMISSION_LEVELS], options.opencode.permission);
});

// —— 状态栏模型段 → 目录行别名(锚点形态映射;绑定兜底拒收)——
test("状态栏段映射:完整行锚点段唯一命中目录行 → 别名", () => {
  assert.equal(
    opencodeAliasForSegment("isolated mock (live-a) isolated mock", ROWS),
    "kaya/live-a",
  );
  assert.equal(
    opencodeAliasForSegment("isolated mock (live-b) isolated mock", ROWS),
    "kaya/live-b",
  );
  // 逐字等于锚点(无 provider 后缀)同样认。
  assert.equal(opencodeAliasForSegment("isolated mock (live-a)", ROWS), "kaya/live-a");
});

test("状态栏段映射:裸模型 id(绑定兜底形态)不是当轮真实证据 → 拒收", () => {
  assert.equal(opencodeAliasForSegment("live-a", ROWS), null);
  assert.equal(opencodeAliasForSegment("live-b", ROWS), null);
});

test("状态栏段映射:零命中 / 多命中 / 空串 → null(不猜)", () => {
  assert.equal(opencodeAliasForSegment("something else entirely", ROWS), null);
  // 两个目录行互为前缀锚点(live-a 的锚点是 live-b 锚点的前缀)→ 多命中拒收。
  const prefixRows = [
    { alias: "kaya/x", display_name: "p (m)" },
    { alias: "kaya/y", display_name: "p (m) extra" },
  ];
  assert.equal(opencodeAliasForSegment("p (m) extra p", prefixRows), null);
  assert.equal(opencodeAliasForSegment("", ROWS), null);
  assert.equal(opencodeAliasForSegment(null, ROWS), null);
});

// —— 基线解析(纯函数)——
//
// brief:基线优先新鲜状态栏完整行锚点;不足时用 `/models` 的 `●` 只读
// 探测。绑定兜底(裸模型 id)**绝不**冒充基线(映射拒收后回落探测)。
test("基线解析:状态栏锚点段映射成功 → 基线 = 别名(来源 status_bar)", () => {
  const plan = resolveOpencodeBaseline({
    observed: "isolated mock (live-a) isolated mock",
    rows: ROWS,
  });
  assert.equal(plan.baseline, "kaya/live-a");
  assert.equal(plan.baselineSource, "status_bar");
});

test("基线解析:状态栏是绑定兜底(裸 id)→ 回落只读原生探测", () => {
  const probed = resolveOpencodeBaseline({
    observed: "live-a",
    probed: "kaya/live-a",
    rows: ROWS,
  });
  assert.equal(probed.baseline, "kaya/live-a");
  assert.equal(probed.baselineSource, "native_probe");
  // 两侧都缺 → 基线不可知(不猜)。
  assert.throws(
    () => resolveOpencodeBaseline({ observed: "live-a", probed: null, rows: ROWS }),
    /verify_baseline_unknown/,
  );
  // 探测返回 unknown(读到真实值但不在闭集)→ 不可作为往返锚点。
  assert.throws(
    () => resolveOpencodeBaseline({ observed: null, probed: "unknown", rows: ROWS }),
    /verify_baseline_not_returnable/,
  );
});

// —— 目标解析(纯函数)——
test("目标解析:基线缺失 → 基线不可知(零提交)", () => {
  assert.throws(
    () => opencodeModelGoal({
      requested: "kaya/live-b",
      baseline: null,
      options: ["kaya/live-a", "kaya/live-b"],
    }),
    /verify_baseline_unknown/,
  );
});

test("目标解析:目标不在候选集合 → 数据层证明不在闭集(零写入)", () => {
  assert.throws(
    () => opencodeModelGoal({
      requested: "kaya/live-c",
      baseline: "kaya/live-a",
      options: ["kaya/live-a", "kaya/live-b"],
    }),
    /verify_target_not_in_closed_set/,
  );
});

test("目标解析:候选集合读不出来 → 读失败(不是闭集判定)", () => {
  assert.throws(
    () => opencodeModelGoal({
      requested: "kaya/live-b",
      baseline: "kaya/live-a",
      options: [],
    }),
    /read_only_failed/,
  );
});

test("目标解析:前向允许在「目标 == 基线」时换一个候选;目标 ≠ 基线原样取", () => {
  assert.equal(
    opencodeModelGoal({
      requested: "kaya/live-b",
      baseline: "kaya/live-a",
      options: ["kaya/live-a", "kaya/live-b"],
    }),
    "kaya/live-b",
  );
  assert.equal(
    opencodeModelGoal({
      requested: "kaya/live-a",
      baseline: "kaya/live-a",
      options: ["kaya/live-a", "kaya/live-b"],
    }),
    "kaya/live-b",
  );
  assert.throws(
    () => opencodeModelGoal({
      requested: "kaya/live-a",
      baseline: "kaya/live-a",
      options: ["kaya/live-a", "kaya/live-b"],
      allowSubstitute: false,
    }),
    /verify_no_change_target/,
  );
});

// —— 返回目标闸(standalone return 缺 baseline 零提交)——
test("返回目标闸:缺 returnTarget(standalone return)→ 零提交 not_proven", () => {
  assert.throws(
    () => opencodeReturnGoal({ returnTarget: null, candidates: ["kaya/live-a", "kaya/live-b"] }),
    /verify_baseline_unknown/,
  );
  assert.throws(
    () => opencodeReturnGoal({ returnTarget: "", candidates: ["kaya/live-a", "kaya/live-b"] }),
    /verify_baseline_unknown/,
  );
  assert.throws(
    () => opencodeReturnGoal({ candidates: ["kaya/live-a", "kaya/live-b"] }),
    /verify_baseline_unknown/,
  );
});

test("返回目标闸:returnTarget 不在候选集合 → 数据层证明不可选(零写入)", () => {
  assert.throws(
    () => opencodeReturnGoal({ returnTarget: "kaya/live-c", candidates: ["kaya/live-a", "kaya/live-b"] }),
    /verify_target_not_in_closed_set/,
  );
});

test("返回目标闸:有当轮前向 baseline 且仍在候选集合里才允许(原样返回,不替换)", () => {
  assert.equal(
    opencodeReturnGoal({ returnTarget: "kaya/live-a", candidates: ["kaya/live-a", "kaya/live-b"] }),
    "kaya/live-a",
  );
});

// —— 有效集合与 thinking / Permission 基线(纯函数;Task 6M)——
test("有效集合:生产同一规则(trim/lowercase → 闭集过滤 → 去重 → 字典序)", () => {
  assert.deepEqual(
    opencodeEffectiveThinkingSet([" Low ", "high", "low", "xhigh", "turbo", "HIGH", "  "]),
    ["high", "low", "xhigh"],
    "turbo 在 OpenCode 闭集外必须被过滤;首项按字典序,不按共享词表",
  );
  assert.deepEqual(opencodeEffectiveThinkingSet([]), []);
  assert.deepEqual(opencodeEffectiveThinkingSet(null), []);
  assert.deepEqual(opencodeEffectiveThinkingSet(["minimal", "max"]), ["max", "minimal"]);
});

// —— 字段隔离(队列残留判定;Task 6M fix round 2)——
//
// 根因钉在 `src/lib/__tests__/agentRuntimeConfig.test.ts`(「失败字段的
// 待生效意图保留在队列,下一次保存会把它 merge 进 dispatch」):thinking
// 失败后残留 {thinking} intent,permission 保存 merge 成
// {thinking, permission} —— controller run 9f14505e7887 实测 permission
// 没有独立执行(open_sequence=0)。场景在提交前必须经生产弹窗的「取消
// 待生效」按钮清掉残留,使本次提交只含本场景字段。
test("字段隔离:队列有残留 pending(上一失败字段)→ 提交前必须清理", () => {
  // error 相位的失败意图(thinking 失败后残留)。
  assert.equal(
    opencodePendingIsolationNeeded({ phase: "error", changes: { thinking: "xhigh" } }),
    true,
  );
  // 其它相位但队列仍有 outstanding(防御形态)。
  assert.equal(
    opencodePendingIsolationNeeded({ phase: "pending", changes: { permission: "plan" } }),
    true,
  );
  // 干净队列 / 残留已清 → 零 UI 操作,直接提交。
  assert.equal(opencodePendingIsolationNeeded(null), false);
  assert.equal(opencodePendingIsolationNeeded(undefined), false);
  assert.equal(opencodePendingIsolationNeeded({ phase: "pending", changes: {} }), false);
  assert.equal(opencodePendingIsolationNeeded({ phase: "applying", changes: {} }), false);
  assert.equal(opencodePendingIsolationNeeded("not-an-object"), false);
});

test("字段隔离:opencode 场景源码经生产「取消待生效」按钮清残留(tripwire)", () => {
  const src = readFileSync(new URL("./opencode.mjs", import.meta.url), "utf8");
  // 必须经生产弹窗的取消待生效按钮(testid 与 AgentRuntimeConfigDialog
  // 逐字一致),不得自由 invoke 清队列。
  assert.ok(
    src.includes("agent-runtime-config-cancel-pending-"),
    "opencode.mjs 必须经生产「取消待生效」按钮清理残留 pending",
  );
  // 清理入口必须包住所有字段提交(model + thinking / Permission 两条路)。
  assert.ok(
    /applyOpencodeField/.test(src),
    "opencode.mjs 必须经 applyOpencodeField 包装提交(统一隔离入口)",
  );
});

// —— 有效集合取值:生产同值优先(Task 6M fix round 1,reviewer Important)——
//
// 生产 `resolve_runtime_thinking_efforts` 用的是
// `effective_thinking_efforts_with_catalog`(supports_thinking 门控 →
// 显式非空优先,否则目录蒸馏);`model_library_list` wire 的
// `effective_thinking_efforts` 正是这个读路径填好的生产同值。只看裸
// `thinking_efforts` 会把目录蒸馏行误报 verify_baseline_unknown。
test("有效集合取值:优先生产同值 effective_thinking_efforts(目录蒸馏行必须可用)", () => {
  // 目录蒸馏行:裸 thinking_efforts 为空,effective 带蒸馏值 —— 旧实现
  // 只看裸字段,这类行取不到集合 → 基线被误报不可知。
  assert.deepEqual(
    opencodeEffortsOfModel({ thinking_efforts: [], effective_thinking_efforts: ["low", "high"] }),
    ["low", "high"],
  );
  // 两个字段并存时以 effective 为准(显式声明被规范化后的生产同值)。
  assert.deepEqual(
    opencodeEffortsOfModel({ thinking_efforts: ["xhigh"], effective_thinking_efforts: ["medium"] }),
    ["medium"],
  );
  // effective 缺省(wire 未带该字段)→ 裸字段回退。
  assert.deepEqual(
    opencodeEffortsOfModel({ thinking_efforts: ["low", "high"] }),
    ["low", "high"],
  );
  // effective 为空数组(生产 supports_thinking 门控的合法结果)→ 原样
  // 使用,不被裸字段掩盖(与生产同值优先一致;空集合 → 基线不可知)。
  assert.deepEqual(
    opencodeEffortsOfModel({ thinking_efforts: ["low"], effective_thinking_efforts: [] }),
    [],
  );
  // 两个字段都不可核验 → null。
  assert.equal(opencodeEffortsOfModel({}), null);
  assert.equal(opencodeEffortsOfModel(null), null);
});

test("目录蒸馏行的生产默认首项可用于基线(default_first,不误报不可知)", () => {
  // 旧实现:裸字段为空 → efforts=null → verify_baseline_unknown(误报)。
  const efforts = opencodeEffortsOfModel({
    thinking_efforts: [],
    effective_thinking_efforts: ["low", "medium", "high", "xhigh"],
  });
  const plan = resolveOpencodeThinkingBaseline({ observed: null, efforts, bindingReady: true });
  assert.deepEqual(plan, { baseline: "high", baselineSource: "default_first" });
});

test("thinking 基线:已选 variant → 状态栏;未选 variant → 生产默认首项(来源 default_first)", () => {
  const observed = resolveOpencodeThinkingBaseline({ observed: "xhigh" });
  assert.deepEqual(observed, { baseline: "xhigh", baselineSource: "status_bar" });
  // 当前 fixture 预计 high(lexicographic 首项),但必须当轮计算。
  const defaulted = resolveOpencodeThinkingBaseline({
    observed: null,
    efforts: ["low", "medium", "high", "xhigh"],
    bindingReady: true,
  });
  assert.deepEqual(defaulted, { baseline: "high", baselineSource: "default_first" });
});

test("thinking 基线:未选 variant 时「当前模型身份 + 绑定 + 有效集合」缺一不可(不猜)", () => {
  // 绑定身份不可核验 → 基线不可知(零提交)。
  assert.throws(
    () => resolveOpencodeThinkingBaseline({ observed: null, efforts: ["low", "high"], bindingReady: false }),
    /verify_baseline_unknown/,
  );
  // 绑定可核验但有效集合为空(当前模型身份 / 集合不可核验)→ 基线不可知。
  assert.throws(
    () => resolveOpencodeThinkingBaseline({ observed: null, efforts: null, bindingReady: true }),
    /verify_baseline_unknown/,
  );
  assert.throws(
    () => resolveOpencodeThinkingBaseline({ observed: null, efforts: [], bindingReady: true }),
    /verify_baseline_unknown/,
  );
});

test("Permission 基线:状态栏模式段是当轮真实证据;当前模式未知不盲按", () => {
  assert.deepEqual(resolveOpencodePermissionBaseline({ observed: "build" }), {
    baseline: "build",
    baselineSource: "status_bar",
  });
  assert.throws(() => resolveOpencodePermissionBaseline({ observed: null }), /verify_baseline_unknown/);
  assert.throws(() => resolveOpencodePermissionBaseline({ observed: "" }), /verify_baseline_unknown/);
});

test("字段目标:基线不在生产候选集合 → 不可作为返回锚点(零提交)", () => {
  assert.throws(
    () => resolveOpencodeFieldTarget({
      requested: "xhigh",
      baseline: "turbo",
      options: ["low", "medium", "high", "xhigh"],
    }),
    /verify_baseline_not_returnable/,
  );
  assert.throws(
    () => resolveOpencodeFieldTarget({ requested: "xhigh", baseline: null, options: ["high", "xhigh"] }),
    /verify_baseline_not_returnable/,
  );
});

test("字段目标:目标不在候选集合 → 数据层证明不在闭集(零写入);读不到 → 读失败", () => {
  assert.throws(
    () => resolveOpencodeFieldTarget({
      requested: "ultra",
      baseline: "high",
      options: ["low", "medium", "high", "xhigh"],
    }),
    /verify_target_not_in_closed_set/,
  );
  assert.throws(
    () => resolveOpencodeFieldTarget({ requested: "plan", baseline: "build", options: [] }),
    /read_only_failed/,
  );
});

test("字段目标:前向允许「目标 == 基线」时换候选;返回不替换(替换等于没返回)", () => {
  const options = ["low", "medium", "high", "xhigh"];
  assert.equal(
    resolveOpencodeFieldTarget({ requested: "xhigh", baseline: "high", options }),
    "xhigh",
  );
  assert.equal(
    resolveOpencodeFieldTarget({ requested: "high", baseline: "high", options }),
    "low",
    "前向无变化提交时换一个候选(生产顺序)",
  );
  assert.throws(
    () => resolveOpencodeFieldTarget({ requested: "high", baseline: "high", options, allowSubstitute: false }),
    /verify_no_change_target/,
  );
});

// —— fresh C 的当轮证据收集 ——
const EMPTY3 = { model: null, thinking: null, permission: null };

test("fresh C 探测:状态栏锚点段优先(不触发 probe),来源标 status_bar", async () => {
  const calls = [];
  const { values, errors, sources } = await probeOpencodeNativeFields(
    async (field) => {
      calls.push(field);
      return "kaya/live-a";
    },
    {
      observed: {
        model: "isolated mock (live-a) isolated mock",
        thinking: "high",
        permission: "build",
      },
      rows: ROWS,
    },
  );
  assert.deepEqual(calls, [], "三个字段的状态栏读数都可用时不得触发原生 probe");
  assert.deepEqual(values, { model: "kaya/live-a", thinking: "high", permission: "build" });
  assert.deepEqual(errors, EMPTY3);
  assert.deepEqual(sources, { model: "status_bar", thinking: "status_bar", permission: "status_bar" });
});

test("fresh C 探测:状态栏缺失 / 绑定兜底形态 → 回落原生 probe(不伪填)", async () => {
  const calls = [];
  const fallback = await probeOpencodeNativeFields(
    async (field) => {
      calls.push(field);
      return "kaya/live-a";
    },
    { observed: { model: "live-a" }, rows: ROWS },
  );
  // model 段是绑定兜底形态 → 回落 probe;thinking / Permission 没有可回落
  // 的探测,缺值如实记录(不盲按、不伪填)。
  assert.deepEqual(calls, ["model"], "绑定兜底形态(裸 id)不得冒充 C 证据");
  assert.deepEqual(fallback.values, { model: "kaya/live-a", thinking: null, permission: null });
  assert.deepEqual(fallback.sources, { model: "native_probe", thinking: null, permission: null });
  const missing = await probeOpencodeNativeFields(async () => "kaya/live-a", { observed: { model: "" }, rows: ROWS });
  assert.equal(missing.values.model, "kaya/live-a");
  assert.equal(missing.sources.model, "native_probe");
});

test("fresh C 探测:thinking 未选 variant → 生产默认首项证据(来源 default_first)", async () => {
  const calls = [];
  const { values, sources } = await probeOpencodeNativeFields(
    async (field) => {
      calls.push(field);
      return "kaya/live-a";
    },
    {
      observed: {
        model: "isolated mock (live-a) isolated mock",
        thinking: null,
        permission: "build",
      },
      rows: ROWS,
      bindingReady: true,
      effortsFor: async () => [" Low ", "high", "low", "xhigh", "turbo"],
    },
  );
  // 生产同一规则:trim/lowercase → 闭集过滤(turbo 出集)→ 去重 → 字典序,
  // 首项 = high(绝不按共享词表猜)。
  assert.deepEqual(calls, [], "结构化默认证据不触发原生 probe");
  assert.deepEqual(values, { model: "kaya/live-a", thinking: "high", permission: "build" });
  assert.deepEqual(sources, { model: "status_bar", thinking: "default_first", permission: "status_bar" });
});

test("fresh C 探测:thinking 未选 variant 但绑定身份不可核验 → 缺值不伪填", async () => {
  const { values, sources } = await probeOpencodeNativeFields(async () => "x", {
    observed: { model: "isolated mock (live-a) isolated mock", thinking: null, permission: "build" },
    rows: ROWS,
    bindingReady: false,
    effortsFor: async () => ["low", "high"],
  });
  assert.equal(values.thinking, null, "绑定身份不可核验时不得猜默认首项");
  assert.equal(sources.thinking, null);
});

test("fresh C 探测:固定错误码过闭集,自由文本不外泄;阶段码闭集外归 null", async () => {
  const fixed = new Error("agent_runtime_not_idle");
  fixed.probeStage = "dto_error";
  const { values, errors, stages } = await probeOpencodeNativeFields(async () => {
    throw fixed;
  });
  assert.deepEqual(values, EMPTY3);
  assert.deepEqual(errors, { model: "agent_runtime_not_idle", thinking: null, permission: null });
  assert.deepEqual(stages, { model: "dto_error", thinking: null, permission: null });
  const free = new Error("some terminal text");
  free.probeStage = "not_a_stage";
  const outcome = await probeOpencodeNativeFields(async () => {
    throw free;
  });
  assert.deepEqual(outcome.errors, { model: "read_only_failed", thinking: null, permission: null });
  assert.deepEqual(outcome.stages, { model: null, thinking: null, permission: null });
});

// —— 页面 scenario 的架构边界(tripwire)——
test("opencode 场景不读运行 HOME、不做 Node-only 证据裁决、不起子进程", () => {
  const url = new URL("./opencode.mjs", import.meta.url);
  if (!existsSync(url)) return;
  const src = readFileSync(url, "utf8");
  for (const token of scenarioBoundaryViolations(src)) {
    assert.ok(false, `opencode.mjs must not contain boundary-violating token ${token}`);
  }
});

// —— 基线诚实性(tripwire)——
//
// 绑定兜底(裸模型 id)不是当轮真实证据:opencode.mjs 不得把基线标成
// projection,也不得按裸模型 id 反查目录行冒充当轮证据。
test("基线诚实性:绑定兜底/裸 id 反查不得冒充当轮证据(源码 tripwire)", () => {
  const src = readFileSync(new URL("./opencode.mjs", import.meta.url), "utf8");
  assert.ok(!src.includes("binding_fallback"), "opencode.mjs 不得出现 binding_fallback 基线");
  assert.ok(
    !src.includes('baselineSource: "projection"'),
    "opencode.mjs 不得把基线标成 projection",
  );
  // 不得按裸模型 id 直接反查目录行(那是绑定兜底形态,不是屏幕证据)。
  assert.ok(
    !/model_id\s*===\s*(value|segment|observed)/.test(src),
    "opencode.mjs 不得按裸模型 id 反查目录行冒充状态栏证据",
  );
});
