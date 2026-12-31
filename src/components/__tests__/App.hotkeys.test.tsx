// App.tsx hotkey dispatcher — v22 tab hotkeys (round-77 TDD coverage).
//
// Inventory of the window-level keydown handler in App.tsx (see the
// "v22: hotkey handler" comment block at the bottom of App.tsx):
//
//   ⌘T         → new tab (inherits active tab's cwd)
//   ⌘D / ⌘⇧D   → split active pane (v31 / Task 5, iTerm2 语义)
//   ⌘W         → close active pane (v31 / Task 6; 最后一格 = 关整 tab)
//   ⌘1-⌘9      → select tab at index i-1
//   ⌘⇧[ / ⌘⇧] → cycle prev/next with wrap
//   -- early-returns --
//   * Target is INPUT/TEXTAREA/contentEditable → skip (only for fall-through)
//   * No metaKey → skip (round-118: Ctrl+letter combinations deliberately
//     pass through to the PTY — iTerm2/WezTerm/Alacritty/VSCode all do
//     the same; readline/vim/bash/fzf need Ctrl+W / Ctrl+T / Ctrl+1-9
//     / Ctrl+A/E/K/U. The PTY encoder at src/lib/terminalKeys.ts maps
//     Ctrl+letter → 0x01-0x1a; the Ctrl-vs-app-hotkey decision lives at
//     App.tsx:384, not in the encoder.)
//   * Modifier key without a mapping → no-op (no preventDefault)
//
// Each hotkey gets one test here.  These do not duplicate the existing
// App.layout.test.tsx tests — that file only asserts ⌘2 (layout) and
// the input-guard skip; this file exercises the v22 tab hotkeys, the
// shift+arrow wrap, and the structural "no-op fall-through" branches.
//
// We render the real <App /> with all Tauri / LLM shims so the test
// exercises the same composition the user sees.

import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { useLayoutEffect } from "react";
import { render, screen, fireEvent, cleanup, act, waitFor } from "@testing-library/react";
import { useStore, FONT_SIZE_DEFAULT, getActivePane } from "../../lib/store";
import type { TerminalPane, TerminalTab } from "../../lib/store";
import {
  __resetConfirmDialogForTests,
  getCurrentConfirm,
  resolveConfirm,
} from "../../lib/confirmDialog";
import {
  __resetAppCloseConfirmedForTests,
  __resetKeyboardClosePendingForTests,
} from "../../lib/tauri";
import { __resetReloadBlockerForTests } from "../../lib/reloadBlocker";

// Heavyweight modules stubbed — same pattern as App.layout.test.tsx.
vi.mock("../../lib/tauri", async () => {
  const actual = await vi.importActual<typeof import("../../lib/tauri")>(
    "../../lib/tauri",
  );
  return {
    ...actual,
    createShellSession: vi.fn().mockResolvedValue({ session_id: "fake-session" }),
    onShellOutput: vi.fn().mockResolvedValue(() => {}),
    onShellDebug: vi.fn().mockResolvedValue(() => {}),
    writeToShell: vi.fn().mockResolvedValue(undefined),
    resizeShell: vi.fn().mockResolvedValue(undefined),
    closeShellSession: vi.fn().mockResolvedValue(undefined),
    probeEnv: vi.fn().mockResolvedValue({}),
    validateDir: vi.fn().mockResolvedValue({ ok: true }),
    getHomeDir: vi.fn().mockResolvedValue("/Users/fake"),
    installWindowCloseIntercept: vi.fn().mockResolvedValue(() => {}),
  };
});

vi.mock("../../lib/reconnect", () => ({
  reconnectShell: vi.fn().mockResolvedValue({ ok: true }),
}));

vi.mock("../../lib/llmEventListener", () => ({
  registerLlmEventListener: vi.fn().mockResolvedValue(() => {}),
}));

vi.mock("../../lib/llmClient", () => ({
  llmLastPersistError: vi.fn().mockResolvedValue(null),
}));

vi.mock("../../lib/appInfo", () => ({
  getAppInfo: vi.fn().mockResolvedValue(null),
}));

vi.mock("../../lib/audit", () => ({
  recordEvent: vi.fn(),
}));

vi.mock("../../lib/cwdUtil", () => ({
  expandCwd: vi.fn().mockResolvedValue("/fake/cwd"),
  escapeForDoubleQuotedShell: vi.fn().mockReturnValue(""),
  resolveHome: vi.fn().mockResolvedValue(undefined),
}));

vi.mock("../../lib/llm", () => ({
  runAgent: vi.fn(async () => {}),
  stopAgent: vi.fn(async () => {}),
  buildJudgeModel: vi.fn(),
  judgeProviderOptions: vi.fn(),
  isLocalBaseUrl: () => false,
  // Task 3(2026-08-22):App.tsx boot 调用;mock 成 no-op 即可。
  startTaskSnapshotSync: vi.fn(),
  // Task 6(2026-09-24):App.tsx boot 调用;mock 成 no-op 即可。
  startPaneLabelsSync: vi.fn(),
}));

vi.mock("../Chat", () => ({ Chat: () => <div data-testid="chat-stub" /> }));
vi.mock("../TerminalPanelMulti", () => ({
  TerminalPanelMulti: () => <div data-testid="terminal-stub" />,
}));
const { settingsLeafMock } = vi.hoisted(() => ({ settingsLeafMock: vi.fn((_props?: unknown): unknown => null) }));
// Settings 在本文件恒为 mock(避免拉真实设置树);叶实现可替换,Task 3
// 的抽屉交错用例借它把探针挂进 App 的提交周期(App 内部自建 navigation
// controller,测试无法从外部注入子组件,Settings 挂载边界是唯一可控的
// 真实挂载点)。
vi.mock("../Settings", () => ({ Settings: (props: unknown) => settingsLeafMock(props) }));
// Round-91: CwdBar mock 删除(组件已删除)

vi.mock("../StatusPill", () => ({ StatusPill: () => <div data-testid="status-pill-stub" /> }));
vi.mock("../NewSessionButton", () => ({
  NewSessionButton: () => <button data-testid="new-session-stub">+</button>,
}));
vi.mock("../Toast", () => ({ ToastContainer: () => null }));
vi.mock("../LocaleProvider", () => ({
  LocaleProvider: ({ children }: { children: React.ReactNode }) => <>{children}</>,
}));

// F4(2026-09-02 review):boot 会跑到 initSchedules —— mock 掉真实调度器
// (60s tick / focus 监听 / 立即 due-check);生命周期由 schedules.test.ts
// 的 fake-timers 用例覆盖。
vi.mock("../../lib/schedules", () => ({
  initSchedules: vi.fn(() => () => {}),
}));

import App from "../../App";
import { closeShellSession, createShellSession } from "../../lib/tauri";
import { stopAgent } from "../../lib/llm";
import { stubHostPlatformEach } from "../../test/stubHostPlatform";

// 本文件主体用例断言 macOS 热键语义(⌘T/⌘W/⌘1-9/⌘⇧[ 等);Phase 3a 起
// 判定走 src/lib/platform.ts(现查 process.platform),CI test-ts 跑在
// ubuntu,不 stub 会整片落空。文件级 stub 成 darwin;底部「Windows 形态
// (Phase 3a)」describe 有自己的 win32 stub,内层 beforeEach 后注册后跑,
// 天然覆盖这里。
stubHostPlatformEach("darwin");

const mockedCreateShellSession = vi.mocked(createShellSession);
const mockedCloseShellSession = vi.mocked(closeShellSession);

async function flushBoot() {
  await act(async () => {});
}

/**
 * Round-91: ⌘W 行为分两路,基于焦点位置。
 *   - 焦点在 .terminal-overlay (shell) → 关 active tab
 *   - 焦点不在 shell → 关闭整个 app
 * 这里建一个虚拟 terminal overlay 并 focus 它,模拟"用户在 shell
 * 区域"的真实场景。tests that exercise tab-close behavior must
 * call this before firing ⌘W. data-testid marker 让 beforeEach
 * 能跨测试清理。
 */
function focusTerminalOverlay() {
  document
    .querySelectorAll('[data-testid="fake-terminal-overlay"]')
    .forEach((el) => el.remove());
  const fakeOverlay = document.createElement("textarea");
  fakeOverlay.className = "terminal-overlay";
  fakeOverlay.setAttribute("data-testid", "fake-terminal-overlay");
  document.body.appendChild(fakeOverlay);
  fakeOverlay.focus();
  expect(document.activeElement).toBe(fakeOverlay);
  return fakeOverlay;
}

/** v31 pane 模型:组件测试统一约定 pane.id === tab.id。 */
function makeTab(id: string, over: Partial<TerminalPane> = {}): TerminalTab {
  return {
    id,
    layout: { kind: "leaf", paneId: id },
    panes: {
      [id]: {
        id,
        sessionId: "",
        title: "shell",
        cwd: "/tmp",
        hasForeground: false,
        status: "alive",
        createdAt: 1,
        ...over,
      },
    },
    activePaneId: id,
    createdAt: 1,
  };
}

/** v31 / Task 6: 双 pane tab(row split,active = 第二个 pane)。 */
function makeTwoPaneTab(
  tabId: string,
  paneA: string,
  paneB: string,
): TerminalTab {
  const mk = (id: string): TerminalPane => ({
    id,
    sessionId: `sess-${id}`,
    title: "shell",
    cwd: "/tmp",
    hasForeground: false,
    status: "alive",
    createdAt: 1,
  });
  return {
    id: tabId,
    layout: {
      kind: "split",
      id: `${tabId}-split`,
      dir: "row",
      ratio: 0.5,
      first: { kind: "leaf", paneId: paneA },
      second: { kind: "leaf", paneId: paneB },
    },
    panes: { [paneA]: mk(paneA), [paneB]: mk(paneB) },
    activePaneId: paneB,
    createdAt: 1,
  };
}

/** Seed n tabs into the store, return ids in order. */
function seedTabs(n: number): string[] {
  const tabs = Array.from({ length: n }, (_, i) =>
    makeTab(`tab${i}`, {
      sessionId: `sess${i}`,
      title: i === 0 ? "shell" : `tab-${i}`,
      cwd: "/tmp",
      createdAt: i,
    }),
  );
  useStore.setState({
    terminal: {
      tabs,
      activeTabId: tabs[0]!.id,
    },
    shellAlive: true,
  });
  return tabs.map((t) => t.id);
}

beforeEach(async () => {
  cleanup();
  vi.clearAllMocks();
  __resetConfirmDialogForTests();
  // Round-91 hygiene: keep these reset helpers in lockstep with
  // App.closeIntercept.test.tsx (same beforeEach contract) so a
  // ⌘W / X-button / confirm-resolve test in one file can't leak
  // flag state into the other.
  __resetAppCloseConfirmedForTests();
  __resetKeyboardClosePendingForTests();
  __resetReloadBlockerForTests();
  const { getCurrentWindowMock: gcw } = await import("../../test/setup");
  gcw.mockClear();
  // Round-91: clear leftover fake terminal overlays between tests
  document
    .querySelectorAll('[data-testid="fake-terminal-overlay"]')
    .forEach((el) => el.remove());
  useStore.setState({
    viewMode: "split",
    lastActivePane: "chat",
    shellAlive: true,
    terminal: { tabs: [], activeTabId: "" },
    // round-98: reset fontSize so ⌘=/-/0 tests start from the
    // default. The clamp/reset tests below rely on a known starting
    // value to verify the step direction without cross-test pollution.
    fontSize: FONT_SIZE_DEFAULT,
  });
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  __resetConfirmDialogForTests();
  __resetReloadBlockerForTests();
  // Task 7 fix(评审 Minor):⌘⌥Arrow 测试往 body 插的假 .pane-leaf
  // 必须清掉,否则跨测试累积重复 data-pane-id 节点,干扰
  // findPaneInDirection 的候选集。
  document
    .querySelectorAll('[data-testid^="fake-leaf-"]')
    .forEach((el) => el.remove());
});

describe("App.tsx hotkey dispatcher — v22 tab hotkeys", () => {
  // ── ⌘T ─────────────────────────────────────────────────────────────

  it("⌘T creates a new tab inheriting the active tab's cwd", async () => {
    seedTabs(2);
    render(<App />);
    await flushBoot();

    // round-99: ⌘T adds a pending tab but does NOT call
    // createShellSession directly — the Terminal mount effect does.
    // The mock is invoked at boot (2 times for the 2 seeded tabs)
    // but NOT by the ⌘T keypress. We assert the tab count grew
    // instead and the mock wasn't called again from the keypress.
    const callsBefore = mockedCreateShellSession.mock.calls.length;
    fireEvent.keyDown(window, { key: "t", metaKey: true });
    // createTab is async — flush microtasks.
    await act(async () => {});
    const callsAfter = mockedCreateShellSession.mock.calls.length;
    expect(callsAfter).toBe(callsBefore);
    const tabs = useStore.getState().terminal.tabs;
    expect(tabs.length).toBe(3);
    // Round-118 (v1.1.6): new tab inserts immediately AFTER the active
    // tab, not at the end. seedTabs(2) sets active = first tab
    // (index 0), so the new tab lands at index 1, and the previous
    // tab at index 1 gets pushed to index 2. activeTabId is the
    // new tab regardless of insertion position.
    expect(useStore.getState().terminal.activeTabId).toBe(tabs[1]!.id);
  });

  it("⌘T with capital T (shift held) does NOT create a tab (shift disqualifies)", async () => {
    seedTabs(1);
    render(<App />);
    await flushBoot();
    const callsBefore = mockedCreateShellSession.mock.calls.length;
    fireEvent.keyDown(window, { key: "T", metaKey: true, shiftKey: true });
    await act(async () => {});
    expect(mockedCreateShellSession.mock.calls.length).toBe(callsBefore);
    expect(useStore.getState().terminal.tabs.length).toBe(1);
  });

  it("⌘T with alt held does NOT create a tab (alt disqualifies)", async () => {
    seedTabs(1);
    render(<App />);
    await flushBoot();
    const callsBefore = mockedCreateShellSession.mock.calls.length;
    fireEvent.keyDown(window, { key: "t", metaKey: true, altKey: true });
    await act(async () => {});
    expect(mockedCreateShellSession.mock.calls.length).toBe(callsBefore);
    expect(useStore.getState().terminal.tabs.length).toBe(1);
  });

  // ── ⌘D / ⌘⇧D (v31 / Task 5: tab 内分屏) ────────────────────────────

  it("⌘D splits the active pane vertically (dir row)", async () => {
    seedTabs(1);
    render(<App />);
    await flushBoot();
    fireEvent.keyDown(window, { key: "d", metaKey: true });
    await act(async () => {});
    const tab = useStore.getState().terminal.tabs[0]!;
    // layout 从 leaf 变 split(dir row,原 pane 在 first,新 pane 在 second)
    expect(tab.layout.kind).toBe("split");
    if (tab.layout.kind === "split") {
      expect(tab.layout.dir).toBe("row");
      expect(tab.layout.first).toEqual({ kind: "leaf", paneId: "tab0" });
    }
    // 新 pending pane 插入,activePaneId 切到新 pane
    expect(Object.keys(tab.panes).length).toBe(2);
    expect(tab.activePaneId).not.toBe("tab0");
    expect(tab.panes[tab.activePaneId]?.status).toBe("pending");
    // cwd 继承原 active pane
    expect(tab.panes[tab.activePaneId]?.cwd).toBe("/tmp");
  });

  it("⌘⇧D splits the active pane horizontally (dir col)", async () => {
    seedTabs(1);
    render(<App />);
    await flushBoot();
    fireEvent.keyDown(window, { key: "D", metaKey: true, shiftKey: true });
    await act(async () => {});
    const tab = useStore.getState().terminal.tabs[0]!;
    expect(tab.layout.kind).toBe("split");
    if (tab.layout.kind === "split") {
      expect(tab.layout.dir).toBe("col");
    }
    expect(Object.keys(tab.panes).length).toBe(2);
  });

  it("⌘D with alt held does NOT split (alt disqualifies)", async () => {
    seedTabs(1);
    render(<App />);
    await flushBoot();
    fireEvent.keyDown(window, { key: "d", metaKey: true, altKey: true });
    await act(async () => {});
    const tab = useStore.getState().terminal.tabs[0]!;
    expect(tab.layout.kind).toBe("leaf");
    expect(Object.keys(tab.panes).length).toBe(1);
  });

  it("⌘D when no tabs exist is a no-op (splitPane returns null)", async () => {
    useStore.setState({ terminal: { tabs: [], activeTabId: "" } });
    render(<App />);
    await flushBoot();
    // 2026-08-19: boot 自愈会在零 tab 时自动补建一个(真新装兜底),
    // 测「无 tab 运行态」的热键守卫需在 boot 之后清空内存态。
    useStore.setState({ terminal: { tabs: [], activeTabId: "" } });
    expect(() => {
      fireEvent.keyDown(window, { key: "d", metaKey: true });
    }).not.toThrow();
    await act(async () => {});
    expect(useStore.getState().terminal.tabs.length).toBe(0);
  });

  // ── ⌘⌥←/→/↑/↓ (v31 / Task 7: pane 焦点导航) ────────────────────────
  //
  // TerminalPanelMulti 在本文件被 stub,没有真实 .pane-leaf DOM;
  // findPaneInDirection 是 DOM 几何法,这里往 document.body 里插
  // 两个假 leaf 并 stub getBoundingClientRect(项目既有做法,同
  // TabStrip.test.tsx)。左右布局:paneA [0,0,100x100],paneB
  // [200,0,100x100]。

  function plantFakeLeaf(paneId: string, left: number): HTMLElement {
    const el = document.createElement("div");
    el.className = "pane-leaf";
    el.setAttribute("data-pane-id", paneId);
    el.setAttribute("data-testid", `fake-leaf-${paneId}`);
    el.getBoundingClientRect = () =>
      ({
        left,
        top: 0,
        width: 100,
        height: 100,
        right: left + 100,
        bottom: 100,
        x: left,
        y: 0,
        toJSON: () => ({}),
      }) as DOMRect;
    document.body.appendChild(el);
    return el;
  }

  function seedTwoPaneWithLeaves(activePaneId: string) {
    const tab = { ...makeTwoPaneTab("tabM", "paneA", "paneB"), activePaneId };
    useStore.setState({
      terminal: { tabs: [tab], activeTabId: "tabM" },
      shellAlive: true,
    });
    plantFakeLeaf("paneA", 0);
    plantFakeLeaf("paneB", 200);
  }

  it("⌘⌥→ moves activePaneId to the right neighbor pane", async () => {
    seedTwoPaneWithLeaves("paneA");
    render(<App />);
    await flushBoot();
    fireEvent.keyDown(window, {
      key: "ArrowRight",
      metaKey: true,
      altKey: true,
    });
    await act(async () => {});
    expect(useStore.getState().terminal.tabs[0]!.activePaneId).toBe("paneB");
  });

  it("⌘⌥← moves activePaneId back to the left pane", async () => {
    seedTwoPaneWithLeaves("paneB");
    render(<App />);
    await flushBoot();
    fireEvent.keyDown(window, {
      key: "ArrowLeft",
      metaKey: true,
      altKey: true,
    });
    await act(async () => {});
    expect(useStore.getState().terminal.tabs[0]!.activePaneId).toBe("paneA");
  });

  it("⌘⌥→ at the right edge is a no-op (no candidate → null)", async () => {
    seedTwoPaneWithLeaves("paneB");
    render(<App />);
    await flushBoot();
    fireEvent.keyDown(window, {
      key: "ArrowRight",
      metaKey: true,
      altKey: true,
    });
    await act(async () => {});
    expect(useStore.getState().terminal.tabs[0]!.activePaneId).toBe("paneB");
  });

  it("⌘⌥Arrow with focus inside the tablist yields to TabStrip reorder", async () => {
    seedTwoPaneWithLeaves("paneA");
    render(<App />);
    await flushBoot();
    // 焦点在 [role="tablist"] 内:⌥⌘←/→ 是 TabStrip 的 tab 重排
    // (round-118),pane 导航必须让位(activePaneId 不变)。
    const tablist = document.createElement("div");
    tablist.setAttribute("role", "tablist");
    const btn = document.createElement("button");
    tablist.appendChild(btn);
    document.body.appendChild(tablist);
    btn.focus();
    try {
      fireEvent.keyDown(btn, {
        key: "ArrowRight",
        metaKey: true,
        altKey: true,
      });
      await act(async () => {});
      expect(useStore.getState().terminal.tabs[0]!.activePaneId).toBe("paneA");
    } finally {
      tablist.remove();
    }
  });

  it("⌘⌥↑/↓ with no vertical neighbor is a no-op", async () => {
    seedTwoPaneWithLeaves("paneA");
    render(<App />);
    await flushBoot();
    fireEvent.keyDown(window, {
      key: "ArrowDown",
      metaKey: true,
      altKey: true,
    });
    await act(async () => {});
    expect(useStore.getState().terminal.tabs[0]!.activePaneId).toBe("paneA");
  });

  // ── ⌘W ─────────────────────────────────────────────────────────────

  it("⌘W closes the active tab via JS keydown path (Chromium fallback)", async () => {
    const ids = seedTabs(3);
    useStore.setState((s) => ({
      terminal: { ...s.terminal, activeTabId: ids[1]! },
    }));
    render(<App />);
    await flushBoot();
    // Round-91: ⌘W 关 tab 要求焦点在 shell
    focusTerminalOverlay();

    // After boot, App's createShellSession mock replaces every tab's
    // sessionId with "fake-session".  Capture the active tab's runtime
    // sessionId from the store (post-boot) to verify what ⌘W closes.
    const activeTab = useStore
      .getState()
      .terminal.tabs.find((t) => t.id === ids[1])!;
    const activeSessionId = getActivePane(activeTab)!.sessionId;

    const callsBefore = mockedCloseShellSession.mock.calls.length;
    fireEvent.keyDown(window, { key: "w", metaKey: true });
    // Round-90c: ⌘W opens the custom confirm modal; resolve as OK.
    await waitFor(() => expect(getCurrentConfirm()).not.toBeNull());
    act(() => {
      resolveConfirm(true);
    });
    await waitFor(() =>
      expect(mockedCloseShellSession.mock.calls.length).toBe(callsBefore + 1),
    );
    expect(mockedCloseShellSession).toHaveBeenCalledWith(activeSessionId);
    expect(useStore.getState().terminal.tabs.map((t) => t.id)).toEqual([
      ids[0],
      ids[2],
    ]);
  });

  it("⌘W closes the active PANE only — 2-pane tab stays alive (Task 6)", async () => {
    // v31 / Task 6: ⌘W(焦点在 shell)语义从「关整 tab」改为「关 active
    // tab 的 active pane」。2 pane 时只收缩布局,tab 保留,activePaneId
    // 落到 sibling。
    const tab = makeTwoPaneTab("tabM", "paneA", "paneB");
    useStore.setState({
      terminal: { tabs: [tab], activeTabId: "tabM" },
      shellAlive: true,
    });
    render(<App />);
    await flushBoot();
    focusTerminalOverlay();

    // post-boot 读 active pane 的 runtime sessionId(boot 可能改写)。
    const activePane = getActivePane(
      useStore.getState().terminal.tabs[0]!,
    )!;
    expect(activePane.id).toBe("paneB");

    const callsBefore = mockedCloseShellSession.mock.calls.length;
    fireEvent.keyDown(window, { key: "w", metaKey: true });
    await waitFor(() => expect(getCurrentConfirm()).not.toBeNull());
    act(() => {
      resolveConfirm(true);
    });
    await waitFor(() =>
      expect(mockedCloseShellSession.mock.calls.length).toBe(callsBefore + 1),
    );
    // 只关 active pane 的 PTY
    expect(mockedCloseShellSession).toHaveBeenCalledWith(activePane.sessionId);
    // tab 还在,paneB 被移除,activePaneId 落到 sibling paneA
    const tabs = useStore.getState().terminal.tabs;
    expect(tabs.map((t) => t.id)).toEqual(["tabM"]);
    const after = tabs[0]!;
    expect(Object.keys(after.panes)).toEqual(["paneA"]);
    expect(after.activePaneId).toBe("paneA");
    expect(after.layout).toEqual({ kind: "leaf", paneId: "paneA" });
  });

  it("⌘W on the LAST pane closes the whole tab (activeTabId switches to neighbor)", async () => {
    // 单 pane tab 下 closePane 的「树删空」分支 = 关整 tab;
    // ⌘W 分支不需要特判,语义与旧 closeTab 一致(含邻居切换)。
    const ids = seedTabs(2);
    useStore.setState((s) => ({
      terminal: { ...s.terminal, activeTabId: ids[1]! },
    }));
    render(<App />);
    await flushBoot();
    focusTerminalOverlay();

    fireEvent.keyDown(window, { key: "w", metaKey: true });
    await waitFor(() => expect(getCurrentConfirm()).not.toBeNull());
    act(() => {
      resolveConfirm(true);
    });
    await waitFor(() =>
      expect(useStore.getState().terminal.tabs.map((t) => t.id)).toEqual([
        ids[0],
      ]),
    );
    expect(useStore.getState().terminal.activeTabId).toBe(ids[0]);
  });

  it("⌘W with capital W + shift held does NOT close a tab", async () => {
    seedTabs(2);
    render(<App />);
    await flushBoot();
    focusTerminalOverlay();
    const callsBefore = mockedCloseShellSession.mock.calls.length;
    fireEvent.keyDown(window, { key: "W", metaKey: true, shiftKey: true });
    await act(async () => {});
    expect(mockedCloseShellSession.mock.calls.length).toBe(callsBefore);
    expect(useStore.getState().terminal.tabs.length).toBe(2);
  });

  it("⌘W with alt held does NOT close a tab", async () => {
    seedTabs(2);
    render(<App />);
    await flushBoot();
    focusTerminalOverlay();
    const callsBefore = mockedCloseShellSession.mock.calls.length;
    fireEvent.keyDown(window, { key: "w", metaKey: true, altKey: true });
    await act(async () => {});
    expect(mockedCloseShellSession.mock.calls.length).toBe(callsBefore);
    expect(useStore.getState().terminal.tabs.length).toBe(2);
  });

  it("⌘W when no tabs exist is a no-op (early-return activeId empty)", async () => {
    // Seed empty strip.
    useStore.setState({
      terminal: { tabs: [], activeTabId: "" },
    });
    render(<App />);
    await flushBoot();
    // 2026-08-19: boot 自愈会在零 tab 时自动补建一个(真新装兜底),
    // 测「无 tab 运行态」需在 boot 之后清空内存态。
    useStore.setState({ terminal: { tabs: [], activeTabId: "" } });
    focusTerminalOverlay();
    // Round-91: ⌘W + no tabs + focus in shell → app close confirm(走新路径)
    // 不直接关 shell(没 tab 可关),弹 app close 询问。
    fireEvent.keyDown(window, { key: "w", metaKey: true });
    await waitFor(() => expect(getCurrentConfirm()).not.toBeNull());
    // 验证:不调 closeShellSession
    expect(mockedCloseShellSession).not.toHaveBeenCalled();
    // tab 数量仍为 0(没新建也没关)
    expect(useStore.getState().terminal.tabs.length).toBe(0);
  });

  // ── Round-90: ⌘W confirm dialog ────────────────────────────────

  it("⌘W on idle tab with confirm=cancel keeps the tab", async () => {
    const ids = seedTabs(2);
    useStore.setState((s) => ({
      terminal: { ...s.terminal, activeTabId: ids[0]! },
    }));
    render(<App />);
    await flushBoot();
    focusTerminalOverlay();

    const callsBefore = mockedCloseShellSession.mock.calls.length;
    fireEvent.keyDown(window, { key: "w", metaKey: true });
    // Wait for modal to open, then cancel.
    await waitFor(() => expect(getCurrentConfirm()).not.toBeNull());
    act(() => { resolveConfirm(false); });
    await act(async () => {});

    // Confirm was shown, no close fired, tabs unchanged.
    expect(mockedCloseShellSession.mock.calls.length).toBe(callsBefore);
    expect(useStore.getState().terminal.tabs.map((t) => t.id)).toEqual(ids);
  });

  it("⌘W on foreground tab uses the foreground wording (running process)", async () => {
    // 两个 tab:active 是 foreground —— 关的是 pane(非最后一格),
    // 措辞仍是 tab 级的 "正在运行的进程"。最后一个 tab 的 app 级措辞
    // 由下面的 v33 用例锁定。
    const ids = seedTabs(2);
    useStore.setState((s) => ({
      terminal: {
        ...s.terminal,
        activeTabId: ids[0]!,
        tabs: [
          makeTab(ids[0]!, {
            sessionId: "sess0",
            title: "vim",
            cwd: "/tmp",
            hasForeground: true,  // foreground process
            createdAt: 0,
          }),
          makeTab(ids[1]!, {
            sessionId: "sess1",
            title: "shell",
            cwd: "/tmp",
            createdAt: 1,
          }),
        ],
      },
    }));
    render(<App />);
    await flushBoot();
    focusTerminalOverlay();

    fireEvent.keyDown(window, { key: "w", metaKey: true });
    // Modal opens with the foreground wording.
    await waitFor(() => expect(getCurrentConfirm()).not.toBeNull());
    const message = getCurrentConfirm()?.message ?? "";
    // Default test locale is zh-CN → foreground path includes "正在运行的进程"
    expect(message).toContain("正在运行的进程");
    act(() => { resolveConfirm(false); });
    await act(async () => {});
  });

  it("⌘W on the LAST tab's last pane → app close confirm (退出 kaya), cancel keeps tab + no destroy (v33)", async () => {
    // v33 (2026-08-18): 关最后一个 tab 的最后一格 = 关 app(iTerm2 语义)。
    // 措辞是 app 级("退出 kaya"),不再是 tab 级;取消 → tab 保留,
    // requestAppClose(destroy)不触发。
    const ids = seedTabs(1);
    useStore.setState((s) => ({
      terminal: { ...s.terminal, activeTabId: ids[0]! },
    }));
    render(<App />);
    await flushBoot();
    focusTerminalOverlay();
    const { getCurrentWindowMock: gcw } = await import("../../test/setup");

    fireEvent.keyDown(window, { key: "w", metaKey: true });
    await waitFor(() => expect(getCurrentConfirm()).not.toBeNull());
    const message = getCurrentConfirm()?.message ?? "";
    expect(message).toContain("退出 kaya");
    act(() => { resolveConfirm(false); });
    await act(async () => {});

    expect(useStore.getState().terminal.tabs.length).toBe(1);
    // requestAppClose 未触发 → getCurrentWindow 根本没被调用
    // (getCurrentWindowMock() 每次返回新 window 对象,不能断言
    // 返回值的 destroy —— 断言工厂本身未被调用)
    expect(gcw).not.toHaveBeenCalled();
  });

  it("⌘W on the LAST tab's last pane, confirm OK → drain + requestAppClose, tab retained in store (v33)", async () => {
    // OK 路径:drainBeforeClose(HISTFILE merge)+ requestAppClose(destroy)。
    // tab 【不】从 store 移除 —— 与红 X 关窗一致,下次启动 restore。
    const ids = seedTabs(1);
    useStore.setState((s) => ({
      terminal: { ...s.terminal, activeTabId: ids[0]! },
    }));
    render(<App />);
    await flushBoot();
    focusTerminalOverlay();
    const { getCurrentWindowMock: gcw } = await import("../../test/setup");

    fireEvent.keyDown(window, { key: "w", metaKey: true });
    await waitFor(() => expect(getCurrentConfirm()).not.toBeNull());
    act(() => { resolveConfirm(true); });

    // getCurrentWindowMock() 每次返回新 window 对象;从 mock.results
    // 拿 requestAppClose 实际拿到的那个实例断言 destroy。
    await waitFor(() => expect(gcw).toHaveBeenCalled());
    const win = gcw.mock.results[0]!.value as { destroy: ReturnType<typeof vi.fn> };
    await waitFor(() => expect(win.destroy).toHaveBeenCalled());
    expect(useStore.getState().terminal.tabs.length).toBe(1);
    // 没有走 pane 关闭路径(无 closeShellSession 新调用)
    expect(mockedCloseShellSession).not.toHaveBeenCalled();
    // round-111 C6 invariant:drain(history merge)必须先于 destroy。
    // merge 走 invoke("append_history_to_global"),destroy 是 window mock
    // —— invocationCallOrder 跨 mock 可比。
    const { invokeMock } = await import("../../test/setup");
    const mergeOrders = invokeMock.mock.calls
      .map((c, i) =>
        c[0] === "append_history_to_global"
          ? invokeMock.mock.invocationCallOrder[i]!
          : null,
      )
      .filter((x): x is number => x !== null);
    expect(mergeOrders.length).toBeGreaterThan(0);
    expect(Math.max(...mergeOrders)).toBeLessThan(
      win.destroy.mock.invocationCallOrder[0]!,
    );
  });

  it("⌘W clears keyboard-close-pending after confirm resolves (round-91 race fix)", async () => {
    // Round-91 review fix: 之前 flag 在 200ms 窗口内留着,用户
    // 想从 ⌘W confirm 切到点 X 按钮会被错误地"intercept"。
    // 新行为:confirmCloseTab.resolve 后立刻 resetKeyboardClosePending
    // (try/finally 保证 OK / Cancel 都 reset),用户切到 X 不会被
    // 误拦截。
    const ids = seedTabs(1);
    useStore.setState((s) => ({
      terminal: { ...s.terminal, activeTabId: ids[0]! },
    }));
    render(<App />);
    await flushBoot();
    focusTerminalOverlay();

    fireEvent.keyDown(window, { key: "w", metaKey: true });
    // Modal opens, user cancels.
    await waitFor(() => expect(getCurrentConfirm()).not.toBeNull());
    // 关键:flag 在 ⌘W 触发后立即 mark(下面查 true)
    const { isKeyboardClosePending } = await import("../../lib/tauri");
    expect(isKeyboardClosePending()).toBe(true);
    act(() => { resolveConfirm(false); });
    await act(async () => {});

    // confirmCloseTab resolve 后,flag 立即 reset(cancel / OK 都 reset)
    expect(isKeyboardClosePending()).toBe(false);
  });

  // ── ⌘1..⌘9 ──────────────────────────────────────────────────────────

  it("⌘1 with multiple tabs selects the FIRST tab", async () => {
    const ids = seedTabs(3);
    useStore.setState((s) => ({
      terminal: { ...s.terminal, activeTabId: ids[2]! },
    }));
    render(<App />);
    await flushBoot();
    fireEvent.keyDown(window, { key: "1", metaKey: true });
    expect(useStore.getState().terminal.activeTabId).toBe(ids[0]);
  });

  it("⌘3 with ≥3 tabs selects the THIRD tab", async () => {
    const ids = seedTabs(4);
    render(<App />);
    await flushBoot();
    fireEvent.keyDown(window, { key: "3", metaKey: true });
    expect(useStore.getState().terminal.activeTabId).toBe(ids[2]);
  });

  it("⌘2 selects the SECOND tab (round-81: ⌘1-⌘9 all switch tabs)", async () => {
    // Round-81: ⌘2 used to be the layout hotkey (terminal-focused),
    // but in v22 multi-tab that meant ⌘2 was the ONLY ⌘N that
    // didn't select a tab. Per macOS-standard (iTerm2/Chrome/VSCode
    // ⌘1-⌘9 all switch tabs), ⌘2 is now unified to select tab 2.
    // The viewMode / setViewMode path is preserved but no longer
    // bound to ⌘2 — users switch view mode via the UI button.
    const ids = seedTabs(3);
    useStore.setState({ viewMode: "split" });
    render(<App />);
    await flushBoot();
    fireEvent.keyDown(window, { key: "2", metaKey: true });
    expect(useStore.getState().terminal.activeTabId).toBe(ids[1]);
    // viewMode is NOT changed by ⌘2 anymore (it was before; round-81
    // removes that side effect to keep the contract clean).
    expect(useStore.getState().viewMode).toBe("split");
  });

  it("⌘N when N > tabs.length is a no-op for tab selection (clamped)", async () => {
    const ids = seedTabs(2);
    render(<App />);
    await flushBoot();
    // Seed 2 tabs. ⌘5 → idx=4, no tab at that index.
    fireEvent.keyDown(window, { key: "5", metaKey: true });
    // Active tab unchanged — neither ids[0] nor ids[1] should have been
    // re-selected. Also: ⌘5 has no layout mapping, so the only fall-
    // through is the layout table (HOTKEY_ACTIONS['5']) which is
    // undefined → no preventDefault, no state change.
    expect(useStore.getState().terminal.activeTabId).toBe(ids[0]);
  });

  it("⌘N with shift held does NOT select a tab (shift disqualifies)", async () => {
    const ids = seedTabs(3);
    render(<App />);
    await flushBoot();
    fireEvent.keyDown(window, { key: "1", metaKey: true, shiftKey: true });
    expect(useStore.getState().terminal.activeTabId).toBe(ids[0]);
  });

  // ── ⌘⇧[ / ⌘⇧] (cycle prev/next with wrap) ─────────────────────────

  it("⌘⇧[ cycles to the PREVIOUS tab (wraps)", async () => {
    const ids = seedTabs(3);
    useStore.setState((s) => ({
      terminal: { ...s.terminal, activeTabId: ids[1]! },
    }));
    render(<App />);
    await flushBoot();
    fireEvent.keyDown(window, { key: "[", metaKey: true, shiftKey: true });
    expect(useStore.getState().terminal.activeTabId).toBe(ids[0]);
  });

  it("⌘⇧[ at the FIRST tab wraps to the LAST tab", async () => {
    const ids = seedTabs(3);
    // active = ids[0]; prev of 0 = (0-1+3) % 3 = 2 → ids[2]
    render(<App />);
    await flushBoot();
    fireEvent.keyDown(window, { key: "{", metaKey: true, shiftKey: true });
    // "{" is the shift+[ variant — both must work.
    expect(useStore.getState().terminal.activeTabId).toBe(ids[2]);
  });

  it("⌘⇧] cycles to the NEXT tab (wraps)", async () => {
    const ids = seedTabs(3);
    useStore.setState((s) => ({
      terminal: { ...s.terminal, activeTabId: ids[1]! },
    }));
    render(<App />);
    await flushBoot();
    fireEvent.keyDown(window, { key: "]", metaKey: true, shiftKey: true });
    expect(useStore.getState().terminal.activeTabId).toBe(ids[2]);
  });

  it("⌘⇧] at the LAST tab wraps to the FIRST tab", async () => {
    const ids = seedTabs(3);
    useStore.setState((s) => ({
      terminal: { ...s.terminal, activeTabId: ids[2]! },
    }));
    render(<App />);
    await flushBoot();
    fireEvent.keyDown(window, { key: "}", metaKey: true, shiftKey: true });
    expect(useStore.getState().terminal.activeTabId).toBe(ids[0]);
  });

  it("⌘⇧[ with NO tabs does not throw", async () => {
    useStore.setState({
      terminal: { tabs: [], activeTabId: "" },
    });
    render(<App />);
    await flushBoot();
    expect(() => {
      fireEvent.keyDown(window, { key: "[", metaKey: true, shiftKey: true });
    }).not.toThrow();
  });

  it("⌘⇧[ without shift held does NOT cycle (shift is required)", async () => {
    const ids = seedTabs(3);
    useStore.setState((s) => ({
      terminal: { ...s.terminal, activeTabId: ids[1]! },
    }));
    render(<App />);
    await flushBoot();
    fireEvent.keyDown(window, { key: "[", metaKey: true });
    // Without shift, this branch is not entered; active stays the same.
    expect(useStore.getState().terminal.activeTabId).toBe(ids[1]);
  });

  // ── ⌘⇧F (focus-mode toggle — same as the AppMenu 「聚焦」 item) ─────

  it("⌘⇧F in split mode focuses the last-active pane (chat by default)", async () => {
    seedTabs(1);
    useStore.setState({ viewMode: "split", lastActivePane: "chat" });
    render(<App />);
    await flushBoot();
    fireEvent.keyDown(window, { key: "F", metaKey: true, shiftKey: true });
    expect(useStore.getState().viewMode).toBe("chat-focused");
  });

  it("⌘⇧F in split mode focuses the terminal when lastActivePane is terminal", async () => {
    seedTabs(1);
    useStore.setState({ viewMode: "split", lastActivePane: "terminal" });
    render(<App />);
    await flushBoot();
    fireEvent.keyDown(window, { key: "F", metaKey: true, shiftKey: true });
    expect(useStore.getState().viewMode).toBe("terminal-focused");
  });

  it("⌘⇧F exits focus mode back to split", async () => {
    seedTabs(1);
    useStore.setState({ viewMode: "chat-focused", lastActivePane: "chat" });
    render(<App />);
    await flushBoot();
    fireEvent.keyDown(window, { key: "F", metaKey: true, shiftKey: true });
    expect(useStore.getState().viewMode).toBe("split");
  });

  it("⌘F without shift does NOT toggle focus mode", async () => {
    seedTabs(1);
    useStore.setState({ viewMode: "split", lastActivePane: "chat" });
    render(<App />);
    await flushBoot();
    fireEvent.keyDown(window, { key: "f", metaKey: true });
    expect(useStore.getState().viewMode).toBe("split");
  });

  // ── early-returns / fall-through ─────────────────────────────────────

  it("hotkey with NO modifier (metaKey + ctrlKey both false) is a no-op", async () => {
    const ids = seedTabs(2);
    useStore.setState({ viewMode: "split" });
    render(<App />);
    await flushBoot();
    // App boot calls createShellSession for each persisted tab — capture
    // that baseline so we can detect any extra call from the keypress.
    const callsAfterBoot = mockedCreateShellSession.mock.calls.length;
    // No mod, no shift — pure letter. App effect early-returns.
    fireEvent.keyDown(window, { key: "t" });
    await act(async () => {});
    expect(mockedCreateShellSession.mock.calls.length).toBe(callsAfterBoot);
    expect(useStore.getState().viewMode).toBe("split");
    expect(useStore.getState().terminal.activeTabId).toBe(ids[0]);
  });

  it("Ctrl+T does NOT create a new tab — pass-through to PTY (round-118 inversion)", async () => {
    // Pre-round-118, this test asserted that Ctrl+T DID create a
    // tab (`e.metaKey || e.ctrlKey` was the gate). Round-118
    // narrowed the gate to `e.metaKey` only, so Ctrl+letter falls
    // through to the PTY where vim / readline / bash etc. handle
    // it. The original assertion was a tautology (`tabsBefore =
    // tabsAfter - 1`) so it never actually verified Ctrl+T
    // behavior — the test passed regardless. The 6 new round-118
    // tests at the bottom of this file lock the negative (Ctrl+T
    // does NOT create a tab); this test is now their inverse, with
    // a real assertion that the tab count is unchanged.
    //
    // Linux/Windows note: kaya's desktop distribution is macOS-only
    // post-round-92 per desktop-release.yml, so this contract is
    // effectively macOS-only. The Tauri dev mode Chromium runs
    // Ctrl+T as a browser shortcut, which is acceptable in dev.
    seedTabs(1);
    render(<App />);
    await flushBoot();
    const callsBefore = mockedCreateShellSession.mock.calls.length;
    // CRITICAL: capture tab count BEFORE the keydown. The pre-round-118
    // bug was `const tabsBefore = tabsAfter - 1` which is self-referential
    // and would have passed even if the implementation was a no-op.
    const tabsBeforeKey = useStore.getState().terminal.tabs.length;
    fireEvent.keyDown(window, { key: "t", ctrlKey: true });
    await act(async () => {});
    // Round-99: ⌘T adds a pending tab to the store but does NOT
    // call createShellSession directly — the Terminal mount effect
    // does. We assert the tab count is UNCHANGED (round-118 contract).
    const tabsAfter = useStore.getState().terminal.tabs.length;
    expect(tabsAfter).toBe(tabsBeforeKey);
    // Mock must not have been called from the Ctrl+T path either.
    expect(mockedCreateShellSession.mock.calls.length).toBe(callsBefore);
  });

  it("modifier+letter without a registered mapping (e.g. ⌘Z) is a no-op fall-through", async () => {
    const ids = seedTabs(2);
    useStore.setState({ viewMode: "split", lastActivePane: "chat" });
    render(<App />);
    await flushBoot();
    fireEvent.keyDown(window, { key: "z", metaKey: true });
    // ⌘Z has no mapping. tab strip unchanged, viewMode unchanged.
    expect(useStore.getState().viewMode).toBe("split");
    expect(useStore.getState().terminal.activeTabId).toBe(ids[0]);
  });

  // ── Round-79 regression:hotkey fires when target is TEXTAREA ─────
  // User report (2026-07-07):"command + 0, 1, 2... 等数字,以及
  // command + t、w 等快捷键都不生效".
  //
  // Root cause: App.tsx hotkey handler had a form-element guard at the
  // TOP that returned early when `e.target.tagName === "TEXTAREA"`.
  // This fired whenever the terminal overlay (a <textarea>) had focus,
  // which is the user's normal state while typing. The handler also
  // ran in bubble phase, so it was the LAST to see the event. Combined,
  // Cmd+T/W/1/0/[/] never reached the handler's preventDefault — the
  // browser's default ran (in dev: opens new tab; in Tauri: no-op).
  //
  // The existing tests all `fireEvent.keyDown(window, {...})` which
  // fires at window with no real target element → the form guard's
  // `target.tagName === "TEXTAREA"` check returns undefined (window
  // has no tagName) → guard doesn't trigger. False positive.
  //
  // Real user scenario: terminal overlay <textarea> is focused
  // (the user just clicked into the terminal body). They press Cmd+T.
  // e.target is the overlay TEXTAREA. Hotkey MUST fire.
  //
  // Fix: App.tsx hotkey handler is moved to capture phase, and the
  // form-element guard no longer applies to registered app hotkeys
  // (Cmd+T/W/1/0/[/]/2 all always work, regardless of focused pane).
  // Layout hotkeys (Cmd+1-9 reassigned to tab select) also always work.
  //
  // These tests simulate the real user scenario by firing keydown on
  // a real <textarea> element with `target` set via the native event
  // constructor — this is what `dispatchEvent` actually delivers.

  it("⌘T creates a new tab even when target is the terminal overlay TEXTAREA", async () => {
    // Render a real textarea to use as the event target — must have
    // tagName === "TEXTAREA" and be in the DOM for jsdom's form-guard
    // check to match the buggy code path.
    seedTabs(2);
    const { container } = render(<App />);
    await flushBoot();

    // Plant a <textarea> in the DOM that the buggy handler would
    // think is the event target.
    const fakeOverlay = document.createElement("textarea");
    fakeOverlay.setAttribute("data-testid", "fake-terminal-overlay");
    container.appendChild(fakeOverlay);

    const callsBefore = mockedCreateShellSession.mock.calls.length;
    // Fire a native KeyboardEvent targeting the textarea — this is
    // what browsers actually do when a textarea has focus and the user
    // presses a key.
    fakeOverlay.dispatchEvent(
      new KeyboardEvent("keydown", {
        key: "t",
        metaKey: true,
        bubbles: true,
        cancelable: true,
      }),
    );
    await act(async () => {});

    // round-99: ⌘T adds a pending tab; the Terminal mount effect
    // (not the hotkey path) is responsible for createShellSession.
    // We assert the tab count grew instead.
    expect(useStore.getState().terminal.tabs.length).toBe(3);
    // Mock is not called from the hotkey path.
    expect(
      mockedCreateShellSession.mock.calls.length,
      "Cmd+T with TEXTAREA target must not call createShellSession (round-99)",
    ).toBe(callsBefore);
  });

  it("⌘W in chat composer (TEXTAREA, focus NOT in shell) → app close confirm", async () => {
    // Round-91: 用户在 chat composer(也是 TEXTAREA)写消息时按 ⌘W,
    // 不再走 close-tab 路径(旧版是错的:用户在 chat 里也想 ⌘W 关
    // tab 是反直觉的),而是关整个 app。
    //
    // 旧 round-79 测试名称 "⌘W closes the active tab even when target
    // is a TEXTAREA (chat composer)" 锁的旧行为与新规范矛盾,改名。
    const ids = seedTabs(3);
    useStore.setState((s) => ({
      terminal: { ...s.terminal, activeTabId: ids[1]! },
    }));
    const { container } = render(<App />);
    await flushBoot();

    const composerLikeTextarea = document.createElement("textarea");
    // 不带 terminal-overlay class,代表 chat composer(不在 shell)
    container.appendChild(composerLikeTextarea);
    composerLikeTextarea.focus();

    const callsBefore = mockedCloseShellSession.mock.calls.length;
    composerLikeTextarea.dispatchEvent(
      new KeyboardEvent("keydown", {
        key: "w",
        metaKey: true,
        bubbles: true,
        cancelable: true,
      }),
    );
    // 弹 app close confirm,不是 tab close confirm
    await waitFor(() => expect(getCurrentConfirm()).not.toBeNull());
    expect(getCurrentConfirm()?.message ?? "").toMatch(/kaya/);
    act(() => {
      resolveConfirm(true);
    });
    await act(async () => {});

    // tab 没动(我们关的是 app,不是 tab)
    expect(
      mockedCloseShellSession.mock.calls.length,
      "Cmd+W in chat composer must NOT close any shell tab",
    ).toBe(callsBefore);
    expect(useStore.getState().terminal.tabs.length).toBe(3);
  });

  it("⌘0 resets terminal font size to default (round-98)", async () => {
    // round-98: ⌘0 is repurposed from "select last tab" (round-77) to
    // "reset terminal font size to FONT_SIZE_DEFAULT". User explicitly
    // approved the conflict (macOS-standard Cmd+0 = reset zoom).
    // Last-tab is still reachable via ⌘⇧] (next with wrap).
    seedTabs(3);
    // Pretend the user has bumped the font up.
    useStore.getState().setFontSize(20);
    expect(useStore.getState().fontSize).toBe(20);

    const { container } = render(<App />);
    await flushBoot();

    const fakeOverlay = document.createElement("textarea");
    container.appendChild(fakeOverlay);

    fakeOverlay.dispatchEvent(
      new KeyboardEvent("keydown", {
        key: "0",
        metaKey: true,
        bubbles: true,
        cancelable: true,
      }),
    );
    // ⌘0 must reset to FONT_SIZE_DEFAULT, not select last tab.
    expect(useStore.getState().fontSize).toBe(12.5);
  });

  it("⌘= bumps font size up by FONT_SIZE_STEP (round-98)", async () => {
    // round-98: ⌘= (US Mac = key, no shift) increases terminal font
    // size by 1px. Pre-round-98 font size was hardcoded 12.5; users
    // who never pressed ⌘= still see 12.5 because the default is
    // unchanged.
    useStore.setState({ fontSize: 12.5 });
    render(<App />);
    await flushBoot();
    fireEvent.keyDown(window, { key: "=", metaKey: true });
    expect(useStore.getState().fontSize).toBe(13.5);
  });

  it("⌘+ (shift+ =) also bumps font size up (US Mac keyboard layout)", async () => {
    // On US Mac keyboards, "=" and "+" are the same physical key —
    // "=" without shift, "+" with shift. App.tsx matches both so
    // users on any keyboard layout (where "+" may be its own key)
    // work.
    useStore.setState({ fontSize: 12.5 });
    render(<App />);
    await flushBoot();
    fireEvent.keyDown(window, { key: "+", metaKey: true });
    expect(useStore.getState().fontSize).toBe(13.5);
  });

  it("⌘- bumps font size down by FONT_SIZE_STEP (round-98)", async () => {
    useStore.setState({ fontSize: 14.5 });
    render(<App />);
    await flushBoot();
    fireEvent.keyDown(window, { key: "-", metaKey: true });
    expect(useStore.getState().fontSize).toBe(13.5);
  });

  it("⌘= clamps at FONT_SIZE_MAX (32px)", async () => {
    useStore.setState({ fontSize: 32 });
    render(<App />);
    await flushBoot();
    fireEvent.keyDown(window, { key: "=", metaKey: true });
    // Already at max — no change.
    expect(useStore.getState().fontSize).toBe(32);
  });

  it("⌘- clamps at FONT_SIZE_MIN (8px)", async () => {
    useStore.setState({ fontSize: 8 });
    render(<App />);
    await flushBoot();
    fireEvent.keyDown(window, { key: "-", metaKey: true });
    // Already at min — no change.
    expect(useStore.getState().fontSize).toBe(8);
  });

  it("setFontSize clamps out-of-range values from any source (defense in depth)", () => {
    // setFontSize is the single entry point for fontSize mutation.
    // Even if a future caller bypasses the hotkey handler and passes
    // a value outside [MIN, MAX], the clamp keeps the state valid.
    useStore.getState().setFontSize(999);
    expect(useStore.getState().fontSize).toBe(32);
    useStore.getState().setFontSize(-1);
    expect(useStore.getState().fontSize).toBe(8);
    useStore.getState().setFontSize(15.7);
    // Non-integer values pass through unchanged (clamp only enforces bounds).
    expect(useStore.getState().fontSize).toBe(15.7);
  });

  it("FONT_SIZE_DEFAULT = 12.5 matches pre-round-98 hardcoded value", () => {
    // Pre-round-98 Terminal.tsx had `fontSize: 12.5` hardcoded in
    // the xterm options. The new default must match so users who
    // never press ⌘= see the same UI as before.
    expect(FONT_SIZE_DEFAULT).toBe(12.5);
    expect(useStore.getState().fontSize).toBe(12.5);
  });

  it("⌘1 selects the first tab even when target is a TEXTAREA", async () => {
    const ids = seedTabs(3);
    useStore.setState((s) => ({
      terminal: { ...s.terminal, activeTabId: ids[2]! },
    }));
    const { container } = render(<App />);
    await flushBoot();

    const fakeOverlay = document.createElement("textarea");
    container.appendChild(fakeOverlay);

    fakeOverlay.dispatchEvent(
      new KeyboardEvent("keydown", {
        key: "1",
        metaKey: true,
        bubbles: true,
        cancelable: true,
      }),
    );
    expect(useStore.getState().terminal.activeTabId).toBe(ids[0]);
  });

  it("Cmd+T preventDefault is called when target is a TEXTAREA (no browser default)", async () => {
    // Beyond state mutation: the KEY contract is that preventDefault()
    // is called so the browser doesn't act on Cmd+T. Otherwise in dev
    // mode Vite opens a new tab on every ⌘T press.
    seedTabs(1);
    const { container } = render(<App />);
    await flushBoot();
    const fakeOverlay = document.createElement("textarea");
    container.appendChild(fakeOverlay);

    const ev = new KeyboardEvent("keydown", {
      key: "t",
      metaKey: true,
      bubbles: true,
      cancelable: true,
    });
    fakeOverlay.dispatchEvent(ev);
    expect(
      ev.defaultPrevented,
      "Cmd+T with TEXTAREA target must call preventDefault",
    ).toBe(true);
  });

  // ── Bug A: stale tabList closure regression (round-77) ─────────────
  //
  // Bug A: App.tsx hotkey effect's deps array is
  // [setViewMode, setLastActivePane], so onKey captures `tabList` from
  // the FIRST render only. After ⌘T creates a new tab, ⌘N still uses
  // the stale list (no ⌘3 if there are now 4 tabs — only the
  // original-3 tabs are visible).  Same for reorder: ⌘N after
  // dragging tab[2]→tab[0] selects the WRONG tab.
  //
  // Fix: read tabs fresh via useStore.getState().terminal.tabs inside
  // onKey — same pattern already used by createTab / closeTab /
  // selectTab (they all stay correct because they read fresh state
  // internally).

  it("BUG-A: ⌘3 selects the third CURRENT tab after ⌘T adds more (no stale closure)", async () => {
    // Boot with 2 tabs.
    seedTabs(2);
    render(<App />);
    await flushBoot();
    // Create a 3rd tab via ⌘T — same way the user would mid-session.
    fireEvent.keyDown(window, { key: "t", metaKey: true });
    await act(async () => {});
    const tabs = useStore.getState().terminal.tabs;
    expect(tabs.length).toBe(3);
    // Move active back to tab[0] so the test detects the bug: pre-fix,
    // ⌘3's `idx < tabList.length` uses stale tabList of length 2 → ⌘3
    // is clamped to no-op and active stays at tab[0]. Post-fix, ⌘3
    // selects tabs[2].
    useStore.setState((s) => ({
      terminal: { ...s.terminal, activeTabId: tabs[0]!.id },
    }));
    fireEvent.keyDown(window, { key: "3", metaKey: true });
    expect(useStore.getState().terminal.activeTabId).toBe(tabs[2]!.id);
  });

  it("BUG-A: ⌘⇧] cycles across newly-added tabs (no stale closure)", async () => {
    seedTabs(1);
    render(<App />);
    await flushBoot();
    // Add 2 more tabs via ⌘T to take us from 1 → 3.
    fireEvent.keyDown(window, { key: "t", metaKey: true });
    await act(async () => {});
    fireEvent.keyDown(window, { key: "t", metaKey: true });
    await act(async () => {});
    const tabs = useStore.getState().terminal.tabs;
    expect(tabs.length).toBe(3);
    // Force active back to tabs[0] so ⌘⇧]'s wrap math is unambiguous:
    // pre-fix bug, the closure's stale tabList had length=1, so
    // findIndex(cur=tab0) → 0, but `curTabs[1]` (the second new tab)
    // was unavailable → the closure threw OR walked to tabs[0]
    // wrapping. Post-fix, ⌘⇧] reads curTabs.length=3 fresh and
    // correctly lands on tabs[1].
    useStore.setState((s) => ({
      terminal: { ...s.terminal, activeTabId: tabs[0]!.id },
    }));
    fireEvent.keyDown(window, { key: "]", metaKey: true, shiftKey: true });
    expect(useStore.getState().terminal.activeTabId).toBe(tabs[1]!.id);
  });

  // ── round-98: ⌘0 repurposed from "select last tab" to "reset font" ──
  //
  // round-77 originally implemented ⌘0 → selectTab(tabs[last]) with
  // Bug B as the test driver. round-98 re-uses ⌘0 for font-size reset
  // (macOS-standard: Cmd+0 resets zoom in Chrome / VSCode / iTerm2).
  // The user explicitly approved the conflict. Last-tab is reachable
  // via ⌘⇧] (next with wrap). Tests below assert the new behavior:
  // ⌘0 calls setFontSize(FONT_SIZE_DEFAULT) and does NOT change
  // activeTabId.

  it("round-98: ⌘0 resets font size to FONT_SIZE_DEFAULT", async () => {
    useStore.getState().setFontSize(20);
    render(<App />);
    await flushBoot();
    fireEvent.keyDown(window, { key: "0", metaKey: true });
    expect(useStore.getState().fontSize).toBe(12.5);
  });

  it("round-98: ⌘0 does NOT change active tab (last-tab conflict resolved)", async () => {
    const ids = seedTabs(3);
    useStore.setState((s) => ({
      terminal: { ...s.terminal, activeTabId: ids[0]! },
    }));
    render(<App />);
    await flushBoot();
    fireEvent.keyDown(window, { key: "0", metaKey: true });
    // ⌘0 must leave activeTabId alone — it only touches fontSize.
    expect(useStore.getState().terminal.activeTabId).toBe(ids[0]);
  });

  it("round-98: ⌘0 is a safe no-op when no tabs exist (just resets font)", async () => {
    useStore.setState({ terminal: { tabs: [], activeTabId: "" } });
    useStore.getState().setFontSize(25);
    render(<App />);
    await flushBoot();
    // 2026-08-19: boot 自愈会在零 tab 时自动补建一个(真新装兜底),
    // 测「无 tab 运行态」需在 boot 之后清空内存态。
    useStore.setState({ terminal: { tabs: [], activeTabId: "" } });
    expect(() => {
      fireEvent.keyDown(window, { key: "0", metaKey: true });
    }).not.toThrow();
    expect(useStore.getState().terminal.activeTabId).toBe("");
    // Font is still reset to default (no xterm to receive the call,
    // but the store-side mutation happens unconditionally).
    expect(useStore.getState().fontSize).toBe(12.5);
  });

  // ── Round-118 (v1.1.6): Ctrl+letter combinations pass through to PTY ───
  //
  // Industry-standard (iTerm2 / WezTerm / Alacritty / VSCode all do the
  // same): Ctrl+W (backward-kill-word in readline/vim), Ctrl+T (transpose
  // in readline, window prefix in vim), Ctrl+1-9 (digit-arg in bash, count
  // in vim), Ctrl+A/E/K/U (line ops in readline) all need to reach the
  // shell. The PTY encoder at src/lib/terminalKeys.ts already maps
  // Ctrl+letter → 0x01-0x1a; the bug pre-round-118 was the `mod` check at
  // App.tsx:384 treating `ctrlKey` as an app-hotkey modifier. These tests
  // verify the app layer doesn't intercept Ctrl+letter — the actual PTY
  // byte path is covered by src/lib/__tests__/terminalKeys.test.ts.

  it("Ctrl+W does NOT close the active tab (passes through to PTY)", async () => {
    const ids = seedTabs(3);
    useStore.setState((s) => ({
      terminal: { ...s.terminal, activeTabId: ids[1]! },
    }));
    render(<App />);
    await flushBoot();
    focusTerminalOverlay();
    const callsBefore = mockedCloseShellSession.mock.calls.length;
    fireEvent.keyDown(window, { key: "w", ctrlKey: true });
    await act(async () => {});
    // App layer must not intercept — neither closeShellSession nor any
    // tab mutation should fire. The keydown continues to the overlay
    // (Terminal.tsx encoder), which feeds \x17 to writeToShell.
    expect(mockedCloseShellSession.mock.calls.length).toBe(callsBefore);
    expect(useStore.getState().terminal.tabs.map((t) => t.id)).toEqual(ids);
    expect(useStore.getState().terminal.activeTabId).toBe(ids[1]);
  });

  it("Ctrl+T does NOT create a new tab (passes through to PTY)", async () => {
    const ids = seedTabs(2);
    render(<App />);
    await flushBoot();
    const activeBefore = useStore.getState().terminal.activeTabId;
    fireEvent.keyDown(window, { key: "t", ctrlKey: true });
    await act(async () => {});
    expect(useStore.getState().terminal.tabs.map((t) => t.id)).toEqual(ids);
    expect(useStore.getState().terminal.activeTabId).toBe(activeBefore);
  });

  it("Ctrl+1 does NOT switch to the first tab (passes through to PTY)", async () => {
    const ids = seedTabs(3);
    useStore.setState((s) => ({
      terminal: { ...s.terminal, activeTabId: ids[2]! },
    }));
    render(<App />);
    await flushBoot();
    fireEvent.keyDown(window, { key: "1", ctrlKey: true });
    await act(async () => {});
    // Active tab must still be ids[2] — the digit went to the shell,
    // not to the tab strip.
    expect(useStore.getState().terminal.activeTabId).toBe(ids[2]);
  });

  it("Ctrl+0 does NOT reset font size (passes through to PTY)", async () => {
    useStore.setState({ terminal: { tabs: [], activeTabId: "" } });
    useStore.getState().setFontSize(20);
    render(<App />);
    await flushBoot();
    fireEvent.keyDown(window, { key: "0", ctrlKey: true });
    expect(useStore.getState().fontSize).toBe(20);
  });

  it("Ctrl+= does NOT bump font size up (passes through to PTY)", async () => {
    useStore.setState({ terminal: { tabs: [], activeTabId: "" } });
    useStore.getState().setFontSize(14);
    render(<App />);
    await flushBoot();
    fireEvent.keyDown(window, { key: "=", ctrlKey: true });
    expect(useStore.getState().fontSize).toBe(14);
  });

  it("Ctrl+- does NOT bump font size down (passes through to PTY)", async () => {
    useStore.setState({ terminal: { tabs: [], activeTabId: "" } });
    useStore.getState().setFontSize(14);
    render(<App />);
    await flushBoot();
    fireEvent.keyDown(window, { key: "-", ctrlKey: true });
    expect(useStore.getState().fontSize).toBe(14);
  });

  // Round-133: 验证 reload 拦截
  describe("reload hotkey blocking", () => {
    it("Cmd+R is preventDefaulted at window level", async () => {
      render(<App />);
      await flushBoot();
      const ev = new KeyboardEvent("keydown", {
        key: "r",
        metaKey: true,
        bubbles: true,
        cancelable: true,
      });
      window.dispatchEvent(ev);
      expect(ev.defaultPrevented).toBe(true);
    });

    it("Shift+Cmd+R is preventDefaulted at window level", async () => {
      render(<App />);
      await flushBoot();
      const ev = new KeyboardEvent("keydown", {
        key: "r",
        metaKey: true,
        shiftKey: true,
        bubbles: true,
        cancelable: true,
      });
      window.dispatchEvent(ev);
      expect(ev.defaultPrevented).toBe(true);
    });

    it("F5 (no modifier) is preventDefaulted at window level", async () => {
      render(<App />);
      await flushBoot();
      const ev = new KeyboardEvent("keydown", {
        key: "F5",
        bubbles: true,
        cancelable: true,
      });
      window.dispatchEvent(ev);
      expect(ev.defaultPrevented).toBe(true);
    });

    it("Ctrl+R is NOT preventDefaulted at window level (preserves shell reverse-i-search)", async () => {
      // round-118 contract: Ctrl+letter passes through to PTY.
      // In zsh/bash/fish, Ctrl+R is reverse-i-search (src/lib/terminalKeys.ts
      // maps it to 0x12). reloadBlocker must NOT block it.
      render(<App />);
      await flushBoot();
      const ev = new KeyboardEvent("keydown", {
        key: "r",
        ctrlKey: true,
        bubbles: true,
        cancelable: true,
      });
      window.dispatchEvent(ev);
      expect(ev.defaultPrevented).toBe(false);
    });
  });
});

// ─── E23(2026-09-18):全局 Esc 停止流式 LLM 回合 ─────────────────────
// 此前 Esc 只挂在 Composer textarea 的 onKeyDown 上,焦点不在输入框时
// 永远到不了 stopAgent。现在 App 的 capture keydown 兜底:仅流式中生效;
// modal 打开不抢;焦点在终端 overlay 让 Esc 进 PTY;焦点在 composer 内
// 让位给 Composer 自己的处理(不双发)。
describe("App.tsx 全局 Esc(E23)", () => {
  const stopAgentMock = vi.mocked(stopAgent);

  /** 种一个 .composer 结构并聚焦其输入框,返回清理函数。 */
  function focusComposerLike() {
    const wrap = document.createElement("div");
    wrap.className = "composer";
    const ta = document.createElement("textarea");
    ta.setAttribute("data-testid", "composer-input");
    wrap.appendChild(ta);
    document.body.appendChild(wrap);
    ta.focus();
    expect(document.activeElement).toBe(ta);
    return () => wrap.remove();
  }

  function pressEscape(): KeyboardEvent {
    const ev = new KeyboardEvent("keydown", {
      key: "Escape",
      bubbles: true,
      cancelable: true,
    });
    window.dispatchEvent(ev);
    return ev;
  }

  beforeEach(() => {
    useStore.setState({ llmStreaming: false });
  });
  afterEach(() => {
    useStore.setState({ llmStreaming: false });
    // 防泄漏:本 describe 种的 modal 残留会影响其它用例的 modal 守卫。
    document
      .querySelectorAll(".modal-mask, .confirm-dialog-overlay")
      .forEach((el) => el.remove());
  });

  it("流式中 + 焦点在 body → stopAgent 被调且 preventDefault", async () => {
    seedTabs(1);
    render(<App />);
    await flushBoot();
    useStore.setState({ llmStreaming: true });
    (document.body as HTMLElement).focus?.();
    const ev = pressEscape();
    expect(stopAgentMock).toHaveBeenCalledTimes(1);
    expect(ev.defaultPrevented).toBe(true);
  });

  it("非流式 → 不 stop、不 preventDefault(空闲 Esc 无 app 语义)", async () => {
    seedTabs(1);
    render(<App />);
    await flushBoot();
    const ev = pressEscape();
    expect(stopAgentMock).not.toHaveBeenCalled();
    expect(ev.defaultPrevented).toBe(false);
  });

  it("流式中 + 焦点在终端 overlay → 不拦截(Esc 照常进 PTY)", async () => {
    seedTabs(1);
    render(<App />);
    await flushBoot();
    useStore.setState({ llmStreaming: true });
    focusTerminalOverlay();
    const ev = pressEscape();
    expect(stopAgentMock).not.toHaveBeenCalled();
    expect(ev.defaultPrevented).toBe(false);
  });

  it("流式中 + 焦点在 composer 输入框 → 让位给 Composer(不双发)", async () => {
    seedTabs(1);
    render(<App />);
    await flushBoot();
    useStore.setState({ llmStreaming: true });
    const cleanupComposer = focusComposerLike();
    try {
      pressEscape();
      // 全局 handler 让位;Composer 自己的 onKeyDown 在本文件被 Chat stub
      // 挡掉,故断言的是「App 层不触发」而非「总共一次」。
      expect(stopAgentMock).not.toHaveBeenCalled();
    } finally {
      cleanupComposer();
    }
  });

  it("流式中 + modal(.modal-mask)打开 → 不抢(Esc 属于 modal)", async () => {
    seedTabs(1);
    render(<App />);
    await flushBoot();
    useStore.setState({ llmStreaming: true });
    const modal = document.createElement("div");
    modal.className = "modal-mask";
    document.body.appendChild(modal);
    pressEscape();
    expect(stopAgentMock).not.toHaveBeenCalled();
  });

  it("流式中 + 确认弹窗(.confirm-dialog-overlay)打开 → 不抢", async () => {
    seedTabs(1);
    render(<App />);
    await flushBoot();
    useStore.setState({ llmStreaming: true });
    const modal = document.createElement("div");
    modal.className = "confirm-dialog-overlay";
    document.body.appendChild(modal);
    pressEscape();
    expect(stopAgentMock).not.toHaveBeenCalled();
  });

  // v2.3.3 review R1:全局 Esc 的局部语义豁免 —— 这些场景的 Esc 在
  // bubble/target 阶段有自有 handler,capture 的 preventDefault
  // 挡不住它们,不豁免会一次按键双生效(误停 LLM 回合)。
  it("流式中 + 焦点在 tab 重命名输入框(input)→ 不 stop", async () => {
    seedTabs(1);
    render(<App />);
    await flushBoot();
    useStore.setState({ llmStreaming: true });
    const input = document.createElement("input");
    input.className = "tab-strip-tab-rename-input";
    document.body.appendChild(input);
    try {
      input.focus();
      const ev = pressEscape();
      expect(stopAgentMock).not.toHaveBeenCalled();
      expect(ev.defaultPrevented).toBe(false);
    } finally {
      input.remove();
    }
  });

  it("流式中 + IME 合成中(isComposing)→ 不 stop", async () => {
    seedTabs(1);
    render(<App />);
    await flushBoot();
    useStore.setState({ llmStreaming: true });
    const ev = new KeyboardEvent("keydown", {
      key: "Escape",
      bubbles: true,
      cancelable: true,
    });
    // jsdom 不支持构造器传 isComposing,挂到实例上(守卫读同名属性)。
    Object.defineProperty(ev, "isComposing", { value: true });
    window.dispatchEvent(ev);
    expect(stopAgentMock).not.toHaveBeenCalled();
    expect(ev.defaultPrevented).toBe(false);
  });

  it("流式中 + TaskPanel 打开(焦点在面板内)→ 不 stop", async () => {
    seedTabs(1);
    render(<App />);
    await flushBoot();
    useStore.setState({ llmStreaming: true });
    const panel = document.createElement("div");
    panel.className = "task-panel";
    const btn = document.createElement("button");
    panel.appendChild(btn);
    document.body.appendChild(panel);
    try {
      btn.focus();
      const ev = pressEscape();
      expect(stopAgentMock).not.toHaveBeenCalled();
      expect(ev.defaultPrevented).toBe(false);
    } finally {
      panel.remove();
    }
  });

  // v2.3.3 review R2:AppMenu / ModelSwitcher 下拉打开时 Esc = 关菜单,
  // 与 modal 同款「存在即放行」——不豁免会双生效(菜单关了 + 回合被误停)。
  // .app-menu 仅在菜单打开时挂载(AppMenu / ModelSwitcher 同),种 div
  // 模拟下拉打开态即可,不必渲染整个菜单组件。
  it("流式中 + AppMenu/ModelSwitcher 下拉打开(.app-menu 已挂载)→ 不 stop、不 preventDefault", async () => {
    seedTabs(1);
    render(<App />);
    await flushBoot();
    useStore.setState({ llmStreaming: true });
    const menu = document.createElement("div");
    menu.className = "app-menu";
    document.body.appendChild(menu);
    try {
      const ev = pressEscape();
      expect(stopAgentMock).not.toHaveBeenCalled();
      expect(ev.defaultPrevented).toBe(false);
    } finally {
      menu.remove();
    }
  });
});

// ─── 浮层打开时全局热键整体让位(2026-11-16 产品裁决)────────────────
// 契约:模态浮层(App 级 portal 的待处理抽屉 / 窄窗 Agent 浮层)打开时,
// App 级全局热键**整体让位** —— Escape 与数字应答由浮层自己处理,后台
// tab 的 ⌘1-⌘9 / ⌘W / ⌘T 等一律不触发。顶栏鼠标导航走 pointer 路径,
// 不受 keydown 早退影响,因此不为了「还能点顶栏」而放行后台热键。
// 这里锁住最容易被误放行的两条:⌘1(切后台 tab)与 ⌘W(关 tab / 弹退出)。
describe("App.tsx 浮层打开时全局热键让位", () => {
  const stopAgentMock = vi.mocked(stopAgent);

  /** 种一个浮层根节点(与真实 DOM 同 class);返回清理函数。 */
  function mountOverlay(className: string, testId: string): () => void {
    const el = document.createElement("div");
    el.className = className;
    el.setAttribute("data-testid", testId);
    document.body.appendChild(el);
    return () => el.remove();
  }

  afterEach(() => {
    document
      .querySelectorAll('[data-testid^="fake-overlay-"]')
      .forEach((el) => el.remove());
    useStore.setState({ llmStreaming: false });
  });

  const overlays = [
    ["待处理抽屉", "pending-drawer-overlay", "fake-overlay-pending-drawer"],
    ["窄窗 Agent 浮层", "agents-sidebar--overlay", "fake-overlay-agents-sidebar"],
  ] as const;

  for (const [label, className, testId] of overlays) {
    it(`${label}打开时 ⌘2 不切后台 tab、⌘W 不关 tab 也不弹退出确认`, async () => {
      const ids = seedTabs(2);
      render(<App />);
      await flushBoot();
      // 焦点在 shell:不放行早退的话,⌘W 会走「关 pane / 关 tab」分支。
      focusTerminalOverlay();
      const removeOverlay = mountOverlay(className, testId);
      try {
        const closeCallsBefore = mockedCloseShellSession.mock.calls.length;
        // ⌘2 = 切到第二个 tab:不早退时 activeTabId 会立刻变成 ids[1]。
        fireEvent.keyDown(window, { key: "2", metaKey: true });
        await act(async () => {});
        expect(useStore.getState().terminal.activeTabId).toBe(ids[0]);

        const wEvent = new KeyboardEvent("keydown", {
          key: "w",
          metaKey: true,
          bubbles: true,
          cancelable: true,
        });
        window.dispatchEvent(wEvent);
        await act(async () => {});
        // 让位 = 不吞按键(overlay / 浏览器默认行为仍可处理)。
        expect(wEvent.defaultPrevented).toBe(false);
        expect(getCurrentConfirm()).toBeNull();
        expect(mockedCloseShellSession.mock.calls.length).toBe(closeCallsBefore);
        expect(useStore.getState().terminal.tabs.map((t) => t.id)).toEqual(ids);
      } finally {
        removeOverlay();
      }
    });

    it(`${label}打开时 Escape 归浮层(Esc 不停流式回合)`, async () => {
      seedTabs(1);
      render(<App />);
      await flushBoot();
      useStore.setState({ llmStreaming: true });
      const removeOverlay = mountOverlay(className, testId);
      try {
        const ev = new KeyboardEvent("keydown", {
          key: "Escape",
          bubbles: true,
          cancelable: true,
        });
        window.dispatchEvent(ev);
        expect(stopAgentMock).not.toHaveBeenCalled();
        expect(ev.defaultPrevented).toBe(false);
      } finally {
        removeOverlay();
      }
    });
  }

  it("浮层卸载后 ⌘2 立即恢复(早退不是常驻接管)", async () => {
    const ids = seedTabs(2);
    render(<App />);
    await flushBoot();
    const removeOverlay = mountOverlay("pending-drawer-overlay", "fake-overlay-pending-drawer");
    fireEvent.keyDown(window, { key: "2", metaKey: true });
    await act(async () => {});
    expect(useStore.getState().terminal.activeTabId).toBe(ids[0]);
    removeOverlay();
    fireEvent.keyDown(window, { key: "2", metaKey: true });
    await act(async () => {});
    expect(useStore.getState().terminal.activeTabId).toBe(ids[1]);
  });
});

// ─── Windows 热键形态(Phase 3a,2026-08-24)────────────────────────────
// 平台 helper(src/lib/platform.ts)每次调用现查 detectOsFlavor,stub
// process.platform = "win32" 即可让 dispatcher 走 Windows 分支。
// macOS 形态的逐字节等价由上面全部既有用例锁定(process.platform =
// darwin 时 helper 判定 = 改造前字面条件)。
describe("App.tsx hotkey dispatcher — Windows 形态 (Phase 3a)", () => {
  const origPlatform = Object.getOwnPropertyDescriptor(process, "platform")!;

  beforeEach(() => {
    Object.defineProperty(process, "platform", {
      value: "win32",
      configurable: true,
    });
  });
  afterEach(() => {
    Object.defineProperty(process, "platform", origPlatform);
  });

  it("Ctrl+Shift+T creates a new tab (Windows ⌘T)", async () => {
    seedTabs(1);
    render(<App />);
    await flushBoot();
    fireEvent.keyDown(window, {
      key: "T",
      code: "KeyT",
      ctrlKey: true,
      shiftKey: true,
    });
    await act(async () => {});
    expect(useStore.getState().terminal.tabs.length).toBe(2);
  });

  it("⌘T (metaKey) does NOT create a tab on Windows", async () => {
    seedTabs(1);
    render(<App />);
    await flushBoot();
    fireEvent.keyDown(window, { key: "t", code: "KeyT", metaKey: true });
    await act(async () => {});
    expect(useStore.getState().terminal.tabs.length).toBe(1);
  });

  it("Ctrl+T (no shift) does NOT create a tab on Windows — 裸 Ctrl 透传 PTY", async () => {
    seedTabs(1);
    render(<App />);
    await flushBoot();
    fireEvent.keyDown(window, { key: "t", code: "KeyT", ctrlKey: true });
    await act(async () => {});
    expect(useStore.getState().terminal.tabs.length).toBe(1);
  });

  it("Ctrl+Shift+2 selects the SECOND tab (e.key 是符号,用 e.code 取数)", async () => {
    const ids = seedTabs(3);
    render(<App />);
    await flushBoot();
    // US 布局 Ctrl+Shift+2 → e.key "@",e.code "Digit2"
    fireEvent.keyDown(window, {
      key: "@",
      code: "Digit2",
      ctrlKey: true,
      shiftKey: true,
    });
    expect(useStore.getState().terminal.activeTabId).toBe(ids[1]);
  });

  it("Ctrl+Shift+[ cycles to the PREVIOUS tab (wraps)", async () => {
    const ids = seedTabs(3);
    render(<App />);
    await flushBoot();
    // US 布局 Ctrl+Shift+[ → e.key "{"
    fireEvent.keyDown(window, {
      key: "{",
      code: "BracketLeft",
      ctrlKey: true,
      shiftKey: true,
    });
    expect(useStore.getState().terminal.activeTabId).toBe(ids[2]);
  });

  it("Ctrl+Shift+= bumps font size up (e.key '+')", async () => {
    seedTabs(1);
    render(<App />);
    await flushBoot();
    const before = useStore.getState().fontSize;
    fireEvent.keyDown(window, {
      key: "+",
      code: "Equal",
      ctrlKey: true,
      shiftKey: true,
    });
    expect(useStore.getState().fontSize).toBe(before + 1);
  });

  it("Ctrl+Shift+- bumps font size down (e.key '_')", async () => {
    seedTabs(1);
    render(<App />);
    await flushBoot();
    const before = useStore.getState().fontSize;
    fireEvent.keyDown(window, {
      key: "_",
      code: "Minus",
      ctrlKey: true,
      shiftKey: true,
    });
    expect(useStore.getState().fontSize).toBe(before - 1);
  });

  it("Ctrl+Shift+D splits vertically (dir row;Windows 无 col 变体)", async () => {
    seedTabs(1);
    render(<App />);
    await flushBoot();
    fireEvent.keyDown(window, {
      key: "D",
      code: "KeyD",
      ctrlKey: true,
      shiftKey: true,
    });
    await act(async () => {});
    const tab = useStore.getState().terminal.tabs[0]!;
    expect(tab.layout.kind).toBe("split");
    if (tab.layout.kind === "split") {
      expect(tab.layout.dir).toBe("row");
    }
  });

  it("Ctrl+Shift+F toggles focus mode", async () => {
    seedTabs(1);
    useStore.setState({ viewMode: "split", lastActivePane: "chat" });
    render(<App />);
    await flushBoot();
    fireEvent.keyDown(window, {
      key: "F",
      code: "KeyF",
      ctrlKey: true,
      shiftKey: true,
    });
    expect(useStore.getState().viewMode).toBe("chat-focused");
  });
});

// ─── 2026-11-21 #242:待处理抽屉 × 导航 location 的迟到 effect ────────
// 与 AppMenu #196 / TabStrip #243 同构:导航提交帧抽屉开着(A)时,
// location 被动 effect 可能极端延迟到「手动关 A 再重开 B」之后才落
// 地,旧实现无条件 setPendingOpen(false) 会误关 B。导航入口故意走
// TabStrip 未安装 agent 的 launch 路径 —— 顶栏按钮全部带
// `setPendingOpen(false)` 的 pointer capture,会把 A 提前直接关掉,
// 造不出「提交帧仍开着 A」的时序。
describe("App.tsx 待处理抽屉 location guard (#242)", () => {
  beforeEach(async () => {
    const { invokeMock } = await import("../../test/setup");
    invokeMock.mockImplementation((cmd: string) =>
      cmd === "agents_list"
        ? Promise.resolve({
            agents: [
              { id: "opencode", display_name: "OpenCode", homepage: null, installed: false, version: null, install_methods: [], launch_command: "opencode" },
            ],
            warnings: [],
          })
        : Promise.resolve(undefined),
    );
  });

  /** 打开 launch 菜单并等未安装 agent 条目就绪(TabStrip 真实路径)。 */
  async function openLaunchMenu() {
    fireEvent.click(screen.getByTestId("tab-strip-new-menu"));
    await waitFor(() =>
      expect(screen.getByTestId("tab-strip-launch-opencode")).toBeTruthy(),
    );
  }

  it("抽屉已打开时提交的 committed navigation 仍必须关闭它", async () => {
    seedTabs(1);
    render(<App />);
    await flushBoot();
    await openLaunchMenu();
    await act(async () => {
      fireEvent.click(screen.getByTestId("pending-decisions-toggle"));
    });
    expect(screen.getByTestId("pending-decisions-drawer")).toBeInTheDocument();
    // 未安装 agent → navigate(settings/agents),location 在本 act 内提交,
    // act 退出时被动 effect 落地 —— 同帧打开 instance 被正常关闭。
    await act(async () => {
      fireEvent.click(screen.getByTestId("tab-strip-launch-opencode"));
      await Promise.resolve();
      await Promise.resolve();
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(screen.queryByTestId("pending-decisions-drawer")).toBeNull();
  });

  it("导航提交帧开着 A,迟到 effect 落地前重开 B:B 不被误关", async () => {
    seedTabs(1);
    render(<App />);
    await flushBoot();
    await openLaunchMenu();
    // 抽屉 A 打开(已 committed)。
    await act(async () => {
      fireEvent.click(screen.getByTestId("pending-decisions-toggle"));
    });
    expect(screen.getByTestId("pending-decisions-drawer")).toBeInTheDocument();
    // 确定性复现与 AppMenu/TabStrip 同款交错:App 内部自建 navigation
    // controller,测试无法注入子组件,这里借 Settings 挂载边界(本文件
    // 的 Settings mock,见文件顶部)把探针挂进 App 的提交周期 ——
    // navigate 提交的同一 commit 里,探针的 useLayoutEffect 先于 passive
    // effect flush 完成「关 A → 开 B」(被动 effect 按调度器任务排队,
    // layout 阶段的交错天然先于它落地)。
    // 注意不能在 act 回调里用 fireEvent 交错:作用域内更新被批处理合并
    // 成一个 commit,交失真(会变成 captured=B 的退化情形)。
    function SettingsInterleaver() {
      useLayoutEffect(() => {
        const toggle = screen.getByTestId("pending-decisions-toggle");
        toggle.click(); // 手动关 A
        toggle.click(); // 重开 B
      }, []);
      return null;
    }
    settingsLeafMock.mockImplementation(() => <SettingsInterleaver />);
    try {
      await act(async () => {
        // 非顶栏导航入口:未安装 agent 的 launch 导航(不动抽屉);
        // confirmLeave microtask 链与提交都在本 act 内完成,被动 effect
        // 在 act 退出前不 flush。
        fireEvent.click(screen.getByTestId("tab-strip-launch-opencode"));
        await Promise.resolve();
        await Promise.resolve();
        await Promise.resolve();
        await Promise.resolve();
      });
      // 迟到的上一帧 location effect(captured A)不得关掉新实例 B;
      // 旧实现无条件 setPendingOpen(false) → B 被误关 → 此断言红。
      expect(screen.getByTestId("pending-decisions-drawer")).toBeInTheDocument();
    } finally {
      settingsLeafMock.mockReset();
    }
  });
});

// ─── 2026-11-21 台账 233:窄窗 AgentsSidebar 真实结构锁定 ─────────────
// 浮层热键让位(App.tsx:1232-1233)依赖「关闭态不渲染
// .agents-sidebar--overlay 节点」这一结构事实; earlier 契约回归用合成
// 节点模拟浮层。这里用真实 <App /> + 真实 AgentsSidebar 锁
// closed/open/closed 三态结构,并让 ⌘2 让位/恢复走同一条真实 DOM。
//
// ⌘W 原生 no-op 约束:生产 macOS 上 ⌘W 由原生菜单 / Tauri
// close-requested 拦截器接管(App.tsx round-76 注释),JS keydown 只是
// 「浏览器会把事件冒泡上来」的 Chromium 兜底路径;jsdom 模拟的 keydown
// 只覆盖这条兜底路径,原生 no-op 不在模拟范围内,已在上方
// 「浮层打开时全局热键让位」用例锁定兜底语义。
describe("App.tsx 窄窗 AgentsSidebar 真实结构(台账 233)", () => {
  const originalWidth = window.innerWidth;

  afterEach(() => {
    Object.defineProperty(window, "innerWidth", { configurable: true, value: originalWidth });
  });

  it("关闭态缺失 overlay class、打开存在、关闭消失;热键让位随真实结构切换", async () => {
    Object.defineProperty(window, "innerWidth", { configurable: true, value: 800 });
    const ids = seedTabs(2);
    useStore.setState({ codingMode: true, agentsSidebarOpen: false });
    render(<App />);
    await flushBoot();

    // closed:只有 rail,DOM 里没有 overlay 节点(热键让位的选择器口径)。
    expect(screen.getByTestId("agents-sidebar-rail")).toBeInTheDocument();
    expect(document.querySelector(".agents-sidebar--overlay")).toBeNull();

    // open:真实浮层节点带 overlay class,⌘2 让位(不切后台 tab)。
    await act(async () => {
      fireEvent.click(screen.getByTestId("agents-sidebar-rail"));
    });
    expect(screen.getByTestId("agents-sidebar")).toHaveClass("agents-sidebar--overlay");
    fireEvent.keyDown(window, { key: "2", metaKey: true });
    await act(async () => {});
    expect(useStore.getState().terminal.activeTabId).toBe(ids[0]);

    // closed again:collapse 后 overlay 节点消失、rail 回位,⌘2 恢复。
    await act(async () => {
      fireEvent.click(screen.getByTestId("agents-sidebar-collapse"));
    });
    expect(document.querySelector(".agents-sidebar--overlay")).toBeNull();
    expect(screen.getByTestId("agents-sidebar-rail")).toBeInTheDocument();
    fireEvent.keyDown(window, { key: "2", metaKey: true });
    await act(async () => {});
    expect(useStore.getState().terminal.activeTabId).toBe(ids[1]);
  });
});
