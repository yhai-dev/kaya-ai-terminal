import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import { copyFileSync, mkdtempSync, mkdirSync, readFileSync, realpathSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { evaluateGates, validateEvidence, validateEvidenceBatch } from "./codex-qualification-evidence.mjs";

const script = fileURLToPath(new URL("./codex-qualification-evidence.mjs", import.meta.url));
const parent = join(process.platform === "darwin" ? "/private/tmp" : tmpdir(), "kaya-codex-app-server-integrate", "phase0");

function fixtureEvidence() {
  return {
    case_id: "tool_roundtrip",
    run_id: "run-01",
    code_ref: "a".repeat(40),
    artifact_sha256: "b".repeat(64),
    schema_sha256: "c".repeat(64),
    platform: "darwin",
    arch: "arm64",
    os_build: "25A123",
    route_ref: { provider_id: "p_fixture", model_id: "vendor/model.v2:free", protocol: "responses", alias: "kaya/fixture" },
    source: "synthetic",
    outcome: "PASS",
    counts: { logical_turns: 0, upstream_requests: 0, input_tokens: 1, output_tokens: 0, cost_microusd: null },
    reason_code: "ok",
  };
}

function reject(value, code) {
  assert.deepEqual(validateEvidence(value), { ok: false, codes: [code] });
}

test("evidence accepts complete metadata and an unknown count", () => {
  assert.deepEqual(validateEvidence(fixtureEvidence()), { ok: true, codes: [] });
});

test("evidence accepts blocked observations with unknown hashes, route and counts", () => {
  const value = fixtureEvidence();
  Object.assign(value, {
    source: "real_binary", outcome: "BLOCKED", reason_code: "binary_unavailable",
    artifact_sha256: null, schema_sha256: null, route_ref: null,
  });
  for (const key of Object.keys(value.counts)) value.counts[key] = null;
  assert.equal(validateEvidence(value).ok, true);
});

test("evidence accepts the four source kinds, four outcomes and three wire protocols", () => {
  for (const source of ["synthetic", "real_binary", "real_crate", "live_model"]) {
    assert.equal(validateEvidence({ ...fixtureEvidence(), source }).ok, true);
  }
  for (const [outcome, reason_code] of [["PASS", "ok"], ["FAIL", "assertion_failed"], ["BLOCKED", "authorization_missing"], ["NOT_RUN", "not_run"]]) {
    assert.equal(validateEvidence({ ...fixtureEvidence(), outcome, reason_code }).ok, true);
  }
  for (const protocol of ["responses", "chat_completions", "anthropic"]) {
    const value = fixtureEvidence();
    value.route_ref.protocol = protocol;
    assert.equal(validateEvidence(value).ok, true);
  }
});

test("evidence rejects content-bearing extras", () => {
  reject({ ...fixtureEvidence(), payload: "synthetic" }, "evidence_fields");
});

test("evidence rejects missing fields rather than treating them as null", () => {
  const value = fixtureEvidence();
  delete value.route_ref;
  reject(value, "evidence_fields");
});

test("evidence rejects unknown source", () => {
  reject({ ...fixtureEvidence(), source: "unknown" }, "evidence_source");
});

test("evidence rejects unknown outcome", () => {
  reject({ ...fixtureEvidence(), outcome: "UNKNOWN" }, "evidence_outcome");
});

test("evidence rejects free-form and unregistered reason codes", () => {
  for (const reason_code of ["synthetic text", "arbitrary_identifier", null]) {
    reject({ ...fixtureEvidence(), reason_code }, "evidence_reason");
  }
});

test("evidence rejects invalid nested route fields and unknown protocols", () => {
  for (const patch of [{ header: "synthetic" }, { protocol: "custom" }, { alias: "https://invalid.example" }]) {
    const value = fixtureEvidence();
    Object.assign(value.route_ref, patch);
    reject(value, "evidence_route");
  }
});

test("evidence rejects drive-prefixed routes", () => {
  const value = fixtureEvidence();
  value.route_ref.model_id = "C:/fixture/model";
  reject(value, "evidence_route");
});

test("evidence rejects missing and additional count fields", () => {
  const value = fixtureEvidence();
  delete value.counts.input_tokens;
  reject(value, "evidence_counts");
  value.counts.input_tokens = null;
  value.counts.total = 0;
  reject(value, "evidence_counts");
});

test("evidence counts must be non-negative safe integers or null", () => {
  for (const n of [-1, Number.MAX_SAFE_INTEGER + 1, 0.5, "0", Infinity, NaN]) {
    const value = fixtureEvidence();
    value.counts.logical_turns = n;
    reject(value, "evidence_counts");
  }
  const value = fixtureEvidence();
  value.counts.logical_turns = Number.MAX_SAFE_INTEGER;
  assert.equal(validateEvidence(value).ok, true);
});

test("evidence rejects malformed hashes, revisions, metadata and unsupported targets", () => {
  for (const [patch, code] of [
    [{ artifact_sha256: "a".repeat(63) }, "evidence_hash"],
    [{ code_ref: "main" }, "evidence_identity"],
    [{ os_build: "/synthetic/absolute" }, "evidence_identity"],
    [{ run_id: "run-01\n" }, "evidence_identity"],
    [{ platform: "win32", arch: "arm64" }, "evidence_target"],
  ]) reject({ ...fixtureEvidence(), ...patch }, code);
});

test("evidence CLI emits only fixed verdicts including on parse, read and usage errors", (t) => {
  mkdirSync(parent, { recursive: true });
  const root = mkdtempSync(join(parent, "evidence-test-"));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const input = join(root, "input.json");
  function check(args, status, codes) {
    const result = spawnSync(process.execPath, [script, ...args], { encoding: "utf8" });
    assert.equal(result.status, status);
    assert.equal(result.stderr === "", true);
    assert.equal(result.stdout === `${JSON.stringify({ ok: !status, codes })}\n`, true);
  }
  writeFileSync(input, JSON.stringify(fixtureEvidence()));
  check(["--check", "--input", input], 0, []);
  writeFileSync(input, JSON.stringify({ ...fixtureEvidence(), payload: "synthetic" }));
  check(["--check", "--input", input], 1, ["evidence_fields"]);
  writeFileSync(input, "{synthetic");
  check(["--check", "--input", input], 1, ["evidence_json"]);
  check(["--check", "--input", join(root, "missing.json")], 1, ["evidence_read"]);
  check(["--check"], 1, ["evidence_usage"]);
});

test("evidence CLI rejects duplicate keys even with escaped spellings", (t) => {
  mkdirSync(parent, { recursive: true });
  const root = mkdtempSync(join(parent, "evidence-test-"));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const input = join(root, "input.json");
  writeFileSync(input, JSON.stringify(fixtureEvidence()).replace('"counts":{', '"counts":{"input_\\u0074okens":null,'));
  const child = spawnSync(process.execPath, [script, "--check", "--input", input], { encoding: "utf8" });
  assert.equal(child.status, 1);
  assert.equal(child.stdout === '{"ok":false,"codes":["evidence_json"]}\n' && child.stderr === "", true);
});

function checkWireCount(t, token, code) {
  mkdirSync(parent, { recursive: true });
  const root = mkdtempSync(join(parent, "evidence-test-"));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const input = join(root, "input.json");
  const fixture = fixtureEvidence();
  fixture.counts.input_tokens = "COUNT_TOKEN";
  writeFileSync(input, JSON.stringify(fixture).replace('"COUNT_TOKEN"', token));
  const child = spawnSync(process.execPath, [script, "--check", "--input", input], { encoding: "utf8", timeout: 5000 });
  assert.equal(child.status, code ? 1 : 0);
  assert.equal(child.stdout === `${JSON.stringify({ ok: !code, codes: code ? [code] : [] })}\n`
    && child.stderr === "", true);
}

test("evidence CLI rejects a fraction that rounds to an integer", (t) => {
  checkWireCount(t, "1.0000000000000001", "evidence_counts");
});

test("evidence CLI rejects a negative number that rounds to zero", (t) => {
  checkWireCount(t, "-1e-400", "evidence_counts");
});

for (const [label, token, code] of [
  ["zero", "0"],
  ["the maximum safe integer", "9007199254740991"],
  ["null", "null"],
  ["an overflowing integer", "9007199254740992", "evidence_counts"],
  ["a negative integer", "-1", "evidence_counts"],
  ["negative zero", "-0"],
  ["decimal spelling of an integer", "1.0"],
  ["exponent spelling of an integer", "1e0"],
  ["an exact integer with a positive exponent", "1.2500E+2"],
  ["an exact integer with a negative exponent", "1200e-2"],
  ["the maximum safe integer in scientific notation", "0.9007199254740991e16"],
  ["a fraction that rounds down to the maximum safe integer", "9007199254740991.0000000000001", "evidence_counts"],
  ["an out-of-range integer in scientific notation", "90071992547409920e-1", "evidence_counts"],
  ["a scientific-notation fraction with trailing zeros", "1250e-3", "evidence_counts"],
  ["a positive fraction that underflows to zero", "1e-400", "evidence_counts"],
  ["a nonzero negative in scientific notation", "-1000e-3", "evidence_counts"],
  ["a long fraction scaled to an integer", `0.${"0".repeat(400)}1e401`],
  ["a long significand scaled to an integer", `1${"0".repeat(400)}e-400`],
  ["a small exponent with many leading zeros", `1.0e+${"0".repeat(4096)}1`],
  ["signed decimal zero with a huge exponent", `-0.000e+${"9".repeat(4096)}`],
  ["a nonzero value with a huge positive exponent", `1e+${"9".repeat(4096)}`, "evidence_counts"],
  ["a nonzero value with a huge negative exponent", `1e-${"9".repeat(4096)}`, "evidence_counts"],
  ["invalid JSON number syntax", "01", "evidence_json"],
]) {
  test(`evidence CLI ${code ? "rejects" : "accepts"} ${label} as a count`, (t) => {
    checkWireCount(t, token, code);
  });
}

function expectedBatch() {
  return {
    code_ref: "0123456789abcdef0123456789abcdef01234567",
    schema_sha256: "c".repeat(64),
    runs: [
      {
        run_id: "run-01", platform: "darwin", arch: "arm64", os_build: "25A123",
        artifacts: { synthetic: "b".repeat(64), real_binary: "d".repeat(64), real_crate: "e".repeat(64), live_model: "f".repeat(64) },
        routes: [
          { provider_id: "p_fixture", model_id: "vendor/model.v2:free", protocol: "responses", alias: "kaya/fixture" },
          { provider_id: "p_fixture", model_id: "vendor/model.v2:free", protocol: "chat_completions", alias: "kaya/fixture" },
        ],
        budget: { logical_turns: 12, upstream_requests: 48, input_tokens: 120, output_tokens: 60, cost_microusd: 400 },
      },
      {
        run_id: "run-02", platform: "darwin", arch: "arm64", os_build: "25A124",
        artifacts: { synthetic: null, real_binary: "1".repeat(64), real_crate: "2".repeat(64), live_model: null },
        routes: [
          { provider_id: "p_fixture", model_id: "vendor/model.v2:free", protocol: "responses", alias: "kaya/fixture" },
          { provider_id: "p_other", model_id: "other/model", protocol: "anthropic", alias: "kaya/other" },
        ],
        budget: null,
      },
    ],
  };
}

function batchRow(patch = {}) {
  return {
    ...fixtureEvidence(),
    code_ref: "0123456789abcdef0123456789abcdef01234567",
    source: "live_model",
    artifact_sha256: "f".repeat(64),
    counts: { logical_turns: 7, upstream_requests: 29, input_tokens: 90, output_tokens: 50, cost_microusd: 300 },
    ...patch,
  };
}

function secondRow(patch = {}) {
  const row = batchRow();
  return batchRow({
    case_id: "retry",
    route_ref: { ...row.route_ref, protocol: "chat_completions" },
    source: "real_crate", artifact_sha256: "e".repeat(64), outcome: "FAIL", reason_code: "assertion_failed",
    counts: { logical_turns: 5, upstream_requests: 19, input_tokens: 30, output_tokens: 10, cost_microusd: 100 },
    ...patch,
  });
}

function checkBatch(rows, expected, code, label) {
  assert.deepEqual(validateEvidenceBatch(rows, expected), { ok: !code, codes: code ? [code] : [] }, label);
}

test("batch accepts independent targets, routes and exact per-run limits in all five dimensions", () => {
  const row = batchRow();
  const sameCaseOtherBuild = batchRow({
    run_id: "run-02", os_build: "25A124", source: "real_binary", artifact_sha256: "1".repeat(64),
  });
  checkBatch([
    row,
    secondRow({ case_id: row.case_id }),
    sameCaseOtherBuild,
    { ...sameCaseOtherBuild, case_id: "crate_blocked", route_ref: null, source: "real_crate",
      outcome: "BLOCKED", reason_code: "binary_unavailable", artifact_sha256: null, schema_sha256: null },
    { ...sameCaseOtherBuild, case_id: "probe_not_run", route_ref: null, outcome: "NOT_RUN", reason_code: "not_run",
      artifact_sha256: null, schema_sha256: null, counts: fixtureEvidence().counts },
  ], expectedBatch());
});

test("batch accepts inclusive array bounds and unbudgeted non-live null counts", () => {
  const expected = expectedBatch();
  const run = { ...expected.runs[1], routes: [] };
  expected.runs = Array.from({ length: 64 }, (_, i) => ({ ...run, run_id: `run-${i}` }));
  expected.runs[0].routes = Array.from({ length: 64 }, (_, i) => ({
    provider_id: "p_fixture", model_id: `vendor/model-${i}`, protocol: "responses", alias: "kaya/fixture",
  }));
  const rows = Array.from({ length: 2048 }, (_, i) => batchRow({
    run_id: "run-0", os_build: "25A124", case_id: `case-${i}`, route_ref: null,
    source: "synthetic", artifact_sha256: null, counts: fixtureEvidence().counts,
  }));
  checkBatch(rows, expected);
});

test("batch validates the entire closed expectation before inspecting the evidence", () => {
  for (const [label, change] of [
    ["unknown top-level field", (e) => { e.extra = true; }],
    ["missing top-level field", (e) => { delete e.schema_sha256; }],
    ["bad tree", (e) => { e.code_ref = "A".repeat(40); }],
    ["bad schema", (e) => { e.schema_sha256 = ""; }],
    ["empty runs", (e) => { e.runs = []; }],
    ["sparse runs", (e) => { delete e.runs[1]; }],
    ["too many runs", (e) => { e.runs = Array.from({ length: 65 }, (_, i) => ({ ...e.runs[0], run_id: `r${i}` })); }],
    ["duplicate run", (e) => { e.runs[1].run_id = e.runs[0].run_id; }],
    ["invalid run id", (e) => { e.runs[1].run_id = "/invalid"; }],
    ["invalid target", (e) => { e.runs[1].platform = "win32"; }],
    ["invalid OS build", (e) => { e.runs[1].os_build = ""; }],
    ["extra run field", (e) => { e.runs[1].code_ref = e.code_ref; }],
    ["omitted budget", (e) => { delete e.runs[1].budget; }],
    ["extra artifact source", (e) => { e.runs[1].artifacts.unknown = null; }],
    ["omitted artifact source", (e) => { delete e.runs[1].artifacts.live_model; }],
    ["invalid artifact", (e) => { e.runs[1].artifacts.synthetic = ""; }],
    ["null route", (e) => { e.runs[1].routes[0] = null; }],
    ["unknown route field", (e) => { e.runs[1].routes[0].extra = null; }],
    ["malformed route", (e) => { e.runs[1].routes[0].model_id = "C:/model"; }],
    ["sparse routes", (e) => { delete e.runs[1].routes[0]; }],
    ["too many routes", (e) => {
      e.runs[1].routes = Array.from({ length: 65 }, (_, i) => ({ ...e.runs[1].routes[0], model_id: `m${i}` }));
    }],
    ["duplicate route with reordered fields", (e) => {
      const { alias, protocol, model_id, provider_id } = e.runs[1].routes[0];
      e.runs[1].routes.push({ alias, protocol, model_id, provider_id });
    }],
    ["extra budget dimension", (e) => { e.runs[0].budget.total = 0; }],
    ["missing budget dimension", (e) => { delete e.runs[0].budget.input_tokens; }],
    ["null budget dimension", (e) => { e.runs[0].budget.cost_microusd = null; }],
    ["negative budget dimension", (e) => { e.runs[0].budget.output_tokens = -1; }],
    ["fractional budget dimension", (e) => { e.runs[0].budget.output_tokens = 0.5; }],
    ["unsafe budget dimension", (e) => { e.runs[0].budget.input_tokens = Number.MAX_SAFE_INTEGER + 1; }],
    ["hard turn limit", (e) => { e.runs[0].budget.logical_turns = 13; }],
    ["hard request limit", (e) => { e.runs[0].budget.upstream_requests = 49; }],
  ]) {
    const expected = expectedBatch();
    change(expected);
    checkBatch([], expected, "batch_expected", label);
    checkBatch([{ ...batchRow(), extra: "fixture" }], expected, "batch_expected", label);
  }
  for (const expected of [null, [], {}, undefined]) checkBatch([batchRow()], expected, "batch_expected");
});

test("batch rejects invalid arrays and keeps original row validation codes", () => {
  const expected = expectedBatch();
  for (const rows of [null, {}, [], [, batchRow()], Array(2049).fill(batchRow()), Object.assign(Array(2), { 0: {} })]) {
    checkBatch(rows, expected, "batch_rows");
  }
  checkBatch([batchRow({ extra: "fixture" })], expected, "evidence_fields");
  checkBatch([batchRow({ route_ref: {} })], expected, "evidence_route");
  const row = batchRow();
  row.counts.input_tokens = Number.MAX_SAFE_INTEGER + 1;
  checkBatch([row], expected, "evidence_counts");
});

test("batch binds every row to the approved run and exact tree and target", () => {
  const expected = expectedBatch();
  checkBatch([batchRow({ run_id: "run-unapproved" })], expected, "batch_run");
  // 两个源码树字面值共享本次测试所在 HEAD，不用 HEAD 代替任一树。
  for (const patch of [
    { code_ref: "89abcdef0123456789abcdef0123456789abcdef" },
    { platform: "win32", arch: "x64" }, { arch: "x64" }, { os_build: "25A124" },
  ]) checkBatch([batchRow(patch)], expected, "batch_identity");
});

test("batch checks schema and each source artifact against its own approval", () => {
  const expected = expectedBatch();
  checkBatch([batchRow({ schema_sha256: "b".repeat(64) })], expected, "batch_hash");
  checkBatch([batchRow({ schema_sha256: "" })], expected, "evidence_hash");
  for (const [source, good, other] of [
    ["synthetic", "b", "d"], ["real_binary", "d", "e"], ["real_crate", "e", "f"], ["live_model", "f", "b"],
  ]) {
    checkBatch([batchRow({ source, artifact_sha256: good.repeat(64) })], expected);
    checkBatch([batchRow({ source, artifact_sha256: other.repeat(64) })], expected, "batch_hash", source);
  }
  checkBatch([batchRow({ source: "real_binary", artifact_sha256: "1".repeat(64) })], expected, "batch_hash");
});

test("batch allows unavailable fingerprints only for non-results or explicitly approved synthetic nulls", () => {
  for (const [outcome, reason_code] of [["PASS", "ok"], ["FAIL", "assertion_failed"]]) {
    for (const [source, artifact] of [["synthetic", "b"], ["real_binary", "d"], ["real_crate", "e"], ["live_model", "f"]]) {
      for (const field of ["artifact_sha256", "schema_sha256"]) {
        const expected = expectedBatch();
        const row = batchRow({ source, artifact_sha256: artifact.repeat(64), outcome, reason_code, [field]: null });
        checkBatch([row], expected, "batch_hash");
        if (field === "artifact_sha256") expected.runs[0].artifacts[source] = null;
        else expected.schema_sha256 = null;
        checkBatch([row], expected, source === "synthetic" ? undefined : "batch_hash");
      }
    }
  }
  for (const [outcome, reason_code] of [["BLOCKED", "authorization_missing"], ["NOT_RUN", "not_run"]]) {
    const row = batchRow({ outcome, reason_code, schema_sha256: null });
    checkBatch([row], expectedBatch());
    checkBatch([{ ...row, artifact_sha256: "b".repeat(64) }], expectedBatch(), "batch_hash");
    checkBatch([{ ...row, artifact_sha256: null, schema_sha256: "b".repeat(64) }], expectedBatch(), "batch_hash");
  }
});

test("batch compares complete run-local routes and requires a live route even when not run", () => {
  const expected = expectedBatch();
  const row = batchRow();
  const { alias, protocol, model_id, provider_id } = row.route_ref;
  checkBatch([{ ...row, route_ref: { alias, protocol, model_id, provider_id } }], expected);
  for (const patch of [
    { provider_id: "p_other" }, { model_id: "other/model" }, { protocol: "anthropic" }, { alias: "kaya/other" },
  ]) checkBatch([{ ...row, route_ref: { ...row.route_ref, ...patch } }], expected, "batch_route");
  checkBatch([{ ...row, route_ref: {
    provider_id: "p_other", model_id: "other/model", protocol: "anthropic", alias: "kaya/other",
  } }], expected, "batch_route");
  checkBatch([{ ...row, route_ref: null, outcome: "NOT_RUN", reason_code: "not_run" }], expected, "batch_route");
});

test("batch rejects duplicates across runs and sources regardless of route field order", () => {
  const expected = expectedBatch();
  expected.runs[1].os_build = "25A123";
  const row = batchRow();
  const { alias, protocol, model_id, provider_id } = row.route_ref;
  const duplicate = batchRow({
    run_id: "run-02", source: "real_binary", artifact_sha256: "1".repeat(64),
    route_ref: { alias, protocol, model_id, provider_id },
  });
  checkBatch([row, row], expected, "batch_duplicate");
  checkBatch([row, duplicate], expected, "batch_duplicate");
  checkBatch([{ ...row, route_ref: null, source: "real_binary", artifact_sha256: "d".repeat(64) },
    { ...duplicate, route_ref: null }], expected, "batch_duplicate");
  Object.assign(expected.runs[1], { platform: "win32", arch: "x64" });
  checkBatch([row, { ...duplicate, platform: "win32", arch: "x64" }], expected);
});

test("batch counts failed non-live increments across routes and rejects any unknown budgeted count", () => {
  const expected = expectedBatch();
  for (const field of ["logical_turns", "upstream_requests", "input_tokens", "output_tokens", "cost_microusd"]) {
    const retry = secondRow();
    retry.counts[field] += 1;
    checkBatch([retry], expected);
    checkBatch([batchRow(), retry], expected, "batch_budget_exceeded", field);
    retry.counts[field] = null;
    checkBatch([batchRow(), retry], expected, "batch_usage_unknown", field);
  }
});

test("batch detects a safe-integer boundary plus one without overflowing an aggregate", () => {
  const expected = expectedBatch();
  expected.runs[0].budget.input_tokens = Number.MAX_SAFE_INTEGER;
  const row = batchRow();
  row.counts.input_tokens = Number.MAX_SAFE_INTEGER - 1;
  const retry = secondRow();
  retry.counts.input_tokens = 1;
  checkBatch([row, retry], expected);
  retry.counts.input_tokens = 2;
  checkBatch([row, retry], expected, "batch_budget_exceeded");
});

test("batch requires a numeric budget for every live row, even when not run", () => {
  const expected = expectedBatch();
  const row = batchRow({
    run_id: "run-02", os_build: "25A124", outcome: "NOT_RUN", reason_code: "not_run",
    artifact_sha256: null, schema_sha256: null, counts: fixtureEvidence().counts,
  });
  checkBatch([row], expected, "batch_budget_missing");
});

test("batch accepts a full synthetic live suite with measured/reserved/rejected rows", () => {
  // live runner 的 12 行批次形状：10 mandatory + 2 rejected 分支；截断行按
  // 预留上界入账（output=512 为 attempt 预留 cap），负向拒绝全 0 且零
  // upstream attempt；每行 counts 全数值（null 一律 batch_usage_unknown）。
  const runId = "run-live-synthetic";
  const expected = {
    code_ref: "0123456789abcdef0123456789abcdef01234567",
    schema_sha256: "c".repeat(64),
    runs: [{
      run_id: runId, platform: "darwin", arch: "arm64", os_build: "25A123",
      artifacts: { synthetic: "b".repeat(64), real_binary: null, real_crate: null, live_model: null },
      routes: [{ provider_id: "p_fixture", model_id: "vendor/model.v2:free", protocol: "responses", alias: "kaya/fixture" }],
      budget: { logical_turns: 12, upstream_requests: 48, input_tokens: 1000000, output_tokens: 100000, cost_microusd: 50000000 },
    }],
  };
  const row = (case_id, counts) => ({
    ...batchRow(),
    case_id, run_id: runId, source: "synthetic", artifact_sha256: "b".repeat(64),
    counts,
  });
  const measured = (input, output, cost) =>
    row("x", { logical_turns: 0, upstream_requests: 1, input_tokens: input, output_tokens: output, cost_microusd: cost });
  const ids = [
    "model_single_turn", "model_tool_roundtrip", "model_stream_completed", "model_stream_failure",
    "model_recover", "model_long_history_resume", "model_concurrent_threads", "model_reasoning_same_route",
    "compact_rejected_unsupported", "image_rejected_unsupported", "model_cancel", "model_stream_truncated",
  ];
  const rows = [
    measured(178, 2, 366),
    row(ids[1], { logical_turns: 0, upstream_requests: 2, input_tokens: 970, output_tokens: 4, cost_microusd: 1960 }),
    measured(183, 2, 376),
    // model_stream_failure 是 terminal 批（F3：先真实转发再失败 → 结算
    // Unknown/预留上界诚实入账并封批，绝不记零用量）。
    row(ids[3], { logical_turns: 0, upstream_requests: 1, input_tokens: 181, output_tokens: 512, cost_microusd: 2922 }),
    measured(174, 2, 358),
    row(ids[5], { logical_turns: 0, upstream_requests: 3, input_tokens: 1906, output_tokens: 6, cost_microusd: 3842 }),
    row(ids[6], { logical_turns: 0, upstream_requests: 2, input_tokens: 358, output_tokens: 4, cost_microusd: 736 }),
    measured(938, 2, 1886),
    row(ids[8], { logical_turns: 0, upstream_requests: 0, input_tokens: 0, output_tokens: 0, cost_microusd: 0 }),
    row(ids[9], { logical_turns: 0, upstream_requests: 0, input_tokens: 0, output_tokens: 0, cost_microusd: 0 }),
    measured(173, 2, 356),
    row(ids[11], { logical_turns: 0, upstream_requests: 1, input_tokens: 183, output_tokens: 512, cost_microusd: 2926 }),
  ];
  rows.forEach((r, i) => { r.case_id = ids[i]; });
  assert.deepEqual(validateEvidenceBatch(rows, expected), { ok: true, codes: [] });
  // 截断行 output 预留（512）仍受预算约束：把预算压到 511 必须超限。
  expected.runs[0].budget.output_tokens = 511;
  assert.deepEqual(validateEvidenceBatch(rows, expected), { ok: false, codes: ["batch_budget_exceeded"] });
  expected.runs[0].budget.output_tokens = 100000;
  // 任一 live 行 null count 一律 batch_usage_unknown（绝不猜 0）。
  rows[11].counts.cost_microusd = null;
  assert.deepEqual(validateEvidenceBatch(rows, expected), { ok: false, codes: ["batch_usage_unknown"] });
  // 拒绝分支声称的 attempt 同样吃预算：超出剩余额度即 batch_budget_exceeded
  // （单 case 的 gate_case_rejection_attempt 由 evaluateGates 另行把关）。
  rows[11].counts.cost_microusd = 2926;
  rows[8].counts.upstream_requests = 37;
  assert.deepEqual(validateEvidenceBatch(rows, expected), { ok: false, codes: ["batch_budget_exceeded"] });
});

test("batch does not rewrite inputs or carry used budget across calls", () => {
  const rows = [batchRow(), secondRow()];
  const expected = expectedBatch();
  const original = structuredClone({ rows, expected });
  checkBatch(rows, expected);
  rows[1].counts.input_tokens += 1;
  checkBatch(rows, expected, "batch_budget_exceeded");
  rows[1].counts.input_tokens -= 1;
  checkBatch(rows, expected);
  assert.deepEqual({ rows, expected }, original);
});

// 独立列举准入矩阵；fixture 和断言不读取实现中的清单。
const gateSharedSynthetic = [
  "fragmented_utf8_and_interleaved_responses",
  "unknown_request_and_shell_are_denied",
  "bounded_frame_pending_and_events",
  "deadlines_and_eof_are_not_completion",
  "old_epoch_and_duplicate_ids_cannot_publish",
  "tool_reply_is_bound_and_single_use",
  "live_gate_requires_flags_and_enforceable_budget",
  "budget_reserves_before_each_upstream_attempt",
  "p0_iso_stop_helper_macos",
  "p0_iso_stop_setsid_macos",
];
const gateSharedBinary = [
  "real_launch_drops_ambient_configuration",
  "real_files_and_descendants_are_confined",
  "real_only_bound_local_endpoint_is_reachable",
  "p0_iso_stop_handshaken_sidecar_macos",
  "p0_iso_stop_unhandshaken_sidecar_macos",
];
const gateRouteBinary = [
  "real_capability_cannot_cross_process_scope_or_route",
  "real_tools_and_ambient_features_are_closed",
  "reasoning_affinity_and_route_revocation",
];
const gateLive = [
  "model_single_turn", "model_tool_roundtrip", "model_stream_completed", "model_stream_failure",
  "model_stream_truncated", "model_long_history_resume", "model_cancel", "model_recover",
  "model_concurrent_threads", "model_reasoning_same_route",
];
const gateMemory = [
  "actual_extract_consolidate_read_delete",
  "scope_acl_is_not_ranking",
  "single_writer_survives_process_race",
  "tombstone_rejects_late_worker",
  "crash_recovery_preserves_revision",
  "supervisor_rollout_eligibility",
  "gateway_failure_has_no_direct_fallback",
  "real_memory_worker_join_and_reclaim",
];
const gateChat = [...gateSharedSynthetic, ...gateSharedBinary, ...gateRouteBinary, ...gateLive, "model_compact", "model_image"];
const gateOptions = [["model_compact", "compact_rejected_unsupported"], ["model_image", "image_rejected_unsupported"]];
const gateProblem = (case_id, reason_code) => ({ case_id, reason_code });
const gateMissing = (cases) => cases.map((id) => gateProblem(id, "gate_case_missing"));

function gateFixture() {
  const { schema_sha256, code_ref, runs: [baseRun] } = expectedBatch();
  const code_tree_sha256 = "3".repeat(64);
  const dependency_sha256 = "4".repeat(64);
  const run = { ...baseRun, code_tree_sha256, dependency_sha256,
    artifacts: { ...baseRun.artifacts, live_model: baseRun.artifacts.real_binary },
  };
  const expected = {
    code_ref, schema_sha256, code_tree_sha256, dependency_sha256,
    runs: [run],
    release: {
      version: "codex-cli 0.169.0",
      source_revision: "d32063f96c2dff1dc96af839b3952abb6acfeda4",
      manifest_sha256: "5".repeat(64),
      license_sha256: "6".repeat(64),
      notice_sha256: "9d71575ecfd9a843fc1677b0efb08053c6ba9fd686a0de1a6f5382fd3c220915",
      schema_sha256: "c".repeat(64),
      artifacts: [{ platform: "darwin", arch: "arm64", sha256: "d".repeat(64) }],
    },
    targets: [{
      platform: "darwin", arch: "arm64", os_build: "25A123",
      route_ref: structuredClone(run.routes[0]), service: "standard", service_decision_sha256: null,
    }],
  };
  const row = (case_id, source, route_ref = run.routes[0]) => ({
    ...batchRow(), case_id, source, route_ref: structuredClone(route_ref),
    artifact_sha256: run.artifacts[source],
    counts: {
      logical_turns: source === "live_model" ? 1 : 0, upstream_requests: source === "live_model" ? 1 : 0,
      input_tokens: 0, output_tokens: 0, cost_microusd: 0,
    },
  });
  const chat = [
    ...gateSharedSynthetic.map((id) => row(id, "synthetic", null)),
    ...gateSharedBinary.map((id) => row(id, "real_binary", null)),
    ...gateRouteBinary.map((id) => row(id, "real_binary")),
    ...[...gateLive, "model_compact", "model_image"].map((id) => row(id, "live_model")),
  ];
  const memory = gateMemory.map((id) => row(id, "real_crate"));
  return { expected, chat, memory, row };
}

function gateView(target, blockers = [], limitations = []) {
  const { platform, arch, os_build, route_ref } = target;
  return { platform, arch, os_build, route_ref, decision: blockers.length ? "NO_GO" : "GO", blockers, limitations };
}

function expectGates(evidence, expected, chatBlockers = [], memoryBlockers = [], limitations = []) {
  const [target] = expected.targets;
  assert.deepEqual(evaluateGates(evidence, expected), {
    chat: [gateView(target, chatBlockers, limitations)],
    memory: [gateView(target, memoryBlockers)],
  });
}

test("gates return independent Chat and Memory decisions and never invent targets or cases", () => {
  const { expected, chat, memory, row } = gateFixture();
  const extra = row("not_a_registered_case", "real_crate", expected.runs[0].routes[1]);
  const before = structuredClone({ expected, chat, memory });
  expectGates([...chat, extra], expected, [], gateMissing(gateMemory));
  expectGates(memory, expected, gateMissing(gateChat));
  expectGates([...memory, ...chat].reverse(), expected);
  assert.deepEqual({ expected, chat, memory }, before);
});

test("gates fail each matrix omission only in its own gate, in fixed case order", () => {
  const { expected, chat, memory } = gateFixture();
  for (const id of gateChat) {
    expectGates([...chat.filter((row) => row.case_id !== id), ...memory], expected, gateMissing([id]));
  }
  for (const id of gateMemory) {
    expectGates([...chat, ...memory.filter((row) => row.case_id !== id)], expected, [], gateMissing([id]));
  }
  expectGates([], expected, gateMissing(gateChat), gateMissing(gateMemory));
});

test("gates cannot combine complementary common cases from different builds or fall back to a routed case", () => {
  const a = gateFixture();
  const b = gateFixture();
  const secondRun = { ...b.expected.runs[0], run_id: "run-build-b", os_build: "25A124" };
  const secondTarget = { ...b.expected.targets[0], os_build: "25A124" };
  const [firstId, secondId] = gateSharedSynthetic;
  a.expected.runs.push(secondRun);
  a.expected.targets.unshift(secondTarget);
  const rows = [
    ...a.chat.filter((row) => row.case_id !== firstId), ...a.memory,
    ...b.chat.filter((row) => row.case_id !== secondId).concat(b.memory)
      .map((row) => ({ ...row, run_id: secondRun.run_id, os_build: secondRun.os_build })),
    a.row(firstId, "synthetic"),
  ];
  assert.deepEqual(evaluateGates(rows, a.expected), {
    chat: [gateView(secondTarget, gateMissing([secondId])), gateView(a.expected.targets[1], gateMissing([firstId]))],
    memory: a.expected.targets.map((target) => gateView(target)),
  });
});

test("gates use the full approved route tuple and render the approved route view", () => {
  const { expected, chat, memory } = gateFixture();
  const [target] = expected.targets;
  const reordered = { alias: target.route_ref.alias, protocol: target.route_ref.protocol,
    model_id: target.route_ref.model_id, provider_id: target.route_ref.provider_id };
  const other = [
    { provider_id: "p_other" }, { model_id: "other/model" }, { protocol: "chat_completions" }, { alias: "kaya/other" },
  ].map((patch) => ({ ...target, route_ref: { ...target.route_ref, ...patch } }));
  expected.targets = [...other, { ...target, route_ref: reordered }];
  expected.runs[0].routes = [target.route_ref, ...other.map((t) => t.route_ref)];
  const verdict = evaluateGates([...chat, ...memory], expected);
  assert.deepEqual(verdict, {
    chat: [...other.map((t) => gateView(t, gateMissing(gateChat.slice(gateSharedSynthetic.length + gateSharedBinary.length)))), gateView(expected.targets[4])],
    memory: [...other.map((t) => gateView(t, gateMissing(gateMemory))), gateView(expected.targets[4])],
  });
  assert.deepEqual(Reflect.ownKeys(verdict.chat[4].route_ref).sort(), ["alias", "model_id", "protocol", "provider_id"]);
});

test("gates reject malformed approval with only gate_expected before inspecting evidence", () => {
  const invalid = (expected) => {
    for (const evidence of [[], [{ unregistered: true }]]) {
      assert.throws(() => evaluateGates(evidence, expected), { name: "Error", message: "gate_expected" });
    }
  };
  for (const expected of [null, {}, [], undefined]) invalid(expected);
  for (const change of [
    (e) => { e.go = true; },
    (e) => { e.code_ref = "main"; },
    (e) => { delete e.release; },
    (e) => { e.schema_sha256 = "9".repeat(64); },
    (e) => { e.code_tree_sha256 = null; },
    (e) => { e.dependency_sha256 = "A".repeat(64); },
    (e) => { e.runs = []; },
    (e) => { delete e.runs[0]; },
    (e) => { e.runs.push({ ...e.runs[0] }); },
    (e) => { e.runs[0].budget.input_tokens = "120"; },
    (e) => { e.runs[0].artifacts.extra = null; },
    (e) => { delete e.runs[0].dependency_sha256; },
    (e) => { e.runs[0].extra = true; },
    (e) => { e.targets = []; },
    (e) => { e.targets = Array(65).fill(e.targets[0]); },
    (e) => { delete e.targets[0]; },
    (e) => { e.targets[0].extra = null; },
    (e) => { e.targets[0].route_ref = null; },
    (e) => { e.targets[0].route_ref.extra = true; },
    (e) => { e.targets[0].arch = "powerpc"; },
    (e) => { e.targets[0].os_build = ""; },
    (e) => { e.targets[0].service = "unknown"; },
    (e) => { e.targets[0].service_decision_sha256 = "8".repeat(64); },
    (e) => { e.targets[0].service = "chatgpt_subscription"; e.targets[0].service_decision_sha256 = ""; },
    (e) => { e.targets[0].route_ref.provider_id = "openai-chatgpt"; },
    (e) => {
      const { alias, protocol, model_id, provider_id } = e.targets[0].route_ref;
      e.targets.push({ ...e.targets[0], route_ref: { alias, protocol, model_id, provider_id } });
    },
    (e) => { e.release.version = "0.169.0"; },
    (e) => { e.release.source_revision = "1".repeat(40); },
    (e) => { e.release.extra = true; },
    ...["manifest_sha256", "license_sha256", "notice_sha256", "schema_sha256"]
      .map((key) => (e) => { e.release[key] = null; }),
    (e) => { e.release.artifacts = []; },
    (e) => { e.release.artifacts.length = 2; },
    (e) => { e.release.artifacts = Array(4).fill(e.release.artifacts[0]); },
    (e) => { e.release.artifacts.push({ ...e.release.artifacts[0], sha256: "9".repeat(64) }); },
    (e) => { e.release.artifacts[0].platform = "win32"; },
    (e) => { e.release.artifacts[0].sha256 = ""; },
    (e) => { e.release.artifacts[0].extra = true; },
  ]) {
    const { expected } = gateFixture();
    change(expected);
    invalid(expected);
  }
});

test("gates refuse the entire approval when even an unused run mixes source or dependency fingerprints", () => {
  for (const field of ["code_tree_sha256", "dependency_sha256"]) {
    const { expected, chat, memory } = gateFixture();
    expected.runs.push({ ...expected.runs[0], run_id: "different-build", [field]: "9".repeat(64) });
    assert.throws(() => evaluateGates([...chat, ...memory], expected), { name: "Error", message: "gate_expected" });
  }
});

test("gates surface only the first R15 batch error for all targets, before any local calculation", () => {
  for (const [code, change] of [
    ["batch_rows", () => null],
    ["evidence_fields", (rows) => { rows[0].payload = true; return rows; }],
    ["evidence_reason", (rows) => { rows[0].reason_code = "unregistered"; return rows; }],
    ["evidence_counts", (rows) => { rows.at(-1).counts.input_tokens = "1"; return rows; }],
    ["batch_run", (rows) => { rows[0].run_id = "not-approved"; return rows; }],
    ["batch_identity", (rows) => { rows[0].os_build = "25A124"; return rows; }],
    ["batch_hash", (rows) => { rows[0].artifact_sha256 = "9".repeat(64); return rows; }],
    ["batch_route", (rows) => { rows.at(-1).route_ref.alias = "kaya/unapproved"; return rows; }],
    ["batch_duplicate", (rows) => [...rows, { ...rows[0], source: "real_binary", artifact_sha256: "d".repeat(64) }]],
    ["batch_budget_missing", (rows, expected) => { expected.runs[0].budget = null; return rows; }],
    ["batch_usage_unknown", (rows) => { rows.at(-1).counts.upstream_requests = null; return rows; }],
    ["batch_budget_exceeded", (rows) => { rows.at(-1).counts.upstream_requests = 48; return rows; }],
  ]) {
    const { expected, chat, memory } = gateFixture();
    expected.release = null;
    expected.targets.push({ ...expected.targets[0], os_build: "25A124" });
    const rows = change([...chat, ...memory], expected);
    const blocked = expected.targets.map((t) => gateView(t, [gateProblem(null, code)]));
    assert.deepEqual(evaluateGates(rows, expected), { chat: blocked, memory: blocked }, code);
  }
});

test("gates require exact case source, PASS with ok, matched non-null hashes, and a live attempt", () => {
  const { expected, chat, memory } = gateFixture();
  const badSource = chat.find((row) => row.case_id === "p0_iso_stop_handshaken_sidecar_macos");
  Object.assign(badSource, { source: "real_crate", artifact_sha256: "e".repeat(64), outcome: "FAIL" });
  Object.assign(chat[0], { outcome: "NOT_RUN", artifact_sha256: null, schema_sha256: null, reason_code: "not_run" });
  chat[1].reason_code = "assertion_failed";
  expected.runs[0].artifacts.synthetic = null;
  for (const row of chat.slice(1, gateSharedSynthetic.length)) row.artifact_sha256 = null;
  chat.find((row) => row.case_id === "model_stream_failure").counts.upstream_requests = 0;
  memory[0].outcome = "FAIL";
  expectGates([...chat, ...memory], expected, [
    gateProblem(gateSharedSynthetic[0], "gate_case_outcome"),
    gateProblem(gateSharedSynthetic[1], "gate_case_outcome"),
    ...gateSharedSynthetic.slice(2).map((id) => gateProblem(id, "gate_case_artifact")),
    gateProblem("p0_iso_stop_handshaken_sidecar_macos", "gate_case_source"),
    gateProblem("model_stream_failure", "gate_case_no_attempt"),
  ], [gateProblem(gateMemory[0], "gate_case_outcome")]);
});

test("gates do not let a synthetic case with an approved null schema qualify", () => {
  const { expected, chat } = gateFixture();
  expected.release = null;
  expected.schema_sha256 = null;
  const row = { ...chat[0], schema_sha256: null };
  const release = gateProblem(null, "gate_release_missing");
  expectGates([row], expected, [
    release, gateProblem(gateChat[0], "gate_case_artifact"), ...gateMissing(gateChat.slice(1)),
  ], [release, ...gateMissing(gateMemory)]);
});

test("gates require release and a matching platform and architecture for both decisions", () => {
  const { expected, chat, memory } = gateFixture();
  const evidence = [...chat, ...memory];
  const release = expected.release;
  expected.release = null;
  const missing = [gateProblem(null, "gate_release_missing")];
  expectGates(evidence, expected, missing, missing);
  expected.release = release;
  for (const artifact of [{ platform: "win32", arch: "x64" }, { platform: "darwin", arch: "x64" }]) {
    Object.assign(release.artifacts[0], artifact);
    const wrongTarget = [gateProblem(null, "gate_release_target")];
    expectGates(evidence, expected, wrongTarget, wrongTarget);
  }
  release.artifacts.push({ platform: "darwin", arch: "arm64", sha256: "d".repeat(64) });
  expectGates(evidence, expected);
});

test("gates bind every reported binary hash to the release on its exact route, including extra failed cases", () => {
  const { expected, chat, memory, row } = gateFixture();
  const run = expected.runs[0];
  const otherRoute = run.routes[1];
  const [target] = expected.targets;
  const other = { ...target, route_ref: otherRoute };
  expected.targets.push(other);
  const differentHash = "9".repeat(64);
  expected.runs.push({
    ...run, run_id: "run-other", artifacts: { ...run.artifacts, real_binary: differentHash },
  });
  const extra = {
    ...row("unregistered_binary_case", "real_binary", otherRoute), run_id: "run-other",
    artifact_sha256: differentHash, outcome: "FAIL", reason_code: "assertion_failed",
  };
  const rows = [...chat, ...memory, ...memory.map((item) => ({ ...item, route_ref: otherRoute })), extra];
  const binary = gateProblem(null, "gate_release_binary");
  assert.deepEqual(evaluateGates(rows, expected), {
    chat: [gateView(target), gateView(other, [binary, ...gateMissing(gateChat.slice(gateSharedSynthetic.length + gateSharedBinary.length))])],
    memory: [gateView(target), gateView(other, [binary])],
  });
  extra.artifact_sha256 = null;
  extra.outcome = "BLOCKED";
  assert.deepEqual(evaluateGates(rows, expected).memory, [gateView(target), gateView(other)]);
});

test("gates accept a run-approved private real-binary artifact while release identity stays official", () => {
  const { expected, chat, memory } = gateFixture();
  const run = expected.runs[0];
  // Task 4A 的冻结批次形状：官方 release identity 仍是 manifest 的
  // 739cda86…；real-binary 证据来自 run approval 明确登记的私有
  // 51d7e21d…，公开路由是与授权 live 同源的 DeepSeek 四元组。
  const privateHash = "51d7e21d088c47004f2077e7749f227a680e5734c87d4a93fcf1ae641f7b5da2";
  const officialHash = "739cda86e15d30a6e2b40cf8dcbbfb988aaf48b305b27065573bb8e9fd41d002";
  const deepseek = {
    provider_id: "p_571181de", model_id: "deepseek-v4.1-flash",
    protocol: "responses", alias: "kaya/deepseek-v4-1-flash",
  };
  expected.release.artifacts[0].sha256 = officialHash;
  run.artifacts.real_binary = privateHash;
  run.artifacts.live_model = privateHash;
  run.routes[0] = structuredClone(deepseek);
  expected.targets[0].route_ref = structuredClone(deepseek);
  for (const item of [...chat, ...memory]) {
    if (item.route_ref !== null) item.route_ref = structuredClone(deepseek);
    if (item.source === "real_binary" || item.source === "live_model") item.artifact_sha256 = privateHash;
  }
  expectGates([...chat, ...memory], expected);
});

test("gates check a common binary against the release on its own build", () => {
  const { expected, chat, memory, row } = gateFixture();
  const run = expected.runs[0];
  const otherRun = { ...run, run_id: "run-other-build", os_build: "25A124" };
  expected.runs.push(otherRun);
  const offBuild = { ...row("unregistered_common_binary", "real_binary", null),
    run_id: otherRun.run_id, os_build: otherRun.os_build, artifact_sha256: "9".repeat(64) };
  otherRun.artifacts = { ...run.artifacts, real_binary: offBuild.artifact_sha256 };
  expectGates([...chat, ...memory, offBuild], expected);
  const sameBuild = { ...offBuild, os_build: run.os_build };
  otherRun.os_build = run.os_build;
  const blocker = [gateProblem(null, "gate_release_binary")];
  expectGates([...chat, ...memory, sameBuild], expected, blocker, blocker);
});

test("gates accept bounded compact and image rejections as ordered limitations only", () => {
  const { expected, chat, memory, row } = gateFixture();
  const rejections = [...gateOptions].reverse().map(([, id]) => row(id, "real_binary"));
  const withoutOptional = chat.filter((item) => !gateOptions.some(([id]) => item.case_id === id));
  const limitations = gateOptions.map(([, id]) => gateProblem(id, "gate_unsupported"));
  expectGates([...withoutOptional, ...memory, ...rejections], expected, [], [], limitations);
  expectGates([...withoutOptional.slice(1), ...memory, ...rejections], expected, gateMissing([gateChat[0]]), [], limitations);
  expectGates([...chat, ...memory, ...rejections], expected,
    gateOptions.map(([id]) => gateProblem(id, "gate_case_conflict")));
  expectGates([...chat, ...memory, ...rejections, rejections[0]], expected,
    [gateProblem(null, "batch_duplicate")], [gateProblem(null, "batch_duplicate")]);
});

test("gates select a qualifying optional branch or report the positive error ahead of the negative error", () => {
  const { expected, chat, memory, row } = gateFixture();
  const compact = chat.find((item) => item.case_id === "model_compact");
  const rejectCompact = row("compact_rejected_unsupported", "real_binary");
  const withCompact = [...chat, ...memory, rejectCompact];
  const withoutCompact = withCompact.filter((item) => item !== compact);
  rejectCompact.counts.upstream_requests = 1;
  expectGates(withCompact, expected);
  expectGates(withoutCompact, expected, [gateProblem(rejectCompact.case_id, "gate_case_rejection_attempt")]);
  compact.counts.upstream_requests = 0;
  expectGates(withCompact, expected, [gateProblem(compact.case_id, "gate_case_no_attempt")]);
  rejectCompact.counts.upstream_requests = 0;
  expectGates(withCompact, expected, [], [], [gateProblem(rejectCompact.case_id, "gate_unsupported")]);

  expected.runs.push({ ...expected.runs[0], run_id: "run-reject", budget: null });
  rejectCompact.run_id = "run-reject";
  rejectCompact.counts.upstream_requests = null;
  expectGates(withoutCompact, expected, [gateProblem(rejectCompact.case_id, "gate_case_rejection_attempt")]);
  rejectCompact.counts.upstream_requests = 0;
  rejectCompact.reason_code = "assertion_failed";
  expectGates(withoutCompact, expected, [gateProblem(rejectCompact.case_id, "gate_case_outcome")]);
});

test("gates require independent subscription approval per route, not an alias or provider heuristic", () => {
  const { expected, chat, memory } = gateFixture();
  const [target] = expected.targets;
  target.route_ref.alias = "kaya/openai-chatgpt";
  expected.runs[0].routes[0].alias = target.route_ref.alias;
  for (const row of [...chat, ...memory]) {
    if (row.route_ref !== null) row.route_ref.alias = target.route_ref.alias;
  }
  expectGates([...chat, ...memory], expected);
  const sub = {
    ...target, route_ref: { ...target.route_ref, provider_id: "openai-chatgpt" },
    service: "chatgpt_subscription", service_decision_sha256: null,
  };
  expected.targets.unshift(sub);
  expected.runs.push({ ...expected.runs[0], run_id: "run-sub", routes: [sub.route_ref] });
  const rows = [...chat, ...memory, ...[...chat, ...memory].filter((row) => row.route_ref !== null)
    .map((row) => ({ ...row, run_id: "run-sub", route_ref: sub.route_ref }))];
  const blocked = [gateProblem(null, "gate_service_decision_missing")];
  assert.deepEqual(evaluateGates(rows, expected), {
    chat: [gateView(sub, blocked), gateView(target)],
    memory: [gateView(sub, blocked), gateView(target)],
  });
  sub.service_decision_sha256 = "8".repeat(64);
  assert.deepEqual(evaluateGates(rows, expected), {
    chat: [gateView(sub), gateView(target)], memory: [gateView(sub), gateView(target)],
  });
});

test("gates order release, service, fixed cases, then compact and image blockers", () => {
  const { expected, row } = gateFixture();
  const run = expected.runs[0];
  // release blocker：同一 target 的 common/routed 证据混用官方 release binary
  // 与 run-approved 私有 binary（私有与官方不得在同一 target 拼接）。
  const privateHash = "51d7e21d088c47004f2077e7749f227a680e5734c87d4a93fcf1ae641f7b5da2";
  expected.runs.push({
    ...run, run_id: "run-private", artifacts: { ...run.artifacts, real_binary: privateHash, live_model: privateHash },
  });
  const mixed = {
    ...row("unregistered_private_case", "real_binary"),
    run_id: "run-private", artifact_sha256: privateHash,
  };
  expected.targets[0].service = "chatgpt_subscription";
  const blockers = [gateProblem(null, "gate_release_binary"), gateProblem(null, "gate_service_decision_missing")];
  expectGates([row("unregistered_case", "real_binary"), mixed], expected,
    [...blockers, ...gateMissing(gateChat)], [...blockers, ...gateMissing(gateMemory)]);
  expected.release = null;
  blockers[0] = gateProblem(null, "gate_release_missing");
  expectGates([], expected, [...blockers, ...gateMissing(gateChat)], [...blockers, ...gateMissing(gateMemory)]);
});

test("gates reject mixing a release binary and a run-approved private binary in one target", () => {
  const { expected, chat, memory } = gateFixture();
  const run = expected.runs[0];
  const privateHash = "51d7e21d088c47004f2077e7749f227a680e5734c87d4a93fcf1ae641f7b5da2";
  expected.runs.push({
    ...run, run_id: "run-private", artifacts: { ...run.artifacts, real_binary: privateHash, live_model: privateHash },
  });
  // 官方 binary 的 common 行保留 d…；routed 行改由私有 run 出具（51d7…）。
  const routedRows = [...chat, ...memory].map((item) => (item.source === "real_binary"
    && item.route_ref !== null
    ? { ...item, run_id: "run-private", artifact_sha256: privateHash } : item));
  const blocker = [gateProblem(null, "gate_release_binary")];
  const verdict = evaluateGates(routedRows, expected);
  assert.equal(verdict.chat[0].decision, "NO_GO");
  assert.deepEqual(verdict.chat[0].blockers, blocker);
  assert.equal(verdict.memory[0].decision, "NO_GO");
  assert.deepEqual(verdict.memory[0].blockers, blocker);
  // 全 target 统一使用私有 binary 时同一证据即 GO（私有 artifact 被明确批准）。
  const officialFree = [...chat, ...memory].map((item) => (item.source === "real_binary" || item.source === "live_model"
    ? { ...item, run_id: "run-private", artifact_sha256: privateHash } : item));
  expectGates(officialFree, expected);
});

test("G0-Chat refuses live evidence from a different binary even when the run registered both", () => {
  const { expected, chat, memory } = gateFixture();
  const otherHash = "7".repeat(64);
  expected.runs[0].artifacts.live_model = otherHash;
  const mixed = chat.map((row) => row.source === "live_model" ? { ...row, artifact_sha256: otherHash } : row);
  expectGates([...mixed, ...memory], expected, [gateProblem(null, "gate_release_binary")]);
});

test("gates reject an unapproved real-binary hash at the batch boundary", () => {
  const { expected, chat, memory } = gateFixture();
  // 没有 run approval 登记过的 hash：batch 校验先拒绝（既有固定码），
  // gate 输出同样只能 NO_GO，绝不因为 hash 形状合法就放行。
  const unapproved = "6".repeat(64);
  const rows = [...chat, ...memory, {
    ...chat.find((item) => item.source === "real_binary" && item.route_ref === null),
    case_id: "unapproved_binary_case",
    artifact_sha256: unapproved,
  }];
  const verdict = evaluateGates(rows, expected);
  assert.equal(verdict.chat[0].decision, "NO_GO");
  assert.deepEqual(verdict.chat[0].blockers, [gateProblem(null, "batch_hash")]);
  assert.equal(verdict.memory[0].decision, "NO_GO");
});

test("gates still accept the original official release binary when its run approval declares it", () => {
  const { expected, chat, memory } = gateFixture();
  // 官方 release artifact 与 run.artifacts.real_binary 一致时，原 binary
  // 仍可用于其批准 run（release identity 不变）。
  assert.equal(expected.runs[0].artifacts.real_binary, expected.release.artifacts[0].sha256);
  expectGates([...chat, ...memory], expected);
});

function withGateSentinel(check) {
  let calls = 0;
  function sentinel() {
    calls += 1;
    throw new Error("fixture_input_hook");
  }
  try {
    check(sentinel);
  } finally {
    assert.equal(calls, 0, "input hooks must not run");
  }
}

function expectGateDataRejected(evidence, expected) {
  const blocked = expected.targets.map((target) => gateView(target, [gateProblem(null, "gate_evidence_data")]));
  assert.deepEqual(evaluateGates(evidence, expected), { chat: blocked, memory: blocked });
}

for (const field of ["targets", "runs"]) {
  test(`gates reject an approved ${field} iterator without invoking it`, () => withGateSentinel((sentinel) => {
    const { expected } = gateFixture();
    expected[field][Symbol.iterator] = sentinel;
    assert.throws(() => evaluateGates([], expected), { name: "Error", message: "gate_expected" });
  }));
}

test("gates reject an evidence iterator for every approved target without invoking it", () => withGateSentinel((sentinel) => {
  const { expected, chat } = gateFixture();
  expected.targets.push({ ...expected.targets[0], os_build: "25A124" });
  chat[Symbol.iterator] = sentinel;
  expectGateDataRejected(chat, expected);
}));

test("gates reject a nested approval getter without evaluating it", () => withGateSentinel((sentinel) => {
  const { expected } = gateFixture();
  Object.defineProperty(expected.targets[0].route_ref, "model_id", { enumerable: true, get: sentinel });
  assert.throws(() => evaluateGates([], expected), { name: "Error", message: "gate_expected" });
}));

test("gates reject a nested evidence getter without evaluating it", () => withGateSentinel((sentinel) => {
  const { expected, chat } = gateFixture();
  Object.defineProperty(chat[0].counts, "upstream_requests", { enumerable: true, get: sentinel });
  expectGateDataRejected(chat, expected);
}));

test("gates reject an approval Proxy before any reflection", () => withGateSentinel((sentinel) => {
  const { expected } = gateFixture();
  expected.targets[0] = new Proxy(expected.targets[0], {
    getPrototypeOf: sentinel, ownKeys: sentinel, getOwnPropertyDescriptor: sentinel, get: sentinel,
  });
  assert.throws(() => evaluateGates([], expected), { name: "Error", message: "gate_expected" });
}));

test("gates validate the entire approval before rejecting evidence Proxies without reflection", () => withGateSentinel((sentinel) => {
  const { expected, chat } = gateFixture();
  const traps = { getPrototypeOf: sentinel, ownKeys: sentinel, getOwnPropertyDescriptor: sentinel, get: sentinel };
  const proxyArray = new Proxy(chat, traps);
  expected.runs[0].budget.input_tokens = "120";
  assert.throws(() => evaluateGates(proxyArray, expected), { name: "Error", message: "gate_expected" });
  expected.runs[0].budget.input_tokens = 120;
  expectGateDataRejected(proxyArray, expected);
  expectGateDataRejected([new Proxy(chat[0], traps)], expected);
}));

test("gates reject an approved route with an extra symbol instead of echoing it", () => {
  const { expected } = gateFixture();
  expected.targets[0].route_ref[Symbol("fixture_extra")] = 1;
  assert.throws(() => evaluateGates([], expected), { name: "Error", message: "gate_expected" });
});

for (const [label, decorate] of [
  ["a non-enumerable field", (row) => Object.defineProperty(row, "hidden", { value: 1 })],
  ["an own symbol field", (row) => { row[Symbol("fixture_extra")] = 1; }],
  ["a custom clone method", (row, sentinel) => { row.clone = sentinel; }],
  ["a toJSON method", (row, sentinel) => { row.toJSON = sentinel; }],
  ["a custom record prototype", (row) => Object.setPrototypeOf(row, {})],
]) {
  test(`gates reject evidence with ${label} without invoking hooks`, () => withGateSentinel((sentinel) => {
    const { expected, chat } = gateFixture();
    decorate(chat[0], sentinel);
    expectGateDataRejected(chat, expected);
  }));
}

for (const [label, input] of [
  ["a sparse array", () => Array(1)],
  ["an array with extra string fields", () => Object.assign([], { extra: 1 })],
  ["an array with a custom prototype", () => Object.setPrototypeOf([], Object.create(Array.prototype))],
  ["an array beyond the length bound", () => Array(2049).fill(null)],
  ["a record beyond the field bound", () => [Object.fromEntries(Array.from({ length: 33 }, (_, i) => [`k${i}`, i]))]],
  ["input deeper than eight edges", () => Array.from({ length: 9 }).reduce((child) => [child], null)],
  ["a cycle", () => { const record = {}; record.self = record; return [record]; }],
  ["input beyond the node budget", () => {
    const record = Object.fromEntries(Array.from({ length: 32 }, (_, i) => [`k${i}`, i]));
    return Array(1500).fill([record, record]);
  }],
]) {
  test(`gates reject ${label} with the fixed data blocker`, () => {
    const { expected } = gateFixture();
    expectGateDataRejected(input(), expected);
  });
}

test("gates keep plain data semantics including null prototypes, empty arrays, and 2048 rows", () => {
  const { expected, chat, memory, row } = gateFixture();
  const evidence = [...chat, ...memory];
  Object.setPrototypeOf(expected, null);
  Object.setPrototypeOf(expected.targets[0].route_ref, null);
  Object.setPrototypeOf(evidence[0], null);
  for (let i = evidence.length; i < 2048; i += 1) evidence.push(row(`case-${i}`, "synthetic", null));
  const view = gateView({ ...expected.targets[0], route_ref: { ...expected.targets[0].route_ref } });
  assert.deepEqual(evaluateGates(evidence, expected), { chat: [view], memory: [view] });
  const [target] = expected.targets;
  target.route_ref = { ...target.route_ref };
  expectGates([], expected, gateMissing(gateChat), gateMissing(gateMemory));
});

test("gates reject an unevaluated module namespace with fixed approval and evidence errors", () => {
  const { expected } = gateFixture();
  const child = spawnSync(process.execPath, ["--experimental-vm-modules", "--input-type=module", "--eval", `
    import assert from "node:assert/strict";
    import { SourceTextModule } from "node:vm";
    const { evaluateGates } = await import(process.argv[1]);
    const approved = JSON.parse(process.argv[2]);
    const fixture = new SourceTextModule("export let fixture_export = 1;");
    await fixture.link(() => assert.fail("unexpected fixture import"));
    assert.equal(fixture.status, "linked");
    function observe(evidence, expected) {
      try {
        return evaluateGates(evidence, expected);
      } catch ({ name, message }) {
        return { name, message };
      }
    }
    const approval = observe([], fixture.namespace);
    const evidence = observe([fixture.namespace], approved);
    assert.equal(fixture.status, "linked");
    process.stdout.write(JSON.stringify({ approval, evidence }));
  `, new URL("./codex-qualification-evidence.mjs", import.meta.url).href, JSON.stringify(expected)], {
    encoding: "utf8", timeout: 5000,
  });
  assert.equal(child.status, 0, child.error?.message ?? child.stderr);
  const blocked = expected.targets.map((target) => gateView(target, [gateProblem(null, "gate_evidence_data")]));
  assert.deepEqual(JSON.parse(child.stdout), {
    approval: { name: "Error", message: "gate_expected" },
    evidence: { chat: blocked, memory: blocked },
  });
});

test("gates preserve R15 errors for numbers that overflow during JSON parsing", () => {
  const { expected, chat } = gateFixture();
  const overflow = JSON.parse("1e999");
  chat[0].counts.input_tokens = overflow;
  const blocked = [gateProblem(null, "evidence_counts")];
  expectGates(chat, expected, blocked, blocked);

  expected.runs[0].budget.input_tokens = overflow;
  assert.throws(() => evaluateGates(undefined, expected), { name: "Error", message: "gate_expected" });
});

const evaluationLimit = 4 * 1024 * 1024;
const evaluationSource = "d32063f96c2dff1dc96af839b3952abb6acfeda4";
const privateSentinel = "PRIVATE_R18_SYNTHETIC_SENTINEL";
const digest = (bytes) => createHash("sha256").update(bytes).digest("hex");
const evaluationError = (code) => ({ ok: false, codes: [code] });

function evaluationFixture(t) {
  mkdirSync(parent, { recursive: true });
  const root = mkdtempSync(join(realpathSync(parent), "evaluate-test-"));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const lock = join(root, "tests", "fixtures", "codex-app-server", "v0.169.0");
  const schema = join(lock, "schema", "Wire.json");
  const manifestPath = join(lock, "manifest.json");
  const cli = join(root, "scripts", "codex-qualification-evidence.mjs");
  const schemaCli = join(root, "scripts", "codex-app-server-schema.mjs");
  mkdirSync(join(lock, "schema"), { recursive: true });
  mkdirSync(join(root, "scripts"));
  copyFileSync(script, cli);
  copyFileSync(fileURLToPath(new URL("./codex-app-server-schema.mjs", import.meta.url)), schemaCli);

  // The closed fixture and expected protocol table are assembled without production capture or lock helpers.
  const definitions = {};
  const protocol = { denied_methods: [] };
  for (const [direction, envelope, methods] of [
    ["client_requests", "ClientRequest", ["initialize", "thread/resume", "thread/start", "turn/interrupt", "turn/start", "config/read", "modelProvider/list"]],
    ["client_notifications", "ClientNotification", ["initialized"]],
    ["server_requests", "ServerRequest", ["item/tool/call"]],
    ["server_notifications", "ServerNotification", ["item/agentMessage/delta", "item/completed", "item/started", "thread/started", "thread/status/changed", "turn/completed", "turn/started"]],
  ]) {
    const indexed = methods.map((method, i) => [method, i]);
    // The pinned protocol map rows are method-sorted, matching the derived map.
    if (direction === "client_requests") indexed.sort(([a], [b]) => (a < b ? -1 : 1));
    definitions[envelope] = { oneOf: methods.map((method) => ({
      type: "object", required: ["method"], properties: { method: { const: method } },
    })) };
    protocol[direction] = indexed.map(([method, i]) => ({
      method, schema_ref: `Wire.json#/definitions/${envelope}/oneOf/${i}`, allowed: true, reason_code: "p0_allowed",
    }));
  }
  const schemaText = JSON.stringify({ definitions });
  writeFileSync(schema, schemaText);
  writeFileSync(join(lock, "protocol-map.json"), JSON.stringify(protocol));

  const { expected, chat, memory } = gateFixture();
  const windowsArtifact = { platform: "win32", arch: "x64", sha256: "8".repeat(64) };
  const manifest = {
    version: "codex-cli 0.169.0", source_revision: evaluationSource, source_status: "verified",
    distribution: "github_release", license: "Apache-2.0", license_sha256: "6".repeat(64), notice_status: "verified",
    artifacts: [...expected.release.artifacts, windowsArtifact],
    files: [{ path: "Wire.json", sha256: digest(schemaText) }],
    schema_sha256: digest(JSON.stringify([["Wire.json", digest(schemaText)]])),
  };
  const manifestText = JSON.stringify(manifest);
  writeFileSync(manifestPath, manifestText);
  Object.assign(expected.release, {
    // NOTICE is independently approved, not derived from the manifest's notice_status.
    manifest_sha256: digest(manifestText), schema_sha256: manifest.schema_sha256,
    artifacts: structuredClone(manifest.artifacts).reverse(),
  });
  expected.schema_sha256 = manifest.schema_sha256;
  expected.format = "kaya-codex-qualification-approval-v1";
  expected.runs[0].real_crate_build = {
    source_revision: evaluationSource, cargo_lock_sha256: "a".repeat(64),
    patch_sha256: null, probe_sha256: "e".repeat(64),
  };
  for (const row of [...chat, ...memory]) row.schema_sha256 = manifest.schema_sha256;

  const input = join(root, `${privateSentinel}-input.json`);
  const approval = join(root, `${privateSentinel}-approval.json`);
  const args = ["--evaluate", "--input", input, "--expected", approval];
  function persist(rows = [...chat, ...memory]) {
    writeFileSync(input, JSON.stringify(rows));
    writeFileSync(approval, JSON.stringify(expected));
  }
  function invoke(argv = args, nodeArgs = [], entry = cli) {
    return spawnSync(process.execPath, [...nodeArgs, entry, ...argv], { cwd: root, encoding: "utf8", timeout: 5000 });
  }
  persist();
  return { lock, schema, manifest, manifestPath, manifestText, schemaCli, expected, chat, memory,
    input, approval, args, persist, invoke };
}

function assertEvaluation(child, expected) {
  assert.ifError(child.error);
  assert.equal(child.status, expected.ok ? 0 : 1);
  assert.equal(child.stderr === "" && !child.stdout.includes(privateSentinel), true);
  assert.equal(child.stdout, `${JSON.stringify(expected)}\n`);
}

function evaluationGates(expected, chatBlockers = [], memoryBlockers = [], codes = []) {
  return {
    ok: chatBlockers.length === 0 && memoryBlockers.length === 0,
    codes, chat: expected.targets.map((target) => gateView(target, chatBlockers)),
    memory: expected.targets.map((target) => gateView(target, memoryBlockers)),
  };
}

test("R18 evaluate uses the canonical lock and independent approval for two GO decisions", (t) => {
  const f = evaluationFixture(t);
  const before = [f.input, f.approval, f.manifestPath].map((path) => digest(readFileSync(path)));
  assertEvaluation(f.invoke(), evaluationGates(f.expected));
  assert.deepEqual([f.input, f.approval, f.manifestPath].map((path) => digest(readFileSync(path))), before);
});

test("R18 evaluate keeps Chat GO independent from missing Memory evidence", (t) => {
  const f = evaluationFixture(t);
  f.persist(f.chat);
  assertEvaluation(f.invoke(), evaluationGates(f.expected, [], gateMissing(gateMemory)));
});

test("R18 evaluate invalidates every target when the valid lock manifest changes only in whitespace", (t) => {
  const f = evaluationFixture(t);
  f.expected.targets.push({ ...f.expected.targets[0], os_build: "25A124" });
  f.persist(f.chat);
  writeFileSync(f.manifestPath, `${f.manifestText}\n`);
  assertEvaluation(f.invoke(["--check"], [], f.schemaCli), { ok: true, codes: [] });
  const reason = gateProblem(null, "gate_release_identity");
  const [a, b] = f.expected.targets;
  assertEvaluation(f.invoke(), {
    ok: false, codes: ["gate_release_identity"],
    chat: [gateView(a, [reason]), gateView(b, [reason, ...gateMissing(gateChat)])],
    memory: [gateView(a, [reason, ...gateMissing(gateMemory)]), gateView(b, [reason, ...gateMissing(gateMemory)])],
  });
});

for (const [label, drift] of [
  ["source revision", (f) => {
    const changed = JSON.stringify({ ...f.manifest, source_revision: "1".repeat(40) });
    writeFileSync(f.manifestPath, changed);
    f.expected.release.manifest_sha256 = digest(changed);
  }],
  ["manifest hash", (f) => { f.expected.release.manifest_sha256 = "1".repeat(64); }],
  ["license hash", (f) => { f.expected.release.license_sha256 = "1".repeat(64); }],
  ["NOTICE hash", (f) => { f.expected.release.notice_sha256 = "1".repeat(64); }],
  ["schema hash", (f) => {
    const wrong = "1".repeat(64);
    f.expected.schema_sha256 = f.expected.release.schema_sha256 = wrong;
    for (const row of [...f.chat, ...f.memory]) row.schema_sha256 = wrong;
  }],
  ["missing unused artifact", (f) => { f.expected.release.artifacts.shift(); }],
  ["extra unused artifact", (f) => {
    f.expected.release.artifacts.push({ platform: "darwin", arch: "x64", sha256: "8".repeat(64) });
  }],
  ["wrong unused artifact digest", (f) => { f.expected.release.artifacts[0].sha256 = "1".repeat(64); }],
  ["wrong unused artifact platform", (f) => {
    Object.assign(f.expected.release.artifacts[0], { platform: "darwin", arch: "x64" });
  }],
]) {
  test(`R18 evaluate rejects independent release drift: ${label}`, (t) => {
    const f = evaluationFixture(t);
    drift(f);
    f.persist();
    const code = "gate_release_identity";
    const blocker = [gateProblem(null, code)];
    assertEvaluation(f.invoke(), evaluationGates(f.expected, blocker, blocker, [code]));
  });
}

for (const [code, damage] of [
  ["schema_lock_missing", (f) => rmSync(f.lock, { recursive: true })],
  ["schema_file_digest", (f) => writeFileSync(f.schema, "{}")],
  ["manifest_version", (f) => writeFileSync(f.manifestPath, JSON.stringify({ ...f.manifest, version: "codex-cli 0.170.0" }))],
  ["manifest_provenance_pending", (f) => writeFileSync(f.manifestPath, JSON.stringify({ ...f.manifest, notice_status: "pending" }))],
]) {
  test(`R18 evaluate closes both gates on canonical ${code}`, (t) => {
    const f = evaluationFixture(t);
    damage(f);
    const blocker = [gateProblem(null, code)];
    assertEvaluation(f.invoke(), evaluationGates(f.expected, blocker, blocker, [code]));
  });
}

function addEvaluationRun(f, withCrate = true) {
  const other = structuredClone(f.expected.runs[0]);
  Object.assign(other, { run_id: "run-02", platform: "win32", arch: "x64", os_build: "26100.1" });
  other.artifacts.real_binary = "8".repeat(64);
  other.artifacts.live_model = other.artifacts.real_binary;
  other.artifacts.real_crate = withCrate ? "2".repeat(64) : null;
  other.real_crate_build = withCrate ? { ...other.real_crate_build, probe_sha256: other.artifacts.real_crate } : null;
  f.expected.runs.push(other);
  return other;
}

test("R18 evaluate accepts different platform probes from the same independently approved build", (t) => {
  const f = evaluationFixture(t);
  const other = addEvaluationRun(f);
  for (const run of f.expected.runs) run.real_crate_build.patch_sha256 = "0".repeat(64);
  f.expected.targets.push({ ...f.expected.targets[0], platform: other.platform, arch: other.arch, os_build: other.os_build });
  const rows = [...f.chat, ...f.memory];
  const second = rows.map((row) => ({
    ...row, run_id: other.run_id, platform: other.platform, arch: other.arch, os_build: other.os_build,
    artifact_sha256: other.artifacts[row.source],
  }));
  f.persist([...rows, ...second]);
  assertEvaluation(f.invoke(), evaluationGates(f.expected));
});

test("R18 evaluate allows null compilation provenance only for an unavailable crate artifact", (t) => {
  const f = evaluationFixture(t);
  addEvaluationRun(f, false);
  f.persist();
  assertEvaluation(f.invoke(), evaluationGates(f.expected));
});

for (const [label, edit] of [
  ["missing format", (e) => { delete e.format; }],
  ["unknown format", (e) => { e.format = privateSentinel; }],
  ["unknown top-level field", (e) => { e.payload = privateSentinel; }],
  ["missing build approval", (e) => { delete e.runs[0].real_crate_build; }],
  ["null build with a crate", (e) => { e.runs[0].real_crate_build = null; }],
  ["build with a null crate", (e) => { e.runs[0].artifacts.real_crate = null; }],
  ["unknown run field", (e) => { e.runs[0].payload = privateSentinel; }],
  ["unknown compilation field", (e) => { e.runs[0].real_crate_build.payload = privateSentinel; }],
  ["unknown approved source", (e) => { e.runs[0].real_crate_build.source_revision = "1".repeat(40); }],
  ["missing build lock digest", (e) => { e.runs[0].real_crate_build.cargo_lock_sha256 = null; }],
  ["noncanonical patch digest", (e) => { e.runs[0].real_crate_build.patch_sha256 = "A".repeat(64); }],
  ["missing probe digest", (e) => { e.runs[0].real_crate_build.probe_sha256 = null; }],
  ["different probe digest", (e) => { e.runs[0].real_crate_build.probe_sha256 = "1".repeat(64); }],
  ["invalid release version", (e) => { e.release.version = "codex-cli 0.170.0"; }],
  ["invalid release NOTICE digest", (e) => { e.release.notice_sha256 = null; }],
  ["invalid target board", (e) => { e.targets[0].service = privateSentinel; }],
  ["empty target board", (e) => { e.targets = []; }],
  ["different code tree", (e) => { e.runs[0].code_tree_sha256 = "9".repeat(64); }],
  ["different dependency", (e) => { e.runs[0].dependency_sha256 = "9".repeat(64); }],
  ["duplicate run", (e) => { e.runs.push(e.runs[0]); }],
  ["unapproved run budget", (e) => { e.runs[0].budget.logical_turns = 13; }],
]) {
  test(`R18 evaluate rejects a closed-approval violation: ${label}`, (t) => {
    const f = evaluationFixture(t);
    edit(f.expected);
    f.persist();
    assertEvaluation(f.invoke(), evaluationError("gate_expected"));
  });
}

for (const field of ["cargo_lock_sha256", "patch_sha256"]) {
  test(`R18 evaluate rejects cross-run compilation drift: ${field}`, (t) => {
    const f = evaluationFixture(t);
    addEvaluationRun(f).real_crate_build[field] = "1".repeat(64);
    f.persist();
    assertEvaluation(f.invoke(), evaluationError("gate_expected"));
  });
}

test("R18 evaluate never fills in a null approved release from a valid canonical lock", (t) => {
  const f = evaluationFixture(t);
  f.expected.release = null;
  f.persist();
  const blocker = [gateProblem(null, "gate_release_missing")];
  assertEvaluation(f.invoke(), evaluationGates(f.expected, blocker, blocker));
});

for (const [code, edit] of [
  ["batch_rows", () => null],
  ["evidence_fields", (rows) => { rows[0].payload = privateSentinel; return rows; }],
  ["evidence_source", (rows) => { rows[0].source = privateSentinel; return rows; }],
  ["evidence_counts", (rows) => { rows[0].counts.input_tokens = "1"; return rows; }],
  ["batch_run", (rows) => { rows[0].run_id = "unapproved"; return rows; }],
  ["batch_identity", (rows) => { rows[0].os_build = "25A124"; return rows; }],
  ["batch_hash", (rows) => { rows[0].schema_sha256 = "1".repeat(64); return rows; }],
  ["batch_route", (rows) => { rows.at(-1).route_ref.alias = "kaya/unapproved"; return rows; }],
  ["batch_duplicate", (rows) => [...rows, rows[0]]],
  ["batch_budget_exceeded", (rows) => { rows.at(-1).counts.input_tokens = 121; return rows; }],
]) {
  test(`R18 evaluate preserves the R15 fixed blocker: ${code}`, (t) => {
    const f = evaluationFixture(t);
    f.persist(edit([...f.chat, ...f.memory]));
    const blocker = [gateProblem(null, code)];
    assertEvaluation(f.invoke(), evaluationGates(f.expected, blocker, blocker));
  });
}

test("R18 evaluate an empty batch only reports missing cases", (t) => {
  const f = evaluationFixture(t);
  f.persist([]);
  assertEvaluation(f.invoke(), evaluationGates(f.expected, gateMissing(gateChat), gateMissing(gateMemory)));
});

for (const [label, code, edit] of [
  ["unknown field", "evidence_fields", (rows) => { rows[0].payload = 0.5; return rows; }],
  ["source", "evidence_source", (rows) => { rows[0].source = 0.5; return rows; }],
  ["counter name on the wrong object", "evidence_fields", (rows) => {
    rows[0].input_tokens = 0.5;
    return rows;
  }],
  ["unknown count field", "evidence_counts", (rows) => { rows[0].counts.extra = 0.5; return rows; }],
  ["counts array", "evidence_counts", (rows) => { rows[0].counts = [{ input_tokens: 0.5 }]; return rows; }],
  ["nested rather than direct counter", "evidence_counts", (rows) => {
    rows[0].counts.input_tokens = { input_tokens: 0.5 };
    return rows;
  }],
  ["numeric member name in a non-array batch", "batch_rows", () => ({ 0: { counts: { input_tokens: 0.5 } } })],
]) {
  test(`R18 R1 leaves evidence ${label} decimals to R15`, (t) => {
    const f = evaluationFixture(t);
    f.expected.targets.push({ ...f.expected.targets[0], os_build: "25A124" });
    f.persist(edit([...f.chat, ...f.memory]));
    const blocker = [gateProblem(null, code)];
    assertEvaluation(f.invoke(), evaluationGates(f.expected, blocker, blocker));
  });
}

for (const [label, edit] of [
  ["format", (expected) => { expected.format = 0.5; }],
  ["counter name on the wrong object", (expected) => { expected.runs[0].logical_turns = 0.5; }],
  ["unknown budget field", (expected) => { expected.runs[0].budget.extra = 0.5; }],
  ["budget array", (expected) => { expected.runs[0].budget = [{ logical_turns: 0.5 }]; }],
  ["run object with an index-like key", (expected) => { expected.runs = { 0: { budget: { logical_turns: 0.5 } } }; }],
]) {
  test(`R18 R1 leaves approval ${label} decimals to approval validation`, (t) => {
    const f = evaluationFixture(t);
    edit(f.expected);
    f.persist();
    assertEvaluation(f.invoke(), evaluationError("gate_expected"));
  });
}

for (const [member, kind, names] of [
  ["input", "input", [["counts", "\\u0063ounts"], ["input_tokens", "\\u0069nput_tokens"]]],
  ["approval", "expected", [["runs", "\\u0072uns"], ["budget", "\\u0062udget"], ["logical_turns", "\\u006cogical_turns"]]],
]) {
  test(`R18 R1 checks raw numeric tokens under a fully escaped ${kind} path`, (t) => {
    const f = evaluationFixture(t);
    let text = readFileSync(f[member], "utf8");
    for (const [key, escaped] of names) text = text.replace(`"${key}":`, `"${escaped}":`);
    writeFileSync(f[member], text);
    assertEvaluation(f.invoke(), evaluationGates(f.expected));
    const escapedCount = names.at(-1)[1];
    const [original, rounded] = member === "input" ? [0, 1] : [12, 12];
    for (const token of [`${rounded}.0000000000000001`, "-1e-400"]) {
      writeFileSync(f[member], text.replace(`"${escapedCount}":${original}`, `"${escapedCount}":${token}`));
      assertEvaluation(f.invoke(), evaluationError(`evaluation_${kind}_counts`));
    }
  });
}

test("R18 R1 duplicate keys off the count path take priority over an inexact count", (t) => {
  const f = evaluationFixture(t);
  const raw = readFileSync(f.input, "utf8");
  const duplicate = `"payload":{"a":1,"\\u0061":0.5},`;
  writeFileSync(f.input, raw.replace("[{", `[{${duplicate}`).replace('"input_tokens":0', '"input_tokens":0.00000000000000001'));
  assertEvaluation(f.invoke(), evaluationError("evaluation_input_json"));
});

for (const [member, kind, key] of [["input", "input", "input_tokens"], ["approval", "expected", "logical_turns"]]) {
  test(`R18 evaluate rejects duplicate literal and decoded keys in ${kind}`, (t) => {
    const f = evaluationFixture(t);
    const original = readFileSync(f[member], "utf8");
    const escaped = `\\u00${key.charCodeAt(0).toString(16)}${key.slice(1)}`;
    for (const duplicate of [key, escaped]) {
      writeFileSync(f[member], original.replace(`"${key}":`, `"${duplicate}":"${privateSentinel}","${key}":`));
      assertEvaluation(f.invoke(), evaluationError(`evaluation_${kind}_json`));
    }
  });

  test(`R18 evaluate rejects invalid UTF-8 and malformed JSON in ${kind}`, (t) => {
    const f = evaluationFixture(t);
    for (const malformed of [Buffer.concat([Buffer.from(`"${privateSentinel}`), Buffer.from([0xff, 0x22])]),
      `{ "${privateSentinel}": `]) {
      writeFileSync(f[member], malformed);
      assertEvaluation(f.invoke(), evaluationError(`evaluation_${kind}_json`));
    }
  });

  test(`R18 evaluate rejects inexact original numeric tokens in ${kind}`, (t) => {
    const f = evaluationFixture(t);
    const original = readFileSync(f[member], "utf8");
    for (const token of ["9007199254740991.0000000000001", "9007199254740992", "1e999", "-1e-400", "1e-400"]) {
      writeFileSync(f[member], original.replace(new RegExp(`"${key}":\\d+`), `"${key}":${token}`));
      assertEvaluation(f.invoke(), evaluationError(`evaluation_${kind}_counts`));
    }
  });

  test(`R18 evaluate accepts exact numeric tokens beyond the old exponent-width bound in ${kind}`, (t) => {
    const f = evaluationFixture(t);
    const original = readFileSync(f[member], "utf8");
    const n = member === "input" ? 1 : 12;
    const token = `${n}${"0".repeat(100000)}e-100000`;
    writeFileSync(f[member], original.replace(new RegExp(`"${key}":\\d+`), `"${key}":${token}`));
    assertEvaluation(f.invoke(), evaluationGates(f.expected));
  });

  test(`R18 evaluate bounds ${kind} bytes and rejects directories and missing paths`, (t) => {
    const f = evaluationFixture(t);
    const original = readFileSync(f[member], "utf8");
    const full = original.padEnd(evaluationLimit);
    writeFileSync(f[member], full);
    assertEvaluation(f.invoke(), evaluationGates(f.expected));
    writeFileSync(f[member], `${full} `);
    assertEvaluation(f.invoke(), evaluationError(`evaluation_${kind}_read`));
    rmSync(f[member]);
    assertEvaluation(f.invoke(), evaluationError(`evaluation_${kind}_read`));
    mkdirSync(f[member]);
    assertEvaluation(f.invoke(), evaluationError(`evaluation_${kind}_read`));
  });

  test(`R18 evaluate refuses terminal symlinks and FIFOs in ${kind}`, { skip: process.platform === "win32" }, (t) => {
    const f = evaluationFixture(t);
    const target = `${f[member]}.original`;
    copyFileSync(f[member], target);
    rmSync(f[member]);
    symlinkSync(target, f[member]);
    assertEvaluation(f.invoke(), evaluationError(`evaluation_${kind}_read`));
    rmSync(f[member]);
    const fifo = spawnSync("mkfifo", [f[member]], { timeout: 5000 });
    assert.equal(fifo.status, 0);
    assertEvaluation(f.invoke(), evaluationError(`evaluation_${kind}_read`));
  });

  test(`R18 evaluate rejects changes around its FD read in ${kind}`, (t) => {
    for (const mode of ["inode before open", "rename after read", "mtime after read", "short read"]) {
      const f = evaluationFixture(t);
      const path = f[member];
      copyFileSync(path, `${path}.replacement`);
      const preload = `
        import fs from "node:fs";
        import { syncBuiltinESMExports } from "node:module";
        const path = ${JSON.stringify(path)};
        const mode = ${JSON.stringify(mode)};
        const { openSync, readSync } = fs;
        let watched, changed = false;
        fs.openSync = (file, ...args) => {
          if (file !== path) return openSync(file, ...args);
          if (mode === "inode before open") fs.renameSync(path + ".replacement", path);
          return watched = openSync(file, ...args);
        };
        fs.readSync = (fd, ...args) => {
          if (fd !== watched) return readSync(fd, ...args);
          if (mode === "short read") return 0;
          const n = readSync(fd, ...args);
          if (!changed && n > 0) {
            changed = true;
            if (mode === "rename after read") fs.renameSync(path + ".replacement", path);
            if (mode === "mtime after read") fs.utimesSync(path, 1, 1);
          }
          return n;
        };
        syncBuiltinESMExports();`;
      const load = `data:text/javascript,${encodeURIComponent(preload)}`;
      assertEvaluation(f.invoke(f.args, ["--import", load]), evaluationError(`evaluation_${kind}_read`));
    }
  });
}

test("R18 evaluate enforces the exact CLI argument positions and has no lock override", (t) => {
  const f = evaluationFixture(t);
  for (const args of [
    f.args.slice(0, 3), ["--evaluate", "--expected", f.approval, "--input", f.input],
    [...f.args, "--lock-root", f.lock], ["--evaluate", "--input", "", "--expected", f.approval],
  ]) {
    assertEvaluation(f.invoke(args), evaluationError("evidence_usage"));
  }
});

test("R18 preserves the legacy check single-row and 64 KiB contract", (t) => {
  const f = evaluationFixture(t);
  const args = ["--check", "--input", f.input];
  const row = JSON.stringify(fixtureEvidence()).padEnd(64 * 1024);
  writeFileSync(f.input, row);
  assertEvaluation(f.invoke(args), { ok: true, codes: [] });
  writeFileSync(f.input, `${row}\n`);
  assertEvaluation(f.invoke(args), evaluationError("evidence_read"));
  writeFileSync(f.input, `${row.trim()}\n${row.trim()}`);
  assertEvaluation(f.invoke(args), evaluationError("evidence_json"));
});

test("a historical descendant claim cannot supply either real sidecar stop or synthetic descendant evidence", () => {
  const { expected, chat, memory } = gateFixture();
  const realStop = chat.find((row) => row.case_id === "real_stop_reaps_descendants");
  const removed = new Set([
    "p0_iso_stop_helper_macos", "p0_iso_stop_setsid_macos",
    "p0_iso_stop_handshaken_sidecar_macos", "p0_iso_stop_unhandshaken_sidecar_macos",
  ]);
  const rows = chat.filter((row) => !removed.has(row.case_id) && row.case_id !== "real_stop_reaps_descendants");
  rows.push({ ...(realStop ?? chat.find((row) => row.source === "real_binary")), case_id: "real_stop_reaps_descendants" });
  expectGates([...rows, ...memory], expected, [...removed].map((id) => gateProblem(id, "gate_case_missing")));
});
