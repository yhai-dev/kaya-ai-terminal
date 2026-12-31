// 系统菜单事件路由(2026-08-09):menu://action × 7 id。
//   - about → 开 AboutDialog(纯关于,不检查更新)
//   - check_update → 开 UpdateDialog 并自动检查一次
//   - settings → 开 Settings 弹窗
//   - shortcuts → 开 Settings 直落 shortcuts tab(2026-08-23 菜单栏快捷入口)
//   - channel → 开 Settings 直落 channel tab(2026-08-23 菜单栏快捷入口)
//   - agents → 开 Settings 直落「编程 Agent」tab(2026-08-23 review 修复:此前漏在
//     Rust emit 白名单外,原生菜单点击静默无效;2026-10-12 设置页重设计
//     Task 2 起 AgentsPanel 并入设置页 tab,入口改为跳转;本用例防同类回归)
//   - docs → openExternalUrl 打开官网 docs
import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { render, cleanup, waitFor, act, fireEvent } from "@testing-library/react";
import { useStore } from "../../lib/store";

// F4(2026-09-02 review):boot 会跑到 initSchedules —— mock 掉真实调度器
// (60s tick / focus 监听 / 立即 due-check);生命周期由 schedules.test.ts
// 的 fake-timers 用例覆盖。
vi.mock("../../lib/schedules", () => ({
  initSchedules: vi.fn(() => () => {}),
}));

import App from "../../App";
import { listenMock, invokeMock, openUrlMock } from "../../test/setup";
import { __resetAppCloseConfirmedForTests } from "../../lib/tauri";
import { getAppInfo } from "../../lib/appInfo";
import { checkAppUpdate } from "../../lib/updateCheck";

vi.mock("../../lib/llm", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../lib/llm")>()),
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

vi.mock("../../lib/tauri", async () => {
  const actual = await vi.importActual<typeof import("../../lib/tauri")>(
    "../../lib/tauri",
  );
  return {
    ...actual,
    invoke: (cmd: string, args?: unknown) => invokeMock(cmd, args),
    listen: (event: string, handler: (e: { payload: unknown }) => void) =>
      listenMock(event, handler),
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
    getCurrentWindow: vi.fn().mockReturnValue({
      close: vi.fn().mockResolvedValue(undefined),
    }),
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
  getAppInfo: vi.fn(),
}));

vi.mock("../../lib/updateCheck", async () => {
  const actual = await vi.importActual<typeof import("../../lib/updateCheck")>(
    "../../lib/updateCheck",
  );
  return { ...actual, checkAppUpdate: vi.fn() };
});

vi.mock("../../lib/audit", () => ({
  recordEvent: vi.fn(),
}));

vi.mock("../../lib/cwdUtil", () => ({
  expandCwd: vi.fn().mockResolvedValue("/fake/cwd"),
  escapeForDoubleQuotedShell: vi.fn().mockReturnValue(""),
  resolveHome: vi.fn().mockResolvedValue(undefined),
}));

vi.mock("../Chat", () => ({ Chat: () => <div data-testid="chat-stub" /> }));
vi.mock("../TerminalPanelMulti", () => ({
  TerminalPanelMulti: () => <div data-testid="terminal-stub" />,
}));
// 2026-10-12 设置页重设计 Task 2:AgentsPanel 已并入 Settings 的「编程 Agent」
// tab(组件 SettingsAgents,随上面的 Settings stub 一起被 stub 掉),不再有
// 独立面板可 stub。
vi.mock("../StatusPill", () => ({ StatusPill: () => <div data-testid="status-pill-stub" /> }));
vi.mock("../NewSessionButton", () => ({
  NewSessionButton: () => <button data-testid="new-session-stub">+</button>,
}));
vi.mock("../Toast", () => ({ ToastContainer: () => null }));
vi.mock("../LocaleProvider", () => ({
  LocaleProvider: ({ children }: { children: React.ReactNode }) => <>{children}</>,
}));

const RELEASE_INFO = {
  version: "1.2.3",
  product_name: "kaya",
  bundle_id: "com.kaya",
  git_commit: "abc1234",
  build_time: "2026-08-09T00:00:00Z",
  build_mode: "release" as const,
};

const UPDATE = {
  current_version: "1.2.3",
  latest_version: "1.2.4",
  release_url: "https://www.yunhouai.com/download/kaya-1.2.4-universal.dmg",
  has_update: true,
  channel: "stable" as const,
  current_stage: "stable" as const,
  latest_stage: "stable" as const,
  waiting_for_channel: false,
};

const getAppInfoMock = vi.mocked(getAppInfo);
const checkAppUpdateMock = vi.mocked(checkAppUpdate);

/** 按事件名取 listen 注册的 handler(同 App.historyBoot 的 findHandler 模式)。 */
function findMenuHandler(): ((e: { payload: unknown }) => void) | null {
  const calls = listenMock.mock.calls.filter((c) => c[0] === "menu://action");
  if (calls.length === 0) return null;
  return calls[calls.length - 1]![1] as (e: { payload: unknown }) => void;
}

function fireMenu(id: string) {
  const h = findMenuHandler();
  if (!h) throw new Error("menu://action listener not registered");
  act(() => h({ payload: id }));
}

beforeEach(() => {
  cleanup();
  __resetAppCloseConfirmedForTests();
  invokeMock.mockReset();
  invokeMock.mockResolvedValue(undefined);
  listenMock.mockReset();
  listenMock.mockImplementation(async () => () => {});
  getAppInfoMock.mockReset();
  getAppInfoMock.mockResolvedValue(RELEASE_INFO);
  checkAppUpdateMock.mockReset();
  openUrlMock.mockReset();
  openUrlMock.mockResolvedValue(undefined);
  useStore.setState(useStore.getInitialState());
  useStore.setState({
    terminal: { tabs: [], activeTabId: "" },
    lastUpdateCheckAt: Date.now(), // 避免 boot 自动检查干扰计数
    appInfo: RELEASE_INFO,
  });
});

afterEach(() => {
  cleanup();
});

describe("App — menu://action 路由", () => {
  it("about → 打开设置关于页,不自动检查更新", async () => {
    const { findByTestId } = render(<App />);
    await waitFor(() => expect(findMenuHandler()).not.toBeNull());
    fireMenu("about");
    expect(await findByTestId("settings-nav-about")).toHaveAttribute("aria-current", "page");
    expect(checkAppUpdateMock).not.toHaveBeenCalled();
  });

  it("check_update → 打开 UpdateDialog 并自动检查一次", async () => {
    checkAppUpdateMock.mockResolvedValue(UPDATE);
    const { findByTestId } = render(<App />);
    await waitFor(() => expect(findMenuHandler()).not.toBeNull());
    fireMenu("check_update");
    expect(await findByTestId("update-dialog")).toBeTruthy();
    await waitFor(() => expect(checkAppUpdateMock).toHaveBeenCalledTimes(1));
    await waitFor(() => expect(useStore.getState().updateInfo).toEqual(UPDATE));
  });

  it("settings → 打开 Settings 弹窗", async () => {
    const { findByTestId } = render(<App />);
    await waitFor(() => expect(findMenuHandler()).not.toBeNull());
    fireMenu("settings");
    expect(await findByTestId("settings-nav-models")).toHaveAttribute("aria-current", "page");
  });

  it("shortcuts → 打开 Settings 并直落 shortcuts tab(2026-08-23 菜单栏入口)", async () => {
    const { findByTestId } = render(<App />);
    await waitFor(() => expect(findMenuHandler()).not.toBeNull());
    fireMenu("shortcuts");
    expect(await findByTestId("settings-nav-shortcuts")).toHaveAttribute("aria-current", "page");
  });

  it("channel → 打开 Settings 并直落 channel tab(2026-08-23 菜单栏入口)", async () => {
    const { findByTestId } = render(<App />);
    await waitFor(() => expect(findMenuHandler()).not.toBeNull());
    fireMenu("channel");
    expect(await findByTestId("settings-nav-channel")).toHaveAttribute("aria-current", "page");
  });

  it("agents → 打开 Settings 并直落「编程 Agent」tab(2026-08-23 review 修复回归锁;2026-10-12 起并入设置页)", async () => {
    const { findByTestId } = render(<App />);
    await waitFor(() => expect(findMenuHandler()).not.toBeNull());
    fireMenu("agents");
    expect(await findByTestId("settings-nav-agents")).toHaveAttribute("aria-current", "page");
  });

  it("docs → openExternalUrl 打开官网 docs", async () => {
    render(<App />);
    await waitFor(() => expect(findMenuHandler()).not.toBeNull());
    fireMenu("docs");
    await waitFor(() =>
      expect(openUrlMock).toHaveBeenCalledWith("https://www.yunhouai.com/docs"),
    );
  });

  it("原生关于和设置共用同一个全窗口设置面", async () => {
    const { findByTestId, queryAllByTestId } = render(<App />);
    await waitFor(() => expect(findMenuHandler()).not.toBeNull());
    fireMenu("about");
    expect(await findByTestId("settings-nav-about")).toHaveAttribute("aria-current", "page");
    fireMenu("shortcuts");
    expect(await findByTestId("settings-nav-shortcuts")).toHaveAttribute("aria-current", "page");
    expect(queryAllByTestId("settings-nav")).toHaveLength(1);
  });

  it("顶栏设置入口打开设置", async () => {
    const { findByTestId, getByTestId } = render(<App />);
    await waitFor(() => expect(findMenuHandler()).not.toBeNull());
    fireEvent.click(getByTestId("settings-btn"));
    expect(await findByTestId("settings-nav-models")).toHaveAttribute("aria-current", "page");
  });

  it("设置分类切换到快捷键", async () => {
    const { findByTestId, getByTestId } = render(<App />);
    await waitFor(() => expect(findMenuHandler()).not.toBeNull());
    fireEvent.click(getByTestId("settings-btn"));
    fireEvent.click(await findByTestId("settings-nav-shortcuts"));
    await waitFor(() => expect(getByTestId("settings-nav-shortcuts")).toHaveAttribute("aria-current", "page"));
  });

  it("关于页返回后保留最后设置位置", async () => {
    const { findByTestId, getByTestId, queryByTestId } = render(<App />);
    await waitFor(() => expect(findMenuHandler()).not.toBeNull());
    fireMenu("about");
    expect(await findByTestId("settings-nav-about")).toHaveAttribute("aria-current", "page");
    fireEvent.click(getByTestId("settings-close"));
    await waitFor(() => expect(queryByTestId("settings-nav")).toBeNull());
    fireEvent.click(getByTestId("settings-btn"));
    expect(await findByTestId("settings-nav-about")).toHaveAttribute("aria-current", "page");
  });
});
