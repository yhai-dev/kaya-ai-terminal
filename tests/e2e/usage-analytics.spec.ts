// 使用情况统计心跳 e2e(2026-09-04,spec: docs/superpowers/specs/2026-09-04-usage-analytics-design.md)
// boot beat(active_seconds=0)让「打开即活跃」可测,不需要等 5min tick。
// shim 默认登录态(auth_get_snapshot 返回 trial active,tauri-shim.ts:1039),
// seedStore 第三参传 persist 当前版本 42(Task 7 bump)——version 相等时
// zustand 跳过 migrate,seed 原样 rehydrate。
import { test, expect } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { seedStore } from "./helpers/hotkey";

test.beforeEach(async ({ page }) => {
  await installTauriShim(page);
});

test("登录 + 默认开:boot 后上报 usage_report_beats(snake_case wire)", async ({
  page,
}) => {
  await page.goto("/");
  await expect
    .poll(
      async () => {
        const log = await page.evaluate(() =>
          window.__YH_E2E__.getInvokeLog(),
        );
        return log.filter((c) => c.cmd === "usage_report_beats").length;
      },
      { timeout: 15_000 },
    )
    .toBeGreaterThan(0);
  const log = (await page.evaluate(() =>
    window.__YH_E2E__.getInvokeLog(),
  )) as Array<{ cmd: string; args: { args: { beats: Array<Record<string, unknown>> } } }>;
  const call = log.find((c) => c.cmd === "usage_report_beats");
  const beat = call!.args.args.beats[0];
  expect(beat.active_seconds).toBe(0);
  expect(beat.local_date).toMatch(/^\d{4}-\d{2}-\d{2}$/);
  expect(["macos", "windows", "linux"]).toContain(beat.platform);
  expect(typeof beat.client_event_id).toBe("string");
  // wire 防回退:不得出现 camelCase 键
  expect(Object.keys(beat)).not.toContain("clientEventId");
});

test("开关关:不上报", async ({ page }) => {
  await seedStore(page, { analyticsEnabled: false }, 42);
  await page.goto("/");
  // 给 boot 流程充分时间(boot beat 若存在会在 1s 内发起)
  await page.waitForTimeout(3_000);
  const log = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
  expect(log.filter((c) => c.cmd === "usage_report_beats").length).toBe(0);
});
