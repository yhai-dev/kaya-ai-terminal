// 上游拒绝(502 rejected)终态 banner 的「开新会话」动作(2026-09-14)。
// Rust 侧自动压缩重试仍失败后才到这个终态;banner 必须给用户一个
// 可点的出路(此前只能自己敲 /new)。
import { test, expect } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { waitForBoot } from "./helpers/boot";

test.beforeEach(async ({ page }) => {
  await installTauriShim(page);
  // 与 chat.spec.ts 同款预置:API key + 一个 alive 的 terminal tab。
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
            sessionId: "e2e-session",
            shell: "/bin/zsh",
            cwd: "~/.kaya",
          },
          terminal: {
            tabs: [
              {
                id: "tab_seed_1",
                sessionId: "",
                title: "shell",
                cwd: "~/.kaya",
                hasForeground: false,
                status: "alive",
                createdAt: 1,
              },
            ],
            activeTabId: "tab_seed_1",
          },
          shellAlive: true,
          viewMode: "split",
          lastActivePane: "terminal",
        },
        version: 22,
      }),
    );
  });
});

test("upstream rejected banner shows 开新会话 action, click starts new session", async ({
  page,
}) => {
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });

  // 先在会话里留一条消息,便于后面断言「开新会话清空了消息流」。
  await page.evaluate(() => {
    window.__YH_E2E__.setConversationId("c_e2e");
    window.__YH_E2E__.emitLlmEvent({
      kind: "text_delta",
      conversation_id: "c_e2e",
      message_id: "ast_0",
      delta: "旧会话内容",
      ts: Date.now(),
    });
    window.__YH_E2E__.emitLlmEvent({
      kind: "chat_finished",
      conversation_id: "c_e2e",
      message_id: "ast_0",
      finish_reason: "stop",
      error: null,
      ts: Date.now(),
    });
  });
  await expect(page.locator(".message-assistant").last()).toContainText(
    "旧会话内容",
    { timeout: 10_000 },
  );

  // 上游拒绝终态(与 map_http_error 的 detail 形态一致:sentinel
  // "rejected by upstream" 恒在括号 detail 里)。
  await page.evaluate(() => {
    window.__YH_E2E__.emitLlmEvent({
      kind: "chat_finished",
      conversation_id: "c_e2e",
      message_id: "ast_1",
      finish_reason: "error",
      error:
        "API error: yunhou 上游拒绝了本次请求 (502)(可能是内容或配额问题),重试可能无效;可尝试 /new 开新会话 (chat request rejected by upstream)",
      ts: Date.now(),
    });
  });

  // 红 banner + 「开新会话」按钮。
  const banner = page.getByTestId("message-kind-error");
  await expect(banner).toBeVisible({ timeout: 10_000 });
  await expect(banner).toContainText("上游拒绝了本次请求");
  const action = page.getByTestId("message-kind-action-new-session");
  await expect(action).toBeVisible();

  // 点击 → 新会话:消息流清空、banner 随之消失。
  await action.click();
  await expect(page.locator(".message-assistant")).toHaveCount(0);
  await expect(page.getByTestId("message-kind-error")).toHaveCount(0);
});

test("generic 502 error banner has no action button", async ({ page }) => {
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });

  await page.evaluate(() => {
    window.__YH_E2E__.setConversationId("c_e2e");
    window.__YH_E2E__.emitLlmEvent({
      kind: "chat_finished",
      conversation_id: "c_e2e",
      message_id: "ast_1",
      finish_reason: "error",
      error: "API error: yunhou 上游服务异常 (502),请稍后再试 (bad gateway)",
      ts: Date.now(),
    });
  });

  const banner = page.getByTestId("message-kind-error");
  await expect(banner).toBeVisible({ timeout: 10_000 });
  await expect(banner).toContainText("上游服务异常");
  await expect(
    page.getByTestId("message-kind-action-new-session"),
  ).toHaveCount(0);
});
