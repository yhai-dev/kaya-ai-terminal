// 点击运行中 Agent 卡片只做选择、绑定和聚焦，不自动发起模型汇报。
import { test, expect } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { waitForBoot } from "./helpers/boot";
import { seedStore } from "./helpers/hotkey";

const SNAPSHOT = [
  {
    tab_id: "pane-1",
    agent_id: "kimi-code",
    display_name: "Kimi Code",
    state: "running",
    excerpt: "正在写测试",
    options: [],
  },
];

test("点击运行中 Agent 卡片：绑定并聚焦，llm_chat/llm_decide 均为零", async ({
  page,
}) => {
  await installTauriShim(page);
  await page.addInitScript((entries) => {
    window.__YH_E2E__.setAgentStatusSnapshot(entries);
  }, SNAPSHOT);
  await seedStore(
    page,
    {
      shell: { shell: "/bin/zsh", cwd: "~/.kaya" },
      terminal: {
        tabs: [
          {
            id: "tab_seed_1",
            layout: { kind: "leaf", paneId: "pane-1" },
            panes: {
              "pane-1": {
                id: "pane-1",
                title: "kimi",
                createdAt: 1,
                cwd: "~/.kaya",
                status: "alive",
              },
            },
            activePaneId: "pane-1",
            createdAt: 1,
          },
        ],
        activeTabId: "tab_seed_1",
      },
      codingMode: true,
      shellAlive: true,
      viewMode: "split",
      lastActivePane: "terminal",
      agentsSidebarOpen: true,
      chatSessionId: "s_e2e",
      chatSessionStartedAt: 1,
      messages: [{ id: "m_seed", role: "user", content: "seed-msg", createdAt: 1 }],
    },
    64,
  );
  await page.goto("/");
  await waitForBoot(page);

  const card = page.getByTestId("agents-sidebar-item-pane-1");
  await expect(card).toBeVisible();
  await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());
  await card.locator(".agents-card-name").click();

  await expect(card.locator(".agents-card-bound")).toBeVisible();
  await expect(page.getByTestId("composer-input")).toBeFocused();
  await page.waitForTimeout(300);
  const log = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
  expect(log.filter((c) => c.cmd === "llm_chat" || c.cmd === "llm_decide")).toEqual([]);
});
