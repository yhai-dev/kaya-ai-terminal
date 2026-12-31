import { beforeEach, describe, expect, it, vi } from "vitest";

const {
  closeShellSessionMock,
  detachShellUiMock,
  appendTabHistoryToGlobalMock,
  deleteScrollbackMock,
  deleteHistoryMock,
  normalizeTodoListOnAgentExitMock,
} = vi.hoisted(() => ({
  closeShellSessionMock: vi.fn().mockResolvedValue(undefined),
  detachShellUiMock: vi.fn().mockResolvedValue(undefined),
  appendTabHistoryToGlobalMock: vi.fn().mockResolvedValue(undefined),
  deleteScrollbackMock: vi.fn().mockResolvedValue(undefined),
  deleteHistoryMock: vi.fn().mockResolvedValue(undefined),
  normalizeTodoListOnAgentExitMock: vi.fn().mockResolvedValue(undefined),
}));

vi.mock("../tauri", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../tauri")>();
  return {
    ...actual,
    closeShellSession: closeShellSessionMock,
    detachShellUi: detachShellUiMock,
    appendTabHistoryToGlobal: appendTabHistoryToGlobalMock,
    deleteScrollback: deleteScrollbackMock,
    deleteHistory: deleteHistoryMock,
    appendAppLog: vi.fn().mockResolvedValue(undefined),
  };
});

vi.mock("../handoffDispatch", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../handoffDispatch")>();
  return {
    ...actual,
    normalizeTodoListOnAgentExit: normalizeTodoListOnAgentExitMock,
  };
});

import { useStore } from "../store";
import {
  __resetPtyHostStateForTests,
  isHostedMode,
  isHostedSession,
  isSurvivingHostedPane,
  markPaneHostedSession,
  setPtyHostStatus,
} from "../ptyHostState";
import {
  closePaneCore,
  closeTabCore,
  prewarmPendingTabs,
  recordFittedPtySize,
  registerTabD1,
  reportParserWriteFailure,
  unregisterTabD1,
} from "../terminalTabs";
import { reconnectShell } from "../reconnect";
import { __grantForTests, isGranted, removeGrant } from "../controlGrants";

function seedTabs(
  tabs: Array<{
    id: string;
    paneId: string;
    sessionId: string;
    status: "pending" | "alive" | "dead";
  }>,
) {
  useStore.getState().setTerminalTabs(
    tabs.map((t) => ({
      id: t.id,
      title: t.id,
      createdAt: 1,
      layout: { kind: "leaf" as const, paneId: t.paneId },
      activePaneId: t.paneId,
      panes: {
        [t.paneId]: {
          id: t.paneId,
          title: t.paneId,
          cwd: "/tmp",
          sessionId: t.sessionId,
          status: t.status,
          hasForeground: false,
          createdAt: 1,
          lastCommand: null,
          exitCode: null,
        },
      },
    })),
  );
  if (tabs[0]) useStore.getState().setActiveTabId(tabs[0].id);
}

describe("L6a2 hosted PTY reattach, degraded draining-host, background close, and detach/close races", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    __resetPtyHostStateForTests();
    useStore.getState().setTerminalTabs([]);
    useStore.getState().setActiveTabId("");
  });

  it("prewarmPendingTabs skips surviving hosted panes in both hosted and degraded draining-host modes", async () => {
    setPtyHostStatus({
      mode: "degraded",
      host_count: 1,
      live_sessions: 1,
      live_pane_ids: ["pane-surv"],
      live_pane_agents: {},
      degraded_reason: "primary_host_disconnected",
    });
    seedTabs([
      { id: "tab-surv", paneId: "pane-surv", sessionId: "", status: "pending" },
      { id: "tab-new", paneId: "pane-new", sessionId: "", status: "pending" },
    ]);
    recordFittedPtySize("tab-surv", 100, 30);

    const survD1 = vi.fn().mockResolvedValue(undefined);
    const newD1 = vi.fn().mockResolvedValue(undefined);
    registerTabD1("pane-surv", survD1);
    registerTabD1("pane-new", newD1);
    try {
      await prewarmPendingTabs({ proxyWaitMs: 50, perTabTimeoutMs: 500 });
      expect(survD1).not.toHaveBeenCalled();
      expect(newD1).toHaveBeenCalledTimes(1);
    } finally {
      unregisterTabD1("pane-surv");
      unregisterTabD1("pane-new");
    }
  });

  it("closeTabCore explicitly closes unmounted surviving hosted background pane (including degraded draining host)", async () => {
    setPtyHostStatus({
      mode: "degraded",
      host_count: 1,
      live_sessions: 1,
      live_pane_ids: ["pane-bg-1"],
      live_pane_agents: {},
    });
    seedTabs([
      { id: "tab-bg-1", paneId: "pane-bg-1", sessionId: "", status: "pending" },
    ]);
    expect(isSurvivingHostedPane("pane-bg-1")).toBe(true);

    await closeTabCore("tab-bg-1");
    expect(closeShellSessionMock).toHaveBeenCalledWith("pane-bg-1");
    expect(isSurvivingHostedPane("pane-bg-1")).toBe(false);
  });

  it("reconnectShell detaches surviving hosted pane in degraded draining-host mode without killing host process, grants, or ToDos", async () => {
    setPtyHostStatus({
      mode: "degraded",
      host_count: 1,
      live_sessions: 1,
      live_pane_ids: ["pane-re-1"],
      live_pane_agents: {},
      degraded_reason: "primary_host_disconnected",
    });
    markPaneHostedSession("pane-re-1", "gui-re-1");
    seedTabs([
      {
        id: "tab-re-1",
        paneId: "pane-re-1",
        sessionId: "gui-re-1",
        status: "alive",
      },
    ]);
    __grantForTests("pane-re-1", "claude-code");
    expect(isHostedMode()).toBe(false);
    expect(isHostedSession("gui-re-1")).toBe(true);

    const res = await reconnectShell("pane-re-1");
    expect(res).toEqual({ ok: true });
    expect(detachShellUiMock).toHaveBeenCalledWith("gui-re-1");
    expect(closeShellSessionMock).not.toHaveBeenCalled();
    expect(normalizeTodoListOnAgentExitMock).not.toHaveBeenCalled();
    expect(isGranted("pane-re-1")).toBe(true);
    expect(useStore.getState().terminal.tabs[0]?.panes["pane-re-1"]?.status).toBe("pending");
    expect(useStore.getState().terminal.tabs[0]?.panes["pane-re-1"]?.sessionId).toBe("");
    removeGrant("pane-re-1");
  });

  it("parser failure on hosted session calls detachShellUi (never closeShellSession) and preserves surviving pane for reconnect", async () => {
    setPtyHostStatus({
      mode: "hosted",
      host_count: 1,
      live_sessions: 1,
      live_pane_ids: ["pane-pf-1"],
      live_pane_agents: {},
    });
    markPaneHostedSession("pane-pf-1", "gui-pf-1");
    seedTabs([
      {
        id: "tab-pf-1",
        paneId: "pane-pf-1",
        sessionId: "gui-pf-1",
        status: "alive",
      },
    ]);

    reportParserWriteFailure("gui-pf-1");
    await Promise.resolve();
    await Promise.resolve();

    expect(detachShellUiMock).toHaveBeenCalledWith("gui-pf-1");
    expect(closeShellSessionMock).not.toHaveBeenCalled();
    expect(isSurvivingHostedPane("pane-pf-1")).toBe(true);
    expect(useStore.getState().terminal.tabs[0]?.panes["pane-pf-1"]?.status).toBe("dead");

    const re = await reconnectShell("pane-pf-1");
    expect(re).toEqual({ ok: true });
    expect(closeShellSessionMock).not.toHaveBeenCalled();
    expect(useStore.getState().terminal.tabs[0]?.panes["pane-pf-1"]?.status).toBe("pending");
  });

  it("[B3] closeTabCore racing with in-flight parser-fail detach awaits detach before reaping detached-* via closeShellSession(pane.id)", async () => {
    setPtyHostStatus({
      mode: "hosted",
      host_count: 1,
      live_sessions: 1,
      live_pane_ids: ["pane-race-pf"],
      live_pane_agents: {},
    });
    markPaneHostedSession("pane-race-pf", "gui-race-pf");
    seedTabs([
      {
        id: "tab-race-pf",
        paneId: "pane-race-pf",
        sessionId: "gui-race-pf",
        status: "alive",
      },
    ]);

    const order: string[] = [];
    let releaseDetach!: () => void;
    detachShellUiMock.mockImplementationOnce(
      () =>
        new Promise<void>((resolve) => {
          order.push("detach_start");
          releaseDetach = () => {
            order.push("detach_done");
            resolve();
          };
        }),
    );
    closeShellSessionMock.mockImplementation(async (id: string) => {
      order.push(`close:${id}`);
    });

    // Triggers non-blocking detachShellUi("gui-race-pf") and clears pane.sessionId = "".
    reportParserWriteFailure("gui-race-pf");
    const closePromise = closeTabCore("tab-race-pf");
    await Promise.resolve();
    await Promise.resolve();
    // closeShellSession MUST NOT have fired before detach finishes!
    expect(order).toEqual(["detach_start"]);

    releaseDetach();
    await closePromise;
    expect(order).toEqual(["detach_start", "detach_done", "close:gui-race-pf", "close:pane-race-pf"]);
    expect(isSurvivingHostedPane("pane-race-pf")).toBe(false);
  });

  it("[B3] closeTabCore racing with reconnectShell detach still reaps detached-* via closeShellSession(pane.id)", async () => {
    setPtyHostStatus({
      mode: "hosted",
      host_count: 1,
      live_sessions: 1,
      live_pane_ids: ["pane-race-re"],
      live_pane_agents: {},
    });
    markPaneHostedSession("pane-race-re", "gui-race-re");
    seedTabs([
      {
        id: "tab-race-re",
        paneId: "pane-race-re",
        sessionId: "gui-race-re",
        status: "alive",
      },
    ]);

    const order: string[] = [];
    let releaseDetach!: () => void;
    detachShellUiMock.mockImplementationOnce(
      () =>
        new Promise<void>((resolve) => {
          order.push("detach_start");
          releaseDetach = () => {
            order.push("detach_done");
            resolve();
          };
        }),
    );
    closeShellSessionMock.mockImplementation(async (id: string) => {
      order.push(`close:${id}`);
    });

    const rePromise = reconnectShell("pane-race-re");
    const closePromise = closeTabCore("tab-race-re");
    await Promise.resolve();
    await Promise.resolve();
    expect(order).toEqual(["detach_start"]);

    releaseDetach();
    await Promise.all([rePromise, closePromise]);
    expect(order).toEqual(["detach_start", "detach_done", "close:gui-race-re", "close:pane-race-re"]);
    expect(isSurvivingHostedPane("pane-race-re")).toBe(false);
  });

  it("[B3] late D1 landing during closePaneCore appendTabHistoryToGlobal does not leak ghost live_pane_ids", async () => {
    setPtyHostStatus({
      mode: "hosted",
      host_count: 1,
      live_sessions: 1,
      live_pane_ids: ["pane-late"],
      live_pane_agents: {},
    });
    seedTabs([
      { id: "tab-late", paneId: "pane-late", sessionId: "", status: "pending" },
    ]);

    appendTabHistoryToGlobalMock.mockImplementationOnce(async () => {
      // Simulate late D1 landing while cleanupPaneSessionAndFiles awaits history merge.
      markPaneHostedSession("pane-late", "gui-late-1");
      useStore.getState().setPaneSessionId("pane-late", "gui-late-1");
    });

    await closePaneCore("pane-late");
    expect(closeShellSessionMock).toHaveBeenCalledWith("gui-late-1");
    expect(closeShellSessionMock).toHaveBeenCalledWith("pane-late");
    expect(isSurvivingHostedPane("pane-late")).toBe(false);
    expect(isHostedSession("gui-late-1")).toBe(false);
  });
});
