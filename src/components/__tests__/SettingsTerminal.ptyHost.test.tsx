import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { SettingsTerminal } from "../SettingsTerminal";
import { useStore } from "../../lib/store";
import {
  __resetPtyHostStateForTests,
  markPaneHostedSession,
  setPtyHostStatus,
} from "../../lib/ptyHostState";
import { invokeMock, toastErrorMock } from "../../test/setup";
import { getCurrentConfirm, resolveConfirm } from "../../lib/confirmDialog";
import { toast } from "../../lib/toast";

vi.mock("../AppNavigation", () => ({
  useScopedDraft: vi.fn(),
}));
vi.mock("../SettingsDetailPage", () => ({
  SettingsDetailPage: ({
    title,
    actions,
    children,
  }: {
    title: string;
    actions?: React.ReactNode;
    children: React.ReactNode;
  }) => (
    <div>
      <h1>{title}</h1>
      <div>{actions}</div>
      <div>{children}</div>
    </div>
  ),
}));

describe("SettingsTerminal hosted PTY status & lifecycle controls", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    invokeMock.mockReset();
    invokeMock.mockResolvedValue(undefined);
    __resetPtyHostStateForTests();
    resolveConfirm(false);
    useStore.setState({
      shell: { sessionId: null, shell: "/bin/zsh", cwd: "/tmp" },
      shellAlive: true,
      terminal: {
        tabs: [
          {
            id: "pane_1",
            layout: { kind: "leaf", paneId: "pane_1" },
            activePaneId: "pane_1",
            createdAt: 1,
            panes: {
              pane_1: {
                id: "pane_1",
                sessionId: "gui_1",
                title: "shell",
                cwd: "/tmp",
                hasForeground: false,
                status: "alive",
                createdAt: 1,
              },
            },
          },
        ],
        activeTabId: "pane_1",
      },
    });
  });

  afterEach(() => {
    cleanup();
  });

  it("hides hosted PTY section in in_process mode and never renders a user disable toggle", () => {
    setPtyHostStatus({
      mode: "in_process",
      host_count: 0,
      live_sessions: 0,
      live_pane_ids: [],
      live_pane_agents: {},
    });
    render(<SettingsTerminal />);
    expect(screen.queryByTestId("settings-pty-host-section")).toBeNull();
  });

  it("renders hosted status, draining hint, and Stop All confirmation without any disable toggle", async () => {
    const infoSpy = vi.spyOn(toast, "info");
    setPtyHostStatus({
      mode: "hosted",
      host_count: 2,
      live_sessions: 2,
      live_pane_ids: ["pane_1", "pane_2"],
      live_pane_agents: {},
    });
    markPaneHostedSession("pane_1", "gui_1");

    let stopped = false;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "pty_host_shutdown_all") {
        stopped = true;
        return 2;
      }
      if (cmd === "pty_host_status") {
        return stopped
          ? {
              mode: "hosted",
              host_count: 1,
              live_sessions: 0,
              live_pane_ids: [],
              live_pane_agents: {},
            }
          : {
              mode: "hosted",
              host_count: 2,
              live_sessions: 2,
              live_pane_ids: ["pane_1", "pane_2"],
              live_pane_agents: {},
            };
      }
      return undefined;
    });

    render(<SettingsTerminal />);
    expect(screen.getByTestId("settings-pty-host-section")).toBeTruthy();
    expect(screen.getByTestId("settings-pty-host-draining")).toBeTruthy();
    expect(screen.queryByTestId("settings-pty-host-retry")).toBeNull();
    // Strictly no disable toggle checkbox inside the hosted PTY section!
    expect(
      screen.getByTestId("settings-pty-host-section").querySelector('input[type="checkbox"]'),
    ).toBeNull();

    fireEvent.click(screen.getByTestId("settings-pty-host-stop-all"));
    await waitFor(() => expect(getCurrentConfirm()).not.toBeNull());
    resolveConfirm(true);

    await waitFor(() => {
      expect(invokeMock.mock.calls.some((c) => c[0] === "pty_host_shutdown_all")).toBe(true);
    });
    await waitFor(() => {
      expect(infoSpy).toHaveBeenCalled();
    });
    // Previously alive hosted pane is marked dead cleanly so user can reconnect.
    expect(useStore.getState().terminal.tabs[0]!.panes.pane_1!.status).toBe("dead");
    expect(useStore.getState().shellAlive).toBe(false);
    infoSpy.mockRestore();
  });

  it("renders degraded reason and Retry Connection button that calls pty_host_retry_connect and adopts surviving orphans", async () => {
    const infoSpy = vi.spyOn(toast, "info");
    setPtyHostStatus({
      mode: "degraded",
      host_count: 0,
      live_sessions: 0,
      live_pane_ids: [],
      live_pane_agents: {},
      degraded_reason: "connect_timeout",
    });

    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "pty_host_status") {
        return {
          mode: "degraded",
          host_count: 0,
          live_sessions: 0,
          live_pane_ids: [],
          live_pane_agents: {},
          degraded_reason: "connect_timeout",
        };
      }
      if (cmd === "pty_host_retry_connect") {
        return {
          mode: "hosted",
          host_count: 1,
          live_sessions: 2,
          live_pane_ids: ["pane_1", "pane_orphan_retry"],
          live_pane_agents: {},
        };
      }
      return undefined;
    });

    render(<SettingsTerminal />);
    expect(screen.getByTestId("settings-pty-host-reason")).toBeTruthy();
    fireEvent.click(screen.getByTestId("settings-pty-host-retry"));

    await waitFor(() => {
      expect(invokeMock.mock.calls.some((c) => c[0] === "pty_host_retry_connect")).toBe(true);
    });
    await waitFor(() => {
      expect(infoSpy).toHaveBeenCalled();
    });
    expect(toastErrorMock).not.toHaveBeenCalled();
    expect(useStore.getState().terminal.tabs.map((t) => t.id)).toContain("pane_orphan_retry");
    infoSpy.mockRestore();
  });

  it("[B3] Retry Connection still triggers agent_status_snapshot when all recovered panes already exist in store (adoptedPaneIds empty)", async () => {
    const infoSpy = vi.spyOn(toast, "info");
    useStore.setState({
      terminal: {
        tabs: [
          {
            id: "pane_1",
            layout: { kind: "leaf", paneId: "pane_1" },
            activePaneId: "pane_1",
            createdAt: 1,
            panes: {
              pane_1: {
                id: "pane_1",
                sessionId: "",
                title: "shell",
                cwd: "/tmp",
                hasForeground: false,
                status: "dead",
                createdAt: 1,
              },
            },
          },
        ],
        activeTabId: "pane_1",
      },
    });
    setPtyHostStatus({
      mode: "degraded",
      host_count: 0,
      live_sessions: 0,
      live_pane_ids: [],
      live_pane_agents: {},
      degraded_reason: "connect_timeout",
    });

    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "pty_host_status") {
        return {
          mode: "degraded",
          host_count: 0,
          live_sessions: 0,
          live_pane_ids: [],
          live_pane_agents: {},
          degraded_reason: "connect_timeout",
        };
      }
      if (cmd === "pty_host_retry_connect") {
        // Only pane_1 (already persisted in store!) recovered -> adoptedPaneIds is empty.
        return {
          mode: "hosted",
          host_count: 1,
          live_sessions: 1,
          live_pane_ids: ["pane_1"],
          live_pane_agents: { pane_1: "claude-code" },
        };
      }
      if (cmd === "agent_status_snapshot") return [];
      return undefined;
    });

    render(<SettingsTerminal />);
    fireEvent.click(screen.getByTestId("settings-pty-host-retry"));

    await waitFor(() => {
      expect(invokeMock.mock.calls.some((c) => c[0] === "agent_status_snapshot")).toBe(true);
    });
    expect(useStore.getState().terminal.tabs[0]!.panes.pane_1!.status).toBe("pending");
    infoSpy.mockRestore();
  });
});
