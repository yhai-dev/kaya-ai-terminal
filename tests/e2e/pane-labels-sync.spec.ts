// pane 项目标签同步 e2e(2026-09-24,分层上下文 v2,spec §3.3):
// seed 一个带 project 的 pane,boot 直推 pane_labels_sync;setPaneProject
// 变更与 agent 出现(agent_appeared)各触发一次 debounce 重推。
// 时序三反模式:debounce flush 一律 expect.poll 等,不写死墙钟上限。
import { test, expect } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { seedStore } from "./helpers/hotkey";

const PERSIST_VERSION = 52;

const SEED = {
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
  // version=52 不走 migrate,tab 必须是 v31+ 当前 shape(layout/panes),
  // 与 partialize 落盘 shape 一致(pane 存 id/title/createdAt/cwd/status/
  // project,sessionId/hasForeground 是 runtime 字段)。
  terminal: {
    tabs: [{
      id: "tab_seed_1",
      layout: { kind: "leaf", paneId: "pane_seed_1" },
      panes: {
        pane_seed_1: {
          id: "pane_seed_1", title: "shell", createdAt: 1,
          cwd: "~/.kaya", status: "alive", project: "文档站",
        },
      },
      activePaneId: "pane_seed_1",
      createdAt: 1,
    }],
    activeTabId: "tab_seed_1",
  },
  viewMode: "split",
  lastActivePane: "terminal",
  chatSessionId: "s_e2e",
  chatSessionStartedAt: 1,
  messages: [{ id: "m_seed", role: "user", content: "seed-msg", createdAt: 1 }],
};

type PaneLabelsCall = {
  cmd: string;
  args: { args?: { labels?: { tab_id: string; project: string }[] } };
};

async function paneLabelsCalls(
  page: import("@playwright/test").Page,
): Promise<PaneLabelsCall[]> {
  const log = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
  return log.filter((c) => c.cmd === "pane_labels_sync") as unknown as PaneLabelsCall[];
}

async function clearInvokeLog(page: import("@playwright/test").Page) {
  await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());
}

test.beforeEach(async ({ page }) => {
  await installTauriShim(page);
  await seedStore(page, SEED, PERSIST_VERSION);
});

test("boot 直推一帧:seed pane 的 project 进 pane_labels_sync payload", async ({ page }) => {
  await page.goto("/");
  // boot 推送可能先于 persist rehydration(空帧),tabs 落库后 debounce
  // 链会补推带标签的帧 —— poll 到「带 seed 标签的调用出现」为止。
  await expect
    .poll(async () => {
      const calls = await paneLabelsCalls(page);
      return calls.some((c) =>
        (c.args.args?.labels ?? []).some(
          (l) => l.tab_id === "pane_seed_1" && l.project === "文档站",
        ),
      );
    }, { timeout: 15_000 })
    .toBe(true);
});

test("setPaneProject 变更 1s debounce 后重推新标签", async ({ page }) => {
  await page.goto("/");
  await expect(page.locator(".terminal-body").first()).toBeVisible({
    timeout: 15_000,
  });
  await clearInvokeLog(page);
  await page.evaluate(() => {
    const w = window as unknown as Record<string, unknown>;
    const store = w.__zustandStore__ as {
      getState: () => { setPaneProject: (paneId: string, project?: string) => void };
    };
    store.getState().setPaneProject("pane_seed_1", "新标签");
  });
  await expect
    .poll(async () => {
      const calls = await paneLabelsCalls(page);
      return calls.some((c) =>
        (c.args.args?.labels ?? []).some(
          (l) => l.tab_id === "pane_seed_1" && l.project === "新标签",
        ),
      );
    }, { timeout: 15_000 })
    .toBe(true);
});

test("agent 出现(agent_appeared)重发回填注册表", async ({ page }) => {
  await page.goto("/");
  // 先等 boot 帧落定,再清 log 隔离本次触发。
  await expect
    .poll(async () => (await paneLabelsCalls(page)).length, { timeout: 15_000 })
    .toBeGreaterThan(0);
  await clearInvokeLog(page);
  await page.evaluate(() => {
    window.__YH_E2E__.emitInteractionEvent({
      kind: "agent_appeared",
      tab_id: "pane_seed_1",
      agent_id: "kimi-code",
      excerpt: "",
      options: [],
    });
  });
  await expect
    .poll(async () => {
      const calls = await paneLabelsCalls(page);
      return calls.some((c) =>
        (c.args.args?.labels ?? []).some(
          (l) => l.tab_id === "pane_seed_1" && l.project === "文档站",
        ),
      );
    }, { timeout: 15_000 })
    .toBe(true);
});
