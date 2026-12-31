import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { useStore } from "../store";
import { useAuth } from "../auth";
import { __resetPtyHostStateForTests, setPtyHostStatus } from "../ptyHostState";
import {
  __resetRunningAgentsForTests,
  applyInteractionEvent,
  getRunningAgent,
} from "../runningAgents";
import { toastWarningMock } from "../../test/setup";

const { runAgentMock, taskRepoDigestMock, agentStatusSnapshotMock } = vi.hoisted(() => ({
  runAgentMock: vi.fn().mockResolvedValue("started"),
  taskRepoDigestMock: vi.fn().mockResolvedValue({ kind: "not_a_repo" }),
  agentStatusSnapshotMock: vi.fn().mockResolvedValue([]),
}));

vi.mock("../llm", () => ({
  runAgent: runAgentMock,
  isLocalBaseUrl: vi.fn(() => false),
}));
vi.mock("../llmEventListener", () => ({
  getCurrentTurnConversationId: vi.fn(() => "conv_reattach"),
}));
vi.mock("../chatCommands", () => ({ bindAgentTarget: vi.fn() }));
vi.mock("../controlGrants", () => ({
  isGranted: vi.fn(() => true),
  invalidateGrantMirror: vi.fn(),
  hasPendingGrantRequest: vi.fn(() => false),
  healGrantMirrorFromRust: vi.fn(async () => true),
}));
vi.mock("../tauri", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../tauri")>()),
  taskRepoDigest: taskRepoDigestMock,
  agentStatusSnapshot: agentStatusSnapshotMock,
}));

import {
  __resetHandoffDispatchForTests,
  __resetTimingAskForTests,
  reconcileTodoList,
  reobserveAgentTodo,
} from "../handoffDispatch";
import { VERIFY_SETTLE_DELAY_MS } from "../handoffQueueCore";

const PAID_SNAPSHOT = {
  user_id: "usr_hosted",
  provider: "wechat",
  plan: "trial",
  status: "active",
  has_access: true,
  trial_expires_at: new Date(Date.now() + 5 * 86400000).toISOString(),
  subscription_expires_at: null,
  balance_fen: 0,
  updated_at: new Date().toISOString(),
};

async function seedPaneAndTodo(opts: {
  paneId: string;
  agentId: string;
  title: string;
  watchPaneId?: string;
  deviceId?: string;
}): Promise<string> {
  const cur = useStore.getState();
  const hasPane = cur.terminal.tabs.some((t) => Boolean(t.panes[opts.paneId]));
  if (!hasPane) {
    useStore.setState({
      terminal: {
        tabs: [
          ...cur.terminal.tabs,
          {
            id: opts.paneId,
            layout: { kind: "leaf", paneId: opts.paneId },
            activePaneId: opts.paneId,
            createdAt: 1,
            panes: {
              [opts.paneId]: {
                id: opts.paneId,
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
        activeTabId: cur.terminal.activeTabId || opts.paneId,
      },
    });
  }
  const id = await useStore.getState().addAgentTodo({
    title: opts.title,
    brief: `do ${opts.title}`,
    target: {
      agentId: opts.agentId,
      paneId: opts.paneId,
      ...(opts.deviceId ? { deviceId: opts.deviceId } : {}),
    },
    ...(opts.watchPaneId ? { watchPaneId: opts.watchPaneId } : {}),
  });
  if (!id) throw new Error(`failed to add todo ${opts.title}`);
  return id;
}

describe("L6b reconcileTodoList hosted Coding Agent keep-alive", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    __resetPtyHostStateForTests();
    __resetRunningAgentsForTests();
    __resetHandoffDispatchForTests();
    __resetTimingAskForTests();
    useAuth.setState({ settled: true, snapshot: PAID_SNAPSHOT } as never);
    useStore.setState({
      terminal: { tabs: [], activeTabId: "" },
      todoList: [],
      codingMode: true,
      llmStreaming: false,
      llm: { ...useStore.getState().llm, apiKey: "k" },
      agentTarget: null,
      pendingAgentTargetNote: null,
    });
    runAgentMock.mockResolvedValue("started");
    taskRepoDigestMock.mockResolvedValue({ kind: "not_a_repo" });
    agentStatusSnapshotMock.mockResolvedValue([]);
  });

  afterEach(() => {
    vi.useRealTimers();
    __resetHandoffDispatchForTests();
  });

  it("keeps running local ToDo running when surviving hosted pane still runs matching agent, hydrates agentStatusSnapshot, and re-arms perception", async () => {
    vi.useFakeTimers();
    setPtyHostStatus({
      mode: "hosted",
      host_count: 1,
      live_sessions: 2,
      live_pane_ids: ["pane_keep", "pane_watch_alive"],
      live_pane_agents: {
        pane_keep: "claude-code",
        pane_watch_alive: "claude-code",
      },
    });
    const keepId = await seedPaneAndTodo({
      paneId: "pane_keep",
      agentId: "claude-code",
      title: "Keep Alive Task",
      watchPaneId: "pane_keep",
    });
    const deadWatchId = await seedPaneAndTodo({
      paneId: "pane_keep",
      agentId: "claude-code",
      title: "Dead Watch Cleanup",
      watchPaneId: "pane_dead_watch",
    });
    await useStore.getState().markAgentTodoRunning(keepId, "pane_keep");
    await useStore.getState().markAgentTodoRunning(deadWatchId, "pane_keep");

    // Backend snapshot reports surviving agent already sitting idle -> 5s direct perceive must arm.
    agentStatusSnapshotMock.mockResolvedValueOnce([
      {
        tab_id: "pane_keep",
        agent_id: "claude-code",
        display_name: "Claude Code",
        state: "idle",
        excerpt: "done",
        options: [],
      },
    ]);

    await reconcileTodoList({ normalizeOnRestart: true });

    const q = useStore.getState().todoList;
    expect(q.find((t) => t.id === keepId)).toMatchObject({
      state: "running",
      target: { agentId: "claude-code", paneId: "pane_keep" },
      watchPaneId: "pane_keep",
    });
    expect(q.find((t) => t.id === deadWatchId)).toMatchObject({
      state: "running",
      target: { agentId: "claude-code", paneId: "pane_keep" },
      watchPaneId: undefined,
    });
    expect(agentStatusSnapshotMock).toHaveBeenCalledTimes(1);
    expect(getRunningAgent("pane_keep")?.state).toBe("idle");

    // Advance past VERIFY_SETTLE_DELAY_MS -> direct perception turn fires!
    await vi.advanceTimersByTimeAsync(VERIFY_SETTLE_DELAY_MS + 50);
    expect(runAgentMock).toHaveBeenCalled();
  });

  it("settles running local ToDo to failed(sensing_failed) preserving target.paneId when pane survived but foreground agent exited or changed", async () => {
    setPtyHostStatus({
      mode: "hosted",
      host_count: 1,
      live_sessions: 2,
      live_pane_ids: ["pane_shell", "pane_other_agent"],
      live_pane_agents: {
        pane_other_agent: "codex",
      },
    });
    const exitedId = await seedPaneAndTodo({
      paneId: "pane_shell",
      agentId: "claude-code",
      title: "Exited Back To Shell",
      watchPaneId: "pane_shell",
    });
    const swappedId = await seedPaneAndTodo({
      paneId: "pane_other_agent",
      agentId: "claude-code",
      title: "Different Foreground Agent",
      watchPaneId: "pane_other_agent",
    });
    await useStore.getState().markAgentTodoRunning(exitedId, "pane_shell");
    await useStore.getState().markAgentTodoRunning(swappedId, "pane_other_agent");

    await reconcileTodoList({ normalizeOnRestart: true });

    const q = useStore.getState().todoList;
    const exited = q.find((t) => t.id === exitedId)!;
    expect(exited.state).toBe("failed");
    expect(exited.failCause).toBe("sensing_failed");
    expect(exited.failReason).toBeTruthy();
    expect(exited.target).toEqual({ agentId: "claude-code", paneId: "pane_shell" });
    expect(exited.watchPaneId).toBeUndefined();

    const swapped = q.find((t) => t.id === swappedId)!;
    expect(swapped.state).toBe("failed");
    expect(swapped.failCause).toBe("sensing_failed");
    expect(swapped.target).toEqual({ agentId: "claude-code", paneId: "pane_other_agent" });
    expect(swapped.watchPaneId).toBeUndefined();

    // A second consecutive restart with the pane still alive must keep target.paneId intact.
    await reconcileTodoList({ normalizeOnRestart: true });
    expect(useStore.getState().todoList.find((t) => t.id === exitedId)!.target).toEqual({
      agentId: "claude-code",
      paneId: "pane_shell",
    });
  });

  it("resets dead non-surviving pane ToDo to pending while keeping degraded draining-host matching agent running", async () => {
    setPtyHostStatus({
      mode: "degraded",
      host_count: 1,
      live_sessions: 1,
      live_pane_ids: ["pane_draining"],
      live_pane_agents: { pane_draining: "claude-code" },
      degraded_reason: "primary_host_disconnected",
    });

    const drainingId = await seedPaneAndTodo({
      paneId: "pane_draining",
      agentId: "claude-code",
      title: "Surviving Draining Host",
    });
    const lostId = await seedPaneAndTodo({
      paneId: "pane_lost",
      agentId: "claude-code",
      title: "Lost Pane",
      watchPaneId: "pane_lost",
    });
    await useStore.getState().markAgentTodoRunning(drainingId, "pane_draining");
    await useStore.getState().markAgentTodoRunning(lostId, "pane_lost");

    await reconcileTodoList({ normalizeOnRestart: true });

    const q = useStore.getState().todoList;
    expect(q.find((t) => t.id === drainingId)).toMatchObject({
      state: "running",
      target: { agentId: "claude-code", paneId: "pane_draining" },
    });
    expect(q.find((t) => t.id === lostId)).toMatchObject({
      state: "pending",
      attempts: 1,
      target: { agentId: "claude-code" },
      watchPaneId: undefined,
    });
  });

  it("[B2] preserves cross-agent watchPaneId on surviving running/pending ToDos, clears exited watchPaneId and terminal failed watchPaneId", async () => {
    setPtyHostStatus({
      mode: "hosted",
      host_count: 1,
      live_sessions: 3,
      live_pane_ids: ["pane_codex", "pane_claude", "pane_bare_shell"],
      live_pane_agents: {
        pane_codex: "codex",
        pane_claude: "claude-code",
      },
    });
    const crossPendingId = await seedPaneAndTodo({
      paneId: "pane_codex",
      agentId: "codex",
      title: "Cross-agent Pending",
      watchPaneId: "pane_claude",
    });
    const crossRunningId = await seedPaneAndTodo({
      paneId: "pane_codex",
      agentId: "codex",
      title: "Cross-agent Running",
      watchPaneId: "pane_claude",
    });
    const bareWatchPendingId = await seedPaneAndTodo({
      paneId: "pane_codex",
      agentId: "codex",
      title: "Bare-shell Watch Pending",
      watchPaneId: "pane_bare_shell",
    });
    const preFailedId = await seedPaneAndTodo({
      paneId: "pane_codex",
      agentId: "codex",
      title: "Pre-existing Failed",
      watchPaneId: "pane_codex",
    });
    await useStore.getState().markAgentTodoRunning(crossRunningId, "pane_codex");
    await useStore.getState().transitionAgentTodo(preFailedId, "failed", "old error", "agent_failed");

    await reconcileTodoList({ normalizeOnRestart: true });

    const q = useStore.getState().todoList;
    expect(q.find((t) => t.id === crossPendingId)?.watchPaneId).toBe("pane_claude");
    expect(q.find((t) => t.id === crossRunningId)?.watchPaneId).toBe("pane_claude");
    expect(q.find((t) => t.id === bareWatchPendingId)?.watchPaneId).toBeUndefined();
    expect(q.find((t) => t.id === preFailedId)?.watchPaneId).toBeUndefined();
  });

  it("[B3] reobserveAgentTodo allows bare-shell surviving pane but blocks T4 foreign-agent takeover on preserved target.paneId", async () => {
    setPtyHostStatus({
      mode: "hosted",
      host_count: 1,
      live_sessions: 2,
      live_pane_ids: ["pane_shell", "pane_other_agent"],
      live_pane_agents: {
        pane_other_agent: "codex",
      },
    });
    const exitedId = await seedPaneAndTodo({
      paneId: "pane_shell",
      agentId: "claude-code",
      title: "Bare Shell Reobserve",
    });
    const swappedId = await seedPaneAndTodo({
      paneId: "pane_other_agent",
      agentId: "claude-code",
      title: "Swapped Foreign Agent",
    });
    await useStore.getState().markAgentTodoRunning(exitedId, "pane_shell");
    await useStore.getState().markAgentTodoRunning(swappedId, "pane_other_agent");
    await reconcileTodoList({ normalizeOnRestart: true });

    // Live registry knows pane_other_agent now runs codex (foreign agent); pane_shell has no agent.
    applyInteractionEvent({
      kind: "idle",
      tab_id: "pane_other_agent",
      agent_id: "codex",
      excerpt: "",
      options: [],
    });

    // Foreign-agent pane must be blocked with warning toast and remain failed(sensing_failed).
    await reobserveAgentTodo(swappedId);
    expect(toastWarningMock).toHaveBeenCalled();
    expect(useStore.getState().todoList.find((t) => t.id === swappedId)).toMatchObject({
      state: "failed",
      failCause: "sensing_failed",
    });
    expect(runAgentMock).not.toHaveBeenCalled();

    // Bare-shell surviving pane proceeds to running + triggers perception turn.
    await reobserveAgentTodo(exitedId);
    expect(useStore.getState().todoList.find((t) => t.id === exitedId)?.state).toBe("running");
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalled());
  });
});
