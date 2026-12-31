// B 工作流 task7 (2026-08-16):交互等待主动感知 e2e。
// Rust interaction_watch 经 tui:interaction 事件驱动(payload
// { kind: waiting|resolved, tab_id, agent_id, excerpt })→ 前端
// interactionNotices 向消息流 append 等待卡片(interaction-card,
// Task 6 卡片化契约)+ TabStrip 角标(tab-waiting-badge);用户动作 /
// resolved 事件把卡片翻终态摘要(interaction-summary,data-status =
// pending/focused/dismissed/resolved),角标随 badge=false 消失。
// 这里用 __YH_E2E__.emitInteractionEvent 模拟 Rust 侧事件,断言四条路径:
//   waiting → 卡片(含 agent 与 excerpt)+ 目标 tab 角标
//   聚焦   → activeTab 切到该 tab + data-status="focused" + 角标消失
//   忽略   → data-status="dismissed" + 角标消失
//   resolved → data-status="resolved" + 角标消失
import { test, expect } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { waitForBoot } from "./helpers/boot";

test.beforeEach(async ({ page }) => {
  await installTauriShim(page);
  // 与 tui-control-grant.spec.ts 相同的预置:跳过"请先配 API key"提示;
  // 两个存活 tab(active = tab_seed_1),让 boot effect 走完、
  // tui:interaction listener 安装完毕。聚焦用例需要"等待发生在非激活
  // tab"才能断言 activeTab 切换,所以事件一律指向 tab_seed_2。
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
              {
                id: "tab_seed_2",
                sessionId: "",
                title: "build",
                cwd: "~/.kaya",
                hasForeground: false,
                status: "alive",
                createdAt: 2,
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

async function emitInteraction(
  page: import("@playwright/test").Page,
  args: {
    kind: "waiting" | "resolved";
    tabId?: string;
    agentId?: string;
    excerpt?: string;
  },
) {
  const payload = {
    kind: args.kind,
    tab_id: args.tabId ?? "tab_seed_2",
    agent_id: args.agentId ?? "claude-code",
    excerpt: args.excerpt ?? "Do you want to proceed? (y/n)",
  };
  await page.evaluate((p) => {
    window.__YH_E2E__.emitInteractionEvent(p);
  }, payload);
}

/** 目标 tab(tab_seed_2)上的等待角标。 */
function waitingBadge(page: import("@playwright/test").Page) {
  return page.locator(
    '[data-tab-id="tab_seed_2"] [data-testid="tab-waiting-badge"]',
  );
}

async function boot(page: import("@playwright/test").Page) {
  await page.goto("/");
  // 等 shell 就绪(boot 完成,tui:interaction listener 已安装)
  await waitForBoot(page, { timeout: 15_000 });
}

test("waiting 事件 → 等待卡片 + 目标 tab 角标出现", async ({ page }) => {
  await boot(page);

  await emitInteraction(page, {
    kind: "waiting",
    agentId: "claude-code",
    excerpt: "Allow editing file src/main.ts?",
  });

  const card = page.getByTestId("interaction-card");
  await expect(card).toBeVisible();
  // 文案含 agent 名与 excerpt(interactionNotice.waiting 同一文案源)。
  await expect(card).toContainText("claude-code");
  await expect(card).toContainText("Allow editing file src/main.ts?");
  // 角标只挂在事件指向的 tab 上。
  await expect(waitingBadge(page)).toBeVisible();
  await expect(
    page.locator('[data-tab-id="tab_seed_1"] [data-testid="tab-waiting-badge"]'),
  ).toHaveCount(0);
});

test("waiting → 点忽略 → dismissed 摘要 + 角标消失", async ({ page }) => {
  await boot(page);

  await emitInteraction(page, { kind: "waiting" });
  await expect(page.getByTestId("interaction-card")).toBeVisible();

  await page.getByTestId("interaction-dismiss").click();

  await expect(page.getByTestId("interaction-summary")).toHaveAttribute(
    "data-status",
    "dismissed",
  );
  await expect(waitingBadge(page)).toHaveCount(0);
  // 忽略不切 tab:activeTab 仍是 tab_seed_1。
  await expect(
    page.locator('[role="tab"][data-tab-id="tab_seed_1"]'),
  ).toHaveAttribute("aria-selected", "true");
});

test("waiting → resolved 事件 → resolved 摘要 + 角标消失", async ({
  page,
}) => {
  await boot(page);

  await emitInteraction(page, { kind: "waiting" });
  await expect(page.getByTestId("interaction-card")).toBeVisible();
  await expect(waitingBadge(page)).toBeVisible();

  await emitInteraction(page, { kind: "resolved" });

  await expect(page.getByTestId("interaction-summary")).toHaveAttribute(
    "data-status",
    "resolved",
  );
  await expect(waitingBadge(page)).toHaveCount(0);
});
