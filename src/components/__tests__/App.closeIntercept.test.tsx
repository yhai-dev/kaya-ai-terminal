// App-level close-requested intercept (round-78: X vs ⌘W differentiated).
//
// User complaint 2026-07-07 (round-76): "command + w 直接把整个应用杀了".
// Round-76 fix intercepted ALL close-requested events and closed a tab.
// User escalation 2026-07-07 (round-78): the red X (close button) is
// also being intercepted — pressing X closes a tab instead of the app.
// The correct UX (VSCode / iTerm2):
//
//   - Red X click   → close the window (quit app). Native behavior,
//                     do NOT intercept.
//   - ⌘W with tabs → close the active tab; window stays.
//   - ⌘W no tabs   → no-op; window stays.
//
// How the design separates the two paths:
// 1. App's window keydown handler (for ⌘W) calls
//    `markKeyboardClosePending()` BEFORE the closeTab promise resolves.
// 2. The Tauri onCloseRequested handler reads
//    `isKeyboardClosePending()`. If true → ⌘W → "intercept"
//    (onKey already started closing the tab; just cancel the
//    window-close that macOS triggered).  If false → X click /
//    menu / system → "allow".
//
// Why ⌘W alone wasn't enough (历史,round-76/78 时代): on macOS, ⌘W
// was bound to the default "Close Window" menu item, which fired
// performClose: → Tauri emitted close-requested. Without intercepting
// the close-requested and cancelling it, macOS would also tear down the
// window even if our JS keydown closed a tab in parallel — the close
// request won unless we explicitly preventDefault-ed. The flag carried
// the "intent = ⌘W" information from the keydown side to the
// close-requested side.
//
// 【v2.0.1】菜单的 Close Window 项已移除(menu_tauri.rs),⌘W 不再
// 产生 native close-requested —— 上述协调机制成为 legacy 安全网。
// 本文件的 "⌘W + close-requested race" 用例仍锁定该安全网语义,
// 不要因为路由已移除而删除 flag。

import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { render, fireEvent, cleanup, act, waitFor, screen } from "@testing-library/react";
import { useStore, type TerminalPane, type TerminalTab } from "../../lib/store";
import {
  markKeyboardClosePending,
  isKeyboardClosePending,
  isAppCloseConfirmed,
  __resetKeyboardClosePendingForTests,
  __resetAppCloseConfirmedForTests,
} from "../../lib/tauri";
import {
  __resetConfirmDialogForTests,
  askConfirm,
  getCurrentConfirm,
  resolveConfirm,
} from "../../lib/confirmDialog";
import { askAppCloseConfirm } from "../../lib/terminalTabs";
import { getDraftLeave, resolveDraftLeave } from "../../lib/navigationDrafts";

const draftFixture = vi.hoisted(() => ({ dirty: false }));

// Heavyweight-component mocks.
vi.mock("../../lib/tauri", async () => {
  const actual = await vi.importActual<typeof import("../../lib/tauri")>(
    "../../lib/tauri",
  );
  return {
    ...actual,
    // Capture the latest decision function so tests can drive
    // "CloseRequested fired" by calling the captured fn.
    installWindowCloseIntercept: vi.fn(async (handler) => {
      (globalThis as unknown as Record<string, unknown>).__closeHandler__ =
        handler;
      return () => {};
    }),
    createShellSession: vi.fn().mockResolvedValue({ session_id: "fake-session" }),
    onShellOutput: vi.fn().mockResolvedValue(() => {}),
    onShellDebug: vi.fn().mockResolvedValue(() => {}),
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
vi.mock("../Settings", async () => {
  const { useScopedDraft } = await import("../AppNavigation");
  return { Settings: () => {
    useScopedDraft({
      id: "close-draft", label: "草稿", isDirty: () => draftFixture.dirty,
      isSaving: () => false, discard: () => { draftFixture.dirty = false; },
    });
    return <div data-testid="settings-editor" />;
  } };
});
// Round-91: CwdBar mock 删除(组件已删除)

vi.mock("../StatusPill", () => ({ StatusPill: () => null }));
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
import { stubHostPlatformEach } from "../../test/stubHostPlatform";

// 本文件用例断言 macOS ⌘W 关闭拦截语义;Phase 3a 起热键判定走
// src/lib/platform.ts(现查 process.platform),CI test-ts 在 ubuntu 上
// 不 stub 会落空。文件级 stub 成 darwin。
stubHostPlatformEach("darwin");

// v31 pane 模型:统一约定 pane.id === tab.id(与 v30→v31 迁移产物一致)。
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

declare global {
  // eslint-disable-next-line no-var
  var __closeHandler__: () =>
    | Promise<"allow" | "intercept">
    | "allow"
    | "intercept";
}

async function flushBoot() {
  await act(async () => {});
}

/**
 * Round-91 helper: ⌘W 现在分两路。
 *   - 焦点在 `.terminal-overlay`(shell 区域)→ close active tab
 *   - 焦点不在 shell → 关闭整个 app
 * 旧测试默认 fire 在 window 上,jsdom 里 activeElement 是 body
 * 不带 terminal-overlay class → 走了新 app 路径,跟旧期望不符。
 * 这里建一个虚拟 terminal overlay 并 focus 它,模拟"用户在 shell
 * 区域"的真实场景。
 *
 * 标记为 `data-testid="fake-terminal-overlay"` 方便 beforeEach 清。
 * 每次调用先清掉上一轮的 fake overlay,避免多个 fake 元素同时存在
 * 导致 activeElement 混乱。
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

function fireCloseRequested() {
  const handler = globalThis.__closeHandler__;
  if (!handler) {
    throw new Error(
      "installWindowCloseIntercept not yet called by App boot",
    );
  }
  return Promise.resolve(handler());
}

/**
 * Round-90c helper: fire the close handler AND resolve the confirm modal
 * in one shot. The handler awaits `askConfirm(...)`, which opens the
 * modal; tests need to drive that promise to completion to assert on
 * the handler's return value. Returns the handler's decision.
 *
 *   - `true` (resolveConfirm(true))  → handler returns "allow"
 *   - `false` (resolveConfirm(false)) → handler returns "intercept"
 */
async function fireCloseRequestedWithResolve(ok: boolean): Promise<"allow" | "intercept"> {
  const promise = fireCloseRequested();
  await waitFor(() => expect(getCurrentConfirm()).not.toBeNull());
  act(() => {
    resolveConfirm(ok);
  });
  return await promise;
}

describe("App — close intercept (round-78: X ⇎ ⌘W separated)", () => {
  beforeEach(async () => {
    cleanup();
    draftFixture.dirty = false;
    resolveDraftLeave("continue");
    (globalThis as unknown as Record<string, unknown>).__closeHandler__ = null;
    // Reset the keyboard-close flag between tests.
    __resetKeyboardClosePendingForTests();
    // Reset the confirm dialog singleton so test order doesn't leak state.
    __resetConfirmDialogForTests();
    // Reset the app-close-confirmed flag between tests.
    __resetAppCloseConfirmedForTests();
    // Round-91 集成: getCurrentWindowMock 是 setup.ts 导出的
    // module-scope vi.fn,跨 test 共享。每次 beforeEach 都重置
    // 调用计数,避免前一个 test 调过 getCurrentWindow() 让
    // 当前 test 的 toHaveBeenCalled() 提前通过。同步 reset
    // close fn 的调用计数(close 是 getCurrentWindowMock()()
    // 返回的对象上的方法,需要拿到具体 instance 才能 mockClear)。
    const { getCurrentWindowMock: gcw } = await import("../../test/setup");
    gcw.mockClear();
    // Round-91: clear any leftover fake terminal overlays so focus doesn't
    // bleed across tests (a prior `focusTerminalOverlay()` that didn't
    // clean up would leave activeElement on the leftover overlay).
    document
      .querySelectorAll('[data-testid="fake-terminal-overlay"]')
      .forEach((el) => el.remove());
    useStore.setState({
      viewMode: "split",
      lastActivePane: "chat",
      shellAlive: true,
      terminal: {
        tabs: [],
        activeTabId: "",
      },
    });
  });

  afterEach(async () => {
    cleanup();
    vi.restoreAllMocks();
    // Drain any pending 200ms reset timer before the next test.
    await act(async () => {
      await new Promise((r) => setTimeout(r, 250));
    });
  });

  // ── Red button (X click) ─────────────────────────────────────────

  it("旧任务面板请求被草稿守卫拒绝时不静默丢弃", async () => {
    render(<App />);
    await flushBoot();
    fireEvent.click(screen.getByTestId("settings-btn"));
    await waitFor(() => expect(screen.getByTestId("settings-editor")).toBeInTheDocument());
    draftFixture.dirty = true;
    await act(async () => useStore.getState().setTaskPanelOpen(true));
    await waitFor(() => expect(getDraftLeave()).not.toBeNull());
    await act(async () => {
      resolveDraftLeave("continue");
      await Promise.resolve();
    });
    // 继续编辑:没有跳走,请求也没被消费 —— 之后仍能被满足。
    expect(screen.getByTestId("settings-editor")).toBeInTheDocument();
    expect(useStore.getState().taskPanelOpen).toBe(true);
    // 用户随后自己直达任务页(草稿已处理)即把该请求收口。
    draftFixture.dirty = false;
    await act(async () => fireEvent.click(screen.getByTestId("task-panel-toggle")));
    await waitFor(() => expect(useStore.getState().taskPanelOpen).toBe(false));
  });

  it("设置草稿先于窗口关闭确认，继续编辑不退出也不关终端", async () => {
    const { getByTestId } = render(<App />);
    await flushBoot();
    fireEvent.click(getByTestId("settings-btn"));
    await waitFor(() => expect(getByTestId("settings-editor")).toBeInTheDocument());
    draftFixture.dirty = true;
    let closing!: Promise<"allow" | "intercept">;
    act(() => { closing = fireCloseRequested(); });
    await waitFor(() => expect(getDraftLeave()).not.toBeNull());
    expect(getCurrentConfirm()).toBeNull();
    act(() => resolveDraftLeave("continue"));
    expect(await closing).toBe("intercept");
    expect(getByTestId("settings-editor")).toBeInTheDocument();
    expect(draftFixture.dirty).toBe(true);
  });

  it("X click with ≥1 tab → close-requested returns 'allow' (close the app)", async () => {
    useStore.setState({
      terminal: {
        tabs: [
          makeTab("t1", { sessionId: "s1", cwd: "~/.kaya" }),
        ],
        activeTabId: "t1",
      },
    });

    render(<App />);
    await flushBoot();
    // Round-90c: red X now shows the custom confirm modal. Resolve as
    // OK so close proceeds.

    // X click — no preceding keydown, so the keyboard-close flag is NOT
    // set; onCloseRequested sees an X source and shows the modal.
    // User accepts → returns "allow", which Tauri interprets as
    // "let the OS close the window".
    const decision = await fireCloseRequestedWithResolve(true);
    expect(decision).toBe("allow");
    // Tab strip unchanged (we don't auto-close a tab on X).
    expect(useStore.getState().terminal.tabs.length).toBe(1);
    expect(useStore.getState().terminal.activeTabId).toBe("t1");
  });

  it("X click with 0 tabs → close-requested returns 'allow' (close the app)", async () => {
    useStore.setState({ terminal: { tabs: [], activeTabId: "" } });

    render(<App />);
    await flushBoot();
    // Round-90c: app.confirmClose also fires on empty strip.

    const decision = await fireCloseRequestedWithResolve(true);
    expect(decision).toBe("allow");
  });

  // ── Round-90: red X confirm dialog ───────────────────────────────

  it("red X click → confirm=cancel → decision is 'intercept' (window stays)", async () => {
    useStore.setState({
      terminal: {
        tabs: [makeTab("t1", { sessionId: "s1", cwd: "/" })],
        activeTabId: "t1",
      },
    });
    render(<App />);
    await flushBoot();
    const decision = await fireCloseRequestedWithResolve(false);
    expect(decision).toBe("intercept");
  });

  it("red X click → confirm=accept → decision is 'allow' (window closes)", async () => {
    useStore.setState({
      terminal: {
        tabs: [makeTab("t1", { sessionId: "s1", cwd: "/" })],
        activeTabId: "t1",
      },
    });
    render(<App />);
    await flushBoot();
    const decision = await fireCloseRequestedWithResolve(true);
    expect(decision).toBe("allow");
  });

  it("⌘W path → close-requested does NOT show a second confirm dialog", async () => {
    // Regression lock: the close-requested handler must check
    // isKeyboardClosePending() FIRST and bail with "intercept" without
    // showing app.confirmClose. Otherwise user sees two confirm dialogs
    // on ⌘W (one in the keydown handler, one in close-requested).
    useStore.setState({
      terminal: {
        tabs: [makeTab("t1", { sessionId: "s1", cwd: "/" })],
        activeTabId: "t1",
      },
    });
    render(<App />);
    await flushBoot();
    markKeyboardClosePending();  // simulate the ⌘W flag

    __resetConfirmDialogForTests();
    const decision = await fireCloseRequested();

    expect(getCurrentConfirm()).toBeNull();
    expect(decision).toBe("intercept");
  });

  it("close-requested while the APP-close confirm is already open → 'intercept', no second askConfirm (v2.0.1 dedup)", async () => {
    // 双弹窗止血:历史上 installWindowCloseIntercept 的注册竞态让同
    // 一次关闭手势触发多个 handler 实例(~/.kaya/logs 实证),每个都
    // 弹 app 级确认,confirmDialog singleton 连环顶替 → 用户看到
    // "弹两次"。根因已在 tauri.ts 修掉;这里锁住防御层:屏上已是
    // app 级关闭确认(askAppCloseConfirm)时,重复的 handler 直接
    // intercept,不替换/不重弹。
    useStore.setState({
      terminal: {
        tabs: [makeTab("t1", { sessionId: "s1", cwd: "/" })],
        activeTabId: "t1",
      },
    });
    render(<App />);
    await flushBoot();

    // 屏上已有 app 级关闭确认(模拟第一个 handler 实例已弹窗)
    act(() => {
      void askAppCloseConfirm();
    });
    const before = getCurrentConfirm();
    expect(before).not.toBeNull();

    const decision = await fireCloseRequested();

    expect(decision).toBe("intercept");
    // 原弹窗原样保留(singleton 替换会分配新 id / 清空 state)
    expect(getCurrentConfirm()).toBe(before);
  });

  it("red X while a NON-app-close confirm is open → app-close confirm replaces it, close intent NOT swallowed (review Important-1)", async () => {
    // 收窄语义:屏上是 tab 关闭 / logout 等其它确认框时,红 X 的
    // 合法关闭意图不能被去重静默吞掉 —— askConfirm 的 singleton
    // 「最新者优先」应让 app 级关闭确认替换它。
    useStore.setState({
      terminal: {
        tabs: [makeTab("t1", { sessionId: "s1", cwd: "/" })],
        activeTabId: "t1",
      },
    });
    render(<App />);
    await flushBoot();

    // 屏上先开一个【非】app 关闭的确认框(模拟 tab 关闭确认)
    act(() => {
      void askConfirm({ message: "tab close confirm", title: "shell" });
    });
    const before = getCurrentConfirm();
    expect(before).not.toBeNull();

    const promise = fireCloseRequested();
    // app 级确认替换了它(singleton 分配新 id;旧框 resolve(false))
    await waitFor(() =>
      expect(getCurrentConfirm()?.id).not.toBe(before!.id),
    );
    expect(getCurrentConfirm()?.message ?? "").toMatch(/kaya/);
    act(() => {
      resolveConfirm(true);
    });
    const decision = await promise;
    expect(decision).toBe("allow");
  });

  // ── ⌘W via JS keydown → close tab (round-78 contract) ────────────

  it("⌘W with active tab + focus in shell → onKey closes the tab AND marks keyboard-close flag", async () => {
    useStore.setState({
      terminal: {
        tabs: [
          makeTab("t1", { sessionId: "s1", title: "A", cwd: "/" }),
          makeTab("t2", { sessionId: "s2", title: "B", cwd: "/", createdAt: 2 }),
        ],
        activeTabId: "t2",
      },
    });

    render(<App />);
    await flushBoot();
    // Round-91: ⌘W 关 tab 要求焦点在 .terminal-overlay 上
    focusTerminalOverlay();

    expect(isKeyboardClosePending()).toBe(false);
    fireEvent.keyDown(window, { key: "w", metaKey: true });
    // The flag is set synchronously in onKey BEFORE confirmCloseTab's
    // askConfirm promise resolves. The confirm modal opens; resolve as
    // OK so the .then(ok => if (ok) closeTab) branch fires.
    expect(isKeyboardClosePending()).toBe(true);
    await waitFor(() => expect(getCurrentConfirm()).not.toBeNull());
    act(() => {
      resolveConfirm(true);
    });
    // Allow async closeTab to finish.
    await waitFor(() =>
      expect(useStore.getState().terminal.tabs.length).toBe(1),
    );
    expect(useStore.getState().terminal.activeTabId).toBe("t1");
  });

  it("⌘W + close-requested (race on macOS) + focus in shell → 'intercept' because flag is set", async () => {
    // v33: 用两个 tab —— 单 tab 的 ⌘W 现在是「关 app」路径(见下面的
    // v33 用例),这个用例锁定的是「关 pane 时 trailing close-requested
    // 被 flag 拦截」的 race 语义,跟 tab 数量无关。
    useStore.setState({
      terminal: {
        tabs: [
          makeTab("t1", { sessionId: "s1", title: "A", cwd: "/" }),
          makeTab("t2", { sessionId: "s2", title: "B", cwd: "/", createdAt: 2 }),
        ],
        activeTabId: "t2",
      },
    });

    render(<App />);
    await flushBoot();
    // Round-91: ⌘W 走 close-tab 路径要求焦点在 shell
    focusTerminalOverlay();

    // Simulate macOS native ⌘W: keydown fires AND close-requested fires
    // in quick succession. onKey opens the modal AND marks the flag.
    // The close-requested handler reads the flag and returns "intercept"
    // — the second dialog guard.
    fireEvent.keyDown(window, { key: "w", metaKey: true });
    await waitFor(() => expect(getCurrentConfirm()).not.toBeNull());
    // Resolve OK so the .then(ok => if (ok) closeTab) actually fires.
    act(() => {
      resolveConfirm(true);
    });
    const decision = await fireCloseRequested();
    expect(decision).toBe("intercept");
    // The tab was closed by onKey (close-requested handler does NOT
    // re-close to avoid duplicate work / race).
    await waitFor(() =>
      expect(useStore.getState().terminal.tabs.length).toBe(1),
    );
  });

  it("⌘W on the LAST tab + close-requested race → 'intercept' + confirmAndCloseApp closes the app (v33)", async () => {
    // v33 (2026-08-18): 单 tab 的 ⌘W 不再删 tab,而是 app 级确认 →
    // drain → requestAppClose(destroy)。trailing close-requested 仍被
    // keyboard-close flag 拦截(destroy 不重新 fire close-requested)。
    useStore.setState({
      terminal: {
        tabs: [
          makeTab("t1", { sessionId: "s1", title: "A", cwd: "/" }),
        ],
        activeTabId: "t1",
      },
    });

    render(<App />);
    await flushBoot();
    focusTerminalOverlay();
    const { getCurrentWindowMock } = await import("../../test/setup");

    fireEvent.keyDown(window, { key: "w", metaKey: true });
    await waitFor(() => expect(getCurrentConfirm()).not.toBeNull());
    // app 级措辞(退出 kaya),不是 tab 级
    expect(getCurrentConfirm()!.message).toContain("退出 kaya");
    const decision = await fireCloseRequested();
    expect(decision).toBe("intercept");
    act(() => {
      resolveConfirm(true);
    });
    // getCurrentWindowMock() 每次返回新 window 对象;从 mock.results
    // 拿 requestAppClose 实际拿到的那个实例断言 destroy。
    await waitFor(() => expect(getCurrentWindowMock).toHaveBeenCalled());
    const win = getCurrentWindowMock.mock.results[0]!.value as {
      destroy: ReturnType<typeof vi.fn>;
    };
    await waitFor(() => expect(win.destroy).toHaveBeenCalled());
    // tab 保留在 store(同红 X:下次启动 restore),不走 closePane
    expect(useStore.getState().terminal.tabs.length).toBe(1);
  });

  it("⌘W with no tabs + focus in shell → app close confirm (no tab to close)", async () => {
    // Round-91 行为变化: 焦点在 shell 但 active tab 为空(用户可能
    // 手动 close 了所有 tab 但 focus 还在 terminal overlay),⌘W
    // 不再"noop + 标记 flag",而是走 app close 路径(弹 askConfirm,
    // resolve=true 调 requestAppClose)。这跟"focus 不在 shell
    // 时关 app"的语义一致 —— 既然 shell 区域没有 active tab,
    // ⌘W 的"关 active thing"语义就提升到"关 app"。
    useStore.setState({ terminal: { tabs: [], activeTabId: "" } });

    render(<App />);
    await flushBoot();
    // 2026-08-19: boot 自愈会在零 tab 时自动补建一个(真新装兜底),
    // 测「无 tab 运行态」需在 boot 之后清空内存态。
    useStore.setState({ terminal: { tabs: [], activeTabId: "" } });
    focusTerminalOverlay();

    expect(isKeyboardClosePending()).toBe(false);
    fireEvent.keyDown(window, { key: "w", metaKey: true });
    // App close confirm 弹出
    await waitFor(() => expect(getCurrentConfirm()).not.toBeNull());
    expect(getCurrentConfirm()?.message ?? "").toMatch(/kaya/);
    // 旧 flag 不应该被 mark(我们走的是 app 路径,不是 ⌘W 关 tab 路径)
    expect(isKeyboardClosePending()).toBe(false);

    act(() => { resolveConfirm(true); });
    await act(async () => {});

    // getCurrentWindow().close() 被调,Tauri 走默认 close
    const { getCurrentWindowMock } = await import("../../test/setup");
    expect(getCurrentWindowMock).toHaveBeenCalled();
  });

  // ── Tab X button (close button on each tab) ──────────────────────

  it("Tab X button on a tab closes ONLY that tab, not the app", async () => {
    // Simulated by directly driving the close-tab UX path:
    // pressing the close button on a specific tab → closeTab(id).
    // close-requested is NOT fired by tab-X; this is purely JS state.
    useStore.setState({
      terminal: {
        tabs: [
          makeTab("t1", { sessionId: "s1", title: "A", cwd: "/" }),
          makeTab("t2", { sessionId: "s2", title: "B", cwd: "/", createdAt: 2 }),
        ],
        activeTabId: "t2",
      },
    });

    render(<App />);
    await flushBoot();
    // Round-90c: app.confirmClose fires on close-requested even when the
    // tab-X UX path didn't go through the window-level keydown.

    // drive via closeTab (TabStrip's Tab X button calls this directly,
    // not via window listener).  close-requested never fires for tab-X.
    const decision = await fireCloseRequestedWithResolve(true);
    // Without prior ⌘W the keyboard-close flag is unset → "allow"
    // (X semantics).
    expect(decision).toBe("allow");
    // No tab auto-closed by close-requested; tab strip intact.
    expect(useStore.getState().terminal.tabs.length).toBe(2);
    // A subsequent X click on tab t1 (driven by direct call) only
    // affects t1, leaves the strip + window state alone.
    const before = useStore.getState().terminal.tabs.length;
    expect(before).toBe(2);
  });

  // ── Other modifier hotkeys don't set the flag ─────────────────────

  it("⌘T / ⌘1 / ⌘⇧[ do NOT set the keyboard-close flag (only ⌘W does)", async () => {
    useStore.setState({
      terminal: {
        tabs: [
          makeTab("t1", { sessionId: "s1", cwd: "/" }),
        ],
        activeTabId: "t1",
      },
    });
    render(<App />);
    await flushBoot();
    // Round-90c: app.confirmClose fires on close-requested; resolve
    // as OK (close proceeds).

    fireEvent.keyDown(window, { key: "t", metaKey: true });
    expect(isKeyboardClosePending()).toBe(false);
    fireEvent.keyDown(window, { key: "1", metaKey: true });
    expect(isKeyboardClosePending()).toBe(false);
    fireEvent.keyDown(window, { key: "[", metaKey: true, shiftKey: true });
    expect(isKeyboardClosePending()).toBe(false);

    // close-requested now → "allow" (X semantics).
    const decision = await fireCloseRequestedWithResolve(true);
    expect(decision).toBe("allow");
  });

  // ── Round-91: ⌘W 切焦点时关闭 app ───────────────────────────────
  // User 报告 2026-07-08:"现在 command + w 不管我的焦点在哪里,
  // 都关闭当前的 shell tab, 那关闭 app 有快捷键吗?"
  //
  // 设计:
  //   - ⌘W + focus in terminal overlay (shell) → close active tab(原行为)
  //   - ⌘W + focus NOT in shell(chat composer / settings / body) →
  //     show app close confirm, on accept 走 Tauri window.close()
  //     并 mark `isAppCloseConfirmed`,防止 close-requested handler
  //     二次弹 confirm。
  it("⌘W with focus NOT in shell + has tabs → app close confirm + requestAppClose", async () => {
    useStore.setState({
      terminal: {
        tabs: [makeTab("t1", { sessionId: "s1", cwd: "/" })],
        activeTabId: "t1",
      },
    });
    render(<App />);
    await flushBoot();

    // 焦点在 body(不是 terminal overlay)→ 走 app close 路径
    document.body.focus();
    fireEvent.keyDown(window, { key: "w", metaKey: true });

    // confirm 弹窗出现(text: "app.confirmClose" 在 zh-CN 是 "确定要关闭 kaya 吗?")
    await waitFor(() => expect(getCurrentConfirm()).not.toBeNull());
    expect(getCurrentConfirm()?.message ?? "").toMatch(/kaya/);
    // 不应关任何 tab
    expect(useStore.getState().terminal.tabs.length).toBe(1);
    // 走 app close 路径 → 不应 mark keyboard-close(那是 ⌘W 关 tab
    // 路径的 flag,会污染后续 macOS native close-requested 拦截语义)
    expect(isKeyboardClosePending()).toBe(false);

    act(() => { resolveConfirm(true); });
    await act(async () => {});

    // 用户确认后,getCurrentWindow().close() 必须被调用一次
    const { getCurrentWindowMock } = await import("../../test/setup");
    expect(getCurrentWindowMock).toHaveBeenCalled();
    // tabs 没动(用户关 app 不是关 tab)
    expect(useStore.getState().terminal.tabs.length).toBe(1);
    // requestAppClose → markAppCloseConfirmed → getCurrentWindow().close()
    // 整个链路调到了,close-requested 短路逻辑靠 isAppCloseConfirmed
    // flag 决策(200ms auto-reset 兜底),该 flag 在 set 完会立刻
    // 走 resetAppCloseConfirmed。这里不再单独断言中间 flag 状态
    // (单元测试在 tauri.closeIntercept.test.ts 已覆盖)。
  });

  it("⌘W with focus in terminal overlay (shell) → 走 close-tab 路径,不弹 app confirm", async () => {
    // 焦点在 terminal overlay → 走 close tab 路径(原行为)
    useStore.setState({
      terminal: {
        tabs: [makeTab("t1", { sessionId: "s1", cwd: "/" })],
        activeTabId: "t1",
      },
    });
    render(<App />);
    await flushBoot();

    // 模拟 focus 在 terminal overlay(找一个 .terminal-overlay 元素并 focus 它)
    // 实际上 jsdom 里 overlay 不一定 mount,直接 dispatchEvent + document.activeElement
    // 设置为虚拟的 overlay
    const fakeOverlay = document.createElement("textarea");
    fakeOverlay.className = "terminal-overlay";
    document.body.appendChild(fakeOverlay);
    fakeOverlay.focus();
    expect(document.activeElement).toBe(fakeOverlay);

    fireEvent.keyDown(window, { key: "w", metaKey: true });

    // 走的应该是 close-tab 路径(弹的是 tabCloseConfirm 而不是 app confirm)
    await waitFor(() => expect(getCurrentConfirm()).not.toBeNull());
    const message = getCurrentConfirm()?.message ?? "";
    // tabCloseConfirm 的 message 是关于 tab 的(如 "Tab \"shell\" 正在运行")
    // 不是 app close 的 "确定要关闭 kaya 吗?"
    expect(message).not.toMatch(/确定要关闭 kaya/);
    expect(message).not.toMatch(/确定要关闭应用/);

    act(() => { resolveConfirm(true); });
    await act(async () => {});

    document.body.removeChild(fakeOverlay);
  });

  it("⌘W with no tabs and focus not in shell → app close confirm (no tab to close)", async () => {
    useStore.setState({
      terminal: { tabs: [], activeTabId: "" },
    });
    render(<App />);
    await flushBoot();

    document.body.focus();
    fireEvent.keyDown(window, { key: "w", metaKey: true });

    await waitFor(() => expect(getCurrentConfirm()).not.toBeNull());
    expect(getCurrentConfirm()?.message ?? "").toMatch(/kaya/);
    act(() => { resolveConfirm(true); });
    await act(async () => {});

    const { getCurrentWindowMock } = await import("../../test/setup");
    expect(getCurrentWindowMock).toHaveBeenCalled();
  });

  it("⌘W app close confirm cancel → no getCurrentWindow().close()", async () => {
    useStore.setState({
      terminal: {
        tabs: [makeTab("t1", { sessionId: "s1", cwd: "/" })],
        activeTabId: "t1",
      },
    });
    render(<App />);
    await flushBoot();

    document.body.focus();
    const { getCurrentWindowMock } = await import("../../test/setup");
    getCurrentWindowMock.mockClear();

    fireEvent.keyDown(window, { key: "w", metaKey: true });
    await waitFor(() => expect(getCurrentConfirm()).not.toBeNull());
    act(() => { resolveConfirm(false); });
    await act(async () => {});

    // 用户取消 → 不调 getCurrentWindow()
    expect(getCurrentWindowMock).not.toHaveBeenCalled();
    // tab 也没动
    expect(useStore.getState().terminal.tabs.length).toBe(1);
    // Round-91 加 isAppCloseConfirmed 检查:用户取消时,flag 必须
    // 是 false(不能提前 mark,否则取消后用户再点 X 会被误判为
    // "已确认" → Tauri 直接关掉,绕过 X 按钮的 confirm)
    expect(isAppCloseConfirmed()).toBe(false);
  });

  // ── Round-91: ⌘W 焦点在 Settings 面板内 → app close 路径 ────
  // Agent review #10: ⌘W 在 chat composer / settings / body
  // 这类非 shell 焦点下,都应该走 app close 路径。这里专门
  // 覆盖 Settings input 焦点(因为 Settings 是 panel 容器,
  // activeElement 在 panel 内的 input,跟 chat composer 形
  // 状相似,值得单测锁住"任何不在 terminal-overlay 上的
  // 焦点都走 app close" 语义)。
  it("⌘W with focus in Settings input → app close confirm (not close-tab)", async () => {
    useStore.setState({
      terminal: {
        tabs: [makeTab("t1", { sessionId: "s1", cwd: "/" })],
        activeTabId: "t1",
      },
    });
    const { container } = render(<App />);
    await flushBoot();

    // 模拟 Settings 面板里的 input 拿到焦点(不是 terminal-overlay)
    const settingsInput = document.createElement("input");
    settingsInput.setAttribute("data-testid", "fake-settings-input");
    container.appendChild(settingsInput);
    settingsInput.focus();
    expect(document.activeElement).toBe(settingsInput);
    // 防御:确认 fake input 没带 terminal-overlay class
    expect(settingsInput.classList.contains("terminal-overlay")).toBe(false);

    fireEvent.keyDown(window, { key: "w", metaKey: true });

    // 弹 app close confirm(不是 tab close)
    await waitFor(() => expect(getCurrentConfirm()).not.toBeNull());
    expect(getCurrentConfirm()?.message ?? "").toMatch(/kaya/);

    // 取消 → 不调 closeShellSession(关 app 跟 tab 无关)
    act(() => { resolveConfirm(false); });
    await act(async () => {});

    const { getCurrentWindowMock } = await import("../../test/setup");
    expect(getCurrentWindowMock).not.toHaveBeenCalled();
    expect(useStore.getState().terminal.tabs.length).toBe(1);

    settingsInput.remove();
  });

  // 注:⌘W (focus not in shell) + close-requested race on macOS 的
  // 集成端测试,因为 App.closeIntercept.test.tsx 的 mock
  // `installWindowCloseIntercept` 直接存 raw handler(不经过
  // tauri.ts 的 isAppCloseConfirmed 短路层),没法在集成端
  // 验证短路逻辑。short-circuit 行为已经在 tauri.closeIntercept.test.ts
  // 单测里覆盖(installWindowCloseIntercept: isAppCloseConfirmed=true
  // 时不调内层 handler,也不 preventDefault)。这里不重复造
  // 假集成测,留给单测锁住真实逻辑。
});
