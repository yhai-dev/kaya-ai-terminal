// fetch-provider-catalog.mjs 蒸馏规则的离线测试(node --test;scripts/ 目录无
// vitest 惯例,node 内置 test runner 零依赖)。
// 覆盖:协议族过滤(只收 openai 系 / anthropic 系 npm 包,且 api 非空)、
// vision 由 modalities.input 含 "image" 蒸馏(不含则省略该键)、
// input_modalities / thinking_efforts 词表过滤与固定顺序、
// context_window / max_output_tokens 由 limit.context / limit.output 蒸馏
// (缺失 / 非法则省略该键)、providers 按 id 排序、产物带 version / generated_at。
import { test } from "node:test";
import assert from "node:assert/strict";
import { distill } from "./fetch-provider-catalog.mjs";

const provider = (models, extra = {}) => ({
  name: "Acme",
  npm: "@ai-sdk/openai",
  api: "https://api.acme.example/v1",
  models,
  ...extra,
});

test("distill 只保留协议兼容且 api 非空的供应商", () => {
  const out = distill({
    "opencode-go": { name: "OpenCode Go", npm: "@ai-sdk/openai-compatible",
      api: "https://opencode.ai/inference/go/v1",
      models: { "glm-5.2": { modalities: { input: ["text", "image"] } }, "kimi-k3": {} } },
    "groq": { name: "Groq", npm: "@ai-sdk/groq", api: null, models: {} },
    "freemodel": { name: "FreeModel", npm: "@ai-sdk/anthropic",
      api: "https://cc.freemodel.dev/v1", models: { "m1": {} } },
  });
  // 注:brief 原始 fixture 期望 ["opencode-go", "freemodel"](插入序),
  // 与 test 2 标题及 Step 3 的「按 id 排序」矛盾;此处按排序口径修正。
  const ids = out.providers.map((p) => p.id);
  assert.deepEqual(ids, ["freemodel", "opencode-go"]);
  const go = out.providers[1];
  assert.equal(go.family, "openai");
  assert.deepEqual(go.models, [
    { id: "glm-5.2", vision: true, input_modalities: ["text", "image"] },
    { id: "kimi-k3" },
  ]);
  assert.equal(out.providers[0].family, "anthropic");
});

test("distill 输出按 id 排序且带 version/generated_at", () => {
  const out = distill({});
  assert.equal(out.version, 3);
  assert.match(out.generated_at, /^\d{4}-\d{2}-\d{2}T/);
});

test("distill 把 limit.context 蒸馏成 context_window(缺失 / 非法则省略)", () => {
  const out = distill({
    "kimi-code-plan-cn": {
      name: "Kimi Code Plan",
      npm: "@ai-sdk/openai-compatible",
      api: "https://api.kimi.com/coding/v1",
      models: {
        // 有上限:带 context_window / max_output_tokens。
        "kimi-for-coding": { limit: { context: 1048576, output: 32768 } },
        // 无 limit / 无 context / 非正数 / 非整数:一律省略该键。
        "no-limit": {},
        "no-context": { limit: { output: 4096 } },
        "zero-context": { limit: { context: 0 } },
        "negative-context": { limit: { context: -1 } },
        "string-context": { limit: { context: "1048576" } },
      },
    },
  });
  assert.deepEqual(
    out.providers[0].models,
    [
      { id: "kimi-for-coding", context_window: 1048576, max_output_tokens: 32768 },
      { id: "negative-context" },
      // 只有 output 没有 context:output 照常蒸馏(两键独立)。
      { id: "no-context", max_output_tokens: 4096 },
      { id: "no-limit" },
      { id: "string-context" },
      { id: "zero-context" },
    ],
    "只保留正整数 context / output;其余省略对应键",
  );
});

test("distill 把 limit.output 蒸馏成 max_output_tokens(缺失 / 非法则省略)", () => {
  const out = distill({
    acme: provider({
      "has-output": { limit: { context: 262144, output: 65536 } },
      "zero-output": { limit: { output: 0 } },
      "negative-output": { limit: { output: -1 } },
      "string-output": { limit: { output: "65536" } },
      "float-output": { limit: { output: 8192.5 } },
    }),
  });
  assert.deepEqual(
    out.providers[0].models,
    [
      { id: "float-output" },
      { id: "has-output", context_window: 262144, max_output_tokens: 65536 },
      { id: "negative-output" },
      { id: "string-output" },
      { id: "zero-output" },
    ],
    "只保留正整数 output;0 / 负数 / 字符串 / 非整数一律省略(0 会被下游当 max_tokens clamp)",
  );
});

test("distill 的窗口字段与能力字段共存(键序 id → vision → thinking → thinking_efforts → input_modalities → tool_use → context_window → max_output_tokens)", () => {
  const out = distill({
    acme: provider({
      m1: {
        modalities: { input: ["text", "image"] },
        reasoning: true,
        reasoning_options: [{ type: "effort", values: ["medium", "high"] }],
        tool_call: true,
        limit: { context: 262144, output: 8192 },
      },
    }),
  });
  assert.deepEqual(out.providers[0].models, [
    {
      id: "m1",
      vision: true,
      thinking: true,
      thinking_efforts: ["medium", "high"],
      input_modalities: ["text", "image"],
      tool_use: true,
      context_window: 262144,
      max_output_tokens: 8192,
    },
  ]);
  assert.deepEqual(Object.keys(out.providers[0].models[0]), [
    "id",
    "vision",
    "thinking",
    "thinking_efforts",
    "input_modalities",
    "tool_use",
    "context_window",
    "max_output_tokens",
  ]);
});

test("distill 把 reasoning === true 蒸馏成 thinking(其余一律省略)", () => {
  const out = distill({
    acme: provider({
      "reasoning-true": { reasoning: true },
      // 缺失 / false / 非布尔:一律视为「未知」,省略该键。
      "reasoning-false": { reasoning: false },
      "reasoning-missing": {},
      "reasoning-string": { reasoning: "true" },
    }),
  });
  assert.deepEqual(
    out.providers[0].models,
    [
      { id: "reasoning-false" },
      { id: "reasoning-missing" },
      { id: "reasoning-string" },
      { id: "reasoning-true", thinking: true },
    ],
    "只有 reasoning === true 产出 thinking: true",
  );
});

test("distill 把 modalities.input 过滤成固定词表的 input_modalities", () => {
  const out = distill({
    acme: provider({
      // 词表外的值丢弃;输出顺序按词表(text → image → audio → video → pdf)。
      "all-kinds": { modalities: { input: ["PDF", "video", "audio", "image", "text", "file"] } },
      // 空数组 / 缺失 / 非数组:省略该键(未知 ≠ 空集)。
      "empty": { modalities: { input: [] } },
      "missing": {},
      "bad-shape": { modalities: { input: "text" } },
      // 只有词表外的值:同样省略。
      "unknown-only": { modalities: { input: ["hologram"] } },
    }),
  });
  assert.deepEqual(out.providers[0].models, [
    {
      id: "all-kinds",
      vision: true,
      input_modalities: ["text", "image", "audio", "video", "pdf"],
    },
    { id: "bad-shape" },
    { id: "empty" },
    { id: "missing" },
    { id: "unknown-only" },
  ]);
});

test("distill 把 reasoning_options 的 effort 值蒸馏成 thinking_efforts", () => {
  const out = distill({
    acme: provider({
      // 词表外的值丢弃;none / default 是开关语义不是档位;顺序按词表。
      "effort-list": {
        reasoning_options: [
          { type: "effort", values: ["ULTRA", "MAX", "xhigh", "high", "medium", "low", "minimal", "none", "default"] },
        ],
      },
      // 多个 effort 选项合并去重。
      "effort-merged": {
        reasoning_options: [
          { type: "effort", values: ["low"] },
          { type: "effort", values: ["low", "high"] },
        ],
      },
      // budget_tokens / toggle 不是离散档位 → 不产档位。
      "budget-only": { reasoning_options: [{ type: "budget_tokens", values: [16000] }] },
      "toggle-only": { reasoning_options: [{ type: "toggle" }] },
      "missing": {},
      "bad-shape": { reasoning_options: "effort" },
    }),
  });
  assert.deepEqual(out.providers[0].models, [
    { id: "bad-shape" },
    // 只有 budget_tokens，未声明 reasoning：不推断 thinking，也不产档位。
    { id: "budget-only" },
    {
      id: "effort-list",
      thinking: true,
      thinking_efforts: ["minimal", "low", "medium", "high", "xhigh", "max", "ultra"],
    },
    { id: "effort-merged", thinking: true, thinking_efforts: ["low", "high"] },
    { id: "missing" },
    { id: "toggle-only" },
  ]);
});

test("distill 只有 tool_call === true 才产出 tool_use", () => {
  const out = distill({
    acme: provider({
      "tool-true": { tool_call: true },
      "tool-false": { tool_call: false },
      "tool-missing": {},
      "tool-string": { tool_call: "true" },
    }),
  });
  assert.deepEqual(out.providers[0].models, [
    { id: "tool-false" },
    { id: "tool-missing" },
    { id: "tool-string" },
    { id: "tool-true", tool_use: true },
  ]);
});
