// 普通状态本地更新;开启、完成和等待决策触发低频只读汇报。
import { test, expect, type Page } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { seedStore } from "./helpers/hotkey";
import { waitForBoot } from "./helpers/boot";

function seed(codingMode: boolean) {
  return {
    // 只读汇报也走 Codex，使用 shim 模型库中已有的兼容路由。
    activeModelId: "p_c0de0001:deepseek-v4-flash",
    modelLibrarySynced: true,
    llm: { provider: "openai-compatible", model: "deepseek-v4-flash", thinking: false, maxContextMessages: 50 },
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
    codingMode,
    shellAlive: true,
    viewMode: "split",
    lastActivePane: "chat",
    chatSessionId: "s_e2e",
    chatSessionStartedAt: 1,
    messages: [{ id: "m_seed", role: "user", content: "seed-msg", createdAt: 1 }],
  };
}

async function waitForInteractionPipeline(page: Page) {
  await waitForBoot(page, { timeout: 15_000 });
  await expect
    .poll(async () => {
      const log = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
      return log.some(
        (c) =>
          c.cmd === "plugin:event|listen" &&
          JSON.stringify(c.args).includes("tui:interaction"),
      );
    })
    .toBe(true);
  await expect.poll(() => page.evaluate(() => {
    const store = (window as unknown as { __zustandStore__: { getState: () => {
      terminal: { tabs: { panes: Record<string, { sessionId?: string; status: string }> }[] };
    } } }).__zustandStore__;
    const pane = store.getState().terminal.tabs.flatMap((tab) => Object.values(tab.panes)).find((item) => item.sessionId);
    return pane?.status === "alive";
  })).toBe(true);
}

async function emitInteraction(
  page: Page,
  kind: "idle" | "busy" | "agent_exited",
) {
  await page.evaluate((k) => {
    window.__YH_E2E__.emitInteractionEvent({
      kind: k,
      tab_id: "pane-1",
      agent_id: "kimi-code",
      excerpt: k === "busy" ? "正在运行测试" : "本轮已完成",
      options: [],
    });
  }, kind);
}

async function automaticModelCallCount(page: Page) {
  const log = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
  return log.filter((c) => c.cmd === "llm_chat" || c.cmd === "llm_decide").length;
}

async function enableChatCredential(page: Page) {
  await page.evaluate(() => {
    const store = (window as unknown as { __zustandStore__: {
      setState: (updater: (s: { llm: Record<string, unknown> }) => unknown) => void;
    } }).__zustandStore__;
    store.setState((s) => ({ llm: { ...s.llm, apiKey: "sk-test" } }));
    window.__YH_E2E__.clearInvokeLog();
  });
}

test("Codex busy 只更新状态，完成后读取输出跟进一次且不开放写工具", async ({ page }) => {
  await installTauriShim(page);
  await seedStore(page, seed(true), 64);
  await page.goto("/");
  await waitForInteractionPipeline(page);
  await enableChatCredential(page);

  const codexEvent = async (kind: "busy" | "idle") => page.evaluate((k) => {
    window.__YH_E2E__.emitInteractionEvent({ kind: k, tab_id: "pane-1", agent_id: "codex", excerpt: "PROBE_DONE: tests passed", options: [] });
  }, kind);
  await codexEvent("busy");
  const card = page.getByTestId("agents-sidebar-item-pane-1");
  await expect(card).toHaveClass(/agents-card--running/);
  await page.waitForTimeout(600);
  expect(await automaticModelCallCount(page)).toBe(0);
  await codexEvent("idle");
  await expect(card).toHaveClass(/agents-card--idle/);
  await expect.poll(() => automaticModelCallCount(page)).toBe(1);
  const calls = await page.evaluate(() => window.__YH_E2E__.getLlmChatCalls());
  const args = (calls[0].args as { args: { user_text: string; coding_mode: boolean; host_turn: boolean; must_reply: boolean } }).args;
  expect(args.user_text).toContain("pane-1");
  expect(args.user_text).toContain("codex");
  expect(args.user_text).toContain("terminal_read");
  expect(args).toMatchObject({ coding_mode: false, host_turn: true, must_reply: true });
  await expect(page.getByText("Agent 状态有更新，正在读取输出并跟进…")).toBeVisible();
  await page.evaluate(() => {
    window.__YH_E2E__.emitLlmEvent({ kind: "chat_finished", conversation_id: "c_live", finish_reason: "stop", ts: Date.now() });
  });
  await codexEvent("idle");
  await page.waitForTimeout(600);
  expect(await automaticModelCallCount(page)).toBe(1);
  const writes = await page.evaluate(() => window.__YH_E2E__.getInvokeLog().filter((c) => ["agent_command", "interaction_answer", "terminal_write"].includes(c.cmd)));
  expect(writes).toEqual([]);
});

test("非 Coding 切换到 Coding 后汇报全工作区的忙闲状态", async ({ page }) => {
  await installTauriShim(page);
  const initial = seed(false);
  const second = { ...initial.terminal.tabs[0], id: "tab-2", layout: { kind: "leaf", paneId: "pane-2" }, panes: { "pane-2": { ...initial.terminal.tabs[0].panes["pane-1"], id: "pane-2", title: "codex" } }, activePaneId: "pane-2" };
  await seedStore(page, { ...initial, terminal: { ...initial.terminal, tabs: [...initial.terminal.tabs, second] } }, 64);
  await page.goto("/");
  await waitForInteractionPipeline(page);
  await enableChatCredential(page);
  await page.evaluate(() => window.__YH_E2E__.setAgentStatusSnapshot([
    { tab_id: "pane-1", agent_id: "kimi-code", display_name: "Kimi Code", state: "running", excerpt: "running tests", options: [] },
    { tab_id: "pane-2", agent_id: "codex", display_name: "Codex", state: "idle", excerpt: "PROBE_DONE", options: [] },
  ]));
  await page.getByTestId("coding-mode-toggle").click();
  await expect.poll(() => automaticModelCallCount(page)).toBe(1);
  const calls = await page.evaluate(() => window.__YH_E2E__.getLlmChatCalls());
  const args = (calls[0].args as { args: { user_text: string; coding_mode: boolean } }).args;
  expect(args.user_text).toContain("pane-1");
  expect(args.user_text).toContain("pane-2");
  expect(args.user_text).toContain("running");
  expect(args.user_text).toContain("idle");
  expect(args.coding_mode).toBe(false);
  await expect(page.getByText("Coding 模式已开启，正在汇报工作区 Agent 状态…")).toBeVisible();
});

test("Chat 忙时保留完成事件，收尾后补报", async ({ page }) => {
  await installTauriShim(page);
  await seedStore(page, seed(true), 64);
  await page.goto("/");
  await waitForInteractionPipeline(page);
  await enableChatCredential(page);
  await page.evaluate(() => window.__YH_E2E__.setLlmStreaming(true));
  await emitInteraction(page, "idle");
  await page.waitForTimeout(600);
  expect(await automaticModelCallCount(page)).toBe(0);
  await page.evaluate(() => window.__YH_E2E__.setLlmStreaming(false));
  await expect.poll(() => automaticModelCallCount(page)).toBe(1);
});

test("coding 模式关闭时 busy/idle 同样不起模型回合", async ({ page }) => {
  await installTauriShim(page);
  await seedStore(page, seed(false), 64);
  await page.goto("/");
  await waitForInteractionPipeline(page);
  await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());

  await emitInteraction(page, "busy");
  await emitInteraction(page, "idle");
  await page.waitForTimeout(300);
  expect(await automaticModelCallCount(page)).toBe(0);
});

test("agent_exited 解除绑定但不自动汇报", async ({ page }) => {
  await installTauriShim(page);
  await seedStore(page, seed(true), 64);
  await page.goto("/");
  await waitForInteractionPipeline(page);
  await page.evaluate(() => {
    const w = window as unknown as {
      __zustandStore__: {
        getState: () => { setAgentTarget: (target: unknown) => void };
      };
    };
    w.__zustandStore__.getState().setAgentTarget({
      tabId: "pane-1",
      agentId: "kimi-code",
      displayName: "Kimi Code",
      label: "Kimi Code #1",
    });
    window.__YH_E2E__.clearInvokeLog();
  });

  await emitInteraction(page, "agent_exited");
  await expect
    .poll(() =>
      page.evaluate(() => {
        const w = window as unknown as {
          __zustandStore__: { getState: () => { agentTarget: unknown } };
        };
        return w.__zustandStore__.getState().agentTarget;
      }),
    )
    .toBeNull();
  await page.waitForTimeout(300);
  expect(await automaticModelCallCount(page)).toBe(0);
});
