// Task 2:verify trace scope 的 Node 侧契约测试(设计 §6.1)。
// Rust 权威实现在 kaya-core app_log::context + src-tauri verify_trace;
// 本文件锁 supervisor / 前端与 Rust 共用的两份 wire 形状,防单侧漂移:
//   1. verify_scope payload 严格四键(run_id 12hex / scenario_id / revision /
//      action_seq),多余字段(含嵌套 secret 形态)一律非法;
//   2. app_log JSONL 行仍是 {ts,tag,level,payload},provider 启用时
//      payload.verify 恰好四键 —— feature-off 行不得出现 verify。
// 文件名说明:brief 原写 dev-verify-trace.test.mjs,该文件名已被 Task 3 的
// trace proxy 契约测试占用(同名并发写入),Task 2 scope 契约改用本文件名。
import { test } from "node:test";
import assert from "node:assert/strict";

export const VERIFY_SCOPE_KEYS = ["run_id", "scenario_id", "revision", "action_seq"];
const RUN_ID_RE = /^[0-9a-f]{12}$/;
const SCENARIO_ID_RE = /^[A-Za-z0-9_-]{1,64}$/;

/** 严格解析 verify_scope payload;任何形状偏差抛错(Rust parse_scope 的镜像)。 */
export function parseVerifyScope(payload) {
  if (payload === null || typeof payload !== "object" || Array.isArray(payload)) {
    throw new Error("verify scope must be a JSON object");
  }
  for (const key of Object.keys(payload)) {
    if (!VERIFY_SCOPE_KEYS.includes(key)) {
      throw new Error(`unexpected field: ${key}`);
    }
  }
  const { run_id, scenario_id, revision, action_seq } = payload;
  if (typeof run_id !== "string" || !RUN_ID_RE.test(run_id)) {
    throw new Error("run_id must be a 12-char lowercase hex string");
  }
  if (typeof scenario_id !== "string" || !SCENARIO_ID_RE.test(scenario_id)) {
    throw new Error("scenario_id must match ^[A-Za-z0-9_-]{1,64}$");
  }
  if (!Number.isSafeInteger(revision) || revision < 0) {
    throw new Error("revision must be a non-negative integer");
  }
  if (action_seq !== null && (!Number.isSafeInteger(action_seq) || action_seq < 0)) {
    throw new Error("action_seq must be a non-negative integer or null");
  }
  return { run_id, scenario_id, revision, action_seq };
}

/** app_log 行形状校验:四键集合(serde_json 按字典序落盘,顺序不锁);provider 行额外要求 verify 恰好四键。 */
export function assertAppLogLineShape(line, { expectVerify = false } = {}) {
  assert.equal(typeof line, "object");
  assert.deepEqual(Object.keys(line).slice().sort(), ["level", "payload", "tag", "ts"]);
  assert.equal(typeof line.ts, "string");
  assert.equal(typeof line.tag, "string");
  assert.equal(typeof line.payload, "object");
  const verify = line.payload?.verify;
  if (expectVerify) {
    assert.deepEqual(Object.keys(verify).slice().sort(), VERIFY_SCOPE_KEYS.slice().sort());
  } else {
    assert.equal(verify, undefined, "feature-off/no-provider line must not carry verify");
  }
}

test("parseVerifyScope: 合法形状(含 null action_seq 与整数边界)", () => {
  assert.deepEqual(
    parseVerifyScope({ run_id: "abc123def456", scenario_id: "boot", revision: 3, action_seq: 17 }),
    { run_id: "abc123def456", scenario_id: "boot", revision: 3, action_seq: 17 },
  );
  assert.equal(
    parseVerifyScope({ run_id: "abc123def456", scenario_id: "kimi-model", revision: 0, action_seq: null })
      .action_seq,
    null,
  );
  const big = 2 ** 40; // Rust u64 远超 JS safe int;此处只锁「非负安全整数」口径
  assert.equal(
    parseVerifyScope({ run_id: "abc123def456", scenario_id: "boot", revision: big, action_seq: big })
      .action_seq,
    big,
  );
});

test("parseVerifyScope: 缺键/多键/坏类型一律拒绝(嵌套 secret 键不纳入 scope)", () => {
  const valid = { run_id: "abc123def456", scenario_id: "boot", revision: 1, action_seq: 1 };
  const cases = [
    "not-an-object",
    ["array"],
    42,
    null,
    { ...valid, api_key: "x" },
    { ...valid, nested: { token: "x" } },
    { ...valid, run_id: "abc123def45" },
    { ...valid, run_id: "ABC123DEF456" },
    { ...valid, run_id: "abc123def45g" },
    { ...valid, run_id: 42 },
    { ...valid, scenario_id: "" },
    { ...valid, scenario_id: "a/b" },
    { ...valid, scenario_id: "a b" },
    { ...valid, scenario_id: "场景" },
    { ...valid, revision: "3" },
    { ...valid, revision: -1 },
    { ...valid, revision: 1.5 },
    { ...valid, action_seq: "17" },
    { ...valid, action_seq: -1 },
  ];
  for (const bad of cases) {
    assert.throws(() => parseVerifyScope(bad), undefined, `must reject ${JSON.stringify(bad).slice(0, 60)}`);
  }
  for (const key of VERIFY_SCOPE_KEYS) {
    const missing = { ...valid };
    delete missing[key];
    assert.throws(() => parseVerifyScope(missing), undefined, `must reject missing ${key}`);
  }
});

test("assertAppLogLineShape: 行逐字四键;verify 仅在 expectVerify 时存在且四键", () => {
  assert.doesNotThrow(() =>
    assertAppLogLineShape(
      { ts: "2026-11-10T00:00:00+08:00", tag: "cursor", level: "info", payload: { stage: "A" } },
    ),
  );
  assert.throws(() =>
    assertAppLogLineShape({
      ts: "t",
      tag: "cursor",
      level: "info",
      payload: { stage: "A", verify: { run_id: "abc123def456" } },
    }),
  );
  assert.doesNotThrow(() =>
    assertAppLogLineShape(
      {
        ts: "t",
        tag: "agent_runtime",
        level: "info",
        payload: {
          event: "runtime_open_sequence",
          verify: { run_id: "abc123def456", scenario_id: "boot", revision: 3, action_seq: 17 },
        },
      },
      { expectVerify: true },
    ),
  );
  assert.throws(() =>
    assertAppLogLineShape(
      {
        ts: "t",
        tag: "x",
        level: "info",
        payload: {
          verify: { run_id: "abc123def456", scenario_id: "boot", revision: 3, action_seq: 17, extra: 1 },
        },
      },
      { expectVerify: true },
    ),
  );
  // 行结构不得膨胀(不新建正文日志系统)。
  assert.throws(() =>
    assertAppLogLineShape({ ts: "t", tag: "x", level: "info", payload: {}, extra: 1 }),
  );
});
