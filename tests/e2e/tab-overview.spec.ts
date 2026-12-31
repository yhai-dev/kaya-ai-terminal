import { test, expect, type Page } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { appChord, seedStore, setActiveTabByIndex } from "./helpers/hotkey";
import { waitForBoot } from "./helpers/boot";

async function boot(page: Page, count: number, rightDir = "/tmp") {
  await installTauriShim(page);
  await page.addInitScript(() => window.__YH_E2E__.setPerTabShellSessionIds(true));
  const tabs = Array.from({ length: count }, (_, index) => {
    const id = "tab" + index;
    const shell = (paneId: string) => ({ id: paneId, title: paneId, createdAt: 1, cwd: "/tmp", status: "alive" });
    const leaf = (paneId: string) => ({ kind: "leaf", paneId });
    if (index === 0) return {
      id, createdAt: 1, activePaneId: "left", panes: { left: shell("left"), right: { ...shell("right"), cwd: rightDir } },
      layout: { kind: "split", dir: "row", ratio: 0.4, id: "pair", first: leaf("left"), second: leaf("right") },
    };
    return { id, createdAt: 1, activePaneId: id, panes: { [id]: shell(id) }, layout: leaf(id) };
  });
  await seedStore(page, {
    shell: { shell: "/bin/zsh", cwd: "/tmp" }, terminal: { tabs, activeTabId: "tab0" }, viewMode: "terminal-focused",
  }, 31);
  await page.goto("/");
  await waitForBoot(page);
  await expect.poll(() => page.evaluate(() => window.__YH_E2E__.getInvokeLog()
    .filter(c => c.cmd === "create_shell_session").length)).toBeGreaterThanOrEqual(2);
}

test("缩略图随原会话输出变化，保留分屏比例和终端尺寸，键盘与粘贴不穿透", async ({ page }) => {
  await boot(page, 2);
  const overlay = page.locator('.terminal-overlay[data-pane-id="right"]');
  const right = page.locator('.pane-leaf[data-pane-id="right"]');
  await page.evaluate(() => window.__YH_E2E__.sendShellOutput("e2e-session-right", "initial"));
  await expect(right.locator(".xterm-rows")).toContainText("initial");
  const size = await right.evaluate(el => [el.clientWidth, el.clientHeight]);
  await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());
  await page.getByTestId("tab-strip-overview").click();
  await expect(page.locator(".app-body")).toHaveAttribute("inert");
  const previews = page.locator(".overview-card").first().locator(".overview-pane");
  await expect(previews).toHaveCount(2);
  const widths = await previews.evaluateAll(els => els.map(el => el.getBoundingClientRect().width));
  expect(widths[0] / (widths[0] + widths[1])).toBeCloseTo(0.4);
  const picture = previews.nth(1).locator("canvas");
  const pixels = () => picture.evaluate((el: HTMLCanvasElement) =>
    el.getContext("2d")!.getImageData(0, 0, el.width, el.height).data.reduce((sum, value) => sum + value, 0));
  await expect.poll(pixels).toBeGreaterThan(0);
  const before = await pixels();
  await page.evaluate(() => window.__YH_E2E__.sendShellOutput("e2e-session-right", "\r\n\x1b[32mprogress 72%\x1b[0m"));
  await expect.poll(pixels).not.toBe(before);
  await page.getByRole("button", { name: "隐藏画面" }).click();
  await expect(previews.locator("canvas")).toHaveCount(0);
  await page.getByRole("button", { name: "显示画面" }).click();
  await expect(previews.locator("canvas")).toHaveCount(2);
  await page.keyboard.press(appChord("KeyD"));
  await page.keyboard.type("test");
  await overlay.evaluate(el => {
    el.focus();
    const clipboardData = new DataTransfer();
    clipboardData.setData("text/plain", "no-leak");
    el.dispatchEvent(new ClipboardEvent("paste", { clipboardData, bubbles: true, cancelable: true }));
  });
  expect(await right.evaluate(el => [el.clientWidth, el.clientHeight])).toEqual(size);
  await previews.nth(1).click();
  await expect(overlay).toBeFocused();
  expect(await page.evaluate(() => window.__YH_E2E__.getInvokeLog().filter(c =>
    ["create_shell_session", "write_to_shell"].includes(c.cmd)))).toEqual([]);
});

test("在总览搜索非活动分屏的目录，点击目录聚焦该分屏", async ({ page }) => {
  await boot(page, 2, "/tmp/right-worktree");
  await page.getByTestId("tab-strip-overview").click();
  await page.locator(".overview-filters input").fill("right-worktree");
  const directory = page.locator(".overview-card footer code");
  await expect(directory).toHaveText("/tmp/right-worktree");
  await directory.click();
  await expect(page.locator('.terminal-overlay[data-pane-id="right"]')).toBeFocused();
});

test("两向浏览按窗口排布，方向键选择并保留返回位置", async ({ page }) => {
  await page.setViewportSize({ width: 960, height: 700 });
  await boot(page, 10);
  const open = page.getByTestId("tab-strip-overview");
  await open.click();
  const board = page.locator(".overview-grid");
  await expect(page.locator(".overview-card")).toHaveCount(10);
  expect(await board.evaluate(el => el.scrollHeight > el.clientHeight)).toBe(true);
  await page.keyboard.press("ArrowRight");
  await expect(page.locator(".overview-heading").nth(1)).toBeFocused();
  await page.getByRole("button", { name: "横向" }).click();
  await expect(board).toHaveClass(/across/);
  await expect.poll(() => board.evaluate(el => el.scrollWidth > el.clientWidth)).toBe(true);
  const last = page.locator(".overview-heading").last();
  await last.scrollIntoViewIfNeeded();
  await expect.poll(() => board.evaluate(el => el.scrollLeft)).toBeGreaterThan(0);
  const left = await board.evaluate(el => el.scrollLeft);
  await last.click();
  await open.click();
  await expect(last).toBeFocused();
  await expect.poll(() => board.evaluate(el => el.scrollLeft)).toBe(left);
});

test("非活动 Tab 的新输出更新缩略图，点击目录直接进入相同会话", async ({ page }) => {
  await boot(page, 2);
  await setActiveTabByIndex(page, 1);
  const other = page.locator('[data-tab-id="tab1"].terminal-panel');
  await expect(other).toBeVisible();
  await expect.poll(() => page.evaluate(() => window.__YH_E2E__.getInvokeLog()
    .filter(c => c.cmd === "create_shell_session").length)).toBe(3);
  await page.evaluate(() => window.__YH_E2E__.sendShellOutput("e2e-session-tab1", "baseline"));
  await expect(other.locator(".xterm-rows")).toContainText("baseline");
  await setActiveTabByIndex(page, 0);
  await page.getByTestId("tab-strip-overview").click();
  const card = page.locator('[data-overview-id="tab1"]');
  const canvas = card.locator("canvas");
  const sum = () => canvas.evaluate((c: HTMLCanvasElement) => c.width && c.getContext("2d")!
    .getImageData(0, 0, c.width, c.height).data.reduce((s, pixel) => s + pixel, 0));
  await expect.poll(sum).toBeGreaterThan(0);
  const before = await sum();
  await page.evaluate(() => window.__YH_E2E__.sendShellOutput("e2e-session-tab1", "\r\n\x1b[32m42 tests passed\x1b[0m"));
  await expect(card.locator(".overview-output")).toBeVisible();
  await expect.poll(sum).not.toBe(before);
  await expect(card).toHaveAttribute("aria-current", "false");
  await expect(card.locator(".overview-output")).toBeHidden();
  await card.locator("footer code").click();
  await expect(other.locator(".terminal-overlay")).toBeFocused();
  await expect(other.locator(".xterm-rows")).toContainText("42 tests passed");
});
