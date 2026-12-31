// Token 用量统计视图 e2e(2026-10-21,Task 14;Settings 模型 tab
// 「模型库 | 用量统计」分段,视图实现 src/components/settings/models/
// UsageStatsView.tsx)。
//
// 边界:Rust 不运行,`usage_stats_query` 的返回经 setInvokeResult
// (round-24 覆盖机制,先于默认 handler)钉死;锁的是
//   1. 进入视图查一次数据并渲染日粒度行(provider 名解析:builtin →
//      i18n 特判,未知 provider_id 回退 id 本身);
//   2. 天/周/月切换在前端重分桶(周 = ISO 周周一 2026-10-19,月 =
//      2026-10),不重发 IPC;
//   3. agent chip 过滤:选中 chat 后 claude-code 的行消失、builtin 行保留。

import { test, expect, type Page } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { waitForBoot } from "./helpers/boot";

test.beforeEach(async ({ page }) => {
  await installTauriShim(page);
  // 预置 localStorage(persist key "kaya")+ usage_stats_query mock。
  // addInitScript 按注册序执行,installTauriShim 的 __YH_E2E__ 先就位。
  await page.addInitScript(() => {
    if (localStorage.getItem("kaya") === null) {
      localStorage.setItem(
        "kaya",
        JSON.stringify({
          state: {
            llm: {
              provider: "yunhou",
              baseUrl: "https://api.deepseek.com/v1",
              apiKey: "sk-test",
              model: "deepseek-v4-flash",
              reasoningModel: "deepseek-v4-flash",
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
    }
    // UsageDayRow wire(snake_case)镜像 src/lib/usageStats.ts。
    window.__YH_E2E__.setInvokeResult("usage_stats_query", {
      days: [
        {
          date: "2026-10-20",
          source: "chat",
          agent: "chat",
          provider_id: "builtin",
          model_id: "default",
          prompt_tokens: 10,
          completion_tokens: 5,
          total_tokens: 15,
          requests: 1,
        },
        {
          date: "2026-10-21",
          source: "gateway",
          agent: "claude-code",
          provider_id: "p_1",
          model_id: "m-x",
          prompt_tokens: 20,
          completion_tokens: 8,
          total_tokens: 28,
          requests: 2,
        },
      ],
    });
  });
});

/** boot 就绪 → Settings(默认落 models tab)→ 切「用量统计」分段。 */
async function openUsageView(page: Page) {
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });
  await page.getByTestId("app-menu-toggle").click();
  await page.getByRole("menuitem", { name: "用量", exact: true }).click();
  const view = page.locator(".usage-stats-view");
  await expect(view.getByTestId("period-day")).toBeVisible();
  return view;
}

test("用量统计:天/周/月重分桶 + agent chip 过滤", async ({ page }) => {
  const view = await openUsageView(page);

  // 日粒度:两行原始日期;provider 名解析(builtin → i18n「内置」,
  // 未知 p_1 回退 id 本身)。「供应商 · 模型」文本在表格行与总量区
  // (2026-10-22)各出现一次,用 first() 消歧。
  await expect(view.getByText("2026-10-20")).toBeVisible();
  await expect(view.getByText("内置 · default").first()).toBeVisible();
  await expect(view.getByText("p_1 · m-x").first()).toBeVisible();
  // 总量区:按模型 / 按 Agent 两栏标题与合计行(整窗口期不分桶)。
  const totals = view.getByTestId("usage-totals");
  await expect(totals.getByText("按模型")).toBeVisible();
  await expect(totals.getByText("按 Agent")).toBeVisible();
  await expect(totals.getByText("15 tokens · 1 次请求")).toHaveCount(2);
  await expect(totals.getByText("28 tokens · 2 次请求")).toHaveCount(2);
  // agent chip 来自数据(chat / cli 置顶,其余字母序)。
  await expect(view.getByTestId("agent-chip-chat")).toBeVisible();
  await expect(view.getByTestId("agent-chip-claude-code")).toBeVisible();

  // 周:两个日期同属 ISO 周(周一 2026-10-19);前端重分桶不重发 IPC。
  await view.getByTestId("period-week").click();
  await expect(view.getByText("2026-10-19")).toHaveCount(2);
  await expect(view.getByText("2026-10-20")).toHaveCount(0);

  // 月:自然月桶 2026-10。
  await view.getByTestId("period-month").click();
  await expect(view.getByText("2026-10", { exact: true })).toHaveCount(2);

  // 回天粒度后按 agent 过滤:选中 chat → claude-code 行消失、builtin 行保留
  // (总量区同步收窄,m-x 处处消失)。
  await view.getByTestId("period-day").click();
  await expect(view.getByText("2026-10-21")).toBeVisible();
  await view.getByTestId("agent-chip-chat").click();
  await expect(view.getByText("m-x")).toHaveCount(0);
  await expect(view.getByText("内置 · default").first()).toBeVisible();
  await expect(
    view.getByTestId("usage-totals").getByText("28 tokens · 2 次请求"),
  ).toHaveCount(0);
  // 回全部:两行都回来。
  await view.getByTestId("agent-chip-all").click();
  await expect(view.getByText("p_1 · m-x").first()).toBeVisible();
});
