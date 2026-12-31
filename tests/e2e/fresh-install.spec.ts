// 真新装回归(2026-08-19):kaya 是 terminal,首次启动必须至少有一个
// 已创建好的 tab。
//
// 历史 bug:localStorage 没有任何 `kaya` key 时,zustand persist 不调
// migrate(只有存在旧 payload 且版本不一致才调),而「自动建首个 tab」
// 此前只写在 migrate 的 fresh-install 分支 —— 真新装 tab 栏全空;首次
// store mutation 又把空 tabs 以当前版本写回,之后 migrate 永远不再执行,
// 自锁死。修复:App.tsx boot IIFE 对零 tab 兜底补建(与 ⌘T 同路径)。
//
// 本 spec 与其它 spec 的关键区别:beforeEach **不 seed 任何 localStorage**,
// 模拟真新装。

import { test, expect } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { waitForBoot } from "./helpers/boot";

test.beforeEach(async ({ page }) => {
  await installTauriShim(page);
  // 故意不写 localStorage —— 这就是被测场景。
});

test("fresh install boots with one ready terminal tab (no seeded localStorage)", async ({
  page,
}) => {
  await page.goto("/");

  // boot 完成后应有一个 tab,而不是空 tab 栏的孤立 "+" 按钮。
  await expect(page.locator(".tab-strip--empty")).toHaveCount(0);
  await expect(page.locator(".tab-strip-tab-title")).toHaveCount(1);

  // PTY(shim mock)完成创建:terminal body 可见 + 状态灯就绪。
  await waitForBoot(page);
});
