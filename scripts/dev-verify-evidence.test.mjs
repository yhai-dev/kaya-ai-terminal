// Task 3: evidence 只读查询的契约测试(设计 §5.5 / §6.2 / §10.1)。
// 锁:
//  1) 操作闭集 list_runs/get_trace/read_backend_log/get_scenario_evidence/
//     get_report;run id / scenario id / cursor / limit 严格校验;
//  2) 路径只允许明确 reportRoot / runRoot 下的本 run 文档与 app_log JSONL,
//     symlink / 目录穿越 / 其它 checkout / 任意路径一律拒绝;
//  3) 输出只含固定元数据,绝不透出 token/secret/terminal 正文/env 值;
//  4) 分页默认 50、上限 200,输出 ≤1MiB;cursor 单调不后退;坏行标 degraded,
//     缺失文件如实报 verify_evidence_not_found,不伪报。
import { test } from "node:test";
import assert from "node:assert/strict";
import { mkdtempSync, mkdirSync, writeFileSync, symlinkSync, chmodSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { readEvidence } from "./dev-verify-evidence.mjs";

const RUN_A = "abcd1234ef56";
const RUN_B = "ffff9999aaaa";

function fixture() {
  const base = mkdtempSync(join(tmpdir(), "kaya-evidence-"));
  const reportRoot = join(base, "reports", "checkout-x");
  const runRoot = join(base, "run-home");
  mkdirSync(reportRoot, { recursive: true });
  mkdirSync(join(runRoot, RUN_A, "evidence"), { recursive: true, mode: 0o700 });
  mkdirSync(join(runRoot, RUN_B), { recursive: true, mode: 0o700 });
  // 报告(固定 schema 合法内容)
  writeFileSync(join(reportRoot, `${RUN_A}.json`), JSON.stringify({ run: { result: "proven" }, isolation: { ok: true } }) + "\n", { mode: 0o600 });
  writeFileSync(join(reportRoot, `${RUN_B}.json`), JSON.stringify({ run: { result: "not_run" } }) + "\n", { mode: 0o600 });
  // trace:5 行固定字段事件
  const traceLines = Array.from({ length: 5 }, (_, i) => ({
    action_seq: i + 1, run_id: RUN_A, scenario_id: "boot", revision: 1,
    route: i === 0 ? "create_session" : "element_click",
    started_ms: 1000 + i, duration_ms: 3, outcome: "ok", bytes_in: 12, bytes_out: 4,
  }));
  writeFileSync(join(runRoot, RUN_A, "trace.jsonl"), traceLines.map((l) => JSON.stringify(l)).join("\n") + "\n", { mode: 0o600 });
  // app_log:与 crates/kaya-core/src/app_log/io.rs
  // append_line_in_blocking_with_scope 相同形状的真实行(RFC3339 字符串 ts):
  // 一条带 payload.verify 的 runtime_apply_begin + 一条敏感 payload 普通行
  // + 坏行 + 非法 ts 行。
  const TS_A = "2026-11-10T09:30:00.123456789+08:00";
  const TS_B = "2026-11-10T09:30:01.000000000+08:00";
  const scopeLine = { ts: TS_A, tag: "runtime_apply_begin", level: "info", payload: { verify: { run_id: RUN_A, scenario_id: "boot", revision: 1, action_seq: 2 }, field: "model" } };
  const dirtyLine = { ts: TS_B, tag: "runtime_open_sequence", level: "info", payload: { token: "SECRET-TOKEN", command: "rm -rf /", env: { HOME: "/root" }, transcript: "SECRET-TTY" } };
  const bogusTsLine = { ts: "not-a-timestamp", tag: "x", level: "info", payload: {} };
  writeFileSync(join(runRoot, RUN_A, "app_log.jsonl"), [JSON.stringify(scopeLine), JSON.stringify(dirtyLine), "{broken json", JSON.stringify(bogusTsLine)].join("\n") + "\n", { mode: 0o600 });
  // 场景证据(合法 schema)
  writeFileSync(join(runRoot, RUN_A, "evidence", "boot.json"), JSON.stringify({ result: "proven", counts: { nodes: 3 } }) + "\n", { mode: 0o600 });
  return { base, reportRoot, runRoot };
}

const ev = (fx, args) => readEvidence({ reportRoot: fx.reportRoot, runRoot: fx.runRoot, ...args });

test("操作闭集与 id 严格校验", async () => {
  const fx = fixture();
  await assert.rejects(ev(fx, { runId: "../other", operation: "get_report" }), /invalid_run_id/);
  await assert.rejects(ev(fx, { runId: "UPPER1234567", operation: "get_report" }), /invalid_run_id/);
  await assert.rejects(ev(fx, { runId: RUN_A, operation: "read_file" }), /invalid_operation/);
  await assert.rejects(ev(fx, { runId: RUN_A, operation: "get_scenario_evidence", scenario_id: "../boot" }), /invalid_scenario_id/);
  await assert.rejects(ev(fx, { runId: RUN_A, operation: "get_trace", limit: 201 }), /invalid_limit/);
  await assert.rejects(ev(fx, { runId: RUN_A, operation: "get_trace", limit: 0 }), /invalid_limit/);
  await assert.rejects(ev(fx, { runId: RUN_A, operation: "get_trace", cursor: "abc" }), /invalid_cursor/);
  await assert.rejects(ev(fx, { runId: RUN_A, operation: "get_trace", cursor: -1 }), /invalid_cursor/);
});

test("list_runs 只列本 checkout 报告根下的合法 run 文档", async () => {
  const fx = fixture();
  // 非 run 文档与 symlink 条目不混入
  writeFileSync(join(fx.reportRoot, "notes.txt"), "x");
  symlinkSync(join(fx.reportRoot, `${RUN_B}.json`), join(fx.reportRoot, "deadbeef1234.json"));
  const res = await ev(fx, { runId: RUN_A, operation: "list_runs" });
  assert.deepEqual(res.entries.map((e) => e.run_id).sort(), [RUN_A, RUN_B].sort());
});

test("get_trace 分页默认 50、cursor 单调不后退、形状严格投影", async () => {
  const fx = fixture();
  const all = await ev(fx, { runId: RUN_A, operation: "get_trace" });
  assert.equal(all.entries.length, 5);
  assert.equal(all.degraded, undefined);
  const page1 = await ev(fx, { runId: RUN_A, operation: "get_trace", limit: 2 });
  assert.equal(page1.entries.length, 2);
  const page2 = await ev(fx, { runId: RUN_A, operation: "get_trace", limit: 2, cursor: page1.next_cursor });
  assert.equal(page2.entries.length, 2);
  const ids1 = new Set(page1.entries.map((e) => e.action_seq));
  for (const e of page2.entries) assert.ok(!ids1.has(e.action_seq), "cursor 不后退、不重叠");
  const page3 = await ev(fx, { runId: RUN_A, operation: "get_trace", limit: 2, cursor: page2.next_cursor });
  assert.equal(page3.entries.length, 1);
  assert.equal(page3.next_cursor, null);
  // 严格投影:塞入未知字段的行被标 degraded 而不是原样透出
  mkdirSync(join(fx.runRoot, RUN_B), { recursive: true });
  writeFileSync(join(fx.runRoot, RUN_B, "trace.jsonl"), JSON.stringify({ action_seq: 1, route: "element_click", secret: "SECRET-EXTRA", text: "typed!" }) + "\n", { mode: 0o600 });
  const dirty = await ev(fx, { runId: RUN_B, operation: "get_trace" });
  assert.equal(dirty.degraded, true);
  assert.ok(!JSON.stringify(dirty.entries).includes("SECRET-EXTRA"));
  assert.ok(!JSON.stringify(dirty.entries).includes("typed!"));
  // 大列表默认 50:60 行只回 50
  const many = Array.from({ length: 60 }, (_, i) => ({ action_seq: i + 1, run_id: RUN_B, scenario_id: "boot", revision: 1, route: "element_click", started_ms: i, duration_ms: 1, outcome: "ok" }));
  writeFileSync(join(fx.runRoot, RUN_B, "trace.jsonl"), many.map((l) => JSON.stringify(l)).join("\n") + "\n", { mode: 0o600 });
  const def = await ev(fx, { runId: RUN_B, operation: "get_trace" });
  assert.equal(def.entries.length, 50);
});

test("get_trace projects only known scope errors on rejected actions", async () => {
  const fx = fixture();
  const trace = [
    { outcome: "error", w3c_error: "verify_trace_rejected", scope_error: "scope_response_timeout" },
    { outcome: "error", w3c_error: "verify_trace_rejected", scope_error: "private_detail" },
    { outcome: "ok", scope_error: "scope_response_timeout" },
  ].map((line, i) => JSON.stringify({ ...line, action_seq: i + 1, route: "execute_script" }));
  writeFileSync(join(fx.runRoot, RUN_A, "trace.jsonl"), trace.join("\n") + "\n");
  const res = await ev(fx, { runId: RUN_A, operation: "get_trace" });
  assert.equal(res.entries[0].scope_error, "scope_response_timeout");
  assert.equal(res.degraded, true);
  assert.deepEqual(res.entries.slice(1).map((entry) => entry.scope_error), [undefined, undefined]);
});

test("read_backend_log 接受真实 Rust RFC3339 ts,payload.verify 四键投影,sensitive payload 零透出", async () => {
  const fx = fixture();
  const res = await ev(fx, { runId: RUN_A, operation: "read_backend_log" });
  assert.equal(res.degraded, true, "坏行与非法 ts 行如实标 degraded");
  assert.equal(res.entries.filter((e) => e.degraded).length, 2);
  assert.equal(res.entries.filter((e) => !e.degraded).length, 2, "真实 Rust 行(字符串 ts)不再被整行丢弃");
  const raw = JSON.stringify(res.entries);
  assert.ok(!raw.includes("SECRET-TOKEN"));
  assert.ok(!raw.includes("rm -rf"));
  assert.ok(!raw.includes("/root"));
  assert.ok(!raw.includes("SECRET-TTY"));
  assert.ok(!raw.includes("field"), "payload 除 verify 外一律不透出");
  for (const e of res.entries) {
    if (e.degraded) continue;
    for (const k of Object.keys(e)) assert.ok(["ts", "tag", "level", "verify"].includes(k), k);
  }
  // scope 行可带固定 verify 块,action_seq 可过滤;ts 原样透出字符串
  const scope = res.entries.find((e) => e.tag === "runtime_apply_begin");
  assert.equal(typeof scope.ts, "string");
  assert.match(scope.ts, /^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}/);
  assert.deepEqual(scope.verify, { run_id: RUN_A, scenario_id: "boot", revision: 1, action_seq: 2 });
  const filtered = await ev(fx, { runId: RUN_A, operation: "read_backend_log", action_seq: 2 });
  assert.equal(filtered.entries.filter((e) => !e.degraded).length, 1);
});

test("launch evidence exposes only the fixed attempt receipt and refuses free fields", async () => {
  const fx = fixture();
  const base = { ts: "2026-11-10T12:00:00+08:00", tag: "agent_launch", level: "info" };
  const payload = { phase: "observed", agent_id: "codex",
    pane_id: "6531077c-9bfa-4516-963a-ba84baab1ecf", attempt_id: "b411e9d2-11cf-4e1a-ad75-fb7b75e4e37f" };
  writeFileSync(join(fx.runRoot, RUN_B, "app_log.jsonl"), [
    { ...base, payload },
    { ...base, payload: { ...payload, phase: "free terminal text" } },
    { ...base, payload: { ...payload, command: "secret prompt" } },
  ].map((line) => JSON.stringify(line)).join("\n") + "\n", { mode: 0o600 });
  const res = await ev(fx, { runId: RUN_B, operation: "read_backend_log" });
  assert.deepEqual(res.entries[0], { ...base, launch: payload });
  assert.equal(res.entries[1].launch, undefined);
  assert.equal(res.entries[2].launch, undefined);
  assert.ok(!JSON.stringify(res).includes("secret prompt"));
});

test("runtime gate diagnostics expose only fixed reason codes and scope", async () => {
  const fx = fixture();
  const verify = { run_id: RUN_B, scenario_id: "kimi-model", revision: 4, action_seq: 42 };
  const rows = [
    { ts: "2026-11-10T12:00:00+08:00", tag: "agent_runtime", level: "info", payload: { event: "runtime_driver_gate", reason: "driver_row_not_found", verify } },
    { ts: "2026-11-10T12:00:01+08:00", tag: "agent_runtime", level: "info", payload: { event: "runtime_write_gate", reason: "terminal text SECRET", text: "SECRET-TTY", verify } },
  ];
  writeFileSync(join(fx.runRoot, RUN_B, "app_log.jsonl"), rows.map((row) => JSON.stringify(row)).join("\n") + "\n", { mode: 0o600 });
  const result = await ev(fx, { runId: RUN_B, operation: "read_backend_log", scenario_id: "kimi-model" });
  const valid = result.entries.find((entry) => !entry.degraded);
  assert.equal(valid?.event, "runtime_driver_gate");
  assert.equal(valid?.reason, "driver_row_not_found");
  assert.deepEqual(valid?.verify, verify);
  assert.ok(!JSON.stringify(result).includes("terminal text"));
  assert.ok(!JSON.stringify(result).includes("SECRET-TTY"));
});

test("runtime_apply_field exposes only validated native outcomes", async () => {
  const fx = fixture();
  const lines = [
    { ts: "2026-11-10T12:00:00+08:00", tag: "agent_runtime_config", level: "info", payload: {
      event: "runtime_apply_field", tab_id: "pane-a", agent_id: "kimi-code", field: "model",
      target: "kaya/live-b", result: "applied",
      verify: { run_id: RUN_B, scenario_id: "kimi-model", revision: 4, action_seq: 42 },
    } },
    { ts: "2026-11-10T12:00:01+08:00", tag: "agent_runtime_config", level: "info", payload: {
      event: "runtime_apply_field", tab_id: "pane-a", agent_id: "kimi-code", field: "model",
      target: "sk-secret-model-value", result: "applied",
      verify: { run_id: RUN_B, scenario_id: "kimi-model", revision: 4, action_seq: 43 },
    } },
  ];
  mkdirSync(join(fx.runRoot, RUN_B), { recursive: true });
  writeFileSync(join(fx.runRoot, RUN_B, "app_log.jsonl"), lines.map((line) => JSON.stringify(line)).join("\n") + "\n", { mode: 0o600 });
  const res = await ev(fx, { runId: RUN_B, operation: "read_backend_log" });
  const outcome = res.entries.find((entry) => entry.field === "model");
  assert.equal(outcome.target, "kaya/live-b");
  assert.equal(outcome.result, "applied");
  assert.equal(outcome.pane_id, "pane-a");
  assert.equal(outcome.verify.action_seq, 42);
  assert.equal(outcome.secret, undefined);
  assert.ok(!JSON.stringify(res).includes("sk-secret-model-value"));
});

test("M-1 list_runs 不要求 runId", async () => {
  const fx = fixture();
  const res = await readEvidence({ reportRoot: fx.reportRoot, runRoot: fx.runRoot, operation: "list_runs" });
  assert.deepEqual(res.entries.map((e) => e.run_id).sort(), [RUN_A, RUN_B].sort());
});

test("M-2 degraded 占位行同样计输出预算", async () => {
  const fx = fixture();
  mkdirSync(join(fx.runRoot, RUN_B), { recursive: true });
  writeFileSync(join(fx.runRoot, RUN_B, "trace.jsonl"), Array.from({ length: 20 }, (_, i) => `{broken-${i}`).join("\n") + "\n", { mode: 0o600 });
  const res = await ev(fx, { runId: RUN_B, operation: "get_trace", limit: 200, maxOutputBytes: 256 });
  assert.equal(res.truncated, true);
  assert.ok(res.entries.length < 20, "占位行也受预算截断");
  assert.ok(res.entries.every((e) => e.degraded));
  assert.ok(Buffer.byteLength(JSON.stringify(res)) <= 256 + 64);
  // cursor 不前跳:重读从截断点继续
  const again = await ev(fx, { runId: RUN_B, operation: "get_trace", limit: 1, cursor: res.next_cursor, maxOutputBytes: 256 });
  assert.ok(again.entries.length >= 1);
  assert.ok(!again.entries.some((e) => res.entries.some((p) => p.line === e.line)), "不重叠");
});

test("get_scenario_evidence / get_report 走 assertEvidenceSchema 证据闸", async () => {
  const fx = fixture();
  const se = await ev(fx, { runId: RUN_A, operation: "get_scenario_evidence", scenario_id: "boot" });
  assert.deepEqual(se.entry, { result: "proven", counts: { nodes: 3 } });
  const report = await ev(fx, { runId: RUN_A, operation: "get_report" });
  assert.equal(report.entry.run.result, "proven");
  // 带 banned key 的证据文件过不了闸
  writeFileSync(join(fx.runRoot, RUN_A, "evidence", "evil.json"), JSON.stringify({ command: "ls" }) + "\n", { mode: 0o600 });
  await assert.rejects(ev(fx, { runId: RUN_A, operation: "get_scenario_evidence", scenario_id: "evil" }), /verify_evidence_schema|verify_evidence_rejected/);
});

test("symlink / 目录穿越 / 其它 checkout 一律拒绝", async () => {
  const fx = fixture();
  const outside = mkdtempSync(join(tmpdir(), "kaya-evil-"));
  writeFileSync(join(outside, "trace.jsonl"), JSON.stringify({ action_seq: 1, route: "element_click", started_ms: 1, duration_ms: 1, outcome: "ok" }) + "\n", { mode: 0o600 });
  // run 目录本身是 symlink(指向其它 checkout / 外部目录)
  symlinkSync(outside, join(fx.runRoot, "cafe0000beef"));
  await assert.rejects(ev(fx, { runId: "cafe0000beef", operation: "get_trace" }), /verify_evidence_rejected/);
  // trace.jsonl 是 symlink → 拒绝
  symlinkSync(join(outside, "trace.jsonl"), join(fx.runRoot, RUN_B, "trace.jsonl"));
  await assert.rejects(ev(fx, { runId: RUN_B, operation: "get_trace" }), /verify_evidence_rejected/);
  // 报告是 symlink → 拒绝
  symlinkSync(join(outside, "trace.jsonl"), join(fx.reportRoot, "aaaabbbbcccc.json"));
  await assert.rejects(ev(fx, { runId: "aaaabbbbcccc", operation: "get_report" }), /verify_evidence_rejected/);
  // runId 穿越组件在上层校验拦截
  await assert.rejects(ev(fx, { runId: "../../../../etc/passwd".slice(0, 12), operation: "get_report" }), /invalid_run_id/);
});

test("缺失文件如实报 verify_evidence_not_found,不伪报空结果", async () => {
  const fx = fixture();
  await assert.rejects(ev(fx, { runId: RUN_B, operation: "get_trace" }), /verify_evidence_not_found/);
  await assert.rejects(ev(fx, { runId: RUN_B, operation: "read_backend_log" }), /verify_evidence_not_found/);
  await assert.rejects(ev(fx, { runId: "999988887777", operation: "get_report" }), /verify_evidence_not_found/);
});

test("输出预算:单页 ≤1MiB 且条目不超 limit", async () => {
  const fx = fixture();
  const big = { action_seq: 1, run_id: RUN_B, scenario_id: "boot", revision: 1, route: "element_click", started_ms: 1, duration_ms: 1, outcome: "ok", bytes_in: 1, bytes_out: 1, w3c_error: "x".repeat(64) };
  big.testid = "t".repeat(64);
  const lines = Array.from({ length: 200 }, (_, i) => ({ ...big, action_seq: i + 1, testid: `t${String(i).padStart(4, "0")}-node` }));
  writeFileSync(join(fx.runRoot, RUN_B, "trace.jsonl"), lines.map((l) => JSON.stringify(l)).join("\n") + "\n", { mode: 0o600 });
  const res = await ev(fx, { runId: RUN_B, operation: "get_trace", limit: 200 });
  assert.equal(res.entries.length, 200);
  assert.ok(Buffer.byteLength(JSON.stringify(res)) <= 1024 * 1024, "输出 ≤1MiB");
  // 字节预算(注入小 maxOutputBytes):超限行体积被截断而不是撑破预算
  const capped = await ev(fx, { runId: RUN_B, operation: "get_trace", limit: 200, maxOutputBytes: 2048 });
  assert.ok(capped.entries.length < 200, "预算内截断");
  assert.equal(capped.truncated, true);
  assert.ok(Buffer.byteLength(JSON.stringify(capped)) <= 2048 + 64);
  // 预算耗尽后 cursor 仍指向前一行,重读不会跳过未消费行
  const again = await ev(fx, { runId: RUN_B, operation: "get_trace", limit: 1, cursor: capped.next_cursor });
  assert.equal(again.entries.length, 1);
});


// 2026-11-14 #185:输出预算是**字节**预算(1MiB / 注入的更小值),旧实现用
// UTF-16 `String.length` 近似 —— 非 ASCII 正文下每行只算 1/2~1/3 的真实
// 字节,一整页可以显著超预算(客户端据此判超限 / 截断)。改用
// `Buffer.byteLength` 精确计量后,多字节行必须与 ASCII 行同口径。
test("输出预算按 UTF-8 字节精确计量:多字节正文不越界", async () => {
  const fx = fixture();
  // w3c_error 是 trace 投影里唯一不限定 ASCII 的自由短串(≤128)。
  const multi = "错".repeat(100);
  const projected = { action_seq: 1, route: "element_click", outcome: "ok", w3c_error: multi };
  const sample = JSON.stringify(projected);
  const chars = sample.length;
  const byteLen = Buffer.byteLength(sample);
  assert.ok(byteLen > chars * 1.5, "回归前提:多字节行的真实字节数明显大于 UTF-16 长度");
  const lines = Array.from({ length: 10 }, (_, i) => JSON.stringify({
    ...projected, action_seq: i + 1, run_id: RUN_B, scenario_id: "boot",
    revision: 1, started_ms: 1, duration_ms: 1,
  }));
  writeFileSync(join(fx.runRoot, RUN_B, "trace.jsonl"), lines.join("\n") + "\n", { mode: 0o600 });
  // 预算按真实字节只放得下 2 行;按 UTF-16 长度会放进 4 行以上。
  const maxOutputBytes = (byteLen + 1) * 2 + 10;
  const res = await ev(fx, { runId: RUN_B, operation: "get_trace", limit: 200, maxOutputBytes });
  assert.equal(res.truncated, true, "字节预算用尽必须标 truncated");
  const pageBytes = Buffer.byteLength(JSON.stringify(res));
  assert.ok(
    pageBytes <= maxOutputBytes + 64,
    `单页按真实字节落在预算内:${pageBytes} > ${maxOutputBytes + 64}`,
  );
  assert.ok(res.entries.length <= 2, `按字节只放得下 2 行,实际 ${res.entries.length}`);
  assert.ok(res.entries.length >= 1);
});

// ─── Task 6P:read_backend_log 的 scenario_id 过滤 ──────────────────────
//
// 全矩阵同 run 的 app_log 会超过客户端 32 页 × 200 行的取证预算(controller
// run c470966f96e8 实证:6602 行,opencode 的 runtime 事件在 6300+ 行,
// 预算内扫不到 → open_sequence=0 / fieldOutcomes 缺失 / rejected 进
// pagination_budget_exceeded)。scenario_id 过滤在**行级投影侧**收窄:
// 只回(a)本场景的 runtime 行,(b)无 scope 的 runtime 行(客户端据此拒成
// unscoped 诊断,不静默丢),(c)degraded 占位行;非本场景的 runtime 行与
// 非 runtime 行不再占 limit/cursor 预算。判定语义不变:计数与结局仍由
// 客户端按 scope 复核,rejected 非空仍不 proven。
test("6P read_backend_log 的 scenario_id 过滤只回目标场景 runtime 行与诊断行", async () => {
  const fx = fixture();
  mkdirSync(join(fx.runRoot, RUN_B), { recursive: true });
  const runtimeLine = (scenarioId, seq) => JSON.stringify({
    ts: "2026-11-10T12:00:00+08:00", tag: "agent_runtime", level: "info",
    payload: { event: "runtime_open_sequence", verify: { run_id: RUN_B, scenario_id: scenarioId, revision: 1, action_seq: seq } },
  });
  const applyLine = (scenarioId, seq) => JSON.stringify({
    ts: "2026-11-10T12:00:01+08:00", tag: "agent_runtime_config", level: "info",
    payload: {
      event: "runtime_apply_field", tab_id: "pane-a", agent_id: "opencode",
      field: "model", target: "kaya/live-b", result: "applied",
      verify: { run_id: RUN_B, scenario_id: scenarioId, revision: 1, action_seq: seq },
    },
  });
  const unscopedRuntime = (verify) => JSON.stringify({
    ts: "2026-11-10T12:00:02+08:00", tag: "agent_runtime", level: "info",
    payload: { event: "runtime_open_sequence", ...(verify ? { verify } : {}) },
  });
  const noiseSameScope = JSON.stringify({
    ts: "2026-11-10T12:00:03+08:00", tag: "some_other_tag", level: "info",
    payload: { verify: { run_id: RUN_B, scenario_id: "opencode-model", revision: 1, action_seq: 9 }, stuff: 1 },
  });
  writeFileSync(join(fx.runRoot, RUN_B, "app_log.jsonl"), [
    runtimeLine("opencode-thinking", 1),
    runtimeLine("opencode-model", 2),
    applyLine("opencode-model", 3),
    unscopedRuntime(),                                        // 无 verify
    unscopedRuntime({ run_id: RUN_B, scenario_id: null, revision: 1, action_seq: 4 }),      // null
    unscopedRuntime({ run_id: RUN_B, scenario_id: 42, revision: 1, action_seq: 5 }),        // 数字
    unscopedRuntime({ run_id: RUN_B, scenario_id: "bad id!", revision: 1, action_seq: 6 }), // 非法字符串
    noiseSameScope,
  ].join("\n") + "\n", { mode: 0o600 });
  const filtered = await ev(fx, { runId: RUN_B, operation: "read_backend_log", scenario_id: "opencode-model" });
  const events = filtered.entries.filter((e) => e.event);
  assert.deepEqual(
    events.map((e) => [e.event, e.verify?.action_seq ?? null]),
    [
      ["runtime_open_sequence", 2],
      ["runtime_apply_field", 3],
      // 无 scope / 非法 scope(null / 数字 / 非法字符串)的 runtime 行全部
      // 保留:客户端拒成 unscoped 诊断,绝不在过滤层静默吞(fix round 1)。
      ["runtime_open_sequence", null],
      ["runtime_open_sequence", null],
      ["runtime_open_sequence", null],
      ["runtime_open_sequence", null],
    ],
    "只回目标场景的 runtime 行 + 无 scope/非法 scope 诊断行;非本场景 runtime 行与非 runtime 行不回",
  );
  // 不带过滤:行为与既有口径一致(全部行按 limit 分页)。
  const all = await ev(fx, { runId: RUN_B, operation: "read_backend_log", limit: 200 });
  assert.equal(all.entries.filter((e) => e.event).length, 7);
  // 非法 scenario_id 拒绝(与 get_scenario_evidence 同一校验)。
  await assert.rejects(
    ev(fx, { runId: RUN_B, operation: "read_backend_log", scenario_id: "../x" }),
    /invalid_scenario_id/,
  );
});


// ─── Task 6P fix round 1(reviewer agent-37)───
//
// scenario_id 过滤的显式谓词:只保留(a)合法字符串且等于当前场景的
// runtime 行,(b)无 scope / 非法 scope(null / 数字 / 非法字符串 / 缺
// action_seq 等)的 runtime 行 —— 后者必须落入客户端 unscoped/rejected
// 诊断通道,绝不在过滤层静默吞。当前行为经 projectVerify 对非法 verify
// 块整体置空的副作用达成;这里把谓词显式导出并由测试钉死,防回归。
import { scenarioFilterKeep } from "./dev-verify-evidence.mjs";

test("6P fix round 1:scenarioFilterKeep 只放行本场景 / 无 scope / 非法 scope 行", () => {
  const scope = { run_id: "abc123def456", scenario_id: "kimi-model", revision: 1, action_seq: 1 };
  const runtime = (verify) => ({ event: "runtime_open_sequence", ...(verify ? { verify } : {}) });
  // 本场景(合法字符串)→ 放行。
  assert.equal(scenarioFilterKeep(runtime(scope), "kimi-model"), true);
  // 合法字符串但别的场景 → 过滤(服务端归属)。
  assert.equal(
    scenarioFilterKeep(runtime({ ...scope, scenario_id: "kimi-thinking" }), "kimi-model"),
    false,
  );
  // 无 scope / 各类非法 scope(null / 数字 / 非法字符串 / 缺 action_seq)→
  // 放行给客户端 unscoped/rejected 通道,不静默吞。
  for (const bad of [
    null,                                      // 无 verify
    { ...scope, scenario_id: null },           // null
    { ...scope, scenario_id: 42 },             // 数字
    { ...scope, scenario_id: "bad id!" },      // 非法字符串
    { run_id: "abc123def456", scenario_id: "kimi-model", revision: 1 }, // 缺 action_seq
  ]) {
    assert.equal(scenarioFilterKeep(runtime(bad), "kimi-model"), true, JSON.stringify(bad));
  }
  // 非 runtime 行 → 过滤。
  assert.equal(scenarioFilterKeep({ ts: "t", tag: "pty", level: "info" }, "kimi-model"), false);
  // 无过滤参数 → 全放行(既有口径)。
  assert.equal(scenarioFilterKeep({ ts: "t", tag: "pty", level: "info" }, null), true);
  assert.equal(scenarioFilterKeep(runtime(scope), null), true);
});
