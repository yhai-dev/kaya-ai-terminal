import test from "node:test";
import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
test("标准与覆盖率共用有界 worker 入口", async () => {
  const pkg = JSON.parse(await readFile(new URL("../package.json", import.meta.url)));
  assert.match(pkg.scripts["test:unlocked"], /scripts\/vitest-workers.mjs/);
  assert.match(pkg.scripts["test:fast"], /scripts\/vitest-workers\.mjs.*--pool=vmForks.*--testTimeout=15000/);
  assert.match(pkg.scripts["test:coverage"], /frontend-full.*scripts\/vitest-workers.mjs --coverage/);
});
test("worker 上限兼容小机器且最多四个", async () => {
  const { workerLimit } = await import("./vitest-workers.mjs");
  assert.deepEqual([1, 2, 4, 32].map(workerLimit), [1, 2, 4, 4]);
});

test("Mac 全量测试适配双 runner 负载，CI 保留失败日志，定向调用保留原参数", async () => {
  const { runOptions } = await import("./vitest-workers.mjs");
  assert.deepEqual(runOptions([], "darwin", true), ["--testTimeout=15000", "--silent=passed-only"]);
  assert.deepEqual(runOptions([], "darwin", false), ["--testTimeout=15000"]);
  assert.deepEqual(runOptions([], "linux", true), []);
  for (const args of [["--coverage"], ["src/app.test.ts", "--testTimeout=8000", "--silent=false"]]) {
    assert.deepEqual(runOptions([...args], "darwin", true), args);
  }
});
