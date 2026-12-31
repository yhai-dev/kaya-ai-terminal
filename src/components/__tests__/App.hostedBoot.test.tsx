import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, render, waitFor } from "@testing-library/react";
import * as React from "react";
import { invokeMock, listenMock } from "../../test/setup";
import { useStore } from "../../lib/store";
import { __resetPtyHostStateForTests, getPtyHostStatus } from "../../lib/ptyHostState";
import { __resetPeerSyncForTests } from "../../lib/peerSync";
import { __resetPeerGrantsForTests } from "../../lib/peerGrants";
import { __resetGrantsForTests } from "../../lib/controlGrants";
import { __resetRunningAgentsForTests, listRunningAgents } from "../../lib/runningAgents";

const reconcileTodoListMock = vi.hoisted(() => vi.fn(async () => {}));
const pruneHistoryOrphansMock = vi.hoisted(() => vi.fn(async () => 0));
const copyGlobalHistoryToTabMock = vi.hoisted(() => vi.fn(async () => {}));
const refreshCodingWatchesMock = vi.hoisted(() => vi.fn(async () => {}));

vi.mock("../../lib/handoffDispatch", () => ({
  handleQueueInteraction: vi.fn(async () => {}),
  reconcileTodoList: reconcileTodoListMock,
}));
vi.mock("../../lib/codingMode", () => ({
  handleCodingInteraction: vi.fn(),
  refreshCodingWatches: refreshCodingWatchesMock,
  syncChannelCodingMode: vi.fn(),
  clearCodingModeForNewSession: vi.fn(),
}));
vi.mock("../../lib/schedules", () => ({ initSchedules: vi.fn(() => () => {}) }));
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
    pruneHistoryOrphans: pruneHistoryOrphansMock,
    copyGlobalHistoryToTab: copyGlobalHistoryToTabMock,
    onShellOutput: vi.fn().mockResolvedValue(() => {}),
    onShellDebug: vi.fn().mockResolvedValue(() => {}),
    probeEnv: vi.fn().mockResolvedValue({}),
    validateDir: vi.fn().mockResolvedValue({ ok: true }),
    getHomeDir: vi.fn().mockResolvedValue("/Users/fake"),
  };
});
vi.mock("../../lib/reconnect", () => ({ reconnectShell: vi.fn().mockResolvedValue({ ok: true }) }));
vi.mock("../../lib/llmEventListener", () => ({
  registerLlmEventListener: vi.fn().mockResolvedValue(() => {}),
  cancelPendingLlmListenerInstall: vi.fn(),
}));
vi.mock("../../lib/llmClient", () => ({ llmLastPersistError: vi.fn().mockResolvedValue(null) }));
vi.mock("../../lib/appInfo", () => ({ getAppInfo: vi.fn().mockResolvedValue(null) }));
vi.mock("../../lib/audit", () => ({ recordEvent: vi.fn() }));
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
vi.mock("../Chat", () => ({ Chat: () => <div data-testid="chat-stub" /> }));
vi.mock("../AgentWorkspace", () => ({
  AgentWorkspace: ({ children }: { children: React.ReactNode }) => <div>{children}</div>,
}));
vi.mock("../TerminalPanelMulti", () => ({ TerminalPanelMulti: () => <div /> }));
vi.mock("../Settings", () => ({ Settings: () => null }));
vi.mock("../StatusPill", () => ({ StatusPill: () => <div /> }));
vi.mock("../NewSessionButton", () => ({ NewSessionButton: () => <button>+</button> }));
vi.mock("../Toast", () => ({ ToastContainer: () => null }));
vi.mock("../LocaleProvider", () => ({
  LocaleProvider: ({ children }: { children: React.ReactNode }) => <>{children}</>,
}));

import App from "../../App";

describe("App boot hosted PTY reconciliation ordering", () => {
  beforeEach(() => {
    cleanup();
    vi.clearAllMocks();
    __resetPtyHostStateForTests();
    __resetPeerSyncForTests();
    __resetPeerGrantsForTests();
    __resetGrantsForTests();
    __resetRunningAgentsForTests();
    invokeMock.mockReset();
    invokeMock.mockResolvedValue(undefined);
    listenMock.mockReset();
    listenMock.mockResolvedValue(() => {});
  });

  afterEach(() => {
    cleanup();
    __resetPtyHostStateForTests();
  });

  it("refreshes hosted status, heals dead surviving pane, adopts orphan pane BEFORE pruneHistoryOrphans, skips copyGlobalHistoryToTab for surviving panes, and keeps reconcileTodoList signature", async () => {
    let statusAtReconcile: string | null = null;
    reconcileTodoListMock.mockImplementation(async () => {
      statusAtReconcile = getPtyHostStatus().mode;
    });

    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "pty_host_status") {
        return {
          mode: "hosted",
          host_count: 1,
          live_sessions: 2,
          live_pane_ids: ["pane_dead_surv", "pane_orphan"],
          live_pane_agents: { pane_orphan: "claude-code" },
        };
      }
      return undefined;
    });

    useStore.setState({
      messages: [],
      codingMode: false,
      channelEnabled: false,
      terminal: {
        tabs: [
          {
            id: "pane_dead_surv",
            layout: { kind: "leaf", paneId: "pane_dead_surv" },
            activePaneId: "pane_dead_surv",
            createdAt: 1,
            panes: {
              pane_dead_surv: {
                id: "pane_dead_surv",
                sessionId: "",
                title: "shell",
                cwd: "/tmp",
                hasForeground: false,
                status: "dead",
                createdAt: 1,
              },
            },
          },
          {
            id: "pane_cold_new",
            layout: { kind: "leaf", paneId: "pane_cold_new" },
            activePaneId: "pane_cold_new",
            createdAt: 2,
            panes: {
              pane_cold_new: {
                id: "pane_cold_new",
                sessionId: "",
                title: "shell",
                cwd: "/tmp",
                hasForeground: false,
                status: "pending",
                createdAt: 2,
              },
            },
          },
        ],
        activeTabId: "pane_dead_surv",
      },
    });

    const { unmount } = render(<App />);
    try {
      await waitFor(() => {
        expect(reconcileTodoListMock).toHaveBeenCalledWith({ normalizeOnRestart: true });
      });

      expect(statusAtReconcile).toBe("hosted");
      const tabs = useStore.getState().terminal.tabs;
      expect(tabs.map((t) => t.id)).toEqual(["pane_dead_surv", "pane_cold_new", "pane_orphan"]);
      expect(tabs[0]!.panes.pane_dead_surv!.status).toBe("pending");
      expect(tabs[2]!.panes.pane_orphan!.status).toBe("pending");

      // pruneHistoryOrphans MUST include the adopted orphan paneId!
      expect(pruneHistoryOrphansMock).toHaveBeenCalledTimes(1);
      const keepIds = (pruneHistoryOrphansMock.mock.calls[0] as unknown[])[0] as string[];
      expect(keepIds).toEqual(["pane_dead_surv", "pane_cold_new", "pane_orphan"]);

      // copyGlobalHistoryToTab only runs for non-surviving pane_cold_new!
      expect(copyGlobalHistoryToTabMock).toHaveBeenCalledTimes(1);
      expect(copyGlobalHistoryToTabMock).toHaveBeenCalledWith("pane_cold_new");
    } finally {
      unmount();
    }
  });

  it("[B1] adopted orphan pane with codingMode:false populates runningAgents after boot refresh", async () => {
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "pty_host_status") {
        return {
          mode: "hosted",
          host_count: 1,
          live_sessions: 1,
          live_pane_ids: ["pane_orphan_agent"],
          live_pane_agents: { pane_orphan_agent: "claude-code" },
        };
      }
      if (cmd === "agent_status_snapshot") {
        return [
          {
            tab_id: "pane_orphan_agent",
            agent_id: "claude-code",
            display_name: "Claude Code",
            state: "running",
            excerpt: "working",
            options: [],
          },
        ];
      }
      return undefined;
    });

    useStore.setState({
      messages: [],
      codingMode: false,
      channelEnabled: false,
      todoList: [],
      terminal: { tabs: [], activeTabId: "" },
    });

    const { unmount } = render(<App />);
    try {
      await waitFor(() => {
        expect(listRunningAgents().map((a) => `${a.paneId}:${a.agentId}`)).toContain(
          "pane_orphan_agent:claude-code",
        );
      });
    } finally {
      unmount();
    }
  });

  it("[B1] codingMode:true awaits refreshCodingWatches strictly before reconcileTodoList", async () => {
    const order: string[] = [];
    let releaseWatches!: () => void;
    refreshCodingWatchesMock.mockImplementationOnce(
      () =>
        new Promise<void>((resolve) => {
          order.push("watches_start");
          releaseWatches = () => {
            order.push("watches_done");
            resolve();
          };
        }),
    );
    reconcileTodoListMock.mockImplementationOnce(async () => {
      order.push("reconcile_todo");
    });

    useStore.setState({
      messages: [],
      codingMode: true,
      channelEnabled: false,
      terminal: {
        tabs: [
          {
            id: "t1",
            layout: { kind: "leaf", paneId: "t1" },
            activePaneId: "t1",
            createdAt: 1,
            panes: {
              t1: {
                id: "t1",
                sessionId: "",
                title: "shell",
                cwd: "/tmp",
                hasForeground: false,
                status: "pending",
                createdAt: 1,
              },
            },
          },
        ],
        activeTabId: "t1",
      },
    });

    const { unmount } = render(<App />);
    try {
      await waitFor(() => expect(order).toEqual(["watches_start"]));
      await Promise.resolve();
      expect(reconcileTodoListMock).not.toHaveBeenCalled();

      releaseWatches();
      await waitFor(() =>
        expect(order).toEqual(["watches_start", "watches_done", "reconcile_todo"]),
      );
    } finally {
      unmount();
    }
  });
});
