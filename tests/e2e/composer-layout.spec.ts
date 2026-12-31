import { test, expect, type Page } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { seedStore } from "./helpers/hotkey";
import { waitForBoot } from "./helpers/boot";

async function boot(page: Page, viewMode = "split") {
  await installTauriShim(page);
  await seedStore(page, {
    llm: { provider: "openai-compatible", baseUrl: "https://example.test/v1", apiKey: "test", model: "test" },
    shell: { shell: "/bin/zsh", cwd: "~" },
    viewMode,
  });
  await page.goto("/");
  await waitForBoot(page);
}

async function metrics(page: Page) {
  return page.getByTestId("composer-input").evaluate((input: HTMLTextAreaElement) => ({
    height: input.getBoundingClientRect().height,
    clientHeight: input.clientHeight,
    scrollHeight: input.scrollHeight,
    lineHeight: Number.parseFloat(getComputedStyle(input).lineHeight),
    padding: Number.parseFloat(getComputedStyle(input).paddingTop)
      + Number.parseFloat(getComputedStyle(input).paddingBottom),
  }));
}

test("Composer: unified surface and compact controls remain contained at all widths", async ({ page }) => {
  await boot(page);
  for (const width of [1440, 960, 390]) {
    await page.setViewportSize({ width, height: 844 });
    await page.getByTestId("composer-input").fill("保留草稿");
    const surface = page.getByTestId("composer-surface");
    await expect(surface).toBeVisible();
    expect(await page.getByTestId("composer-input").evaluate((el) => getComputedStyle(el).borderTopWidth)).toBe("0px");
    const bounds = (await surface.boundingBox())!;
    const send = (await surface.locator(".send-btn").boundingBox())!;
    expect(send.width).toBe(36);
    expect(send.height).toBe(36);
    expect(send.x + send.width).toBeLessThan(bounds.x + bounds.width);
    const model = page.getByTestId("model-switcher-btn");
    const modelBox = (await model.boundingBox())!;
    expect(modelBox.x + modelBox.width).toBeLessThanOrEqual(send.x);
    expect(modelBox.y).toBe(send.y);
    await expect(surface.getByTestId("chat-workspace")).toHaveCount(0);
    await expect(surface).not.toContainText("~/.kaya/");
    expect(modelBox.x).toBeGreaterThanOrEqual(bounds.x);
  }
});

test("Chat: stored tips preference does not restore empty or conversation tips", async ({ page }) => {
  await boot(page);
  await page.evaluate(() => {
    window.__zustandStore__.setState({ tipsEnabled: true, messages: [] });
  });
  await expect(page.locator(".empty-state")).toBeVisible();
  await expect(page.locator(".chat-tips")).toHaveCount(0);
  await page.evaluate(() => {
    window.__zustandStore__.setState({
      messages: [{ id: "tips-test", role: "assistant", content: "测试对话", createdAt: 1 }],
    });
  });
  await expect(page.locator('.chat-scroll [data-message-id="tips-test"]')).toBeVisible();
  await expect(page.locator(".chat-tips")).toHaveCount(0);
});

test("Composer: hidden boot reveals a complete line without focusing or editing", async ({ page }) => {
  await boot(page, "terminal-focused");
  const input = page.getByTestId("composer-input");
  await expect(input).toBeHidden();
  await page.getByTestId("chat-rail").click();
  await expect(input).toBeVisible();
  await expect.poll(async () => {
    const m = await metrics(page);
    return m.clientHeight >= m.lineHeight + m.padding && m.scrollHeight <= m.clientHeight;
  }).toBe(true);
  await expect(input).not.toBeFocused();
});

test("Composer: single lines fit and long text scrolls only at the height cap", async ({ page }) => {
  await boot(page);
  const input = page.getByTestId("composer-input");
  await input.fill("单行文字完整显示");
  await expect.poll(async () => {
    const m = await metrics(page);
    return m.scrollHeight <= m.clientHeight;
  }).toBe(true);
  await input.fill("较长输入\n".repeat(30));
  await expect.poll(async () => (await metrics(page)).height).toBe(200);
  expect((await metrics(page)).scrollHeight).toBeGreaterThan((await metrics(page)).clientHeight);
  await input.fill("短输入");
  await expect.poll(async () => {
    const m = await metrics(page);
    return m.height < 200 && m.scrollHeight <= m.clientHeight;
  }).toBe(true);
});

test("Composer: wrapped drafts resize when the pane width changes without editing", async ({ page }) => {
  await boot(page);
  const input = page.getByTestId("composer-input");
  await input.fill("聊天输入框应按当前宽度自动调整高度。".repeat(5));
  // 用 viewport 改变真实 pane 宽度，不发 input/change，也不聚焦输入框。
  await page.getByTestId("chat-rail").focus();
  const before = await metrics(page);
  await page.setViewportSize({ width: 900, height: 720 });
  await expect.poll(async () => (await metrics(page)).height).toBeGreaterThan(before.height);
  await expect.poll(async () => {
    const m = await metrics(page);
    return m.scrollHeight <= m.clientHeight;
  }).toBe(true);
  await expect(input).not.toBeFocused();
});

test("Tools: menu is hittable outside the topbar and Escape preserves the current page", async ({ page }) => {
  await boot(page);
  await page.getByTestId("app-menu-toggle").click();
  const last = page.getByRole("menuitem", { name: "应用日志", exact: true });
  await expect(last).toBeVisible();
  expect(await last.evaluate((el) => {
    const r = el.getBoundingClientRect();
    return el.contains(document.elementFromPoint(r.x + r.width / 2, r.y + r.height / 2));
  })).toBe(true);
  await last.click();
  await expect(page.locator('[data-app-surface="tool"]')).toBeVisible();
  await page.getByTestId("app-menu-toggle").click();
  await page.keyboard.press("Escape");
  await expect(page.getByRole("menu")).toHaveCount(0);
  await expect(page.locator('[data-app-surface="tool"]')).toBeVisible();
  await expect(page.getByTestId("app-menu-toggle")).toBeFocused();
});

test("Composer: model menu stays above its footer and inside the viewport", async ({ page }) => {
  await boot(page);
  for (const width of [1440, 960, 390]) {
    await page.setViewportSize({ width, height: 844 });
    const button = page.getByTestId("model-switcher-btn");
    await button.click();
    const menu = page.getByTestId("model-switcher-menu");
    await expect(menu).toBeVisible();
    const box = (await menu.boundingBox())!;
    const anchor = (await button.boundingBox())!;
    expect(box.y + box.height).toBeLessThanOrEqual(anchor.y);
    expect(box.x).toBeGreaterThanOrEqual(0);
    expect(box.x + box.width).toBeLessThanOrEqual(width);
    await page.keyboard.press("Escape");
    await expect(button).toBeFocused();
  }
});
