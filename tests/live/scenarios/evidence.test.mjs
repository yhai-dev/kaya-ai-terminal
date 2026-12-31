// Task 5: evidence.mjs(Node-only 证据助手)契约测试 + 页面 scenario 源文本
// tripwire(Node-only 边界锁死)。真实链路见 npm run dev:verify。
import { test } from "node:test";
import assert from "node:assert/strict";
import { existsSync, mkdtempSync, writeFileSync, mkdirSync, symlinkSync, readFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { hashTree, hashTreeDegraded, diffTrees, allowlistViolations, fieldVerdict, CONFIG_ALLOWLISTS } from "./evidence.mjs";
import { scenarioBoundaryViolations } from "./boundary.mjs";

test("hashTree 读取失败显式降级，不把漏读的配置树当作完整证据", async () => {
  const root = mkdtempSync(join(tmpdir(), "kaya-ev-degraded-"));
  mkdirSync(join(root, ".kimi-code"), { recursive: true });
  writeFileSync(join(root, ".kimi-code", "config.toml"), "synthetic-fixture");
  const tree = await hashTree(root, {
    readFile: async () => { throw Object.assign(new Error("private OS error"), { code: "EACCES" }); },
  });
  assert.equal(hashTreeDegraded(tree), true);
  assert.deepEqual(Object.keys(tree), []);
  const healthy = await hashTree(root);
  assert.equal(hashTreeDegraded(healthy), false);
});

test("hashTree 拒绝跟随 symlink 出根;diff 只报变化路径", async () => {
  const root = mkdtempSync(join(tmpdir(), "kaya-ev-"));
  mkdirSync(join(root, ".kimi-code", "logs"), { recursive: true });
  writeFileSync(join(root, ".kimi-code", "logs", "a.log"), "x");
  const outside = mkdtempSync(join(tmpdir(), "kaya-ev-out-"));
  symlinkSync(outside, join(root, "escape"));
  const tree = await hashTree(root);
  assert.equal(tree["escape"], "symlink-not-followed");
  const after = { ...tree };
  delete after[".kimi-code/logs/a.log"];
  const diff = diffTrees(tree, after);
  assert.deepEqual(diff.map((d) => d.path), [".kimi-code/logs/a.log"]);
});

test("kimi 白名单:日志目录允许,config.toml 任何变化都是违规", () => {
  const ok = allowlistViolations("kimi", [{ path: ".kimi-code/logs/x.log" }, { path: ".kimi-code/projects.json.tmp.abc" }]);
  assert.deepEqual(ok, []);
  const bad = allowlistViolations("kimi", [{ path: ".kimi-code/config.toml" }]);
  assert.deepEqual(bad, [".kimi-code/config.toml"]);
});

test("fieldVerdict 四条件全真才 proven;任一未知/矛盾/违规 not_proven", () => {
  assert.equal(fieldVerdict({ applied: true, secondUnchanged: true, freshDefaultUnchanged: true, violations: [] }), "proven");
  assert.equal(fieldVerdict({ applied: true, secondUnchanged: null, freshDefaultUnchanged: true, violations: [] }), "not_proven");
  assert.equal(fieldVerdict({ applied: true, secondUnchanged: true, freshDefaultUnchanged: true, violations: ["config.toml"] }), "not_proven");
  assert.equal(fieldVerdict({ applied: null, secondUnchanged: true, freshDefaultUnchanged: true, violations: [] }), "not_proven");
});

test("CONFIG_ALLOWLISTS 至少覆盖 kimi + codex 两组(逐字来自 native_harness.py)", () => {
  for (const agent of ["kimi", "codex"]) {
    const list = CONFIG_ALLOWLISTS[agent];
    assert.ok(Array.isArray(list) && list.length > 0, `${agent} allowlist 必须非空`);
  }
  // kimi:日志目录前缀在,全局配置文件不在。
  assert.ok(CONFIG_ALLOWLISTS.kimi.includes(".kimi-code/logs/"));
  assert.ok(!CONFIG_ALLOWLISTS.kimi.includes(".kimi-code/config.toml"));
  // codex:会话态前缀在,base config 不在。
  assert.ok(CONFIG_ALLOWLISTS.codex.includes(".codex/sessions/"));
  assert.ok(!CONFIG_ALLOWLISTS.codex.includes(".codex/config.toml"));
});

// 页面 scenario 的架构边界实现住在 `boundary.mjs`(非 test 模块):测试
// 文件 import 一个 `.test.mjs` 会把那里的 `node:test` 用例在本进程重复注册
// (2026-11-14 #185:npm test 实测同一边界用例执行 4 次)。下面的用例是它
// 的契约和唯一实现来源的守护。

test("边界检查本身能抓住架构违规(读运行 HOME / 算 verdict / 起子进程)", () => {
  // 拿运行 HOME 去**读文件** → 违规。
  assert.deepEqual(
    scenarioBoundaryViolations("readFileSync(join(ctx.runHome, 'model-library.json'))"),
    ["fs-read-of-run-home"],
  );
  assert.deepEqual(scenarioBoundaryViolations("existsSync(ctx.runHome)"), ["fs-read-of-run-home"]);
  // 算 verdict / 起子进程 → 违规。
  assert.deepEqual(scenarioBoundaryViolations("const v = fieldVerdict(x);"), ["fieldVerdict"]);
  assert.deepEqual(
    scenarioBoundaryViolations("import { spawn } from 'node:child_process';"),
    ["node:child_process"],
  );
  // 把 runHome 当**路径值**比较是允许的;读仓库内的静态资源也允许。
  assert.deepEqual(scenarioBoundaryViolations("await paneCwd(pane) === ctx.runHome;"), []);
  assert.deepEqual(scenarioBoundaryViolations("import { readFileSync } from 'node:fs';"), []);
});

test("WDIO scenario 不读运行 HOME、不做 Node-only 证据裁决、不起子进程", () => {
  for (const name of ["kimi.mjs", "codex.mjs", "claude.mjs", "opencode.mjs", "boot.mjs", "gateway.mjs", "registry.mjs"]) {
    const url = new URL(`./${name}`, import.meta.url);
    // Task 6/7 才落 codex/claude/opencode 场景:缺失即跳过(不放宽已存在文件的检查)。
    if (!existsSync(url)) continue;
    const src = readFileSync(url, "utf8");
    for (const token of scenarioBoundaryViolations(src)) {
      assert.ok(false, `${name} must not contain boundary-violating token ${token}`);
    }
  }
});

// 2026-11-14 #185:测试文件之间**不得**互相 import。`node --test` 对每个
// 文件单进程,但 import 一个 `.test.mjs` 会把该文件注册的用例在本进程里
// 再注册一遍 —— 同一边界用例实测执行 4 次,失败时的归属也变模糊。
test("测试文件互不 import(否则 node:test 用例会被重复注册)", () => {
  for (const name of ["evidence.test.mjs", "codex.test.mjs", "claude.test.mjs", "opencode.test.mjs"]) {
    const src = readFileSync(new URL(`./${name}`, import.meta.url), "utf8");
    const imported = [...src.matchAll(/from\s+"(\.[^"]*)"/g)].map((m) => m[1]);
    for (const spec of imported) {
      assert.ok(
        !spec.endsWith(".test.mjs"),
        `${name} 不得 import 测试文件 ${spec}(会把对方案例重复注册)`,
      );
    }
  }
});
