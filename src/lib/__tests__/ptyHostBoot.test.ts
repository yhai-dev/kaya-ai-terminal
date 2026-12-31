import { beforeEach, describe, expect, it } from "vitest";
import { useStore, type TerminalTab } from "../store";
import { reconcileHostedTabsAtBoot } from "../ptyHostBoot";
import {
  __resetPtyHostStateForTests,
  markPaneHostedSession,
  setPtyHostStatus,
} from "../ptyHostState";
import {
  __resetRunningAgentsForTests,
  beginAgentStatusSnapshot,
  getRunningAgent,
} from "../runningAgents";

function makeTab(id: string, paneId: string, status: "pending" | "alive" | "dead", sessionId = ""): TerminalTab {
  return {
    id,
    layout: { kind: "leaf", paneId },
    activePaneId: paneId,
    createdAt: 1,
    panes: {
      [paneId]: {
        id: paneId,
        sessionId,
        title: "shell",
        cwd: "/work",
        hasForeground: false,
        status,
        createdAt: 1,
      },
    },
  };
}

describe("reconcileHostedTabsAtBoot", () => {
  beforeEach(() => {
    useStore.setState(useStore.getInitialState());
    useStore.setState({
      shell: { sessionId: null, shell: "/bin/zsh", cwd: "/Users/test" },
      terminal: { tabs: [], activeTabId: "" },
    });
  });

  it("no-ops in in_process mode even if live_pane_ids were populated", () => {
    useStore.setState({
      terminal: {
        tabs: [makeTab("t1", "t1", "dead")],
        activeTabId: "t1",
      },
    });
    const res = reconcileHostedTabsAtBoot({
      mode: "in_process",
      host_count: 0,
      live_sessions: 1,
      live_pane_ids: ["t1", "orphan_1"],
      live_pane_agents: {},
    });
    expect(res).toEqual({ healedPaneIds: [], adoptedPaneIds: [] });
    expect(useStore.getState().terminal.tabs).toHaveLength(1);
    expect(useStore.getState().terminal.tabs[0]!.panes.t1!.status).toBe("dead");
  });

  it("heals dead surviving panes and adopts missing orphan panes in hosted mode (and is idempotent)", () => {
    useStore.setState({
      terminal: {
        tabs: [
          makeTab("t_dead", "t_dead", "dead"),
          makeTab("t_dead_non_surv", "t_dead_non_surv", "dead"),
          makeTab("t_alive_with_sid", "t_alive_with_sid", "alive", "gui_already_mounted"),
        ],
        activeTabId: "t_dead",
      },
    });

    const status = {
      mode: "hosted" as const,
      host_count: 1,
      live_sessions: 3,
      live_pane_ids: ["t_dead", "t_alive_with_sid", "orphan_p1", "orphan_p1"],
      live_pane_agents: { orphan_p1: "claude-code" },
    };
    const first = reconcileHostedTabsAtBoot(status);
    expect(first).toEqual({
      healedPaneIds: ["t_dead"],
      adoptedPaneIds: ["orphan_p1"],
    });

    const tabs = useStore.getState().terminal.tabs;
    expect(tabs).toHaveLength(4);
    expect(tabs[0]!.panes.t_dead!.status).toBe("pending");
    expect(tabs[0]!.panes.t_dead!.sessionId).toBe("");
    // Non-surviving dead pane stays dead.
    expect(tabs[1]!.panes.t_dead_non_surv!.status).toBe("dead");
    // Mounted alive pane with active sessionId is untouched.
    expect(tabs[2]!.panes.t_alive_with_sid!.status).toBe("alive");
    expect(tabs[2]!.panes.t_alive_with_sid!.sessionId).toBe("gui_already_mounted");
    // Adopted orphan tab created cleanly.
    expect(tabs[3]!).toMatchObject({
      id: "orphan_p1",
      activePaneId: "orphan_p1",
      layout: { kind: "leaf", paneId: "orphan_p1" },
    });
    expect(tabs[3]!.panes.orphan_p1).toMatchObject({
      id: "orphan_p1",
      status: "pending",
      sessionId: "",
      cwd: "/Users/test",
    });

    // Idempotent second run (e.g. StrictMode / HMR).
    const second = reconcileHostedTabsAtBoot(status);
    expect(second).toEqual({ healedPaneIds: [], adoptedPaneIds: [] });
    expect(useStore.getState().terminal.tabs).toHaveLength(4);
  });

  it("works in degraded mode with surviving draining-host panes and avoids tab ID collisions", () => {
    // Existing tab has tab.id === "pane_clash" while its leaf pane is "pane_other".
    useStore.setState({
      terminal: {
        tabs: [makeTab("pane_clash", "pane_other", "pending")],
        activeTabId: "pane_clash",
      },
    });

    const res = reconcileHostedTabsAtBoot({
      mode: "degraded",
      host_count: 1,
      live_sessions: 1,
      live_pane_ids: ["pane_clash"],
      live_pane_agents: {},
      degraded_reason: "primary_host_disconnected",
    });
    expect(res).toEqual({ healedPaneIds: [], adoptedPaneIds: ["pane_clash"] });
    const tabs = useStore.getState().terminal.tabs;
    expect(tabs).toHaveLength(2);
    expect(tabs[1]!.id).toBe("recovered-pane_clash");
    expect(tabs[1]!.activePaneId).toBe("pane_clash");
    expect(tabs[1]!.panes.pane_clash!.status).toBe("pending");
  });

  it("heals empty activeTabId immediately when adopting orphans into an empty store", () => {
    const res = reconcileHostedTabsAtBoot({
      mode: "hosted",
      host_count: 1,
      live_sessions: 1,
      live_pane_ids: ["orphan_first"],
      live_pane_agents: {},
    });
    expect(res).toEqual({ healedPaneIds: [], adoptedPaneIds: ["orphan_first"] });
    expect(useStore.getState().terminal.activeTabId).toBe("orphan_first");
  });

  it("[B1] beginAgentStatusSnapshot accepts surviving hosted pane completing Phase-2 AttachUi mid-snapshot, while rejecting in-process/rotated sessions", () => {
    __resetPtyHostStateForTests();
    __resetRunningAgentsForTests();
    setPtyHostStatus({
      mode: "hosted",
      host_count: 1,
      live_sessions: 1,
      live_pane_ids: ["pane_hosted_attach"],
      live_pane_agents: { pane_hosted_attach: "claude-code" },
    });
    useStore.setState({
      terminal: {
        tabs: [
          makeTab("pane_hosted_attach", "pane_hosted_attach", "pending", ""),
          makeTab("pane_inproc", "pane_inproc", "pending", ""),
        ],
        activeTabId: "pane_hosted_attach",
      },
    });

    const guard = beginAgentStatusSnapshot();
    // Phase-2 AttachUi lands on pane_hosted_attach while snapshot is in flight.
    markPaneHostedSession("pane_hosted_attach", "gui_hosted_1");
    useStore.getState().setPaneSessionId("pane_hosted_attach", "gui_hosted_1");
    // In-process session lands on pane_inproc (NOT hosted) -> must still be rejected!
    useStore.getState().setPaneSessionId("pane_inproc", "inproc_1");

    guard.apply([
      {
        tab_id: "pane_hosted_attach",
        agent_id: "claude-code",
        display_name: "Claude Code",
        state: "running",
        excerpt: "still working",
        options: [],
      },
      {
        tab_id: "pane_inproc",
        agent_id: "codex",
        display_name: "Codex",
        state: "idle",
        excerpt: "",
        options: [],
      },
    ]);

    expect(getRunningAgent("pane_hosted_attach")?.agentId).toBe("claude-code");
    expect(getRunningAgent("pane_inproc")).toBeUndefined();
    __resetPtyHostStateForTests();
    __resetRunningAgentsForTests();
  });

  it("beginAgentStatusSnapshot handles rehydrated panes whose persisted sessionId is undefined (both non-hosted reload and hosted Phase-2 attach)", () => {
    __resetPtyHostStateForTests();
    __resetRunningAgentsForTests();
    setPtyHostStatus({
      mode: "hosted",
      host_count: 1,
      live_sessions: 1,
      live_pane_ids: ["pane_hosted_undef"],
      live_pane_agents: { pane_hosted_undef: "claude-code" },
    });
    const rehydratedTab = (id: string): TerminalTab => {
      const tab = makeTab(id, id, "pending", "");
      // Simulate zustand persist partialize omitting sessionId on same-version reload.
      delete (tab.panes[id] as Partial<TerminalTab["panes"][string]>).sessionId;
      return tab;
    };
    useStore.setState({
      terminal: {
        tabs: [
          rehydratedTab("pane_plain_undef"),
          rehydratedTab("pane_hosted_undef"),
          rehydratedTab("pane_inproc_spawned"),
        ],
        activeTabId: "pane_plain_undef",
      },
    });

    const guard = beginAgentStatusSnapshot();
    // Surviving hosted pane completes Phase-2 AttachUi from undefined -> gui_hosted_2.
    markPaneHostedSession("pane_hosted_undef", "gui_hosted_2");
    useStore.getState().setPaneSessionId("pane_hosted_undef", "gui_hosted_2");
    // Non-hosted pane spawns an in-process session mid-snapshot -> must still be rejected.
    useStore.getState().setPaneSessionId("pane_inproc_spawned", "inproc_new");

    guard.apply([
      {
        tab_id: "pane_plain_undef",
        agent_id: "codex",
        display_name: "Codex",
        state: "waiting",
        excerpt: "reload check",
        options: [],
      },
      {
        tab_id: "pane_hosted_undef",
        agent_id: "claude-code",
        display_name: "Claude Code",
        state: "running",
        excerpt: "hosted undef",
        options: [],
      },
      {
        tab_id: "pane_inproc_spawned",
        agent_id: "kimi-code",
        display_name: "Kimi Code",
        state: "idle",
        excerpt: "",
        options: [],
      },
    ]);

    expect(getRunningAgent("pane_plain_undef")?.agentId).toBe("codex");
    expect(getRunningAgent("pane_hosted_undef")?.agentId).toBe("claude-code");
    expect(getRunningAgent("pane_inproc_spawned")).toBeUndefined();
    __resetPtyHostStateForTests();
    __resetRunningAgentsForTests();
  });
});
