// e2e 前端源码覆盖诊断脚本(配合 tests/e2e/helpers/coverage.ts 使用)。
//
// 读取 .e2e-coverage/*.json(Playwright page.coverage 的 V8 精确覆盖)，
// 映射到 src/ 源文件,输出:
//   1. 源文件总数 / 被 e2e 加载数 / 盲区(未被加载)数
//   2. 盲区清单(完全没被 e2e 触达的文件)
//   3. 被覆盖文件清单(粗粒度:执行函数数/总函数数)
//
// 运行:`YH_E2E_COVERAGE=1 npm run test:e2e` 之后执行
// `node scripts/e2e-coverage-report.mjs`(2026-09-14 起落盘默认关)。

import fs from "node:fs";
import path from "node:path";

const COV_DIR = path.resolve(".e2e-coverage");
const SRC_ROOT = path.resolve("src");

// 递归收集 src/ 下的 .ts/.tsx 源文件(排除测试/类型声明/node_modules)。
function walkSource(dir, out = []) {
  for (const name of fs.readdirSync(dir)) {
    const p = path.join(dir, name);
    const st = fs.statSync(p);
    if (st.isDirectory()) {
      if (name === "__tests__" || name === "node_modules" || name === "test") {
        continue;
      }
      walkSource(p, out);
    } else if (
      /\.(ts|tsx)$/.test(name) &&
      !name.endsWith(".d.ts") &&
      !/\.(test|spec)\.(ts|tsx)$/.test(name)
    ) {
      out.push(path.relative(process.cwd(), p).replaceAll("\\", "/"));
    }
  }
  return out;
}

// 读取并合并所有 test 的 coverage entries。
function readEntries() {
  const entries = [];
  if (!fs.existsSync(COV_DIR)) return entries;
  for (const f of fs.readdirSync(COV_DIR)) {
    if (f.endsWith(".json")) {
      entries.push(
        ...JSON.parse(fs.readFileSync(path.join(COV_DIR, f), "utf8")),
      );
    }
  }
  return entries;
}

// 粗粒度执行率:按函数首段 startOffset 去重,任一 entry 执行过即算执行。
// 跳过 functionName 为空的"整脚本伪函数"(它只表示文件被加载,不代表函数被调用)。
function fnExecRate(entryList) {
  const fnMap = new Map();
  for (const e of entryList) {
    for (const fn of e.functions ?? []) {
      if (!fn.functionName) continue;
      const ranges = fn.ranges ?? [];
      const key = ranges[0]?.startOffset ?? fn.functionName;
      const executed = ranges.some((r) => r.count > 0);
      const prev = fnMap.get(key);
      if (!prev) {
        fnMap.set(key, { executed });
      } else if (executed) {
        prev.executed = true;
      }
    }
  }
  const fns = [...fnMap.values()];
  const exec = fns.filter((f) => f.executed).length;
  return { exec, total: fns.length };
}

const srcFiles = walkSource(SRC_ROOT).sort();
const byFile = new Map();
for (const e of readEntries()) {
  let p;
  try {
    p = new URL(e.url).pathname;
  } catch {
    continue;
  }
  p = p.replace(/^\//, "");
  if (!p.startsWith("src/") || !/\.(ts|tsx)$/.test(p)) continue;
  if (!byFile.has(p)) byFile.set(p, []);
  byFile.get(p).push(e);
}

const loaded = [...byFile.keys()];
const loadedSet = new Set(loaded);
const notLoaded = srcFiles.filter((f) => !loadedSet.has(f));
const loadedInfo = loaded
  .map((p) => ({ p, ...fnExecRate(byFile.get(p)) }))
  .sort((a, b) => b.exec / Math.max(1, b.total) - a.exec / Math.max(1, a.total));

const total = srcFiles.length;
console.log("e2e 前端源码覆盖诊断 (Playwright page.coverage / V8)");
console.log("=".repeat(64));
console.log(`源文件总数:          ${total}`);
console.log(
  `被 e2e 加载(触达):   ${loaded.length} (${((100 * loaded.length) / total).toFixed(1)}%)`,
);
console.log(
  `未被 e2e 加载(盲区): ${notLoaded.length} (${((100 * notLoaded.length) / total).toFixed(1)}%)`,
);
console.log("");
console.log("## 盲区(完全未被 e2e 触达的源文件)");
for (const p of notLoaded) console.log(`  - ${p}`);
console.log("");
console.log("## 被覆盖文件(粗粒度:执行函数数/总函数数,已去重合并)");
for (const i of loadedInfo) {
  const pct = i.total ? Math.round((100 * i.exec) / i.total) : 0;
  console.log(
    `  ${String(pct).padStart(3)}%  ${String(i.exec).padStart(3)}/${String(
      i.total,
    ).padEnd(3)}  ${i.p}`,
  );
}
