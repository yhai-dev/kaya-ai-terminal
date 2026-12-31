// /compact 会话压缩(2026-10-02):chat slash 命令 e2e。
// 压缩前的状态校验与错误分流由 chatCommands.test.ts 锁;
// 这里锁「真实 UI 路径」:composer 输入 → tryChatCommand → shim IPC →
// 摘要确认消息上屏。
import { test, expect } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { waitForBoot } from "./helpers/boot";

test.beforeEach(async ({ page }) => {
  await installTauriShim(page);
  // 预置 API key + shell 占位(同 chat.spec.ts),让 Chat 发送门槛通过。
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

test("/compact:空会话 → 提示无可压缩内容", async ({ page }) => {
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });

  await page.getByPlaceholder("有什么需要帮忙的吗？").fill("/compact");
  await page.getByRole("button", { name: "发送" }).click();

  await expect(
    page.locator(".message-assistant").last(),
  ).toContainText("当前会话还没有可压缩的内容");
});

test("/compact:有会话 → 摘要确认消息上屏,可见历史保留", async ({ page }) => {
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });

  // 直调 store 铺一条会话(main.tsx 暴露 __zustandStore__,与 shim 同模式)。
  await page.evaluate(() => {
    const store = (
      window as unknown as {
        __zustandStore__: {
          getState: () => {
            setCurrentConversationId: (id: string) => void;
            pushMessage: (m: { role: string; content: string }) => void;
          };
        };
      }
    ).__zustandStore__;
    store.getState().setCurrentConversationId("c_e2e");
    store.getState().pushMessage({ role: "user", content: "旧消息一" });
  });

  await page.getByPlaceholder("有什么需要帮忙的吗？").fill("/compact");
  await page.getByRole("button", { name: "发送" }).click();

  // 摘要确认消息(shim 默认 handler 的固定摘要 + 移除条数)。
  const last = page.locator(".message-assistant").last();
  await expect(last).toContainText("已压缩会话上下文");
  await expect(last).toContainText("e2e 摘要:讨论了 compact 实现");
  await expect(last).toContainText("4");
  expect(await page.evaluate(() => window.__YH_E2E__.getInvokeLog()
    .filter((call) => call.cmd === "llm_compact_conversation"))).toEqual([
    { cmd: "llm_compact_conversation", args: { args: expect.objectContaining({
      conversation_id: "c_e2e", runtime: "codex",
    }) } },
  ]);
  expect(await page.evaluate(() => window.__YH_E2E__.getInvokeLog().filter(c => c.cmd.startsWith("memory_")))).toHaveLength(0);
  // 可见历史保留(压缩只影响 LLM 上下文)。
  await expect(page.locator(".message-user").first()).toContainText("旧消息一");
});
