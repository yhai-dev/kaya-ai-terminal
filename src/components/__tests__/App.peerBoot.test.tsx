// PR #223 #20: App.tsx boot 必须等待 peer:frame 与 peer:grant-resolved 监听均就绪
// 后才执行 reconcileTodoList({ normalizeOnRestart: true })；卸载时正确取消迟到监听、
// 绝不运行 reconcileTodoList；任一监听注册失败时仅 console.warn 降级并继续正常启动。
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, render, waitFor } from "@testing-library/react";
import * as React from "react";
import { invokeMock, listenMock } from "../../test/setup";
import { useStore } from "../../lib/store";
import { __resetPeerSyncForTests } from "../../lib/peerSync";
import { __resetPeerGrantsForTests } from "../../lib/peerGrants";
import { __resetGrantsForTests } from "../../lib/controlGrants";
import { __resetRunningAgentsForTests } from "../../lib/runningAgents";

const reconcileTodoListMock = vi.hoisted(() => vi.fn(async () => {}));
const handleQueueInteractionMock = vi.hoisted(() => vi.fn(async () => {}));
vi.mock("../../lib/handoffDispatch", () => ({
  handleQueueInteraction: handleQueueInteractionMock,
  reconcileTodoList: reconcileTodoListMock,
}));

vi.mock("../../lib/codingMode", () => ({
  handleCodingInteraction: vi.fn(),
  refreshCodingWatches: vi.fn(),
  syncChannelCodingMode: vi.fn(),
  clearCodingModeForNewSession: vi.fn(),
}));

vi.mock("../../lib/schedules", () => ({
  initSchedules: vi.fn(() => () => {}),
}));

vi.mock("../../lib/channelClient", () => ({
  channelStart: vi.fn(),
  channelStop: vi.fn(),
  channelStatus: vi.fn().mockResolvedValue({ running: false, kind: null, last_error: null, mirror_target: false }),
  channelSetCodingMode: vi.fn().mockResolvedValue(undefined),
  channelSetMirror: vi.fn().mockResolvedValue(undefined),
  startChannelFromStore: vi.fn().mockResolvedValue(true),
  startChannelWhenReadyOnce: vi.fn().mockResolvedValue(true),
  watchChannelAuthRecovery: vi.fn(() => () => {}),
  watchChannelAuthLoss: vi.fn(() => () => {}),
  channelStartErrorText: vi.fn(() => ""),
  startChannelWatchdog: vi.fn(() => () => {}),
}));

vi.mock("../../lib/tauri", async () => {
  const actual = await vi.importActual<typeof import("../../lib/tauri")>("../../lib/tauri");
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
  startTaskSnapshotSync: vi.fn(),
  startPaneLabelsSync: vi.fn(),
}));

vi.mock("../Chat", () => ({
  Chat: () => <div data-testid="chat-stub" />,
}));
vi.mock("../AgentWorkspace", () => ({
  AgentWorkspace: ({ children }: { children: React.ReactNode }) => (
    <div data-testid="agent-workspace-stub">{children}</div>
  ),
}));
vi.mock("../TerminalPanelMulti", () => ({
  TerminalPanelMulti: () => <div data-testid="terminal-stub" />,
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

import App from "../../App";

interface Deferred<T> {
  promise: Promise<T>;
  resolve: (v: T) => void;
  reject: (e: unknown) => void;
}

function createDeferred<T>(): Deferred<T> {
  let resolve!: (v: T) => void;
  let reject!: (e: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

beforeEach(() => {
  cleanup();
  __resetPeerSyncForTests();
  __resetPeerGrantsForTests();
  __resetGrantsForTests();
  __resetRunningAgentsForTests();
  reconcileTodoListMock.mockReset();
  reconcileTodoListMock.mockResolvedValue(undefined);
  handleQueueInteractionMock.mockReset();
  invokeMock.mockReset();
  invokeMock.mockResolvedValue(undefined);
  listenMock.mockReset();
  listenMock.mockResolvedValue(() => {});
  useStore.setState({
    messages: [],
    codingMode: false,
    channelEnabled: false,
    terminal: {
      tabs: [
        {
          id: "tab_boot_1",
          layout: { kind: "leaf", paneId: "tab_boot_1" },
          panes: {
            tab_boot_1: {
              id: "tab_boot_1",
              sessionId: "",
              title: "shell",
              cwd: "/tmp",
              hasForeground: false,
              status: "pending",
              createdAt: 1,
            },
          },
          activePaneId: "tab_boot_1",
          createdAt: 1,
        },
      ],
      activeTabId: "tab_boot_1",
    },
  });
});

afterEach(() => {
  cleanup();
  __resetPeerSyncForTests();
  __resetPeerGrantsForTests();
  vi.restoreAllMocks();
});

describe("App boot peer 监听就绪门控 (#20)", () => {
  it("reconcileTodoList 严格等待 peer:frame 与 peer:grant-resolved 两者都完成订阅后才执行", async () => {
    const peerFrameDeferred = createDeferred<() => void>();
    const peerGrantDeferred = createDeferred<() => void>();
    let frameRequested = false;
    let grantRequested = false;

    listenMock.mockImplementation((event: string) => {
      if (event === "peer:frame") {
        frameRequested = true;
        return peerFrameDeferred.promise;
      }
      if (event === "peer:grant-resolved") {
        grantRequested = true;
        return peerGrantDeferred.promise;
      }
      return Promise.resolve(() => {});
    });

    const { unmount } = render(<App />);

    await waitFor(() => {
      expect(frameRequested).toBe(true);
      expect(grantRequested).toBe(true);
    });
    expect(reconcileTodoListMock).not.toHaveBeenCalled();

    // 仅 peer:frame 就绪时仍不得启动对账
    const unlistenFrame = vi.fn();
    peerFrameDeferred.resolve(unlistenFrame);
    await Promise.resolve();
    await Promise.resolve();
    expect(reconcileTodoListMock).not.toHaveBeenCalled();

    // peer:grant-resolved 也完成后才执行 reconcileTodoList({ normalizeOnRestart: true })
    const unlistenGrant = vi.fn();
    peerGrantDeferred.resolve(unlistenGrant);
    await waitFor(() => {
      expect(reconcileTodoListMock).toHaveBeenCalledWith({ normalizeOnRestart: true });
    });

    unmount();
    expect(unlistenFrame).toHaveBeenCalledTimes(1);
    expect(unlistenGrant).toHaveBeenCalledTimes(1);
  });

  it("在等待 peer 监听期间卸载会解绑两个迟到监听且绝不执行 reconcileTodoList", async () => {
    const peerFrameDeferred = createDeferred<() => void>();
    const peerGrantDeferred = createDeferred<() => void>();
    let frameRequested = false;
    let grantRequested = false;

    listenMock.mockImplementation((event: string) => {
      if (event === "peer:frame") {
        frameRequested = true;
        return peerFrameDeferred.promise;
      }
      if (event === "peer:grant-resolved") {
        grantRequested = true;
        return peerGrantDeferred.promise;
      }
      return Promise.resolve(() => {});
    });

    const { unmount } = render(<App />);
    await waitFor(() => {
      expect(frameRequested).toBe(true);
      expect(grantRequested).toBe(true);
    });

    unmount();

    const unlistenFrame = vi.fn();
    const unlistenGrant = vi.fn();
    peerFrameDeferred.resolve(unlistenFrame);
    peerGrantDeferred.resolve(unlistenGrant);
    await Promise.all([peerFrameDeferred.promise, peerGrantDeferred.promise]);
    await Promise.resolve();
    await Promise.resolve();

    expect(unlistenFrame).toHaveBeenCalledTimes(1);
    expect(unlistenGrant).toHaveBeenCalledTimes(1);
    expect(reconcileTodoListMock).not.toHaveBeenCalled();
  });

  it.each(["peer:frame", "peer:grant-resolved"] as const)(
    "%s 注册失败时打印 warn 并优雅降级继续执行 reconcileTodoList，不报 shellStartFailed",
    async (failingEvent) => {
      const warnSpy = vi.spyOn(console, "warn").mockImplementation(() => {});
      const unlistenOk = vi.fn();
      listenMock.mockImplementation((event: string) => {
        if (event === failingEvent) {
          return Promise.reject(new Error(`${failingEvent} failed`));
        }
        if (event === "peer:frame" || event === "peer:grant-resolved") {
          return Promise.resolve(unlistenOk);
        }
        return Promise.resolve(() => {});
      });

      const { unmount } = render(<App />);

      await waitFor(() => {
        expect(reconcileTodoListMock).toHaveBeenCalledWith({ normalizeOnRestart: true });
      });
      expect(warnSpy).toHaveBeenCalledWith(
        "[boot] peer listener registration failed:",
        expect.objectContaining({ message: `${failingEvent} failed` }),
      );
      // 不落 shellStartFailed 助手报错消息
      expect(
        useStore.getState().messages.some((m) => m.role === "assistant" && /启动失败|shellStartFailed/i.test(m.content)),
      ).toBe(false);

      unmount();
      expect(unlistenOk).toHaveBeenCalledTimes(1);
    },
  );
});
