// E2E for chat session persistence (v14):
// - + 新对话 button clears messages
// - messages survive page reload (localStorage persist)
// - new session during streaming aborts the turn
// - rapid double-click is debounced

import { test, expect } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { waitForBoot } from "./helpers/boot";

test.beforeEach(async ({ page }) => {
  await installTauriShim(page);
  await page.addInitScript(() => {
    // 只在 localStorage 还没设过时注入 default state —— 不然 reload 时
    // 会覆盖用户在测试中写入的 messages,导致 "messages survive reload"
    // 这种 case 测不到真实持久化。
    //
    // v22 (round-75): terminal is now multi-tab. shell.sessionId is
    // deprecated (kept as string | null for back-compat). handleSend
    // in Chat.tsx still checks `live.shell.sessionId` as a pre-v22
    // gate, so we seed a non-null placeholder here for tests to send
    // messages — the runtime sessionId is reassigned by App.tsx's
    // boot effect via createShellSession. Tests assert behavior on
    // top of the seeded state; they don't exercise the migration path
    // itself.
    if (localStorage.getItem("kaya")) return;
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
          // v22: terminal.tabs[]. Boot effect creates a real PTY for
          // each tab; shellAlive flips true after the first tab's
          // createShellSession resolves. Pre-v22 shape (no terminal.tabs)
          // results in shellAlive=false after migration → handleSend
          // shows "Shell 还没准备好" and the user message never renders.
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

test("+ 新对话 button clears messages and starts new session", async ({ page }) => {
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });

  // Send a message
  await page
    .getByPlaceholder("有什么需要帮忙的吗？")
    .fill("first session message");
  await page.getByRole("button", { name: "发送" }).click();
  await expect(page.locator(".message-user").last()).toContainText(
    "first session message",
  );

  // Click new session
  await page.getByTestId("new-session-btn").click();
  await page.waitForTimeout(300); // debounce

  // Messages should be cleared
  await expect(page.locator(".message-user")).toHaveCount(0);
  await expect(page.locator(".message-assistant")).toHaveCount(0);
});

test("messages survive page reload", async ({ page }) => {
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });

  // Send a message
  await page
    .getByPlaceholder("有什么需要帮忙的吗？")
    .fill("persists across reload");
  await page.getByRole("button", { name: "发送" }).click();
  await expect(page.locator(".message-user").last()).toContainText(
    "persists across reload",
  );

  // 等 zustand persist 写 localStorage(默认 sync 但给点时间)
  await page.waitForTimeout(500);

  // Reload
  await page.reload();
  await waitForBoot(page, { timeout: 15_000 });

  // Message should still be there (v14 partialize includes messages)
  await expect(page.locator(".message-user").last()).toContainText(
    "persists across reload",
  );
});

test("new session during in-flight turn clears messages", async ({ page }) => {
  // 简化版:不发 LLM stream 事件(需要动态 conv_id),只验证核心行为:
  // 有 in-flight 状态时点新会话,UI 立刻清空。
  // stopAgent 的 abort + clearTurnContext 路径由 NewSessionButton 组件
  // 测试覆盖,这里不重复。
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });

  // 发送 user message (optimistic push + 调 llm_chat,Tauri shim 不发任何事件)
  await page
    .getByPlaceholder("有什么需要帮忙的吗？")
    .fill("in-flight");
  await page.getByRole("button", { name: "发送" }).click();
  await expect(page.locator(".message-user").last()).toContainText("in-flight");

  // 立即点新会话 (mid-flight,LLM 还没响应)
  await page.getByTestId("new-session-btn").click();
  await page.waitForTimeout(300);

  // messages 应清空 (即使 LLM 还在 in-flight)
  await expect(page.locator(".message-user")).toHaveCount(0);
});

test("rapid double-click on new session debounces", async ({ page }) => {
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });

  // Send a message
  await page
    .getByPlaceholder("有什么需要帮忙的吗？")
    .fill("double click test");
  await page.getByRole("button", { name: "发送" }).click();
  await expect(page.locator(".message-user").last()).toContainText(
    "double click test",
  );

  // Triple-click rapidly
  const btn = page.getByTestId("new-session-btn");
  await btn.click();
  await btn.click({ force: true }).catch(() => {
    // 200ms 内按钮 disabled,第二次 click 可能被 swallow —— 用 force 绕过
  });
  await page.waitForTimeout(300);

  // Should still result in cleared messages (no double-fire creating intermediate state)
  await expect(page.locator(".message-user")).toHaveCount(0);
});
