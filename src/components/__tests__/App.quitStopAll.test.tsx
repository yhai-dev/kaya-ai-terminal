import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import * as React from "react";
import { invokeMock, listenMock } from "../../test/setup";
import { useStore } from "../../lib/store";
import { __resetPtyHostStateForTests } from "../../lib/ptyHostState";
import { __resetPeerSyncForTests } from "../../lib/peerSync";
import { __resetPeerGrantsForTests } from "../../lib/peerGrants";
import { __resetGrantsForTests } from "../../lib/controlGrants";
import { __resetRunningAgentsForTests } from "../../lib/runningAgents";
import { getCurrentConfirm, resolveConfirm } from "../../lib/confirmDialog";
import { useScopedDraft } from "../AppNavigation";

vi.mock("../../lib/handoffDispatch", () => ({
  handleQueueInteraction: vi.fn(async () => {}),
  reconcileTodoList: vi.fn(async () => {}),
}));
vi.mock("../../lib/codingMode", () => ({
  handleCodingInteraction: vi.fn(),
  refreshCodingWatches: vi.fn(),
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

const dirtyDraftState = vi.hoisted(() => ({ dirty: true }));
vi.mock("../Settings", () => ({
  Settings: () => {
    useScopedDraft({
      id: "settings:test-dirty",
      label: "Settings Test",
      isDirty: () => dirtyDraftState.dirty,
      isSaving: () => false,
      save: async () => {
        dirtyDraftState.dirty = false;
        return true;
      },
      discard: () => {
        dirtyDraftState.dirty = false;
      },
    });
    return <div data-testid="settings-dirty-stub" />;
  },
}));
vi.mock("../Chat", () => ({ Chat: () => <div /> }));
vi.mock("../AgentWorkspace", () => ({
  AgentWorkspace: ({ children }: { children: React.ReactNode }) => <div>{children}</div>,
}));
vi.mock("../TerminalPanelMulti", () => ({ TerminalPanelMulti: () => <div /> }));
vi.mock("../StatusPill", () => ({ StatusPill: () => <div /> }));
vi.mock("../NewSessionButton", () => ({ NewSessionButton: () => <button>+</button> }));
vi.mock("../Toast", () => ({ ToastContainer: () => null }));
vi.mock("../LocaleProvider", () => ({
  LocaleProvider: ({ children }: { children: React.ReactNode }) => <>{children}</>,
}));

import App from "../../App";

describe("App menu://action quit_stop_terminals unsaved-draft guard ([B1])", () => {
  beforeEach(() => {
    cleanup();
    vi.clearAllMocks();
    __resetPtyHostStateForTests();
    __resetPeerSyncForTests();
    __resetPeerGrantsForTests();
    __resetGrantsForTests();
    __resetRunningAgentsForTests();
    resolveConfirm(false);
    dirtyDraftState.dirty = true;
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
  });

  afterEach(() => {
    cleanup();
    resolveConfirm(false);
    __resetPtyHostStateForTests();
  });

  it("gates quit_stop_terminals on UnsavedChangesDialog when Settings has a dirty draft, then runs shutdown_all -> app_exit_after_merge after discard", async () => {
    let menuHandler: ((ev: { payload: string }) => void) | null = null;
    listenMock.mockImplementation(async (event: string, cb: (ev: { payload: unknown }) => void) => {
      if (event === "menu://action") menuHandler = cb as (ev: { payload: string }) => void;
      return () => {};
    });

    const invokeOrder: string[] = [];
    invokeMock.mockImplementation(async (cmd: string) => {
      invokeOrder.push(cmd);
      if (cmd === "pty_host_status") {
        return {
          mode: "hosted",
          host_count: 1,
          live_sessions: 2,
          live_pane_ids: ["t1", "t2"],
          live_pane_agents: {},
        };
      }
      if (cmd === "pty_host_shutdown_all") return 2;
      return undefined;
    });

    const { unmount } = render(<App />);
    try {
      await waitFor(() => expect(menuHandler).not.toBeNull());

      // Navigate into Settings so the dirty draft is registered.
      menuHandler!({ payload: "settings" });
      await waitFor(() => expect(screen.getByTestId("settings-dirty-stub")).toBeTruthy());

      // 1) Trigger quit_stop_terminals while dirty -> UnsavedChangesDialog appears first; NO ConfirmDialog stacked!
      menuHandler!({ payload: "quit_stop_terminals" });
      await waitFor(() => expect(screen.getByRole("button", { name: "继续编辑" })).toBeTruthy());
      expect(getCurrentConfirm()).toBeNull();

      // Choosing "Continue editing" aborts quit without calling pty_host_shutdown_all.
      fireEvent.click(screen.getByRole("button", { name: "继续编辑" }));
      await waitFor(() => expect(screen.queryByRole("button", { name: "继续编辑" })).toBeNull());
      expect(invokeOrder).not.toContain("pty_host_shutdown_all");
      expect(invokeOrder).not.toContain("app_exit_after_merge");

      // 2) Trigger again and discard draft -> ConfirmDialog opens -> confirm runs shutdown_all then app_exit_after_merge!
      menuHandler!({ payload: "quit_stop_terminals" });
      await waitFor(() => expect(screen.getByRole("button", { name: "放弃更改" })).toBeTruthy());
      fireEvent.click(screen.getByRole("button", { name: "放弃更改" }));

      await waitFor(() => expect(getCurrentConfirm()).not.toBeNull());
      resolveConfirm(true);

      await waitFor(() => expect(invokeOrder).toContain("app_exit_after_merge"));
      expect(invokeOrder.indexOf("pty_host_shutdown_all")).toBeLessThan(
        invokeOrder.indexOf("app_exit_after_merge"),
      );
    } finally {
      unmount();
    }
  });
});
