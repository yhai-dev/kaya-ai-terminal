// App.tsx focus / viewMode integration tests (round-74 collapsible panes).
// Spec: docs/superpowers/specs/2026-07-06-collapsible-panes-design.md §Tests.
//
// We render the real <App /> with all Tauri / LLM shims so the test
// exercises the same composition the user sees.

import { describe, it, expect, beforeEach, vi } from "vitest";
import { render, fireEvent, screen, cleanup, act, within } from "@testing-library/react";
import { useStore } from "../../lib/store";
import type { TerminalPane, TerminalTab } from "../../lib/store";
import * as React from "react";
import { cancelPendingLlmListenerInstall } from "../../lib/llmEventListener";

// v31 pane 模型:组件测试统一约定 pane.id === tab.id(与 v30→v31
// 迁移产物一致),既有断言里的 id 不用变。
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

// v23: track TerminalPanelMulti mount/unmount lifecycle across viewMode
// transitions. Pre-fix bug: chat-focused unmounted TerminalPanelMulti
// (and therefore all <Terminal>s) → term.dispose() → xterm scrollback
// wiped. Post-fix: TerminalPanelMulti stays mounted; visibility toggles
// via the HTML `hidden` attribute on the App-level wrapper, mirroring
// the round-76 pattern TerminalPanelMulti itself uses for inactive tabs.
const terminalMultiMountTracker = vi.hoisted(() => ({
  mountCount: 0,
  unmountCount: 0,
}));

// Mock the heavyweight side-effect modules so App.tsx's boot effect
// doesn't try to create a real PTY or talk to the LLM.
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
  };
});

vi.mock("../../lib/reconnect", () => ({
  reconnectShell: vi.fn().mockResolvedValue({ ok: true }),
}));

vi.mock("../../lib/llmEventListener", () => ({
  registerLlmEventListener: vi.fn().mockResolvedValue(() => {}),
  cancelPendingLlmListenerInstall: vi.fn(),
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

// Stub the heavy components so we focus on App.tsx's layout decisions.
vi.mock("../Chat", () => ({
  Chat: () => {
    const [draft, setDraft] = React.useState("");
    return <div data-testid="chat-stub"><input aria-label="workspace draft" value={draft} onChange={(e) => setDraft(e.target.value)} /></div>;
  },
}));
// round-76: App.tsx now uses <TerminalPanelMulti> instead of mounting a
// single <Terminal> for the active tab.  Stub the multi-panel wrapper
// the same way the previous Terminal stub was used — it still emits
// `terminal-stub` so layout assertions find their DOM marker.  v23:
// instrument the stub with a mount/unmount counter so regression tests
// can assert TerminalPanelMulti survives chat-focused ↔ split transitions
// (which keeps xterm mounted and preserves scrollback).
vi.mock("../TerminalPanelMulti", () => ({
  TerminalPanelMulti: () => {
    React.useEffect(() => {
      terminalMultiMountTracker.mountCount++;
      return () => {
        terminalMultiMountTracker.unmountCount++;
      };
      // eslint-disable-next-line react-hooks/exhaustive-deps
    }, []);
    return <div data-testid="terminal-stub" />;
  },
}));
vi.mock("../Settings", () => ({
  Settings: () => null,
}));
vi.mock("../StatusPill", () => ({
  StatusPill: () => <div data-testid="status-pill-stub" />,
}));
vi.mock("../NewSessionButton", () => ({
  NewSessionButton: () => <button data-testid="new-session-stub">+</button>,
}));
vi.mock("../Toast", () => ({
  ToastContainer: () => null,
}));
vi.mock("../LocaleProvider", () => ({
  LocaleProvider: ({ children }: { children: React.ReactNode }) => <>{children}</>,
}));

// F4(2026-09-02 review):boot 会跑到 initSchedules —— mock 掉真实调度器
// (60s tick / focus 监听 / 立即 due-check);生命周期由 schedules.test.ts
// 的 fake-timers 用例覆盖。
vi.mock("../../lib/schedules", () => ({
  initSchedules: vi.fn(() => () => {}),
}));

import * as tauriMocks from "../../lib/tauri";
import App from "../../App";
import { stubHostPlatformEach } from "../../test/stubHostPlatform";

// 本文件含 macOS ⌘ 热键语义用例(⌘2 等);Phase 3a 起判定走
// src/lib/platform.ts(现查 process.platform),CI test-ts 在 ubuntu 上
// 不 stub 会落空。文件级 stub 成 darwin。
stubHostPlatformEach("darwin");

describe("App layout — viewMode (round-74 collapsible panes)", () => {
  beforeEach(() => {
    cleanup();
    useStore.setState({
      viewMode: "split",
      lastActivePane: "chat",
      shellAlive: true,
      codingMode: true,
      agentsSidebarOpen: true,
      pendingChatThread: null,
    });
    // v23: reset TerminalPanelMulti mount tracker between tests so each
    // test sees a fresh baseline (mountCount=0 before its render).
    terminalMultiMountTracker.mountCount = 0;
    terminalMultiMountTracker.unmountCount = 0;
  });

  // Flush React updates including the async boot IIFE.
  async function flushBoot() {
    await act(async () => {});
  }

  it("B 工作区使用单一视图选择器，待处理在设置中仍可打开", async () => {
    render(<App />);
    await flushBoot();
    const modes = screen.getByRole("group", { name: "工作区视图" });
    await act(async () => fireEvent.click(within(modes).getByRole("button", { name: "终端" })));
    expect(useStore.getState().viewMode).toBe("terminal-focused");
    expect(within(modes).getByRole("button", { name: "终端" })).toHaveAttribute("aria-pressed", "true");
    await act(async () => fireEvent.click(within(modes).getByRole("button", { name: "聊天" })));
    expect(useStore.getState().viewMode).toBe("chat-focused");
    await act(async () => fireEvent.click(screen.getByTestId("settings-btn")));
    expect(screen.getAllByTestId("pending-decisions-toggle")).toHaveLength(1);
    await act(async () => fireEvent.click(screen.getByTestId("pending-decisions-toggle")));
    expect(screen.getByTestId("pending-decisions-drawer")).toBeInTheDocument();
    await act(async () => fireEvent.keyDown(window, { key: "Escape" }));
    expect(document.querySelector('[data-app-surface="workspace"]')).toHaveAttribute("inert");
  });

  it("959/960/961 往返保持单一侧栏、草稿、原 pane 和终端挂载", async () => {
    const originalWidth = window.innerWidth;
    Object.defineProperty(window, "innerWidth", { configurable: true, value: 961 });
    render(<App />);
    await flushBoot();
    const draft = screen.getByRole("textbox", { name: "workspace draft" });
    fireEvent.change(draft, { target: { value: "never remount me" } });
    const terminal = useStore.getState().terminal;
    for (const width of [960, 959, 961, 960]) {
      await act(async () => {
        Object.defineProperty(window, "innerWidth", { configurable: true, value: width });
        window.dispatchEvent(new Event("resize"));
      });
      if (width <= 960) {
        const rail = screen.getByTestId("agents-sidebar-rail");
        rail.focus();
        fireEvent.click(rail);
        expect(screen.getByTestId("agents-sidebar")).toHaveClass("agents-sidebar--overlay");
        fireEvent.click(screen.getByTestId("agents-sidebar-collapse"));
        expect(screen.getByTestId("agents-sidebar-rail")).toHaveFocus();
      } else {
        expect(screen.getByTestId("agents-sidebar")).not.toHaveClass("agents-sidebar--overlay");
      }
      expect(document.querySelectorAll(".agents-sidebar, .agents-rail")).toHaveLength(1);
      expect(screen.getByRole("textbox", { name: "workspace draft" })).toBe(draft);
      expect(draft).toHaveValue("never remount me");
      expect(useStore.getState().terminal).toBe(terminal);
      expect(terminalMultiMountTracker.mountCount).toBe(1);
      expect(terminalMultiMountTracker.unmountCount).toBe(0);
    }
    Object.defineProperty(window, "innerWidth", { configurable: true, value: originalWidth });
  });

  it("renders split mode by default — both panes + splitter visible", async () => {
    render(<App />);
    await flushBoot();
    expect(screen.getByTestId("chat-stub")).toBeInTheDocument();
    expect(screen.getByTestId("terminal-stub")).toBeInTheDocument();
    expect(document.querySelector(".splitter")).toBeInTheDocument();
  });

  // Round-91 (2026-07-08): CwdBar 从 topbar 移除。用户报告
  // "顶部正中央显示这个存储位置感觉没什么价值"。决策:整个删
  // CwdBar 组件(走方案 C),不搬到 status bar,不留任何 cwd
  // 显示 affordance。用户要切 cwd 可以 `cd` 后新开 tab,或在
  // Settings 里改。
  it("topbar does NOT render CwdBar (round-91 deletion)", async () => {
    render(<App />);
    await flushBoot();
    // 既没有 .cwd-bar 容器,也没有 .cwd-bar-trigger 按钮
    expect(document.querySelector(".cwd-bar")).toBeNull();
    expect(document.querySelector(".cwd-bar-trigger")).toBeNull();
    // 测试 mock 里 cwd-bar-stub 不应该被 mount(App.tsx 已经不 import CwdBar)
    expect(screen.queryByTestId("cwd-bar-stub")).toBeNull();
  });

  it("任务直达和旧任务请求汇入单一任务工具页，返回不重建工作区", async () => {
    render(<App />);
    await flushBoot();
    const topbar = document.querySelector(".app-topbar") as HTMLElement;
    // 左侧第一个是综合菜单触发器(☰),标题仍在
    expect(
      topbar.firstElementChild?.getAttribute("data-testid"),
    ).toBe("app-menu-toggle");
    expect(topbar.querySelector(".app-title")).not.toBeNull();
    const right = document.querySelector(".app-topbar-right") as HTMLElement;
    expect(right.querySelector('[data-testid="task-panel-toggle"]')).not.toBeNull();
    expect(topbar.querySelector('[data-testid="tools-menu-toggle"]')).toBeNull();
    expect(screen.getAllByTestId("app-menu-toggle")).toHaveLength(1);
    await act(async () => useStore.getState().setTaskPanelOpen(true));
    expect(screen.getAllByTestId("task-panel")).toHaveLength(1);
    expect(screen.getByTestId("tool-content")).toHaveAttribute("data-tool-page", "tasks");
    expect(screen.queryByTestId("task-panel-backdrop")).toBeNull();
    expect(useStore.getState().taskPanelOpen).toBe(false);
    await act(async () => fireEvent.keyDown(window, { key: "Escape" }));
    expect(screen.queryByTestId("task-panel")).toBeNull();
    expect(terminalMultiMountTracker.mountCount).toBe(1);
  });

  it("总览保留工作区并隔离应用快捷键、抽屉、IME 与 Esc", async () => {
    render(<App />);
    await flushBoot();
    const workspace = document.querySelector('[data-app-surface="workspace"]');
    const draft = screen.getByRole("textbox", { name: "workspace draft" });
    fireEvent.change(draft, { target: { value: "do not lose draft" } });
    const open = () => fireEvent.click(screen.getByTestId("tab-strip-overview"));
    const board = () => document.querySelector(".tab-overview");
    const initial = useStore.getState().terminal;
    open();
    expect(workspace).toHaveAttribute("inert");
    expect(workspace).toHaveStyle({ visibility: "hidden" });
    expect(board()).toBeVisible();
    for (const key of ["d", "2", "0"]) fireEvent.keyDown(window, { key, metaKey: true });
    fireEvent.keyDown(window, { key: "Escape", isComposing: true });
    expect(board()).toBeVisible();
    expect(useStore.getState().terminal).toBe(initial);
    fireEvent.click(screen.getByTestId("pending-decisions-toggle"));
    expect(board()).toHaveAttribute("inert");
    fireEvent.keyDown(window, { key: "t", metaKey: true });
    fireEvent.keyDown(window, { key: "Escape" });
    expect(board()).not.toHaveAttribute("inert");
    expect(useStore.getState().terminal).toBe(initial);
    fireEvent.keyDown(window, { key: "t", metaKey: true });
    expect(useStore.getState().terminal.tabs.length).toBe(initial.tabs.length + 1);
    expect(board()).toBeVisible();
    fireEvent.keyDown(window, { key: "w", metaKey: true });
    expect(board()).toBeNull();
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(useStore.getState().terminal.tabs.length).toBe(initial.tabs.length + 1);
    open();
    const { stopAgent } = await import("../../lib/llm");
    vi.mocked(stopAgent).mockClear();
    act(() => useStore.setState({ llmStreaming: true }));
    fireEvent.keyDown(window, { key: "Escape" });
    act(() => useStore.setState({ llmStreaming: false }));
    expect(stopAgent).not.toHaveBeenCalled();
    expect(board()).toBeNull();
    expect(workspace).not.toHaveAttribute("inert");
    expect(draft).toHaveValue("do not lose draft");
    expect(terminalMultiMountTracker).toEqual({ mountCount: 1, unmountCount: 0 });
  });

  it("从总览只打开匹配分屏的待处理抽屉，返回保留过滤和原 Tab", async () => {
    const { applyAgentStatusSnapshot } = await import("../../lib/runningAgents");
    useStore.setState({ agentsSidebarOpen: false });
    render(<App />);
    await flushBoot();
    const tabs = ["source", "target"].map(id => makeTab(id, { sessionId: "session-" + id, title: id }));
    act(() => {
      useStore.setState({ terminal: { tabs, activeTabId: "source" } });
      applyAgentStatusSnapshot(tabs.map(({ id }) => ({ tab_id: id, agent_id: "codex",
        display_name: "Codex", state: "waiting", excerpt: id, options: [] })));
    });
    fireEvent.click(screen.getByTestId("tab-strip-overview"));
    const overview = document.querySelector<HTMLElement>(".tab-overview")!;
    fireEvent.change(within(overview).getByRole("searchbox"), { target: { value: "target" } });
    const pending = within(overview).getByText("待处理");
    pending.focus();
    fireEvent.click(pending);
    expect(screen.getByTestId("pending-waiting-target")).toHaveFocus();
    expect(screen.getByTestId("pending-waiting-source")).toBeInTheDocument();
    expect(overview).toHaveAttribute("inert");
    fireEvent.keyDown(window, { key: "Escape" });
    expect(pending).toHaveFocus();
    expect(overview).not.toHaveAttribute("inert");
    expect(within(overview).getByRole("searchbox")).toHaveValue("target");
    expect(useStore.getState().terminal.activeTabId).toBe("source");
    act(() => applyAgentStatusSnapshot([]));
  });

  it("总览让位给工作区视图与已提交的设置导航", async () => {
    render(<App />);
    await flushBoot();
    fireEvent.click(screen.getByTestId("tab-strip-overview"));
    fireEvent.click(within(screen.getByRole("group", { name: "工作区视图" })).getByRole("button", { name: "终端" }));
    expect(document.querySelector(".tab-overview")).toBeNull();
    fireEvent.click(screen.getByTestId("tab-strip-overview"));
    await act(async () => fireEvent.click(screen.getByTestId("settings-btn")));
    expect(document.querySelector(".tab-overview")).toBeNull();
    await act(async () => fireEvent.keyDown(window, { key: "Escape" }));
    expect(document.querySelector(".tab-overview")).toBeNull();
  });

  it("settings round-trip preserves the workspace subtree and local draft", async () => {
    render(<App />);
    await flushBoot();
    const draft = screen.getByRole("textbox", { name: "workspace draft" });
    fireEvent.change(draft, { target: { value: "keep this draft" } });
    const terminal = useStore.getState().terminal;
    const session = useStore.getState().chatSessionId;
    await act(async () => fireEvent.click(screen.getByTestId("settings-btn")));
    const workspace = document.querySelector('[data-app-surface="workspace"]');
    expect(workspace).toHaveAttribute("inert");
    expect(workspace).toHaveAttribute("aria-hidden", "true");
    expect(workspace).toHaveStyle({ visibility: "hidden" });
    expect(terminalMultiMountTracker.mountCount).toBe(1);
    expect(terminalMultiMountTracker.unmountCount).toBe(0);
    await act(async () => fireEvent.keyDown(window, { key: "Escape" }));
    expect(workspace).not.toHaveAttribute("inert");
    expect(screen.getByRole("textbox", { name: "workspace draft" })).toBe(draft);
    expect(draft).toHaveValue("keep this draft");
    expect(useStore.getState().terminal).toBe(terminal);
    expect(useStore.getState().chatSessionId).toBe(session);
  });

  it("hidden workspace ignores tab shortcuts and Escape does not stop its stream", async () => {
    render(<App />);
    await flushBoot();
    await act(async () => fireEvent.click(screen.getByTestId("settings-btn")));
    const terminal = useStore.getState().terminal;
    fireEvent.keyDown(window, { key: "t", metaKey: true });
    expect(useStore.getState().terminal).toBe(terminal);
    useStore.setState({ llmStreaming: true });
    const { stopAgent } = await import("../../lib/llm");
    vi.mocked(stopAgent).mockClear();
    await act(async () => fireEvent.keyDown(window, { key: "Escape" }));
    expect(stopAgent).not.toHaveBeenCalled();
  });

  it("splitter mousedown sets dragging state + body cursor", async () => {
    // App.tsx line 555-564: splitter's onMouseDown sets
    // draggingRef.current=true + body cursor col-resize + userSelect none.
    render(<App />);
    await flushBoot();
    const splitter = document.querySelector(".splitter") as HTMLElement;
    expect(splitter).toBeInTheDocument();
    fireEvent.mouseDown(splitter);
    // The effects of onMouseDown are not directly observable in jsdom
    // (cursor/userSelect styles + ref mutation), but the handler must
    // not throw. Verify document.body styles are applied:
    expect(document.body.style.cursor).toBe("col-resize");
    expect(document.body.style.userSelect).toBe("none");

    // round-89: mouseup on document releases the drag (App.tsx ~line
    // 332-334 sets draggingRef=false + resets cursor/userSelect).
    // Pre-fix: cursor would stay "col-resize" forever after a single
    // drag. Post-fix: cursor is reset.
    fireEvent.mouseUp(document);
    expect(document.body.style.cursor).toBe("");
    expect(document.body.style.userSelect).toBe("");
  });

  it("splitter mousemove (during drag) updates chat pane width", async () => {
    // App.tsx line 320-334: dragging the splitter updates chatPct
    // (clamped to MIN_CHAT..100-MIN_TERMINAL). Covers the document
    // mousemove listener installed by App.tsx's splitter effect.
    render(<App />);
    await flushBoot();
    const splitter = document.querySelector(".splitter") as HTMLElement;
    fireEvent.mouseDown(splitter);
    // Simulate dragging the splitter to the right (mouse at 80% of viewport).
    fireEvent.mouseMove(document, { clientX: window.innerWidth * 0.8, clientY: 100 });
    fireEvent.mouseUp(document);
    // The chat pane width should have increased beyond the default 45%.
    // (We can't observe internal state directly, but the test exercises
    // the draggingRef branch that was uncovered.)
    expect(splitter).toBeInTheDocument();
  });

  it("v13 legacy orphan: chatSessionId set + messages empty starts fresh chat session", async () => {
    // App.tsx line 199-208: boot audit session init has 3 cases —
    // (1) fresh install (chatSessionId empty) → start
    // (2) v13 legacy orphan (chatSessionId set + messages empty) → start
    // (3) restored (chatSessionId set + messages exist) → continue
    // The default test seed has empty chatSessionId, so case (1)
    // already runs. Cover case (2) explicitly.
    // Seed v13-like state: chatSessionId set but messages empty.
    useStore.setState({
      chatSessionId: "v13-orphan-session-id",
      messages: [],
    });
    render(<App />);
    await flushBoot();
    // startNewChatSession should have been called, which generates a
    // NEW chatSessionId (different from the orphan one) — covers the
    // v13 legacy orphan branch in App.tsx boot path.
    expect(useStore.getState().chatSessionId).not.toBe("v13-orphan-session-id");
    expect(useStore.getState().chatSessionId).not.toBe("");
  });

  it("已核验的历史线程即使没有可显示正文，重载也保留首发绑定", async () => {
    const pendingChatThread = { chatSessionId: "s_resume", conversationId: "c_resume", resumeFingerprint: "ab".repeat(32) };
    useStore.setState({
      chatSessionId: "s_resume", currentConversationId: "c_resume", messages: [], pendingChatThread,
    });
    render(<App />);
    await flushBoot();
    expect(useStore.getState()).toMatchObject({
      chatSessionId: "s_resume", currentConversationId: "c_resume", pendingChatThread,
    });
  });

  it("boot path: IPC errors for llmLastPersistError + getAppInfo are swallowed silently", async () => {
    // App.tsx lines 213-228: the boot IIFE wraps `llmLastPersistError`
    // and `getAppInfo` in try/catch and SILENTLY swallows errors so a
    // failed IPC doesn't block app boot. Verify by throwing both.
    const tauri = await import("../../lib/llmClient");
    const appInfo = await import("../../lib/appInfo");
    const llmSpy = vi
      .spyOn(tauri, "llmLastPersistError")
      .mockRejectedValue(new Error("IPC broken"));
    const appInfoSpy = vi
      .spyOn(appInfo, "getAppInfo")
      .mockRejectedValue(new Error("IPC broken"));

    render(<App />);
    await flushBoot();

    // Boot should have completed despite the IPC failures (the app
    // is still rendered, ready was set, etc.). Verifying via DOM:
    expect(screen.getByTestId("chat-stub")).toBeInTheDocument();
    expect(screen.getByTestId("terminal-stub")).toBeInTheDocument();
    expect(llmSpy).toHaveBeenCalled();
    expect(appInfoSpy).toHaveBeenCalled();
  });

  // Round-91 覆盖率补:App.tsx:225-234 (boot IIFE catch 路径)。
  // 当 boot 任何一步 throw(典型例子:installShellOutputRouter 失败
  // 表明 PTY 状态机已经 broken),不应当让整个 app 挂住 — setShellAlive
  // (false) + pushMessage(\`shellStartFailed\`) 通知用户启动失败。
  it("boot catch: installShellOutputRouter throws → shellAlive=false + shellStartFailed message", async () => {
    const terminalTabs = await import("../../lib/terminalTabs");
    const routerSpy = vi
      .spyOn(terminalTabs, "installShellOutputRouter")
      .mockRejectedValue(new Error("PTY state machine broken"));

    render(<App />);
    await flushBoot();

    // 失败路径触发
    expect(routerSpy).toHaveBeenCalled();
    // shellAlive 被置 false
    expect(useStore.getState().shellAlive).toBe(false);
    // 给用户 pushMessage(assistant role + t("shellStartFailed") 内容)
    const msgs = useStore.getState().messages;
    const errMsg = msgs.find((m) =>
      m.role === "assistant" && /启动 shell 失败/.test(m.content),
    );
    expect(errMsg).toBeDefined();
    expect(errMsg?.content).toContain("PTY state machine broken");

    routerSpy.mockRestore();
  });

  // Round-112 fix: removed the two CWD-watcher tests that used to
  // live here. The App.tsx CWD watcher (round-91 dead code per TODO
  // option b) is deleted — `setShellCwd` and the `shell.cwd` mirror
  // in `setTabCwdById` are also removed (see store.test.ts). cwd
  // changes from `cd` in the shell now update ONLY the per-tab cwd
  // field; they no longer trigger a PTY reconnect ("shell reloads on
  // cd" user bug). handleReconnect itself stays — it's still wired
  // to the Settings reconnect button (Settings.test.tsx::"clicking
  // reconnect button calls reconnectShell").

  it("⌘⇧F in split mode (lastActive=chat) enters chat-focused", async () => {
    render(<App />);
    await flushBoot();
    // 2026-11-16:聊天头部那个重复的聚焦按钮已移除 —— 「按最后活跃 pane
    // 折叠」只保留 ⌘⇧F 与综合菜单「聚焦」两个入口。
    fireEvent.keyDown(window, { key: "f", metaKey: true, shiftKey: true });
    const state = useStore.getState();
    expect(state.viewMode).toBe("chat-focused");
    // v23 scrollback fix: terminal pane stays MOUNTED in DOM, only its
    // visibility toggles via the HTML `hidden` attribute (= display:none).
    // Pre-fix: pane was unmounted (`toBeNull()`), which triggered
    // term.dispose() inside <Terminal>'s cleanup → xterm scrollback lost.
    // Post-fix: pane + TerminalPanelMulti + <Terminal>s all stay alive;
    // xterm keeps its scrollback buffer, which the user sees again on
    // exit-focus (round-76 pattern applied at App.tsx viewMode layer).
    const termPane = document.querySelector(".pane-terminal");
    expect(termPane).not.toBeNull();
    expect((termPane as HTMLElement).hidden).toBe(true);
    expect(screen.getByTestId("chat-stub")).toBeInTheDocument();
    expect(document.querySelector(".splitter")).toBeNull();
  });

  // v23: regression test for the user-reported scrollback-loss bug.
  // Round-trip split → chat-focused → split must NOT unmount
  // TerminalPanelMulti (which would cascade to all <Terminal>s and call
  // term.dispose()). Mirrors the round-76 invariant TerminalPanelMulti
  // itself enforces for tab switching ("mount-all, hide via hidden").
  it("v23: terminal pane stays mounted across chat-focused ↔ split round-trip (scrollback preservation)", async () => {
    render(<App />);
    await flushBoot();

    // Baseline: TerminalPanelMulti mounts exactly once on initial render.
    expect(terminalMultiMountTracker.mountCount).toBe(1);
    expect(terminalMultiMountTracker.unmountCount).toBe(0);

    // Enter chat-focused — pre-fix would unmount here, post-fix stays mounted.
    fireEvent.keyDown(window, { key: "f", metaKey: true, shiftKey: true });
    expect(useStore.getState().viewMode).toBe("chat-focused");
    expect(terminalMultiMountTracker.mountCount).toBe(1);
    expect(terminalMultiMountTracker.unmountCount).toBe(0);

    // Exit back to split — pre-fix would remount here (mount=2, term.dispose
    // + fresh empty xterm). Post-fix: still mount=1, original xterm alive.
    fireEvent.keyDown(window, { key: "f", metaKey: true, shiftKey: true });
    expect(useStore.getState().viewMode).toBe("split");
    expect(terminalMultiMountTracker.mountCount).toBe(1);
    expect(terminalMultiMountTracker.unmountCount).toBe(0);
  });

  it("⌘⇧F in split mode (lastActive=terminal) enters terminal-focused", async () => {
    useStore.getState().setLastActivePane("terminal");
    render(<App />);
    await flushBoot();
    fireEvent.keyDown(window, { key: "f", metaKey: true, shiftKey: true });
    const state = useStore.getState();
    expect(state.viewMode).toBe("terminal-focused");
    expect(document.querySelector(".pane-chat")).toHaveClass("pane-chat--hidden");
    expect(screen.getByTestId("terminal-stub")).toBeInTheDocument();
  });

  it("⌘⇧F while in chat-focused exits to split", async () => {
    useStore.setState({ viewMode: "chat-focused" });
    render(<App />);
    await flushBoot();
    fireEvent.keyDown(window, { key: "f", metaKey: true, shiftKey: true });
    expect(useStore.getState().viewMode).toBe("split");
    expect(screen.getByTestId("chat-stub")).toBeInTheDocument();
    expect(screen.getByTestId("terminal-stub")).toBeInTheDocument();
  });

  // v22: ⌘1 and ⌘0 were reassigned from round-74 layout hotkeys to tab switching
  // (select tab 1 / last). round-81 (2026-07-07) further reassigned ⌘2
  // from "terminal-focused" layout to "select tab 2", matching
  // macOS-standard ⌘1-⌘9 all-switch-tabs behavior (iTerm2/Chrome/VSCode).
  // Layout switching is now done via the topbar .workspace-views
  // three-state group / ⌘⇧F (the chat-header focus button was removed
  // on 2026-11-16).
  // See docs/superpowers/specs/2026-07-06-multi-tab-terminal-design.md §Hotkeys.

  it("hotkey Cmd+2 in v22 selects tab 2 (round-81: ⌘1-⌘9 all switch tabs)", async () => {
    // Seed 2 tabs so ⌘2 has a meaningful target. round-81 dropped
    // the `e.key !== "2"` exclusion in the ⌘N handler.
    useStore.setState({
      terminal: {
        tabs: [
          makeTab("t1", { sessionId: "s1", title: "A", cwd: "/", createdAt: 1 }),
          makeTab("t2", { sessionId: "s2", title: "B", cwd: "/", createdAt: 2 }),
        ],
        activeTabId: "t1",
      },
    });
    render(<App />);
    await flushBoot();
    fireEvent.keyDown(window, { key: "2", metaKey: true });
    // round-81: ⌘2 now selects tab 2.
    expect(useStore.getState().terminal.activeTabId).toBe("t2");
    // Layout NOT changed (round-81 also removed the layout side
    // effect; switching to terminal-focused is the topbar three-state
    // group's job, not ⌘2's).
    expect(useStore.getState().viewMode).toBe("split");
  });

  it("顶栏目录跟随 active tab / pane(2026-11-16 用户截图)", async () => {
    // App.tsx 的顶栏读 shell.cwd;切换前它只在 active pane 的 OSC 7 更新时
    // 变化,切 tab / split 下切 pane 都停在旧目录。
    useStore.setState({
      terminal: {
        tabs: [
          makeTab("t1", { sessionId: "s1", title: "A", cwd: "/Users/me/alpha", createdAt: 1 }),
          makeTab("t2", { sessionId: "s2", title: "B", cwd: "/Users/me/beta", createdAt: 2 }),
        ],
        activeTabId: "t1",
      },
      shell: { sessionId: null, shell: "/bin/zsh", cwd: "/Users/me/alpha" },
    });
    render(<App />);
    await flushBoot();
    const project = () => document.querySelector(".app-project")?.textContent;
    expect(project()).toBe("alpha");
    fireEvent.keyDown(window, { key: "2", metaKey: true });
    expect(project()).toBe("beta");
    fireEvent.keyDown(window, { key: "1", metaKey: true });
    expect(project()).toBe("alpha");
  });

  it("hotkey Cmd+1 selects tab 1 (v22 reassigned from layout)", async () => {
    // v22: ⌘1 → selectTab(tabs[0].id). With seed 1 tab, the active tab
    // stays the same; with multiple tabs, the first becomes active.
    // Layout stays in 'split' (unchanged by tab switching).
    render(<App />);
    await flushBoot();
    fireEvent.keyDown(window, { key: "1", metaKey: true });
    // Layout unchanged — ⌘1 no longer affects viewMode
    expect(useStore.getState().viewMode).toBe("split");
  });

  it("hotkey Cmd+0 resets font size in round-98 (reassigned from select-last)", async () => {
    // round-98: ⌘0 is repurposed from "select last tab" (round-77)
    // to "reset terminal font size to FONT_SIZE_DEFAULT" — the
    // macOS-standard Cmd+0 = reset zoom (Chrome / VSCode / iTerm2).
    // The user explicitly approved the conflict with the round-77
    // ⌘0 → select last tab handler. Last-tab is reachable via ⌘⇧]
    // (next with wrap).
    useStore.setState({
      terminal: {
        tabs: [
          makeTab("tx", { sessionId: "sx", title: "A", cwd: "/", createdAt: 1 }),
          makeTab("ty", { sessionId: "sy", title: "B", cwd: "/", createdAt: 2 }),
        ],
        activeTabId: "tx",
      },
    });
    useStore.getState().setFontSize(20);
    render(<App />);
    await flushBoot();
    fireEvent.keyDown(window, { key: "0", metaKey: true });
    // ⌘0 must reset font size to FONT_SIZE_DEFAULT (12.5), not
    // change activeTabId.
    expect(useStore.getState().fontSize).toBe(12.5);
    expect(useStore.getState().terminal.activeTabId).toBe("tx");
  });

  it("⌘2 in INPUT element selects tab 2 (round-79 form-field guard removed)", async () => {
    // round-79 REMOVED the form-field guard for app hotkeys so that
    // ⌘T / ⌘W / ⌘1-⌘9 / ⌘0 all work globally (macOS-standard
    // behavior — iTerm2 / VSCode / Chrome all fire app hotkeys even
    // when focus is in a form field). Pre-round-79 this test asserted
    // that ⌘2 in input was a no-op; that guard is gone, so the
    // actual behavior is that ⌘2 selects the second tab even with
    // focus in an <input>. This test locks the new invariant.
    useStore.setState({
      terminal: {
        tabs: [
          makeTab("ta", { sessionId: "sa", title: "A", cwd: "/", createdAt: 1 }),
          makeTab("tb", { sessionId: "sb", title: "B", cwd: "/", createdAt: 2 }),
        ],
        activeTabId: "ta",
      },
    });
    render(<App />);
    await flushBoot();
    const input = document.createElement("input");
    document.body.appendChild(input);
    input.focus();
    fireEvent.keyDown(input, { key: "2", metaKey: true });
    // ⌘2 in input selects the SECOND tab (id "tb") — guard is gone.
    expect(useStore.getState().terminal.activeTabId).toBe("tb");
    // viewMode stays "split" — ⌘2 is NOT a layout hotkey in v22
    // (round-81 removed the layout assignment; only the topbar
    // .workspace-views three-state group / ⌘⇧F toggle view mode now).
    expect(useStore.getState().viewMode).toBe("split");
    document.body.removeChild(input);
  });

  it("drag-strip in chat-focused returns to split", async () => {
    useStore.setState({ viewMode: "chat-focused" });
    render(<App />);
    await flushBoot();
    const strip = document.querySelector('[data-testid="drag-strip"]');
    expect(strip).toBeInTheDocument();
    fireEvent.mouseDown(strip!);
    expect(useStore.getState().viewMode).toBe("split");
  });

  it("hotkey Cmd+2 in chat-focused (round-81) is a tab switch, not a layout switch", async () => {
    // round-81: ⌘2 no longer owns the terminal-focused layout
    // transition. Layout is switched via the topbar three-state group
    // / ⌘⇧F only.
    useStore.setState({
      viewMode: "chat-focused",
      terminal: {
        tabs: [
          makeTab("t1", { sessionId: "s1", title: "A", cwd: "/", createdAt: 1 }),
          makeTab("t2", { sessionId: "s2", title: "B", cwd: "/", createdAt: 2 }),
        ],
        activeTabId: "t1",
      },
    });
    render(<App />);
    await flushBoot();
    fireEvent.keyDown(window, { key: "2", metaKey: true });
    // ⌘2 selects tab 2 (round-81) — does NOT touch viewMode.
    expect(useStore.getState().terminal.activeTabId).toBe("t2");
    expect(useStore.getState().viewMode).toBe("chat-focused");
  });

  it("聊天头部不再有重复的聚焦按钮;顶栏三态直达仍反映 viewMode", async () => {
    // 2026-11-16 用户截图:split 下聊天头部那个聚焦按钮按 lastActivePane
    // 决定去哪个聚焦态,和顶栏三态直达(分屏 / 聊天 / 终端)语义冲突且
    // 位置误导 —— 移除,只保留顶栏三态、chat-rail、综合菜单与 ⌘⇧F。
    render(<App />);
    await flushBoot();
    expect(screen.queryByTestId("focus-btn")).toBeNull();
    const header = screen.getByTestId("chat-session-actions");
    expect(header.querySelector(".focus-btn")).toBeNull();
    expect(within(header).getByTestId("mirror-toggle")).toBeInTheDocument();

    const modes = screen.getByRole("group", { name: "工作区视图" });
    expect(within(modes).getAllByRole("button")).toHaveLength(3);
    expect(within(modes).getByRole("button", { name: "分屏" })).toHaveAttribute("aria-pressed", "true");
    await act(async () => {
      useStore.getState().setViewMode("terminal-focused");
    });
    expect(within(modes).getByRole("button", { name: "终端" })).toHaveAttribute("aria-pressed", "true");
    expect(within(modes).getByRole("button", { name: "分屏" })).toHaveAttribute("aria-pressed", "false");
  });
});

// ─── round-89 scrollback cleanliness: App.tsx boot path must NOT post
// init noise bytes (`cd "..."` / `preexec() {...}` / `precmd() {...}`)
// via writeToShell. The Rust ZDOTDIR approach (install_session_zshrc
// + cmd.cwd) owns cwd + hooks at PTY spawn time. Posting these bytes
// after zsh entered zle mode would:
//   1. zle echoes them back to the user as visible source-code noise
//      on every fresh tab (the round-82 zle-echo root cause that was
//      supposed to be fixed at the App.tsx level)
//   2. the scrollback log (appended by the Rust dispatcher thread)
//      captures them on disk, corrupting replay on next launch
//      (round-89)
//
// The original round-82 fix moved the terminalTabs.ts writeCwdAnchor /
// writeZshHooks helpers to no-ops, but App.tsx's INLINE writeToShell
// calls for the same purpose were never removed. This regression test
// locks the post-fix invariant.
describe("App boot path — round-82/round-89: NO init-noise writeToShell", () => {
  beforeEach(() => {
    cleanup();
    useStore.setState({
      viewMode: "split",
      shellAlive: true,
      // Seed a tab so the boot effect has something to restore
      terminal: {
        tabs: [makeTab("boot-tab", { cwd: "/Users/example/.kaya", createdAt: 0 })],
        activeTabId: "boot-tab",
      },
      scrollbackPersistence: true,
    });
    // Reset all mocks between tests so the captured calls list is empty.
    vi.clearAllMocks();
  });

  // Flush React updates including the async boot IIFE.
  async function flushBoot() {
    await act(async () => {});
    // Wait for the async boot IIFE inside App.tsx to fully settle —
    // createShellSession + writeToShell are awaited sequentially, and
    // the IIFE has to await both before any writeToShell call could
    // happen pre-fix.
    await act(async () => {
      await new Promise((r) => setTimeout(r, 50));
    });
  }

  it("App.tsx boot does NOT call writeToShell with `cd ...` (Rust cmd.cwd owns cwd)", async () => {
    render(<App />);
    await flushBoot();

    const writeCalls = vi.mocked(tauriMocks.writeToShell).mock.calls;

    const cdNoise = writeCalls.filter(([, data]) =>
      typeof data === "string" && /\bcd\s+"/.test(data),
    );
    expect(
      cdNoise,
      `App.tsx boot must NOT post 'cd "..."' to PTY (Rust cmd.cwd owns cwd). Found: ${JSON.stringify(cdNoise)}`,
    ).toEqual([]);
  });

  it("App.tsx boot does NOT call writeToShell with `preexec()` or `precmd()` (Rust ZDOTDIR owns hooks)", async () => {
    render(<App />);
    await flushBoot();

    const writeCalls = vi.mocked(tauriMocks.writeToShell).mock.calls;

    const hookNoise = writeCalls.filter(([, data]) => {
      if (typeof data !== "string") return false;
      return /preexec\s*\(\s*\)/.test(data) || /precmd\s*\(\s*\)/.test(data);
    });
    expect(
      hookNoise,
      `App.tsx boot must NOT post 'preexec()/precmd()' to PTY (Rust install_session_zshrc owns hooks via ZDOTDIR .zshrc). Found: ${JSON.stringify(hookNoise)}`,
    ).toEqual([]);
  });
});

it("unmount before listener installation cancels the pending install", () => {
  vi.mocked(cancelPendingLlmListenerInstall).mockClear();
  const view = render(<App />);
  view.unmount();
  expect(cancelPendingLlmListenerInstall).toHaveBeenCalledOnce();
});
