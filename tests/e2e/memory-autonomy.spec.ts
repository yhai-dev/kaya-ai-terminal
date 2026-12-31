import { test, expect } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { waitForBoot } from "./helpers/boot";

test.beforeEach(async ({ page }) => {
  await installTauriShim(page);
  // 预置 API key,跳过"请先配 API key"提示(同 chat.spec.ts)。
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
                layout: { kind: "leaf", paneId: "tab_seed_1" },
                panes: {
                  tab_seed_1: {
                    id: "tab_seed_1",
                    sessionId: "",
                    title: "shell",
                    cwd: "~/.kaya",
                    hasForeground: false,
                    status: "alive",
                    createdAt: 1,
                  },
                },
                activePaneId: "tab_seed_1",
                createdAt: 1,
              },
            ],
            activeTabId: "tab_seed_1",
          },
          activeModelId: "p_c0de0001:deepseek-v4-flash",
          modelLibrarySynced: true,
          shellAlive: true,
          viewMode: "split",
          lastActivePane: "terminal",
        },
        version: 69,
      }),
    );
  });
});

test("共享摘要只在工具页展示，始终自动记忆，确认清空后继续开启", async ({ page }) => {
  await page.goto("/");
  await waitForBoot(page);
  await page.getByTestId("app-menu-toggle").click();
  await page.getByRole("menuitem", {name:"记忆",exact:true}).click();
  const automatic = page.getByTestId("codex-memory-automatic");
  await expect(automatic).toHaveText("自动记忆始终开启");
  await expect(page.getByTestId("codex-automatic-memory")).toHaveCount(0);
  await expect(page.getByRole("button", { name: /管理 IM/ })).toHaveCount(0);
  const memoryPanel = page.getByTestId("settings-memory-panel");
  await expect(memoryPanel.getByText(/已授权的 IM 用户.*本机 kaya-cli/)).toBeVisible();
  await expect(page.getByText("Synthetic shared preference")).toBeVisible();
  await expect(memoryPanel.getByText(/所有项目和账号共用长期记忆/)).toBeVisible();
  await page.getByText("清空共享记忆…").click();
  await expect(page.getByRole("group", { name: "清空共享记忆…" })).toContainText(/所有项目和账号.*已授权的 IM 用户.*本机 kaya-cli/);
  await page.getByRole("button",{name:"取消",exact:true}).click();
  await expect(automatic).toBeVisible();
  await page.getByText("清空共享记忆…").click();
  await page.getByRole("button",{name:"确认清空共享记忆"}).click();
  await expect(automatic).toBeVisible();
  await expect(page.getByTestId("codex-memory-status")).toContainText("当前没有可读取的摘要");
  await expect(page.getByTestId("codex-memory-summary")).toHaveCount(0);
  const writes = await page.evaluate(()=>window.__YH_E2E__.getInvokeLog().filter(c=>c.cmd==="codex_clear_shared_memory"));
  expect(writes).toHaveLength(1);
});

test("/memory stats 只展示经过核验的线程计数，摘要和旧记忆均不进入会话", async ({ page }) => {
  await page.goto("/");
  await waitForBoot(page);
  await page.getByTestId("composer-input").fill("/memory stats");
  await page.getByRole("button", {name:"发送"}).click();
  await expect(page.locator(".message-assistant").last()).toContainText("已巩固 3 个线程");
  await expect(page.getByText("Synthetic shared preference")).toHaveCount(0);
  expect(await page.evaluate(() => window.__YH_E2E__.getLlmChatCalls())).toHaveLength(0);
});

test("切换模型、新建会话不触发旧巩固、迁移或记忆写入", async ({page}) => {
  await page.goto("/");
  await waitForBoot(page);
  await page.getByTestId("model-switcher-btn").click();
  await page.getByTestId("model-item-p_c0de0003:gpt-4o-mini").click();
  await expect(page.getByTestId("model-switcher-btn")).toContainText("gpt-4o-mini");
  await page.getByTestId("composer-input").fill("/new");
  await page.getByRole("button",{name:"发送"}).click();
  await expect(page.getByTestId("composer-input")).toHaveValue("");
  const commands = await page.evaluate(()=>window.__YH_E2E__.getInvokeLog().map(c=>c.cmd));
  expect(commands.filter(cmd => cmd.startsWith("memory_"))).toEqual([]);
  expect(commands).not.toContain("codex_clear_shared_memory");
});
