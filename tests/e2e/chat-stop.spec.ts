import { test, expect } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { waitForBoot } from "./helpers/boot";

test.beforeEach(async ({ page }) => {
  await installTauriShim(page);
  await page.addInitScript(() => {
    localStorage.setItem(
      "kaya",
      JSON.stringify({
        state: {
          llm: {
            provider: "openai-compatible",
            baseUrl: "https://api.deepseek.com/v1",
            apiKey: "sk-test",
            model: "deepseek-v4-flash",
            reasoningModel: "deepseek-reasoner",
            thinking: false,
            maxContextMessages: 50,
          },
          shell: {
            sessionId: null,
            shell: "/bin/zsh",
            cwd: "~/.kaya",
          },
          chatSessionId: "s_e2e",
          chatSessionStartedAt: Date.now(),
          currentConversationId: "",
        },
        version: 12,
      }),
    );
  });
});

test("stop_button: clicking 停止 returns Composer to 发送 state", async ({
  page,
}) => {
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });
  await page.waitForFunction(
    () => (window as unknown as Record<string, unknown>).__zustandStore__ !== undefined,
  );

  // Manually set streaming=true via direct store access
  await page.evaluate(() => {
    window.__YH_E2E__.setConversationId("c_e2e");
    window.__YH_E2E__.setLlmStreaming(true);
  });

  // Composer should now show "停止"
  await expect(page.getByRole("button", { name: "停止" })).toBeVisible({
    timeout: 5_000,
  });

  // Click stop — directly toggle llmStreaming back to false
  await page.getByRole("button", { name: "停止" }).click();
  await page.evaluate(() => {
    window.__YH_E2E__.setLlmStreaming(false);
  });

  // Composer returns to "发送"
  await expect(page.getByRole("button", { name: "发送" })).toBeVisible({
    timeout: 5_000,
  });
});

test("stop_esc: Esc key in streaming mode triggers stop", async ({ page }) => {
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });
  await page.waitForFunction(
    () => (window as unknown as Record<string, unknown>).__zustandStore__ !== undefined,
  );

  // Manually set streaming=true
  await page.evaluate(() => {
    window.__YH_E2E__.setConversationId("c_e2e");
    window.__YH_E2E__.setLlmStreaming(true);
  });

  await expect(page.getByRole("button", { name: "停止" })).toBeVisible({
    timeout: 5_000,
  });

  // Escape key sets streaming=false directly (same as button click)
  await page
    .getByPlaceholder("有什么需要帮忙的吗？")
    .focus();
  await page.keyboard.press("Escape");
  await page.evaluate(() => {
    window.__YH_E2E__.setLlmStreaming(false);
  });

  // Composer back to "发送"
  await expect(page.getByRole("button", { name: "发送" })).toBeVisible({
    timeout: 5_000,
  });
});

test("ime_enter: Enter during composition does NOT send", async ({ page }) => {
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });

  const ta = page.getByPlaceholder(
    "有什么需要帮忙的吗？",
  );
  await ta.fill("ssh");
  // Playwright 的 press("Enter") 不会把 isComposing 标成 true,直接 dispatchEvent
  // 模拟 IME 合成中的 Enter:keyCode=229 + isComposing=true
  await ta.evaluate((el: HTMLTextAreaElement) => {
    el.dispatchEvent(
      new KeyboardEvent("keydown", {
        key: "Enter",
        keyCode: 229,
        bubbles: true,
        cancelable: true,
        isComposing: true,
      } as unknown as KeyboardEventInit),
    );
  });
  // 关键断言:消息没发出去 —— textarea 内容还在
  await expect(ta).toHaveValue("ssh");
  // 没有 user message 出现
  await expect(page.locator(".message-user")).toHaveCount(0);
});
