// Playwright e2e 覆盖率收集 fixture(诊断用,非 CI 门槛)。
//
// 用 Playwright 原生 `page.coverage`(V8 精确覆盖)而不是 build 插桩:
//   - 零新增依赖(网络受限时 vite-plugin-istanbul / nyc 装不上)
//   - Vite dev 下每个源模块就是一个独立 ESM,URL 即源文件路径
//     (如 /src/lib/store.ts),所以能直接按「文件是否被 e2e 加载」做诊断
//
// 每个测试结束后把该 test 的 V8 coverage entries 落到 .e2e-coverage/,
// 由 scripts/e2e-coverage-report.mjs 合并、映射到 src/ 并输出覆盖/未覆盖清单。
//
// 2026-09-14:落盘改为 YH_E2E_COVERAGE=1 才启用(此前常开:每用例几 MB
// JSON 只增不减,日常 test:e2e 纯浪费,SMB 卷上更拖慢)。要诊断时:
//   YH_E2E_COVERAGE=1 npm run test:e2e && node scripts/e2e-coverage-report.mjs

import { test as base, expect } from "@playwright/test";
import fs from "node:fs";
import path from "node:path";

export { expect };
export type { Page, Locator } from "@playwright/test";

const OUT_DIR = path.resolve(process.cwd(), ".e2e-coverage");

// 2026-09-14:诊断功能默认关 —— 只在 YH_E2E_COVERAGE=1 时收集/落盘。
const COVERAGE_ENABLED = process.env.YH_E2E_COVERAGE === "1";

// YH_E2E_CPU_THROTTLE(2026-09-05,PR #52 / v2.1.15 发版复盘):设置后用
// CDP `Emulation.setCPUThrottlingRate` 把页面 CPU 限速 N 倍,在本机
// (快机器)模拟 CI 慢 runner。发版三连红的 flake 全是「本机快所以
// 恰好绿」的时序假设——绝对墙钟阈值(drag-storm ≤6)、异步未落定
// 即读(persist 基线 / networkidle 即量 DOM)、rAF 抢焦竞态(tab
// 重命名)——限速后在本机提前现形,不再留到 CI 炸。仅 chromium
// 项目有 CDP;e2e 套件本就单 chromium project。`npm run
// test:e2e:throttled` 默认 4x。
const CPU_THROTTLE_RATE = Number(process.env.YH_E2E_CPU_THROTTLE ?? "0");

export const test = base.extend({
  page: async ({ page }, use, testInfo) => {
    if (CPU_THROTTLE_RATE > 1) {
      const cdp = await page.context().newCDPSession(page);
      await cdp.send("Emulation.setCPUThrottlingRate", {
        rate: CPU_THROTTLE_RATE,
      });
    }
    // 在测试 body / beforeEach 之前启动,覆盖到 page.goto 加载的首屏脚本。
    if (COVERAGE_ENABLED) {
      await page.coverage.startJSCoverage({ resetOnNavigation: false });
    }
    await use(page);
    if (!COVERAGE_ENABLED) return;
    try {
      const entries = await page.coverage.stopJSCoverage();
      fs.mkdirSync(OUT_DIR, { recursive: true });
      const safe = testInfo.title.replace(/[^\w-]+/g, "_").slice(0, 100);
      const file = path.join(
        OUT_DIR,
        `${testInfo.workerIndex}-${safe}-${Date.now()}.json`,
      );
      fs.writeFileSync(file, JSON.stringify(entries));
    } catch {
      // 页面早关/导航异常时 stop 可能失败 —— 诊断场景静默即可,不掩盖测试结果。
    }
  },
});
