// E11 regression (2026-09-18): D1 静默 bail 自愈。
//
// 黑盒缺陷:「+」/ ⌘T 新建 tab 标题停在 "shell"、终端区域永久空白、无
// 提示符,切走再切回也不恢复。根因:Terminal.tsx D1 的「条件未就绪」
// bail 裸 return,pane 永久卡 pending;trigger effect 的依赖
// ([pane.status, isThisTabActive])覆盖不了「tab 保持 active 但容器
// 可见性翻转」(viewMode chat-focused → split)的场景。
//
// 修复:可见 pane 的瞬态 bail 走有界退避重试(耗尽翻 dead + app_log);
// 隐藏 pane 的 defer 不占预算,靠激活 trigger / ResizeObserver 补踢自愈。
// 本 spec 锁端到端路径(真实 Chromium 布局 + 真实 ResizeObserver ——
// jsdom 侧由 Terminal.boot-path.test.tsx 的 E11 describe 覆盖):
//   1. chat-focused boot:隐藏期间保持 pending(defer,不翻 dead),
//      退出聚焦模式(容器变可见)后 RO 补踢 → 自愈 alive。
//      关键:必须等过 prewarm 的 4s 代理尺寸窗口(否则 prewarm 会用
//      代理尺寸把 D1 跑掉,遮掉 RO 补踢路径)。
//   2. 「+」按钮:PTY 真的被创建(create_shell_session IPC + pane alive)
//      —— tabs.spec.ts 只断言 tab 条数,不断言 PTY 落地。
//   3. ⌘T(终端聚焦时):同上,覆盖 App.tsx 热键路径。

import { test, expect, type Page } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { appChord, seedStore } from "./helpers/hotkey";

const TAB_SHAPE = (id: string, title: string, createdAt: number) => ({
  id,
  title,
  createdAt,
  sessionId: "",
  cwd: "~/.kaya",
  hasForeground: false,
  status: "alive" as const,
});

const DEFAULT_SEED = {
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
    tabs: [TAB_SHAPE("tab_seed_1", "shell", 1)],
    activeTabId: "tab_seed_1",
  },
  viewMode: "split",
  lastActivePane: "terminal",
};

async function gotoAndBoot(page: Page) {
  await page.goto("/");
  await page.locator(".composer textarea").waitFor({ timeout: 15_000 });
}

// 包装 __TAURI_INTERNALS__.invoke,统计 create_shell_session 调用数。
async function instrumentCreateSession(page: Page) {
  await page.evaluate(() => {
    const w = window as unknown as {
      __e11?: { creates: number };
      __TAURI_INTERNALS__: {
        invoke: (cmd: string, args: unknown, opts?: unknown) => Promise<unknown>;
      };
    };
    w.__e11 = { creates: 0 };
    const orig = w.__TAURI_INTERNALS__.invoke.bind(w.__TAURI_INTERNALS__);
    w.__TAURI_INTERNALS__.invoke = async (cmd, args, opts) => {
      if (cmd === "create_shell_session") w.__e11!.creates++;
      return orig(cmd, args, opts);
    };
  });
}

async function readPaneStates(page: Page) {
  return page.evaluate(() => {
    const w = window as unknown as {
      __e11?: { creates: number };
      __zustandStore__: {
        getState: () => {
          terminal: {
            activeTabId: string;
            tabs: Array<{
              id: string;
              panes: Record<string, { status: string; sessionId: string }>;
            }>;
          };
        };
      };
    };
    const st = w.__zustandStore__.getState();
    return {
      creates: w.__e11?.creates ?? -1,
      tabs: st.terminal.tabs.map((t) => ({
        active: st.terminal.activeTabId === t.id,
        panes: Object.values(t.panes).map((p) => ({
          status: p.status,
          sessionId: p.sessionId,
        })),
      })),
    };
  });
}

test("chat-focused boot: pending tab defers while hidden, self-heals via RO kick on un-hide (E11)", async ({
  page,
}) => {
  // chat-focused + pending tab(post-migration boot 形态),terminal pane
  // 从 boot 起就 hidden,任何 fit 记录都不存在(无代理尺寸 → D1 defer)。
  await installTauriShim(page);
  await seedStore(page, {
    ...DEFAULT_SEED,
    viewMode: "chat-focused",
    terminal: {
      tabs: [
        { ...TAB_SHAPE("tab_seed_1", "shell", 1), status: "pending" as const },
      ],
      activeTabId: "tab_seed_1",
    },
  });
  await gotoAndBoot(page);

  // 隐藏期间:pane 保持 pending(defer 语义,不翻 dead)。
  await expect
    .poll(
      async () => (await readPaneStates(page)).tabs[0]?.panes[0]?.status,
      { timeout: 5_000 },
    )
    .toBe("pending");

  // 等过 prewarm 的 4s 代理尺寸等待窗口(prewarmPendingTabs 的
  // proxyWaitMs;窗口内 un-hide 会被 prewarm 的代理尺寸路径恢复,
  // 遮掉本测试要锁的 RO 补踢路径)。prewarm 放弃后,唯一恢复路径就是
  // RO 补踢 / 激活 trigger。
  // v2.3.3 review R1:prewarm 放弃无可观测信号(无 store 标志、无
  // invoke 日志 —— 它在等到代理尺寸前静默 return),只能墙钟等过。
  // 9000ms 与 proxyWaitMs=4000 显式耦合(2.25×):4x CPU throttle 下
  // app 侧 4s 定时器可能晚于墙钟才 fire,6000ms 余量曾可能让 un-hide
  // 走代理尺寸路径而非本用例锁的 RO 补踢路径(绿但没测到目标路径)。
  await page.waitForTimeout(9000);
  expect((await readPaneStates(page)).tabs[0]?.panes[0]?.status).toBe(
    "pending",
  );

  // 退出聚焦模式:容器从 display:none 变可见 → ResizeObserver 触发 →
  // doCreate 补踢 → D1 在可见容器上跑通。pre-fix:永久卡 pending。
  await page.evaluate(() => {
    (
      window as unknown as {
        __zustandStore__: {
          getState: () => { setViewMode: (m: string) => void };
        };
      }
    ).__zustandStore__.getState().setViewMode("split");
  });
  await expect
    .poll(
      async () => (await readPaneStates(page)).tabs[0]?.panes[0]?.status,
      // v2.3.3 review R2:与下方两个用例对齐到 20s —— 慢 runner 上
      // E11 D1 有界退避预算(~9.25s)贴 10s 上限,高负载余量不足。
      { timeout: 20_000 },
    )
    .toBe("alive");
  await expect(
    page.locator(".pane-terminal [data-testid='terminal-panel']").first(),
  ).toBeVisible();
});

test("+ button: creates the PTY (create_shell_session invoked, pane alive)", async ({
  page,
}) => {
  await installTauriShim(page);
  await seedStore(page, DEFAULT_SEED);
  await gotoAndBoot(page);
  await instrumentCreateSession(page);

  await page.getByTestId("tab-strip-new").click();

  // 一轮 poll 等到完整终态(AGENTS.md「异步未落定即读」):creates 计数在
  // IPC 入口递增,早于 promise resolve → setPaneSessionId 落店 —— 只数到
  // creates>0 就读 pane 状态,高负载下会抢到「已调用、未落地」的中间态。
  // 20s 上限覆盖 E11 的 D1 有界退避预算(~9.25s)+ 高负载余量。
  await expect
    .poll(
      async () => {
        const s = await readPaneStates(page);
        const newTab = s.tabs.find((t) => t.active);
        return (
          s.creates > 0 &&
          !!newTab &&
          newTab.panes[0]?.status === "alive" &&
          newTab.panes[0]?.sessionId !== ""
        );
      },
      { timeout: 20_000 },
    )
    .toBe(true);
  const state = await readPaneStates(page);
  const newTab = state.tabs.find((t) => t.active);
  expect(newTab?.panes[0]?.status).toBe("alive");
  expect(newTab?.panes[0]?.sessionId).not.toBe("");
});

test("⌘T with terminal focused: creates the PTY (E11 hotkey path)", async ({
  page,
}) => {
  await installTauriShim(page);
  await seedStore(page, DEFAULT_SEED);
  await gotoAndBoot(page);
  await instrumentCreateSession(page);

  // 聚焦终端 overlay(E11 报告的热键触发场景),再按 ⌘T。
  await page.locator("textarea.terminal-overlay").first().click();
  await page.keyboard.press(appChord("KeyT"));

  // 与「+ 按钮」用例同款落定轮询(creates 计数早于 sessionId 落店)。
  await expect
    .poll(
      async () => {
        const s = await readPaneStates(page);
        const newTab = s.tabs.find((t) => t.active);
        return (
          s.creates > 0 &&
          !!newTab &&
          newTab.panes[0]?.status === "alive" &&
          newTab.panes[0]?.sessionId !== ""
        );
      },
      { timeout: 20_000 },
    )
    .toBe(true);
  const state = await readPaneStates(page);
  const newTab = state.tabs.find((t) => t.active);
  expect(newTab?.panes[0]?.status).toBe("alive");
});
