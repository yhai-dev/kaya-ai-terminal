import { beforeEach, describe, expect, it, vi } from "vitest";
import { useStore } from "../store";
import {
  __resetPtyHostStateForTests,
  isSurvivingHostedPane,
  markPaneHostedSession,
  setPtyHostStatus,
} from "../ptyHostState";
import {
  askAppCloseConfirm,
  confirmAndQuitStopAllTerminals,
  stopAllHostedTerminals,
} from "../terminalTabs";
import { getCurrentConfirm, resolveConfirm } from "../confirmDialog";
import { invokeMock, toastErrorMock } from "../../test/setup";
import i18n from "i18next";

describe("L7 hosted app close copy, Quit-Stop-All (Alt+Cmd+Q), and stopAllHostedTerminals", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    invokeMock.mockReset();
    invokeMock.mockResolvedValue(undefined);
    __resetPtyHostStateForTests();
    resolveConfirm(false);
    useStore.setState({
      shellAlive: true,
      terminal: {
        tabs: [
          {
            id: "pane_h1",
            layout: { kind: "leaf", paneId: "pane_h1" },
            activePaneId: "pane_h1",
            createdAt: 1,
            panes: {
              pane_h1: {
                id: "pane_h1",
                sessionId: "gui_h1",
                title: "shell",
                cwd: "/tmp",
                hasForeground: false,
                status: "alive",
                createdAt: 1,
              },
            },
          },
        ],
        activeTabId: "pane_h1",
      },
    });
  });

  it("askAppCloseConfirm uses hosted background-persistence copy when hosted sessions are active and standard copy otherwise", async () => {
    setPtyHostStatus({
      mode: "in_process",
      host_count: 0,
      live_sessions: 0,
      live_pane_ids: [],
      live_pane_agents: {},
    });
    const p1 = askAppCloseConfirm();
    const msg1 = getCurrentConfirm()?.message;
    resolveConfirm(false);
    await p1;

    setPtyHostStatus({
      mode: "hosted",
      host_count: 1,
      live_sessions: 3,
      live_pane_ids: ["pane_h1", "pane_h2", "pane_h3"],
      live_pane_agents: {},
    });
    const p2 = askAppCloseConfirm();
    const msg2 = getCurrentConfirm()?.message;
    resolveConfirm(false);
    await p2;

    expect(msg1).toBe(i18n.t("app.confirmClose"));
    expect(msg2).toBe(i18n.t("app.confirmCloseHosted", { count: 3 }));
  });

  it("confirmAndQuitStopAllTerminals confirms, drains, shuts down all hosted terminals, and invokes app_exit_after_merge", async () => {
    const order: string[] = [];
    invokeMock.mockImplementation(async (cmd: string) => {
      order.push(cmd);
      if (cmd === "pty_host_status") {
        return {
          mode: "hosted",
          host_count: 1,
          live_sessions: 2,
          live_pane_ids: ["pane_h1", "pane_h2"],
          live_pane_agents: {},
        };
      }
      if (cmd === "pty_host_shutdown_all") return 2;
      return undefined;
    });

    const p = confirmAndQuitStopAllTerminals();
    await vi.waitFor(() => expect(getCurrentConfirm()).not.toBeNull());
    const promptMsg = getCurrentConfirm()?.message;
    resolveConfirm(true);
    await p;

    expect(promptMsg).toBe(i18n.t("app.confirmQuitStopAll", { count: 2 }));
    expect(order).toContain("pty_host_shutdown_all");
    expect(order).toContain("app_exit_after_merge");
    expect(order.indexOf("pty_host_shutdown_all")).toBeLessThan(
      order.indexOf("app_exit_after_merge"),
    );
    expect(isSurvivingHostedPane("pane_h1")).toBe(false);
  });

  it("confirmAndQuitStopAllTerminals cancels exit and shows error toast if pty_host_shutdown_all fails", async () => {
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "pty_host_status") {
        return {
          mode: "hosted",
          host_count: 1,
          live_sessions: 1,
          live_pane_ids: ["pane_h1"],
          live_pane_agents: {},
        };
      }
      if (cmd === "pty_host_shutdown_all") {
        throw new Error("shutdown_failed");
      }
      return undefined;
    });

    const p = confirmAndQuitStopAllTerminals();
    await vi.waitFor(() => expect(getCurrentConfirm()).not.toBeNull());
    resolveConfirm(true);
    await p;

    expect(toastErrorMock).toHaveBeenCalled();
    expect(invokeMock.mock.calls.some((c) => c[0] === "app_exit_after_merge")).toBe(false);
  });

  it("stopAllHostedTerminals flips alive hosted panes to dead while leaving in-process panes alive", async () => {
    setPtyHostStatus({
      mode: "hosted",
      host_count: 1,
      live_sessions: 1,
      live_pane_ids: ["pane_h1"],
      live_pane_agents: {},
    });
    markPaneHostedSession("pane_h1", "gui_h1");
    useStore.setState({
      shellAlive: true,
      terminal: {
        tabs: [
          ...useStore.getState().terminal.tabs,
          {
            id: "pane_pwsh",
            layout: { kind: "leaf", paneId: "pane_pwsh" },
            activePaneId: "pane_pwsh",
            createdAt: 2,
            panes: {
              pane_pwsh: {
                id: "pane_pwsh",
                sessionId: "inproc_pwsh",
                title: "pwsh",
                cwd: "/tmp",
                hasForeground: false,
                status: "alive",
                createdAt: 2,
              },
            },
          },
        ],
        activeTabId: "pane_h1",
      },
    });

    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "pty_host_shutdown_all") return 1;
      if (cmd === "pty_host_status") {
        return {
          mode: "hosted",
          host_count: 1,
          live_sessions: 0,
          live_pane_ids: [],
          live_pane_agents: {},
        };
      }
      return undefined;
    });

    const stopped = await stopAllHostedTerminals();
    expect(stopped).toBe(1);
    const tabs = useStore.getState().terminal.tabs;
    expect(tabs[0]!.panes.pane_h1).toMatchObject({ status: "dead", sessionId: "" });
    expect(tabs[1]!.panes.pane_pwsh).toMatchObject({ status: "alive", sessionId: "inproc_pwsh" });
    expect(useStore.getState().shellAlive).toBe(true);
  });

  it("[B2] stopAllHostedTerminals cleans up a hosted D1 session that lands during await pty_host_shutdown_all", async () => {
    setPtyHostStatus({
      mode: "hosted",
      host_count: 1,
      live_sessions: 0,
      live_pane_ids: [],
      live_pane_agents: {},
    });
    useStore.setState({
      shellAlive: false,
      terminal: {
        tabs: [
          {
            id: "pane_late",
            layout: { kind: "leaf", paneId: "pane_late" },
            activePaneId: "pane_late",
            createdAt: 1,
            panes: {
              pane_late: {
                id: "pane_late",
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
        activeTabId: "pane_late",
      },
    });

    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "pty_host_shutdown_all") {
        // Simulate in-flight D1 landing right before Rust shutdown_all sweeps it.
        markPaneHostedSession("pane_late", "gui_late_1");
        useStore.getState().setPaneSessionId("pane_late", "gui_late_1");
        return 1;
      }
      if (cmd === "pty_host_status") {
        return {
          mode: "hosted",
          host_count: 1,
          live_sessions: 0,
          live_pane_ids: [],
          live_pane_agents: {},
        };
      }
      return undefined;
    });

    const stopped = await stopAllHostedTerminals();
    expect(stopped).toBe(1);
    expect(useStore.getState().terminal.tabs[0]!.panes.pane_late).toMatchObject({
      status: "dead",
      sessionId: "",
    });
    expect(useStore.getState().shellAlive).toBe(false);
  });

  it("[B2] stopAllHostedTerminals preserves still-live hosted panes on partial multi-host shutdown", async () => {
    setPtyHostStatus({
      mode: "hosted",
      host_count: 2,
      live_sessions: 2,
      live_pane_ids: ["pane_h1", "pane_h2"],
      live_pane_agents: {},
    });
    markPaneHostedSession("pane_h1", "gui_h1");
    markPaneHostedSession("pane_h2", "gui_h2");
    useStore.setState({
      shellAlive: true,
      terminal: {
        tabs: [
          ...useStore.getState().terminal.tabs,
          {
            id: "pane_h2",
            layout: { kind: "leaf", paneId: "pane_h2" },
            activePaneId: "pane_h2",
            createdAt: 2,
            panes: {
              pane_h2: {
                id: "pane_h2",
                sessionId: "gui_h2",
                title: "shell2",
                cwd: "/tmp",
                hasForeground: false,
                status: "alive",
                createdAt: 2,
              },
            },
          },
        ],
        activeTabId: "pane_h1",
      },
    });

    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "pty_host_shutdown_all") return 1;
      if (cmd === "pty_host_status") {
        // Host 2 timed out during partial shutdown -> pane_h2 is still alive!
        return {
          mode: "degraded",
          host_count: 1,
          live_sessions: 1,
          live_pane_ids: ["pane_h2"],
          live_pane_agents: {},
          degraded_reason: "shutdown_timeout",
        };
      }
      return undefined;
    });

    await stopAllHostedTerminals();
    const tabs = useStore.getState().terminal.tabs;
    expect(tabs[0]!.panes.pane_h1).toMatchObject({ status: "dead", sessionId: "" });
    expect(tabs[1]!.panes.pane_h2).toMatchObject({ status: "alive", sessionId: "gui_h2" });
    expect(useStore.getState().shellAlive).toBe(true);
    expect(isSurvivingHostedPane("pane_h2")).toBe(true);
  });
});
