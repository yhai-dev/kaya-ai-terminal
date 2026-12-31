import { expect, type Page } from "@playwright/test";

/**
 * 等待工作区挂载、终端在屏上且 LLM 状态为空闲。
 * 不保证 PTY 已就绪；依赖写入/尺寸的测试应使用 waitForForegroundTerminalReady。
 *
 * 终端断言分两步：先 attached（PTY 容器已挂载，覆盖多 tab 时的 DOM 顺序），
 * 再要求至少有一个 `.terminal-body` 真的可见。唯一豁免是**所有**终端 pane
 * 都被标了 `hidden`（chat-focused：整窗归聊天）—— 只要还有一个非 hidden 的
 * 终端 pane，就必须证明终端上屏，不拿单个 pane 的隐藏状态代表全部。
 *
 * Timeout: 15s covers the slowest expected boot (PTY creation
 * for 1+ tabs + audit session + LLM listener). Tests that need
 * MORE wait (e.g. multiple tabs with scrollback replay) should
 * pass a custom timeout via the second arg.
 *
 * Usage:
 *   await waitForBoot(page);
 *   // or with custom timeout:
 *   await waitForBoot(page, { timeout: 30_000 });
 */
export async function waitForBoot(
  page: Page,
  options: { timeout?: number } = {},
): Promise<void> {
  const { timeout = 15_000 } = options;
  await expect(page.locator(".terminal-body").first()).toBeAttached({ timeout });
  await expect(page.getByTestId("status-pill")).toHaveClass(/status-pill--idle/, { timeout });
  const hiddenStates = await page.locator(".pane-terminal")
    .evaluateAll((panes) => panes.map((pane) => pane.hasAttribute("hidden")));
  const chatFocused = hiddenStates.length > 0 && hiddenStates.every((hidden) => hidden);
  if (!chatFocused) {
    await expect(page.locator(".terminal-body:visible").first()).toBeVisible({ timeout });
  }
}
