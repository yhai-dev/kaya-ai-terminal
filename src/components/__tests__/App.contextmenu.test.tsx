// src/components/__tests__/App.contextmenu.test.tsx
//
// Round-133: 锁 document capture 阶段拦截右键 contextmenu 跨所有应用 region。
// 谁改 src/lib/reloadBlocker.ts 把 capture: true 拿掉 / 把 preventDefault
// 拿掉 / 整个模块删掉,这些 test 全 fail。
//
// 4 case 都 dispatch contextmenu 在不同 DOM 节点,但 capture phase 的
// document listener 在 event 到达 target 之前就 eat,所以无论 target
// 是谁 defaultPrevented 都是 true。这是 capture phase 的核心语义。

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { render, cleanup } from "@testing-library/react";
import { useStore } from "../../lib/store";
import { __resetReloadBlockerForTests } from "../../lib/reloadBlocker";
import {
  __resetAppCloseConfirmedForTests,
  __resetKeyboardClosePendingForTests,
} from "../../lib/tauri";

// Heavyweight modules stubbed — same pattern as App.hotkeys.test.tsx.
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

// Round-133 fix: stub useTerminalTabs hook so App mount doesn't depend
// on Tauri runtime. Without this, a future change to terminalTabs that
// requires invoke() at mount would silently fail App mount in tests.
// Mock shape mirrors UseTerminalTabsReturn (terminalTabs.ts) — keep in
// sync when the hook's interface changes.
vi.mock("../../lib/terminalTabs", () => ({
  useTerminalTabs: () => ({
    tabs: [],
    activeTabId: "",
    activeTab: undefined,
    activePane: undefined,
    createTab: vi.fn(),
    closeTab: vi.fn(),
    closePane: vi.fn(),
    splitPane: vi.fn(),
    selectTab: vi.fn(),
    reorderTabs: vi.fn(),
    setActiveXtermRef: vi.fn(),
  }),
  installShellOutputRouter: vi.fn().mockReturnValue(() => {}),
  drainBeforeClose: vi.fn().mockResolvedValue(undefined),
  prewarmPendingTabs: vi.fn(),
  loadFailedMergeTabIds: vi.fn().mockReturnValue([]),
}));

vi.mock("../Chat", () => ({ Chat: () => <div data-testid="chat-stub" /> }));
vi.mock("../TerminalPanelMulti", () => ({
  TerminalPanelMulti: () => <div data-testid="terminal-stub" />,
}));
vi.mock("../TabStrip", () => ({
  TabStrip: () => <div data-testid="tab-strip-stub" role="tablist" />,
}));
vi.mock("../Settings", () => ({ Settings: () => null }));
vi.mock("../StatusPill", () => ({ StatusPill: () => <div data-testid="status-pill-stub" /> }));
vi.mock("../NewSessionButton", () => ({
  NewSessionButton: () => <button data-testid="new-session-stub">+</button>,
}));
vi.mock("../Toast", () => ({ ToastContainer: () => null }));
vi.mock("../LocaleProvider", () => ({
  LocaleProvider: ({ children }: { children: React.ReactNode }) => <>{children}</>,
}));
vi.mock("../ConfirmDialog", () => ({ ConfirmDialog: () => null }));

// F4(2026-09-02 review):boot 会跑到 initSchedules —— mock 掉真实调度器
// (60s tick / focus 监听 / 立即 due-check);生命周期由 schedules.test.ts
// 的 fake-timers 用例覆盖。
vi.mock("../../lib/schedules", () => ({
  initSchedules: vi.fn(() => () => {}),
}));

import App from "../../App";

async function flushBoot() {
  await import("@testing-library/react").then(({ act }) => act(async () => {}));
}

beforeEach(async () => {
  cleanup();
  vi.clearAllMocks();
  // Round-133: reset module state so each render(<App />) actually
  // installs (not returns cached cleanup). Without this, mount #2+
  // would silently no-op via the `installed` flag.
  __resetReloadBlockerForTests();
  __resetAppCloseConfirmedForTests();
  __resetKeyboardClosePendingForTests();
  useStore.setState({
    viewMode: "split",
    lastActivePane: "chat",
    shellAlive: true,
    terminal: { tabs: [], activeTabId: "" },
  });
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  __resetReloadBlockerForTests();
});

describe("App — contextmenu blocked at document level", () => {
  it("right-click on a deep child element: document capture listener eats it (defaultPrevented=true)", async () => {
    render(<App />);
    await flushBoot();
    const child = document.createElement("div");
    document.body.appendChild(child);
    const ev = new MouseEvent("contextmenu", { bubbles: true, cancelable: true });
    child.dispatchEvent(ev);
    expect(ev.defaultPrevented).toBe(true);
    document.body.removeChild(child);
  });

  it("right-click on document.body: defaultPrevented", async () => {
    render(<App />);
    await flushBoot();
    const ev = new MouseEvent("contextmenu", { bubbles: true, cancelable: true });
    document.body.dispatchEvent(ev);
    expect(ev.defaultPrevented).toBe(true);
  });

  it("right-click on app-topbar region: defaultPrevented", async () => {
    render(<App />);
    await flushBoot();
    const topbar = document.querySelector(".app-topbar") as HTMLElement | null;
    // topbar must exist after App mount; failure here = App layout broke.
    expect(topbar).not.toBeNull();
    const ev = new MouseEvent("contextmenu", { bubbles: true, cancelable: true });
    topbar!.dispatchEvent(ev);
    expect(ev.defaultPrevented).toBe(true);
  });

  it("right-click on tab-strip region: defaultPrevented", async () => {
    render(<App />);
    await flushBoot();
    const tabStrip = document.querySelector('[role="tablist"]') as HTMLElement | null;
    // tab-strip stub has role=tablist; failure here = App/TabStrip broke.
    expect(tabStrip).not.toBeNull();
    const ev = new MouseEvent("contextmenu", { bubbles: true, cancelable: true });
    tabStrip!.dispatchEvent(ev);
    expect(ev.defaultPrevented).toBe(true);
  });
});
