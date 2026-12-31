import { test, expect, type Page } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { seedStore } from "./helpers/hotkey";
import { waitForBoot } from "./helpers/boot";
import { waitForForegroundTerminalReady } from "./helpers/foregroundAgent";

const SNAPSHOT = [
  {
    tab_id: "pane-a",
    agent_id: "kimi-code",
    display_name: "Kimi Code",
    state: "waiting",
    excerpt: "请选择下一步：A、B 或 C",
    options: [
      { key: "a", label: "执行 A" },
      { key: "b", label: "执行 B" },
      { key: "c", label: "执行 C" },
    ],
  },
  {
    tab_id: "pane-b",
    agent_id: "claude-code",
    display_name: "Claude Code",
    state: "running",
    excerpt: "正在实现",
    options: [],
  },
];

const PNG_1PX_B64 =
  "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";

async function pasteOneImage(page: Page) {
  await page.getByTestId("composer-input").waitFor({ state: "attached" });
  await page.evaluate((b64) => {
    const bytes = Uint8Array.from(atob(b64), (c) => c.charCodeAt(0));
    const dt = new DataTransfer();
    dt.items.add(new File([bytes], "pasted.png", { type: "image/png" }));
    const ev = new ClipboardEvent("paste", {
      clipboardData: dt,
      bubbles: true,
      cancelable: true,
    });
    document.querySelector('[data-testid="composer-input"]')!.dispatchEvent(ev);
  }, PNG_1PX_B64);
}

function seed() {
  const tab = (id: string, paneId: string, title: string) => ({
    id,
    layout: { kind: "leaf", paneId },
    panes: {
      [paneId]: {
        id: paneId,
        title,
        createdAt: 1,
        cwd: "~/.kaya",
        status: "alive",
      },
    },
    activePaneId: paneId,
    createdAt: 1,
  });
  return {
    // 只读汇报也走 Codex，使用 shim 模型库中已有的兼容路由。
    activeModelId: "p_c0de0001:deepseek-v4-flash",
    modelLibrarySynced: true,
    llm: { provider: "openai-compatible", model: "deepseek-v4-flash", thinking: false, maxContextMessages: 50 },
    shell: { shell: "/bin/zsh", cwd: "~/.kaya" },
    terminal: {
      tabs: [tab("tab-a", "pane-a", "kimi"), tab("tab-b", "pane-b", "claude")],
      activeTabId: "tab-a",
    },
    codingMode: true,
    shellAlive: true,
    viewMode: "chat-focused",
    lastActivePane: "chat",
    agentsSidebarOpen: true,
    chatSessionId: "s_e2e_workspace",
    chatSessionStartedAt: 1,
    messages: [{ id: "m_seed", role: "user", content: "seed-msg", createdAt: 1 }],
  };
}

async function bootWorkspace(page: Page) {
  await installTauriShim(page);
  await page.addInitScript((entries) => {
    window.__YH_E2E__.setAgentStatusSnapshot(entries);
  }, SNAPSHOT);
  await seedStore(page, seed(), 64);
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });
  await expect(page.getByTestId("agent-workspace")).toBeVisible();
  if ((page.viewportSize()?.width ?? 0) <= 960) {
    await page.getByTestId("agents-sidebar-rail").click();
  }
  await expect(page.getByTestId("agents-sidebar-item-pane-a")).toBeVisible();
  await expect(page.getByTestId("agents-sidebar-item-pane-b")).toBeVisible();
  await expect(page.getByTestId("composer-input")).toBeVisible();
  await expect(page.getByTestId("pending-decisions-toggle")).toBeVisible();
  await expect(page.locator(".terminal-body")).toHaveCount(2);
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
}

async function modelCalls(page: Page) {
  const log = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
  return log.filter((c) => c.cmd === "llm_chat" || c.cmd === "llm_decide");
}

test("Terminal Tab 与 Agent 卡片按同一观察水位更新，旧 PTY 不承接等待状态", async ({ page }) => {
  const frame = (revision: string, activity: "running" | "waiting_input", session: string, generation = "100:1") => ({
    epoch: "observation-e2e", revision, gap: revision === "4",
    value: { initialized: true, instances: [{
      pane_id: "pane-a", agent_id: "kimi-code", generation, session_id: session,
      projection: {
        identity: { pane_id: "pane-a", agent_id: "kimi-code", generation },
        activity: { effective_value: activity, conflict: false, health: "fresh" },
        pending: { permission: { state: "unknown" }, input: { state: "unknown" }, conflict: false },
        turn: "unknown",
      },
    }] },
  });
  await installTauriShim(page);
  await page.addInitScript(({ entries, initial }) => {
    window.__YH_E2E__.setAgentStatusSnapshot(entries);
    window.__YH_E2E__.setInvokeResult("agents_observation_feed_snapshot", initial);
  }, { entries: SNAPSHOT, initial: frame("1", "running", "e2e-session") });
  await seedStore(page, { ...seed(), viewMode: "split" }, 64);
  await page.goto("/");
  await waitForBoot(page);
  const tab = page.locator('[role="tab"][data-tab-id="tab-a"]');
  const pill = page.getByTestId("agent-main-state-pane-a");
  await expect(tab).toHaveAttribute("data-observation-state", "running");
  await expect(pill).toHaveAttribute("data-observation-state", "running");

  const publish = (snapshot: ReturnType<typeof frame>) => page.evaluate((next) => {
    window.__YH_E2E__.setInvokeResult("agents_observation_feed_snapshot", next);
    window.__YH_E2E__.emitObservationCursor({ epoch: next.epoch, revision: next.revision, gap: next.gap });
  }, snapshot);
  await publish(frame("2", "waiting_input", "e2e-session"));
  await expect(tab).toHaveAttribute("data-observation-state", "waiting_input");
  await expect(pill).toHaveAttribute("data-observation-state", "waiting_input");
  await expect(tab.getByTestId("tab-waiting-badge")).toBeVisible();

  // 名单先观察到退出时，旧帧不得继续显示该实例的等待状态。
  await page.evaluate(() => {
    window.__YH_E2E__.emitObservationCursor({ epoch: "observation-e2e", revision: "2", gap: false, invalidated_panes: ["pane-a"] });
    window.__YH_E2E__.emitInteractionEvent({
      kind: "agent_exited", tab_id: "pane-a", agent_id: "kimi-code", excerpt: "", options: [],
    });
  });
  await expect(tab).not.toHaveAttribute("data-observation-state");
  await expect(tab.getByTestId("tab-waiting-badge")).toHaveCount(0);

  // 同品牌重启后，在该 pane 的新观察到达前不能复用旧实例的等待。
  await page.evaluate(() => window.__YH_E2E__.emitInteractionEvent({
    kind: "agent_appeared", tab_id: "pane-a", agent_id: "kimi-code", excerpt: "", options: [],
  }));
  await expect(tab).toHaveAttribute("data-observation-state", "unknown");
  await expect(pill).toHaveAttribute("data-observation-state", "unknown");
  await publish(frame("3", "running", "e2e-session", "200:2"));
  await expect(tab).toHaveAttribute("data-observation-state", "running");
  await expect(pill).toHaveAttribute("data-observation-state", "running");

  // 新实例出现时，旧帧也不得挂到不同 Agent 上。
  await page.evaluate(() => window.__YH_E2E__.emitInteractionEvent({
    kind: "agent_appeared", tab_id: "pane-a", agent_id: "codex", excerpt: "", options: [],
  }));
  await expect(tab).toHaveAttribute("data-observation-state", "unknown");
  await expect(pill).toHaveAttribute("data-observation-state", "unknown");
  await expect(tab.getByTestId("tab-waiting-badge")).toHaveCount(0);

  await publish(frame("4", "waiting_input", "other-session"));
  await expect(tab).toHaveAttribute("data-observation-state", "unknown");
  await expect(pill).toHaveAttribute("data-observation-state", "unknown");
  await expect(tab.getByTestId("tab-waiting-badge")).toHaveCount(0);
});

test("多 Agent 高频状态合并为一次只读汇报；waiting 操作与直接指令都有明确目标", async ({
  page,
}) => {
  await bootWorkspace(page);
  await page.getByRole("button", { name: "分屏", exact: true }).click();
  await waitForForegroundTerminalReady(page);
  await expect.poll(() => page.evaluate(() => {
    const panes = window.__zustandStore__.getState().terminal.tabs.flatMap((tab) => Object.values(tab.panes));
    return ["pane-a", "pane-b"].every((id) =>
      panes.some((pane) => pane.id === id && pane.status === "alive" && !!pane.sessionId));
  })).toBe(true);
  await page.getByRole("button", { name: "聊天", exact: true }).click();
  await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());

  await page.evaluate(() => {
    for (let i = 0; i < 12; i += 1) {
      window.__YH_E2E__.emitInteractionEvent({
        kind: "status_update",
        tab_id: "pane-b",
        agent_id: "claude-code",
        excerpt: "",
        options: [],
        status: { model: "K3", context_pct: i + 1 },
      });
      window.__YH_E2E__.emitInteractionEvent({
        kind: i % 2 === 0 ? "busy" : "idle",
        tab_id: "pane-b",
        agent_id: "claude-code",
        excerpt: `状态批次 ${i}`,
        options: [],
      });
    }
  });

  await page.getByTestId("pending-decisions-toggle").click();
  const waiting = page.getByTestId("pending-waiting-pane-a");
  await expect(waiting).toBeVisible();
  await expect(waiting).toContainText("请选择下一步：A、B 或 C");
  await expect(page.getByTestId("agents-sidebar-item-pane-b")).toContainText("状态批次 11");
  // busy/status_update 只更新事实；最后的 idle 合并为一次低频只读汇报。
  await expect.poll(() => modelCalls(page)).toHaveLength(1);
  const [report] = await modelCalls(page);
  expect(report).toMatchObject({
    cmd: "llm_chat",
    args: { args: {
      coding_mode: false,
      host_turn: true,
      must_reply: true,
      read_only_report: true,
      interaction_notice: { kind: "idle", tab_id: "pane-b" },
    } },
  });
  const reportArgs = (report.args as { args: { user_text: string; conversation_id: string } }).args;
  expect(reportArgs.user_text).toContain("状态批次 11");
  await page.evaluate((conversationId) => {
    window.__YH_E2E__.emitLlmEvent({
      kind: "chat_finished", conversation_id: conversationId, finish_reason: "stop", ts: Date.now(),
    });
  }, reportArgs.conversation_id);
  await expect(page.getByRole("button", { name: "发送", exact: true })).toBeVisible();

  await waiting.locator('[data-decision-key="a"]').click();
  await expect
    .poll(async () => {
      const log = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
      return log.filter((c) => c.cmd === "interaction_answer").map((c) => c.args);
    })
    .toEqual([{ tabId: "pane-a", key: "a" }]);

  await page.evaluate(() => {
    window.__YH_E2E__.emitInteractionEvent({
      kind: "resolved",
      tab_id: "pane-a",
      agent_id: "kimi-code",
      excerpt: "已选择 A",
      options: [],
    });
  });
  await expect(waiting).toHaveCount(0);
  await page.keyboard.press("Escape");

  await page.getByTestId("agents-sidebar-item-pane-a").locator(".agents-card-name").click();
  const composer = page.getByTestId("composer-input");
  await composer.fill("/workspace-direct");
  expect(await modelCalls(page)).toHaveLength(1);
  await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());
  await composer.press("Enter");
  await expect
    .poll(async () => {
      const log = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
      return log.find((c) => c.cmd === "agent_command")?.args ?? null;
    })
    .toEqual({ tabId: "pane-a", text: "/workspace-direct", agentId: "kimi-code" });
  expect(await modelCalls(page)).toEqual([]);
});

test("Chat 在途时完成汇报延后；手动停止取消待发汇报并恢复输入", async ({ page }) => {
  await bootWorkspace(page);
  const composer = page.getByTestId("composer-input");
  await expect(composer).toBeEditable();
  await composer.fill("手动总结当前态势");

  await page.evaluate(() => {
    const w = window as unknown as {
      __zustandStore__: {
        setState: (
          updater: (state: {
            llm: Record<string, unknown>;
          }) => { llm: Record<string, unknown>; shellAlive: boolean },
        ) => void;
      };
    };
    w.__zustandStore__.setState((state) => ({
      llm: { ...state.llm, apiKey: "sk-test" },
      shellAlive: true,
    }));
    window.__YH_E2E__.clearInvokeLog();
  });
  await composer.press("Enter");
  await expect(page.getByRole("button", { name: "停止" })).toBeVisible();
  expect(await modelCalls(page)).toHaveLength(1);

  await page.evaluate(() => {
    window.__YH_E2E__.emitInteractionEvent({
      kind: "idle",
      tab_id: "pane-b",
      agent_id: "claude-code",
      excerpt: "又完成了一轮",
      options: [],
    });
  });
  await page.waitForTimeout(300);
  expect(await modelCalls(page)).toHaveLength(1);

  await page.getByRole("button", { name: "停止" }).click();
  await expect(page.getByRole("button", { name: "发送" })).toBeVisible();
  await expect(composer).toBeEditable();
  await page.waitForTimeout(600);
  expect(await modelCalls(page)).toHaveLength(1);
  await composer.fill("停止后仍可输入");
  await expect(composer).toHaveValue("停止后仍可输入");
});

test("chat-focused / terminal-focused / split 往返不销毁终端", async ({ page }) => {
  await bootWorkspace(page);
  await page.evaluate(() => {
    (window as unknown as Record<string, unknown>).__workspaceTerminalNode =
      document.querySelector(".pane-terminal");
  });

  await page.getByTestId("chat-rail").click();
  await expect(page.locator(".pane-terminal")).toBeVisible();
  await page.getByTestId("chat-rail").click();
  await expect(page.getByTestId("composer-input")).toBeVisible();
  await page.getByTestId("composer-input").focus();
  // 2026-11-16:头部重复聚焦按钮已移除 → 顶栏三态「聊天」。
  await page.locator(".workspace-views button").nth(1).click();
  await expect(page.getByTestId("agent-workspace")).toBeVisible();

  const sameNode = await page.evaluate(() => {
    const w = window as unknown as Record<string, unknown>;
    return w.__workspaceTerminalNode === document.querySelector(".pane-terminal");
  });
  expect(sameNode).toBe(true);
  await expect(page.locator(".terminal-body")).toHaveCount(2);
});

// 2026-10-30 review C1:切 viewMode / 关 Coding 模式不得丢 Composer 草稿。
// 回归成因:App.tsx 曾按「不同元素类型」条件渲染(AgentWorkspace vs Chat),
// React 换类型即卸载重建 Chat 子树 —— Composer 的草稿与待发图片都是组件
// 本地 state,重建即清零(用户正在打的字静默消失)。
test("切 viewMode 与关 Coding 模式都不丢 Composer 草稿", async ({ page }) => {
  await bootWorkspace(page);
  const composer = page.getByTestId("composer-input");
  await composer.fill("未发送的草稿");

  // split → chat-focused(顶栏三态直达;2026-11-16 头部重复聚焦按钮已移除)
  await page.locator(".workspace-views button").nth(1).click();
  await expect(composer).toHaveValue("未发送的草稿");

  // chat-focused → split
  await page.locator(".workspace-views button").nth(0).click();
  await expect(composer).toHaveValue("未发送的草稿");

  // Coding 模式关 → 开(断言确实切换了,避免空过)
  const codingToggle = page.getByTestId("coding-mode-toggle");
  await codingToggle.click();
  await expect(codingToggle).toHaveAttribute("aria-pressed", "false");
  await expect(composer).toHaveValue("未发送的草稿");
  await codingToggle.click();
  await expect(codingToggle).toHaveAttribute("aria-pressed", "true");
  await expect(composer).toHaveValue("未发送的草稿");
});

test("terminal-focused 往返保留 Composer 草稿与待发图片", async ({ page }) => {
  await bootWorkspace(page);
  const composer = page.getByTestId("composer-input");
  await composer.fill("切换到终端前未发送");
  await pasteOneImage(page);
  await expect(page.getByTestId("composer-image-chip")).toHaveCount(1);

  await page.getByTestId("chat-rail").click();
  await expect(composer).toHaveValue("切换到终端前未发送");
  await expect(page.getByTestId("composer-image-chip")).toHaveCount(1);

  await page.getByTestId("chat-rail").click();
  await expect(composer).toBeVisible();
  await expect(composer).toHaveValue("切换到终端前未发送");
  await expect(page.getByTestId("composer-image-chip")).toHaveCount(1);
});

test("窄窗口:待处理抽屉不压缩工作区,关闭后保留 Composer 草稿", async ({ page }) => {
  await page.setViewportSize({ width: 600, height: 500 });
  await bootWorkspace(page);

  const measure = () =>
    page.evaluate(() => {
      const w = (sel: string) => {
        const el = document.querySelector(sel) as HTMLElement | null;
        return el ? el.getBoundingClientRect().width : 0;
      };
      return {
        workspace: w(".agent-workspace"),
        main: w(".agent-workspace-main"),
        composer: w(".composer"),
      };
    });

  await page.getByTestId("agents-sidebar-collapse").click();
  const focused = await measure();
  expect(focused.main).toBeGreaterThan(focused.workspace - 2);
  await expect(page.locator(".composer textarea")).toBeVisible();
  await page.locator(".composer textarea").fill("narrow workspace draft");
  await expect(page.locator(".composer textarea")).toHaveValue("narrow workspace draft");
  // Chat 列没被挤没(Composer 仍占住 Chat 列的大头)。
  expect(focused.composer).toBeGreaterThan(focused.main * 0.8);

  await page.getByTestId("pending-decisions-toggle").click();
  await expect(page.getByTestId("pending-decisions-drawer")).toBeVisible();
  expect(await measure()).toEqual(focused);
  await page.keyboard.press("Escape");
  await expect(page.getByTestId("pending-decisions-drawer")).toHaveCount(0);
  await expect(page.locator(".composer textarea")).toHaveValue("narrow workspace draft");
  expect(await measure()).toEqual(focused);
});
