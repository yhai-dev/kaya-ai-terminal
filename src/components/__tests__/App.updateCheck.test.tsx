// App 启动自动更新检查(2026-08-09):
//   - release build + 从未检查 / 超过 24h → 调 checkAppUpdate,写 store.updateInfo,
//     has_update 时 toast 提示一次
//   - 24h 内检查过 → 不调
//   - debug build → 不调
//   - 检查失败 → 静默(不 throw、不写 updateInfo)
import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { render, cleanup, waitFor, act } from "@testing-library/react";
import { useStore } from "../../lib/store";

// F4(2026-09-02 review):boot 会跑到 initSchedules —— mock 掉真实调度器
// (60s tick / focus 监听 / 立即 due-check);生命周期由 schedules.test.ts
// 的 fake-timers 用例覆盖。
vi.mock("../../lib/schedules", () => ({
  initSchedules: vi.fn(() => () => {}),
}));

import App from "../../App";
import { listenMock, invokeMock } from "../../test/setup";
import { __resetAppCloseConfirmedForTests } from "../../lib/tauri";
import { getAppInfo } from "../../lib/appInfo";
import { checkAppUpdate } from "../../lib/updateCheck";
import { subscribeToasts, clearAllToasts } from "../../lib/toast";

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
vi.mock("../Settings", () => ({ Settings: () => null }));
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

beforeEach(() => {
  cleanup();
  clearAllToasts();
  __resetAppCloseConfirmedForTests();
  invokeMock.mockReset();
  invokeMock.mockResolvedValue(undefined);
  listenMock.mockReset();
  listenMock.mockImplementation(async () => () => {});
  getAppInfoMock.mockReset();
  checkAppUpdateMock.mockReset();
  useStore.setState(useStore.getInitialState());
  useStore.setState({
    terminal: { tabs: [], activeTabId: "" },
    lastUpdateCheckAt: null,
  });
});

afterEach(() => {
  cleanup();
});

async function flushBoot() {
  await waitFor(() => {
    expect(getAppInfoMock).toHaveBeenCalled();
  });
  // 让 boot IIFE 里 getAppInfo 之后的 microtask(更新检查)跑完
  await new Promise((r) => setTimeout(r, 20));
}

describe("App boot — 自动更新检查", () => {
  it("release + 从未检查 → 调 checkAppUpdate,写 updateInfo,has_update 时 toast", async () => {
    getAppInfoMock.mockResolvedValue(RELEASE_INFO);
    checkAppUpdateMock.mockResolvedValue(UPDATE);
    const seen: string[] = [];
    const unsub = subscribeToasts((ts) => {
      seen.splice(0, seen.length, ...ts.map((t) => t.text));
    });

    render(<App />);
    await flushBoot();

    expect(checkAppUpdateMock).toHaveBeenCalledTimes(1);
    expect(checkAppUpdateMock).toHaveBeenCalledWith("stable");
    expect(useStore.getState().updateInfo).toEqual(UPDATE);
    expect(useStore.getState().lastUpdateCheckAt).not.toBeNull();
    expect(seen.some((s) => s.includes("v1.2.4"))).toBe(true);
    unsub();
  });

  it("release + 持久化通道为 beta → 启动按 beta 通道检查", async () => {
    useStore.setState({ updateChannel: "beta" });
    const betaUpdate = {
      ...UPDATE,
      latest_version: "3.4.0-rc.1",
      channel: "beta" as const,
      latest_stage: "rc" as const,
    };
    getAppInfoMock.mockResolvedValue(RELEASE_INFO);
    checkAppUpdateMock.mockResolvedValue(betaUpdate);

    render(<App />);
    await flushBoot();

    expect(checkAppUpdateMock).toHaveBeenCalledWith("beta");
    expect(useStore.getState().updateInfo).toEqual(betaUpdate);
  });

  it("waiting_for_channel=true → 不弹更新 toast", async () => {
    getAppInfoMock.mockResolvedValue(RELEASE_INFO);
    checkAppUpdateMock.mockResolvedValue({
      ...UPDATE,
      has_update: false,
      waiting_for_channel: true,
      current_stage: "alpha" as const,
    });
    const seen: string[] = [];
    const unsub = subscribeToasts((ts) => {
      seen.splice(0, seen.length, ...ts.map((t) => t.text));
    });

    render(<App />);
    await flushBoot();

    expect(checkAppUpdateMock).toHaveBeenCalledWith("stable");
    expect(seen).toHaveLength(0);
    unsub();
  });

  it("release + 24h 内已检查 → 不调 checkAppUpdate", async () => {
    getAppInfoMock.mockResolvedValue(RELEASE_INFO);
    useStore.setState({ lastUpdateCheckAt: Date.now() - 60 * 60 * 1000 }); // 1h 前

    render(<App />);
    await flushBoot();

    expect(checkAppUpdateMock).not.toHaveBeenCalled();
    expect(useStore.getState().updateInfo).toBeNull();
  });

  it("debug build → 不调 checkAppUpdate", async () => {
    getAppInfoMock.mockResolvedValue({ ...RELEASE_INFO, build_mode: "debug" as const });

    render(<App />);
    await flushBoot();

    expect(checkAppUpdateMock).not.toHaveBeenCalled();
  });

  it("检查失败 → 静默,不写 updateInfo、不 throw", async () => {
    getAppInfoMock.mockResolvedValue(RELEASE_INFO);
    checkAppUpdateMock.mockRejectedValue(new Error("network down"));

    render(<App />);
    await flushBoot();

    expect(checkAppUpdateMock).toHaveBeenCalledTimes(1);
    expect(useStore.getState().updateInfo).toBeNull();
  });

  it("启动检查在途期间用户切换通道并成功后,旧通道晚到失败不得回拨新通道节流时间戳", async () => {
    let rejectBoot: (e: unknown) => void = () => {};
    getAppInfoMock.mockResolvedValue(RELEASE_INFO);
    checkAppUpdateMock.mockImplementationOnce(
      () =>
        new Promise<never>((_res, rej) => {
          rejectBoot = rej;
        }),
    );

    render(<App />);
    await waitFor(() => expect(checkAppUpdateMock).toHaveBeenCalledWith("stable"));

    // 模拟用户已切到 beta 并成功完成手动检查,写下较新的节流时间戳
    const freshCheckTs = Date.now() + 60_000;
    await act(async () => {
      useStore.getState().setUpdateChannel("beta");
      useStore.getState().setLastUpdateCheckAt(freshCheckTs);
      rejectBoot(new Error("stale stable timeout"));
      await new Promise((r) => setTimeout(r, 20));
    });

    expect(useStore.getState().lastUpdateCheckAt).toBe(freshCheckTs);
  });

  it("启动检查返回通道与请求通道不符时不得写入 updateInfo 或弹 toast", async () => {
    getAppInfoMock.mockResolvedValue(RELEASE_INFO);
    checkAppUpdateMock.mockResolvedValue({
      ...UPDATE,
      channel: "beta" as const,
      latest_stage: "rc" as const,
    });
    const seen: string[] = [];
    const unsub = subscribeToasts((ts) => {
      seen.splice(0, seen.length, ...ts.map((t) => t.text));
    });

    render(<App />);
    await flushBoot();

    expect(checkAppUpdateMock).toHaveBeenCalledWith("stable");
    expect(useStore.getState().updateInfo).toBeNull();
    expect(seen).toHaveLength(0);
    unsub();
  });
});
