// Task 6P fix round 3:Kimi 字段场景的提交尝试证据链(applyOutcome /
// applyAttempts / applyFirstError)。
//
// 结构化验收(run 901dcc3dea75)发现六条 Kimi 方向 apply_attempts=null
// (其余 Agent 均为 1)——kimi.mjs 的 runKimiField 把 applyField 返回的
// { outcome, attempts, firstError } 丢掉了。本文件锁死与 codex /
// claude 已验收路径同口径的采集:
//   - 成功:applyAttempts=1、applyOutcome=applied;
//   - preSubmit 失败(目标解析 / 选项选择,还没点保存):applyAttempts=0;
//   - 提交后错误:applyAttempts=1 + applyFirstError 固定码;
//   - 绝不第二次重试(I1);
//   - 缺省(null)不参与判定(既有口径,不得把 null 当 1 反推)。
import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";

const KIMI_SRC = readFileSync(new URL("./kimi.mjs", import.meta.url), "utf8");

test("6P fix round 3:kimi 两个字段分支都采集 applyField 的结局/尝试/首错", () => {
  // applyField 返回 { outcome, attempts, firstError } —— 两个分支都必须
  // 接住并随证据返回(codex/claude 已验收同款口径)。
  assert.equal(
    (KIMI_SRC.match(/apply = await applyField\(/g) ?? []).length,
    2,
    "model 与 thinking/permission 分支都必须采集 applyField 返回值",
  );
  for (const token of [
    "applyOutcome: apply?.outcome ?? null",
    "applyAttempts: apply?.attempts ?? null",
    "applyFirstError: apply?.firstError ?? null",
  ]) {
    assert.ok(KIMI_SRC.includes(token), `kimi.mjs 必须返回 ${token}`);
  }
});

test("6P fix round 3:preSubmit 失败=0 次提交,提交后错误=1 次且带固定首错码", () => {
  // thinking/permission 分支:目标解析 / 选项选择失败发生在**点保存之前**
  // → preSubmit 标记 + 外层的 attempts=0 纠正(codex 同款)。
  assert.ok(
    KIMI_SRC.includes("error.preSubmit = true"),
    "choose 内的目标解析/选项选择失败必须标 preSubmit(零提交≠提交过一次)",
  );
  assert.ok(
    KIMI_SRC.includes("error.applyAttempts = 0"),
    "preSubmit 错误必须把 attachApplyInfo 附上的 attempts 纠正为 0",
  );
  // option_not_found 是生产缺陷映射(新错误不带 apply 信息,缺省即缺省)。
  assert.ok(KIMI_SRC.includes("verify_model_option_missing"));
  assert.ok(KIMI_SRC.includes("verify_field_option_missing"));
  // 单次提交:不得有任何第二次尝试的口子(I1)。
  assert.ok(!KIMI_SRC.includes("maxAttempts"), "kimi.mjs 不得有第二次尝试的口子");
  assert.ok(
    !KIMI_SRC.includes("agent-runtime-config-retry"),
    "kimi.mjs 不得点生产的重试入口",
  );
});

test("6P fix round 3:supervisor 的 Kimi 字段判定链(成功/错误相位/歧义次数)", async () => {
  const { kimiFieldResult } = await import("../../../scripts/dev-verify.mjs");
  const base = {
    diffCount: 0,
    violations: [],
    verifyEvents: { counts: new Map([["runtime_open_sequence", 1]]), rejected: [], foreign: 0 },
    freshDefault: { default_native_state: "model=isolated mock (live-a)|thinking=high|permission=manual" },
    fieldOutcomes: [],
  };
  const successEvidence = {
    ok: true,
    targetPane: "pane-1",
    targetValue: "kaya/live-b",
    applied: true,
    secondInstanceBefore: "model=isolated mock (live-a)|thinking=high|permission=manual",
    secondInstanceAfter: "model=isolated mock (live-a)|thinking=high|permission=manual",
    applyOutcome: "applied",
    applyAttempts: 1,
    applyFirstError: null,
  };
  const success = kimiFieldResult("kimi-model", successEvidence, {
    ...base,
    nativeOutcome: { field: "model", target: "kaya/live-b", result: "applied", pane_id: "pane-1" },
  });
  assert.equal(success.applied, true);
  assert.equal(success.apply_attempts, 1);
  assert.equal(success.apply_outcome, "applied");
  assert.equal(success.result, "proven");
  // error 相位:一次尝试 + 固定首错码,如实记录,绝不拼成成功。
  const errorEvidence = {
    ...successEvidence,
    applied: false,
    applyOutcome: "error",
    applyFirstError: "agent_runtime_not_idle",
  };
  const errored = kimiFieldResult("kimi-model", errorEvidence, {
    ...base,
    nativeOutcome: { field: "model", target: "kaya/live-b", result: "failed", error: "agent_runtime_not_idle", pane_id: "pane-1" },
  });
  assert.equal(errored.applied, false);
  assert.equal(errored.apply_attempts, 1);
  assert.equal(errored.apply_first_error, "agent_runtime_not_idle");
  assert.equal(errored.result, "not_proven");
  // 尝试次数 ≠ 1(有第二次尝试的歧义)→ 不得判 applied(I1)。
  const retried = kimiFieldResult("kimi-model", { ...successEvidence, applyAttempts: 2 }, {
    ...base,
    nativeOutcome: { field: "model", target: "kaya/live-b", result: "applied", pane_id: "pane-1" },
  });
  assert.equal(retried.applied, false, "尝试次数 ≠ 1 不得判 applied");
  assert.equal(retried.result, "not_proven");
  // 缺省(null)= 未报该字段:既有「不参与判定」口径不变,但 kimi.mjs 必须
  // 永远给出真实值(结构化验收不允许 null 当 1,也不允许反推)。
  const legacy = kimiFieldResult("kimi-model", {
    ...successEvidence,
    applyOutcome: undefined,
    applyAttempts: undefined,
    applyFirstError: undefined,
  }, {
    ...base,
    nativeOutcome: { field: "model", target: "kaya/live-b", result: "applied", pane_id: "pane-1" },
  });
  assert.equal(legacy.applied, true, "缺省字段不参与判定(既有口径不回归)");
  assert.equal(legacy.apply_attempts, null);
});
