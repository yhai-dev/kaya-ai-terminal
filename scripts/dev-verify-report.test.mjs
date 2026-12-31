// Task 4: 报告骨架 schema 与 sandbox 只读解析的契约测试。
import { test } from "node:test";
import assert from "node:assert/strict";
import { SECTIONS, RESULT_CODES, assertEvidenceSchema } from "./dev-verify-report.mjs";
import { parseInstalledCommandsJson } from "./dev-verify-sandbox.mjs";

test("SECTIONS 五段与 RESULT_CODES 四值逐字固定", () => {
  assert.deepEqual(SECTIONS, ["run", "isolation", "gateway", "agents", "cleanup"]);
  assert.deepEqual(RESULT_CODES, ["proven", "not_proven", "unsupported", "not_run"]);
});

test("assertEvidenceSchema:合法证据通过;禁止键/超深/超长/非对象拒绝", () => {
  assert.doesNotThrow(() => assertEvidenceSchema({ ok: true, port: 41001, nested: { a: [1, "x"] } }));
  // 边界:深度恰好 8、字符串恰好 4096
  let d8 = "s".repeat(4096);
  for (let i = 0; i < 6; i++) d8 = { k: d8 };
  assert.doesNotThrow(() => assertEvidenceSchema({ v: d8 }));
  for (const bad of [
    { token: "x" },
    { prompt: "x" },
    { command: "x" },
    { env: { A: "1" } },
    { transcript: "x" },
    { raw_output: "x" },
    { nested: { deep: { prompt: "x" } } },
    ["array"],
    "string",
    42,
    null,
    { s: "x".repeat(4097) },
  ]) {
    assert.throws(() => assertEvidenceSchema(bad), undefined, `must reject ${JSON.stringify(bad).slice(0, 40)}`);
  }
  let deep = { v: 1 };
  for (let i = 0; i < 9; i++) deep = { next: deep };
  assert.throws(() => assertEvidenceSchema(deep));
});

test("parseInstalledCommandsJson:只取绝对路径 roots;拒绝畸形输出", () => {
  const sample = JSON.stringify({
    commands: { kimi: ["/usr/bin/node", "/x/kimi.js"] },
    roots: ["/x", "/y", "", "relative", 42],
    metadata: {},
  });
  const parsed = parseInstalledCommandsJson(sample);
  assert.deepEqual(parsed.roots, ["/x", "/y"]);
  assert.throws(() => parseInstalledCommandsJson("not json"));
  assert.throws(() => parseInstalledCommandsJson(JSON.stringify({ roots: "nope" })));
  assert.throws(() => parseInstalledCommandsJson(JSON.stringify({})));
});
