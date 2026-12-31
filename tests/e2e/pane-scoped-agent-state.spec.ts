// paneId ≠ tabId 时 agent 相关 tab 角标与卡片的 pane 粒度回归
// (2026-08-20 tab/pane 失配修复)。
//
// 背景:v31 起每个 pane 独立 PTY,Rust 侧所有 LLM 可见的 tab_id 实为
// paneId(Terminal.tsx createShellSession 传 tab_id = paneId,见
// chatCommands.ts paneLabel 注释)。授权镜像(controlGrants)、交互等待
// 镜像(interactionNotices)、agent 绑定(agentTarget)的 key 都是
// paneId,但 TabStrip 角标/撤销、卡片 label、close 清理曾按 tab.id
// 查询 —— v31 起 tab.id 与 paneId 独立生成(仅迁移旧 tab 相等),
// split pane 场景全部落空:授权角标不亮、撤销带错 id、关 pane 留僵尸
// 授权。本 spec 用 v31 split shape(pane_seed_b ≠ tab_seed_1)锁定:
//   1. 授权卡片 label 用 pane 标题、允许后 tab 亮角标、撤销按 paneId 回写。
//   2. waiting 事件(指向 pane)→ tab 亮角标,点角标聚焦该 pane。
//   3. 关掉已授权的 pane → 角标消失(closePaneCore 的 pane 级清理)。
import { test, expect, type Page } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { waitForBoot } from "./helpers/boot";
import { seedStore } from "./helpers/hotkey";

const PANE_A = "tab_seed_1";
const PANE_B = "pane_seed_b";

// v31 split shape:单 tab 双 pane,pane B 的 id ≠ tab id(失配的触发
// 条件)。与 panes.spec.ts 的 SEED_V31_SPLIT 同构;pane B 标题 "build"
// 用于断言卡片 label 解析到 pane 标题而不是裸 paneId。
const SEED_SPLIT = {
  llm: {
    provider: "openai-compatible",
    baseUrl: "https://api.deepseek.com/v1",
    apiKey: "sk-test",
    model: "deepseek-v4-flash",
    reasoningModel: "deepseek-reasoner",
    thinking: false,
    maxContextMessages: 50,
  },
  shell: { shell: "/bin/zsh", cwd: "~/.kaya" },
  terminal: {
    tabs: [
      {
        id: "tab_seed_1",
        layout: {
          kind: "split",
          id: "split_seed_1",
          dir: "row",
          ratio: 0.5,
          first: { kind: "leaf", paneId: PANE_A },
          second: { kind: "leaf", paneId: PANE_B },
        },
        panes: {
          [PANE_A]: {
            id: PANE_A,
            title: "shell",
            createdAt: 1,
            cwd: "~/.kaya",
            status: "alive",
          },
          [PANE_B]: {
            id: PANE_B,
            title: "build",
            createdAt: 2,
            cwd: "~/proj/app",
            status: "alive",
          },
        },
        activePaneId: PANE_A,
        createdAt: 1,
      },
    ],
    activeTabId: "tab_seed_1",
  },
  shellAlive: true,
  viewMode: "split",
  lastActivePane: "terminal",
};

test.beforeEach(async ({ page }) => {
  await installTauriShim(page);
  // 每 pane 一个 session:id = e2e-session-<paneId>(同 panes.spec.ts;
  // EOF 关 pane 用例按 sessionId 路由,必须 per-pane id)。
  await page.addInitScript(() => {
    window.__YH_E2E__.setPerTabShellSessionIds(true);
  });
  await seedStore(page, SEED_SPLIT, 31);
});

async function emitGrantRequest(
  page: Page,
  args: { tabId: string; agentId: string; pid: number },
) {
  await page.evaluate(({ tabId, agentId, pid }) => {
    window.__YH_E2E__.setConversationId("c_e2e");
    window.__YH_E2E__.emitLlmEvent({
      kind: "tui_control_grant_requested",
      conversation_id: "c_e2e",
      tab_id: tabId,
      agent_id: agentId,
      pid,
      ts: 0,
    });
  }, args);
}

async function boot(page: Page) {
  await page.goto("/");
  await waitForBoot(page);
  await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());
}

/** tab_seed_1 上的授权角标(🤖 撤销按钮)。 */
function grantBadge(page: Page) {
  return page.locator('[data-tab-id="tab_seed_1"] .tab-strip-tab-grant');
}

test("授权请求指向 pane(paneId ≠ tabId):卡片 label 是 pane 标题,允许后 tab 亮角标,撤销按 paneId 回写", async ({
  page,
}) => {
  await boot(page);

  await emitGrantRequest(page, {
    tabId: PANE_B,
    agentId: "claude-code",
    pid: 8152,
  });

  const card = page.getByTestId("grant-card");
  await expect(card).toBeVisible();
  await expect(card).toContainText("claude-code");
  // 2026-09-07(简单有效):裸 pid 不再上屏(见 tui-control-grant.spec.ts)。
  await expect(card).not.toContainText("8152");
  // 卡片 label 应解析为 pane 标题 "build"(失配时回落裸 paneId
  // "pane_seed_b" —— controlGrants.tabLabel 按 tab.id 查不到)。
  await expect(card).toContainText("build");

  await page.getByTestId("grant-allow").click();
  await expect(page.getByTestId("grant-summary")).toHaveAttribute(
    "data-status",
    "granted",
  );

  // 授权镜像的 key 是 paneId;tab 上应亮角标(失配时 isGranted(tab.id)
  // 查不到,角标不亮)。
  await expect(grantBadge(page)).toBeVisible();

  // 撤销:confirm → control_grant_revoke 必须带 paneId 而非 tab id。
  await grantBadge(page).click();
  await page.getByTestId("confirm-dialog-ok").click();
  await expect(grantBadge(page)).toHaveCount(0);

  const revokes = await page.evaluate(() =>
    window
      .__YH_E2E__.getInvokeLog()
      .filter((c) => c.cmd === "control_grant_revoke"),
  );
  expect(revokes).toHaveLength(1);
  // control_grant_revoke 的 invoke 参数直接平铺(不包 args)。
  expect(revokes[0].args).toMatchObject({ tab_id: PANE_B });
});

test("waiting 事件指向 pane:tab 亮角标,点角标聚焦到该 pane", async ({
  page,
}) => {
  await boot(page);

  await page.evaluate(() => {
    window.__YH_E2E__.emitInteractionEvent({
      kind: "waiting",
      tab_id: "pane_seed_b",
      agent_id: "claude-code",
      excerpt: "Allow editing file src/main.ts?",
    });
  });

  await page.getByTestId("pending-decisions-toggle").click();
  const card = page.getByTestId("pending-decisions-drawer").getByTestId("interaction-card");
  await expect(card).toBeVisible();
  await expect(card).toContainText("claude-code");
  // waiting 已登记运行实例，卡片使用与侧栏一致的实例名，而非旧 pane 标题。
  await expect(card).toContainText("claude-code #1");
  await expect(card).not.toContainText(PANE_B);
  await page.keyboard.press("Escape");

  const badge = page.locator(
    '[data-tab-id="tab_seed_1"] [data-testid="tab-waiting-badge"]',
  );
  await expect(badge).toBeVisible();

  // 点角标:切到该 tab 并聚焦 waiting 的 pane(光切 tab 看不到 pane B)。
  await badge.click();
  await expect(page.locator(".pane-leaf.pane-active")).toHaveAttribute(
    "data-pane-id",
    PANE_B,
  );
});

test("关闭已授权的 pane → tab 授权角标消失(closePaneCore 的 pane 级清理)", async ({
  page,
}) => {
  await boot(page);

  await emitGrantRequest(page, {
    tabId: PANE_B,
    agentId: "claude-code",
    pid: 8152,
  });
  await page.getByTestId("grant-allow").click();
  await expect(grantBadge(page)).toBeVisible();

  // pane B 的 shell 退出 → EOF → confirmClosePane → 布局收缩回 1 pane
  // (同 panes.spec.ts 的 eof 用例手法)。
  await page.evaluate((sid) => {
    window.__YH_E2E__.sendShellOutput(sid, "", "eof");
  }, `e2e-session-${PANE_B}`);
  const okBtn = page.getByTestId("confirm-dialog-ok");
  await expect(okBtn).toBeVisible({ timeout: 5_000 });
  await okBtn.click();

  await expect(page.locator(".pane-leaf")).toHaveCount(1, { timeout: 5_000 });
  // pane 已关,它持有的授权必须随 pane 清掉 —— 角标不得残留指向死 pane。
  await expect(grantBadge(page)).toHaveCount(0);
});
